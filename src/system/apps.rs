use std::os::unix::ffi::OsStrExt;
use std::path::{Path, PathBuf};

use colored::Colorize;

use super::{elevated_delete_under, elevated_rm, Delete};
use crate::cli::RunOptions;
use crate::detect::SystemInfo;
use crate::exec::{Listing, WhenEmpty};
use crate::{exec, output, removal, roots};

/// Number of installed Flatpak refs across both the user and system
/// installations. `--columns=ref` keeps the output one machine-stable token per
/// line, with no header, so counting non-empty lines is enough. A failed or
/// missing `flatpak` yields 0, which makes the caller's before/after difference
/// 0 — it reports "no unused runtimes" rather than inventing a count.
fn flatpak_ref_count() -> usize {
    exec::capture_trusted("flatpak", &["list", "--columns=ref"])
        .map(|out| out.lines().filter(|l| !l.trim().is_empty()).count())
        .unwrap_or(0)
}

pub(crate) fn flatpak(opts: RunOptions, sys: &SystemInfo) -> u64 {
    if !sys.has_flatpak {
        if opts.explicit {
            output::section("Flatpak");
            output::skip("Flatpak is not installed — skipped");
        }
        return 0;
    }
    output::section("Flatpak");

    if opts.dry_run {
        output::info("[DRY RUN] Would clean Flatpak unused runtimes & cache");
        if opts.deep {
            output::info("[DRY RUN] Would also repair Flatpak installation");
        }
        return 0;
    }

    // Count installed refs around the uninstall instead of reading flatpak's
    // own words. "Nothing unused to uninstall" is a translated string, so
    // matching it would silently stop working outside an English locale;
    // counting lines works everywhere. Both scopes are collapsed into one
    // number because the user/system split is an implementation detail — what
    // they want to know is how many runtimes went away.
    let before = flatpak_ref_count();

    // Without a scope flag each run reaches for both installations: the user
    // one would ask for authorisation, and the root one would take root's own.
    let user_ok = exec::run_quiet("flatpak", &["uninstall", "--user", "--unused", "-y"], &[]);
    let system_ok = exec::elevated_quiet("flatpak", &["uninstall", "--system", "--unused", "-y"]);
    if !user_ok {
        output::error("Failed to remove unused runtimes from the user installation");
    }
    if !system_ok {
        output::error("Failed to remove unused runtimes from the system installation");
    }

    match before.saturating_sub(flatpak_ref_count()) {
        0 if user_ok && system_ok => output::success("No unused runtimes"),
        0 => {}
        n => output::success(&format!("Removed {n} unused runtime(s)")),
    }

    if opts.deep {
        if exec::elevated_quiet("flatpak", &["repair"]) {
            output::success("Flatpak installation repaired");
        } else {
            output::error("Flatpak repair failed");
        }
    }

    let mut freed =
        roots::xdg_data_join("flatpak/repo/tmp").map_or(0, |dir| removal::rm_contents(&dir));
    freed += clear_var_tmp_caches(Path::new("/var/tmp"));
    if !elevated_delete_under(Path::new("/var/lib/flatpak/repo/tmp"), Delete::Contents) {
        output::error("Could not clear /var/lib/flatpak/repo/tmp");
    }

    // The runtime count above is already this section's result line, so only
    // add a second one when the tmp-dir sweep actually reclaimed something.
    if freed > 0 {
        output::success(&format!("Freed {}", output::format_size(freed).green()));
    }

    freed
}

/// The `flatpak-cache-*` directories directly in `dir`, which is all flatpak
/// makes there. Deeper matches, files and links belong to other programs and
/// users.
fn var_tmp_caches(dir: &Path) -> Vec<PathBuf> {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return Vec::new();
    };
    entries
        .flatten()
        .filter(|entry| entry.file_name().as_bytes().starts_with(b"flatpak-cache-"))
        .filter(|entry| entry.file_type().is_ok_and(|kind| kind.is_dir()))
        .map(|entry| entry.path())
        .collect()
}

