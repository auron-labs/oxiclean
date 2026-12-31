//! Pinned Rust toolchains that nothing selects any more. Removal goes through
//! `rustup toolchain uninstall`, never by deleting directories, so rustup's
//! own bookkeeping stays consistent.

use std::path::PathBuf;

use super::paths::tool_home;
use super::scope::{self, Ctx, Invocation, Sizing};
use super::{Busy, DevCache, Kind, Tool};
use crate::exec;

pub(super) static TOOLCHAINS: Tool = Tool {
    name: "rust toolchains",
    skip_name: "rustup",
    note: "re-download when a project pins it",
    redownload: true,
    busy: Some(Busy {
        names: &["cargo", "rustc", "rustup"],
        argv: &[],
        under_roots: false,
    }),
    kind: Kind::Toolchains,
};

/// A numeric version toolchain such as `1.95.0-x86_64-unknown-linux-gnu` or
/// `1.95-x86_64-unknown-linux-gnu`. Channels (`stable`, `nightly-*`) move on
/// their own and are always kept.
fn is_pinned_version(name: &str) -> bool {
    let version = name.split('-').next().unwrap_or_default();
    version.starts_with(|c: char| c.is_ascii_digit())
        && version.chars().all(|c| c.is_ascii_digit() || c == '.')
}

/// `selector` (as written in an override or toolchain file) selects `name`:
/// either exactly, or as a prefix that stops before the host triple.
fn selects(selector: &str, name: &str) -> bool {
    name == selector
        || name
            .strip_prefix(selector)
            .is_some_and(|rest| rest.starts_with('-'))
}

/// Installed toolchains from `rustup toolchain list`, with the ones rustup
/// itself annotates (default, active, override) set aside as in use.
fn parse_list(list: &str) -> Vec<&str> {
    list.lines()
        .filter(|line| !line.contains('('))
        .filter_map(|line| line.split_whitespace().next())
        .collect()
}

/// The toolchain of each `<directory>  <toolchain>` line of
/// `rustup override list`; `None` when a line has no toolchain.
fn parse_overrides(list: &str) -> Option<Vec<&str>> {
    if list.trim() == "no overrides" {
        return Some(Vec::new());
    }
    list.lines()
        .filter(|line| !line.trim().is_empty())
        .map(|line| line.split_whitespace().next_back())
        .collect()
}

/// The first word of `rustup show active-toolchain`, which may be followed by
/// an annotation such as `(default)` or `(overridden by '...')`.
fn parse_active(output: &str) -> Option<&str> {
    output.split_whitespace().next()
}

fn unused<'a>(list: &'a str, overrides: &[&str], active: &str) -> Vec<&'a str> {
    parse_list(list)
        .into_iter()
        .filter(|name| is_pinned_version(name))
        .filter(|name| !selects(active, name))
        .filter(|name| !overrides.iter().any(|selector| selects(selector, name)))
        .collect()
}

/// The toolchain directories of every installed pinned version that neither
/// the default, an override nor the current directory selects. Any failed
/// probe yields `None`: what is in use is then unknown.
fn unused_toolchains() -> Option<Vec<PathBuf>> {
    let list = exec::capture_user("rustup", &["toolchain", "list"], exec::PROBE_TIMEOUT)?;
    let overrides = exec::capture_user("rustup", &["override", "list"], exec::PROBE_TIMEOUT)?;
    let active = exec::capture_user("rustup", &["show", "active-toolchain"], exec::PROBE_TIMEOUT)?;
    let overrides = parse_overrides(&overrides)?;
    let home = tool_home("RUSTUP_HOME", ".rustup")?.join("toolchains");
    Some(
        unused(&list, &overrides, parse_active(&active)?)
            .into_iter()
            .map(|name| home.join(name))
            .collect(),
    )
}

pub(super) fn scan(ctx: &Ctx, tool: &'static Tool) -> Option<DevCache> {
    if !exec::which("rustup") {
        return None;
    }
    scope::scan_roots(ctx, tool, unused_toolchains(), Sizing::Walk)
}

