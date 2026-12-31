//! System cleanup operations: package caches and orphans, AUR helper caches,
//! Nix GC, the user cache, Flatpak/Snap, journal, trash, crash dumps and TRIM.
//! Each submodule owns one section of the run; `main` calls the entry points
//! re-exported here.
//!
//! Helper commands are captured by default (`exec::*_quiet`): cache-clearing
//! commands emit several lines each and on a full `--all` run their output
//! would bury the section results. Captured stderr is replayed on failure;
//! `--verbose` turns capturing off in human mode, JSON always captures.
//!
//! Three kinds of command stay on the plain `exec::run`/`exec::elevated`
//! because hiding them would cost the user something real rather than noise:
//!
//!   1. Package *removal* (`pacman -Rns`, `apt-get autoremove`, `emerge
//!      --depclean`, ...) is destructive and slow. On a btrfs system with
//!      snapper hooks it takes tens of seconds; silence would read as a hang.
//!   2. Nix garbage collection routinely runs for minutes.
//!   3. `fstrim --verbose` prints the result itself; no oxiclean-generated
//!      line carries the same information.
//!
//! The line is: hide chatter, never results or progress.

mod apps;
mod aur;
mod coredumps;
mod journal;
mod nix;
mod packages;
mod trash;
mod trim;
mod user_cache;

pub(crate) use apps::{flatpak, snap};
pub(crate) use aur::aur_cache;
pub(crate) use coredumps::coredumps;
pub(crate) use journal::journal;
pub(crate) use packages::{orphans, pkg_cache};
pub(crate) use trash::trash;
pub(crate) use trim::trim;
pub(crate) use user_cache::{is_spared_anyway, user_cache};

use std::fs;
use std::io;
use std::path::{Path, PathBuf};

use crate::cli::RunOptions;
use crate::mounts::MountTable;
use crate::{exec, output};

/// Sizes printed by journalctl and Nix use binary multiples (`48.1M`, `2.3 MiB`).
const BINARY_SIZE: parse_size::Config = parse_size::Config::new().with_binary();

/// Whether to run a destructive "deep" step: `--deep` always runs it, `--yes`
/// without `--deep` never does (a non-interactive run must not escalate),
/// otherwise ask (which `--json` declines).
pub(super) fn should_deep(opts: RunOptions, prompt: &str) -> bool {
    if opts.deep {
        return true;
    }
    if opts.yes {
        return false;
    }
    output::confirm(prompt)
}

/// Which entries [`elevated_delete_under`] removes.
#[derive(Clone, Copy)]
pub(super) enum Delete {
    /// Everything below the directory; the directory itself stays.
    Contents,
    /// Regular files at any depth; the directory tree stays.
    Files,
}

/// Delete entries under a root-owned directory through the privilege helper.
/// A directory that does not exist has nothing to delete and counts as success.
/// One with something mounted inside it is left alone, and so is every
/// directory when the list of mounts cannot be read.
#[must_use]
pub(super) fn elevated_delete_under(dir: &Path, what: Delete) -> bool {
    delete_under(dir, what, MountTable::load().as_ref(), |args| {
        exec::elevated_quiet("find", args)
    })
}

fn delete_under(
    dir: &Path,
    what: Delete,
    mounts: Option<&MountTable>,
    find: impl FnOnce(&[&str]) -> bool,
) -> bool {
    // `find` does not follow a link it starts from: it would delete nothing and
    // report success.
    let real = match fs::canonicalize(dir) {
        Ok(real) => real,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return true,
        Err(error) => {
            output::warning(&format!("Could not resolve {}: {error}", dir.display()));
            return false;
        }
    };
    if !real.is_dir() {
        return true;
    }
    let Some(mounts) = mounts else {
        output::warning(&format!(
            "Could not read the list of mounts, so {} was left alone",
            dir.display()
        ));
        return false;
    };
    if let Some(mount) = mounts.mount_points_below(&real).first() {
        output::warning(&format!(
            "Left {} alone: another file system is mounted at {}",
            dir.display(),
            mount.display()
        ));
        return false;
    }
    let Some(real) = real.to_str() else {
        return false;
    };
    let selector = match what {
        Delete::Contents => ["-mindepth", "1"],
        Delete::Files => ["-type", "f"],
    };
    // `-xdev` covers a file system mounted after the list was read.
    find(&[real, "-xdev", selector[0], selector[1], "-delete"])
}

/// `rm` arguments for `paths`. The `--` keeps a path that starts with `-` from
/// being read as an option; a path that is not UTF-8 cannot be passed.
fn rm_args(paths: &[PathBuf], recursive: bool) -> Option<Vec<&str>> {
    let mut args = vec![if recursive { "-rf" } else { "-f" }, "--"];
    for path in paths {
        args.push(path.to_str()?);
    }
    Some(args)
}

/// Remove exactly `paths` through the privilege helper.
#[must_use]
pub(super) fn elevated_rm(paths: &[PathBuf], recursive: bool) -> bool {
    rm_args(paths, recursive).is_some_and(|args| exec::elevated_quiet("rm", &args))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_should_deep_never_escalates_on_yes_alone() {
        let opts = |deep, yes| RunOptions {
            deep,
            yes,
            ..RunOptions::default()
        };
        assert!(should_deep(opts(true, false), "irrelevant"));
        assert!(should_deep(opts(true, true), "irrelevant"));
        assert!(!should_deep(opts(false, true), "irrelevant"));
    }

    #[test]
    fn test_delete_under_runs_find_on_the_real_directory_and_stays_on_it() {
        use crate::test_support::projects::mount_table;
        let tmp = tempfile::tempdir().unwrap();
        let real = fs::canonicalize(tmp.path()).unwrap().join("real");
        fs::create_dir_all(&real).unwrap();
        let link = tmp.path().join("link");
        std::os::unix::fs::symlink(&real, &link).unwrap();
        let none = mount_table(&[(Path::new("/"), Some(true)), (&real, Some(true))]);

        let mut ran = Vec::new();
        assert!(delete_under(&link, Delete::Files, Some(&none), |args| {
            ran = args.iter().map(ToString::to_string).collect();
            true
        }));
        assert_eq!(
            ran,
            [real.to_str().unwrap(), "-xdev", "-type", "f", "-delete"]
        );

        let inside = mount_table(&[(&real.join("mnt"), Some(true))]);
        for mounts in [Some(&inside), None] {
            assert!(!delete_under(&link, Delete::Contents, mounts, |_| panic!(
                "find was run"
            )));
        }
        assert!(delete_under(
            &tmp.path().join("missing"),
            Delete::Files,
            None,
            |_| { panic!("find was run") }
        ));
    }

    #[test]
    fn test_rm_args_end_options_before_paths() {
        let paths = [PathBuf::from("-rf-looking"), PathBuf::from("/var/crash/a")];
        assert_eq!(
            rm_args(&paths, true).unwrap(),
            ["-rf", "--", "-rf-looking", "/var/crash/a"]
        );
        assert_eq!(rm_args(&paths[1..], false).unwrap()[0], "-f");
    }

    #[test]
    fn test_rm_args_reject_non_utf8_paths() {
        use std::ffi::OsString;
        use std::os::unix::ffi::OsStringExt;
        let paths = [PathBuf::from(OsString::from_vec(
            b"/var/crash/\xff".to_vec(),
        ))];
        assert!(rm_args(&paths, false).is_none());
    }
}