/// Remove the top-level Flatpak caches in `dir`; returns the bytes freed.
fn clear_var_tmp_caches(dir: &Path) -> u64 {
    let caches = var_tmp_caches(dir);
    if caches.is_empty() {
        return 0;
    }
    let size = caches.iter().map(|cache| removal::dir_size(cache)).sum();
    if elevated_rm(&caches, true) {
        size
    } else {
        output::error("Failed to clear Flatpak caches in /var/tmp");
        0
    }
}

/// The `(name, revision)` of each disabled revision in `snap list --all`.
///
/// The columns are `Name Version Rev Tracking Publisher Notes`, and Notes is a
/// comma-separated list. Only it decides: a snap or publisher with `disabled` in
/// its name is not a disabled revision.
fn disabled_revisions(listing: &str) -> Vec<(&str, &str)> {
    listing
        .lines()
        .filter_map(|line| {
            let fields: Vec<&str> = line.split_whitespace().collect();
            let notes = fields.last().filter(|_| fields.len() >= 6)?;
            notes
                .split(',')
                .any(|note| note == "disabled")
                .then(|| (fields[0], fields[2]))
        })
        .collect()
}

pub(crate) fn snap(opts: RunOptions, sys: &SystemInfo) -> u64 {
    if !sys.has_snap {
        if opts.explicit {
            output::section("Snap");
            output::skip("Snap is not installed — skipped");
        }
        return 0;
    }
    output::section("Snap");

    if opts.dry_run {
        output::info("[DRY RUN] Would remove disabled snap revisions & cache");
        return 0;
    }

    let listing = exec::list_trusted("snap", &["list", "--all"], WhenEmpty::Exit0);
    let out = match &listing {
        Listing::Found(out) => out.as_str(),
        _ => "",
    };
    let disabled = disabled_revisions(out);

    if listing == Listing::Failed {
        output::error("Could not list snaps (snap list --all failed)");
    } else if disabled.is_empty() {
        output::info("No disabled snap revisions found");
    } else {
        output::info(&format!("Found {} disabled revision(s)", disabled.len()));
        for (name, rev) in &disabled {
            output::info(&format!("Removing {name} (rev {rev})..."));
            if exec::elevated_quiet("snap", &["remove", name, "--revision", rev]) {
                output::success(&format!("Removed {name} rev {rev}"));
            } else {
                output::error(&format!("Failed to remove {name} rev {rev}"));
            }
        }
    }

    let cache = Path::new("/var/lib/snapd/cache");
    let size = removal::dir_size(cache);
    if size == 0 {
        return 0;
    }
    if !elevated_delete_under(cache, Delete::Files) {
        output::error("Failed to clear snap cache");
        return 0;
    }
    output::success(&format!("Freed {}", output::format_size(size).green()));
    size
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_var_tmp_caches_are_top_level_flatpak_cache_directories_only() {
        let dir = tempfile::tempdir().unwrap();
        for path in [
            "flatpak-cache-abc",
            "other",
            "systemd-private-1/tmp/flatpak-cache-nested",
        ] {
            std::fs::create_dir_all(dir.path().join(path)).unwrap();
        }
        // `/var/tmp` is open to everyone: these are not flatpak's.
        std::fs::write(dir.path().join("flatpak-cache-file"), b"x").unwrap();
        std::os::unix::fs::symlink("other", dir.path().join("flatpak-cache-link")).unwrap();
        assert_eq!(
            var_tmp_caches(dir.path()),
            [dir.path().join("flatpak-cache-abc")]
        );
    }

    #[test]
    fn test_only_the_notes_column_decides_what_is_a_disabled_revision() {
        let listing = "\
Name            Version       Rev    Tracking       Publisher     Notes
chromium        98.0.4758.80  1899   latest/stable  canonical*    disabled
chromium        99.0.4844.51  1927   latest/stable  canonical*    -
code            d6ee99e4      87     latest/stable  vscode*       disabled,classic
core18          20211028      2253   latest/stable  canonical*    base,disabled
disabled-notes  1.0           5      latest/stable  someone       -
undisabled      2.0           6      latest/stable  disabled-dev  classic
odd-notes       1.0           8      latest/stable  pub           redisabled
short row 1 2 disabled
";
        assert_eq!(
            disabled_revisions(listing),
            [("chromium", "1899"), ("code", "87"), ("core18", "2253")]
        );
    }
}