/// Uninstall the scanned toolchains, provided the unused set is still the one
/// that was scanned.
pub(super) fn clean(c: &DevCache, ctx: &Ctx) -> u64 {
    let uninstall: Vec<[&str; 3]> = c
        .roots
        .iter()
        .filter_map(|root| Some(["toolchain", "uninstall", root.file_name()?.to_str()?]))
        .collect();
    let commands: Vec<Invocation<'_>> = uninstall
        .iter()
        .map(|args| Invocation {
            program: "rustup",
            args,
        })
        .collect();
    scope::run_owner(&[c], ctx, unused_toolchains(), &commands, &[])
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::dev::clean_row;
    use crate::test_support::{block, isolated, write_executable};
    use std::fs;

    const HOST: &str = "x86_64-unknown-linux-gnu";

    #[test]
    fn only_unselected_pinned_versions_are_unused() {
        let list = format!(
            "stable-{HOST} (default)\n1.100.0-{HOST}\n1.95-{HOST}\n1.95.0-{HOST}\n\
             1.89.0-{HOST}\nnightly-2025-01-01-{HOST}\nbeta-{HOST}\n1.81.0-{HOST} (override)\n"
        );
        assert_eq!(
            unused(&list, &["1.95.0", &format!("1.100.0-{HOST}")], "1.89.0"),
            [format!("1.95-{HOST}")]
        );
    }

    #[test]
    fn a_selector_matches_whole_version_segments_only() {
        assert!(selects("1.9", "1.9-x86_64"));
        assert!(!selects("1.9", "1.95.0-x86_64"));
    }

    #[test]
    fn overrides_are_the_last_word_of_each_line() {
        assert_eq!(parse_overrides("no overrides"), Some(vec![]));
        assert_eq!(
            parse_overrides("/home/me/my proj    1.95.0\n/srv/app  stable-x\n"),
            Some(vec!["1.95.0", "stable-x"])
        );
    }

    /// The fake rustup answers the probes from files and records uninstalls.
    #[test]
    fn unused_pinned_toolchains_are_uninstalled_through_rustup_when_deep() {
        let Some(base) = isolated(
            concat!(
                module_path!(),
                "::unused_pinned_toolchains_are_uninstalled_through_rustup_when_deep"
            ),
            "",
            |base| {
                let home = base.join("home");
                let toolchains = home.join(".rustup/toolchains");
                for name in ["1.99.0", "1.95.0", "1.89.0", "stable"] {
                    let dir = toolchains.join(format!("{name}-{HOST}"));
                    fs::create_dir_all(&dir).unwrap();
                    fs::write(dir.join("rustc"), b"0123456789").unwrap();
                }
                let bin = base.join("bin");
                fs::create_dir_all(&bin).unwrap();
                write_executable(
                    &bin.join("rustup"),
                    &format!(
                        r#"#!/bin/sh
case "$1 $2" in
  "toolchain list") printf '1.99.0-{HOST}\n1.95.0-{HOST}\n1.89.0-{HOST}\nstable-{HOST} (default)\n' ;;
  "override list") printf '/work/app  1.95.0\n' ;;
  "show active-toolchain") printf '1.95.0-{HOST} (overridden by /work/app)\n' ;;
  "toolchain uninstall") echo "$3" >> "{log}"; rm -rf "{toolchains}/$3" ;;
  *) exit 1 ;;
esac
"#,
                        log = base.join("uninstalled").display(),
                        toolchains = toolchains.display()
                    ),
                );
                vec![
                    ("HOME", home.into()),
                    ("PATH", format!("{}:/usr/bin:/bin", bin.display()).into()),
                ]
            },
        ) else {
            return;
        };
        let toolchains = base.join("home/.rustup/toolchains");
        let mut ctx = Ctx::new(false, |_| Some(false));
        ctx.home = Some(base.join("home"));

        let mut row = scan(&ctx, &TOOLCHAINS).unwrap();
        assert_eq!(row.size, 2 * block());
        assert_eq!(clean_row(&mut row, &ctx), 0, "re-download rows need --deep");
        assert!(toolchains.join(format!("1.99.0-{HOST}")).exists());

        ctx.deep = true;
        assert_eq!(clean_row(&mut row, &ctx), 2 * block());
        let log = fs::read_to_string(base.join("uninstalled")).unwrap();
        assert_eq!(
            log.lines().collect::<Vec<_>>(),
            [format!("1.99.0-{HOST}"), format!("1.89.0-{HOST}")]
        );
        for kept in ["1.95.0", "stable"] {
            assert!(toolchains.join(format!("{kept}-{HOST}")).exists());
        }
    }

    #[test]
    fn nothing_is_removed_when_a_probe_fails() {
        let Some(base) = isolated(
            concat!(module_path!(), "::nothing_is_removed_when_a_probe_fails"),
            "",
            |base| {
                let home = base.join("home");
                fs::create_dir_all(home.join(format!(".rustup/toolchains/1.99.0-{HOST}"))).unwrap();
                let bin = base.join("bin");
                fs::create_dir_all(&bin).unwrap();
                write_executable(
                    &bin.join("rustup"),
                    &format!(
                        "#!/bin/sh\n[ \"$2\" = list ] && [ \"$1\" = toolchain ] && echo '1.99.0-{HOST}' && exit 0\nexit 1\n"
                    ),
                );
                vec![("HOME", home.into()), ("PATH", bin.into())]
            },
        ) else {
            return;
        };
        assert!(unused_toolchains().is_none());
        let mut ctx = Ctx::new(true, |_| Some(false));
        ctx.home = Some(base.join("home"));
        assert!(scan(&ctx, &TOOLCHAINS).is_none());
    }
}
