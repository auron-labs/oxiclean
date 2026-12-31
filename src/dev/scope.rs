//! What every tool shares: validating the roots a row may touch, scanning and
//! sizing them, removing measured contents, and running an owner command only
//! while its scope is still the one that was scanned.

use std::cell::Cell;
use std::fs::Metadata;
use std::path::{Path, PathBuf};
use std::time::SystemTime;

use super::{DevCache, Held, Tool};
use crate::process::ProcessMatcher;
use crate::removal::{self, MeasuredContents};
use crate::{exec, output, roots};

/// Run-wide settings and the facts a run reads once: the home directory that
/// anchors root validation, the clock, and how to ask whether a tool is
/// running (replaceable so tests need no real processes).
pub(super) struct Ctx {
    pub(super) deep: bool,
    pub(super) home: Option<PathBuf>,
    pub(super) now: SystemTime,
    pub(super) running: fn(&ProcessMatcher<'_>) -> Option<bool>,
    warned: Cell<bool>,
}

impl Ctx {
    pub(super) fn new(deep: bool, running: fn(&ProcessMatcher<'_>) -> Option<bool>) -> Self {
        Self {
            deep,
            home: roots::home_dir(),
            now: SystemTime::now(),
            running,
            warned: Cell::new(false),
        }
    }

    /// A run reports its first unsafe or unresolvable scope only; more warnings
    /// would add noise without making a skipped action any safer.
    pub(super) fn warn(&self, name: &str) {
        if self.warned.replace(true) {
            return;
        }
        output::warning(&format!(
            "Skipped {name}: its cache location could not be verified as safe to clean"
        ));
    }

    pub(super) fn running(&self, matcher: &ProcessMatcher<'_>) -> Option<bool> {
        (self.running)(matcher)
    }

    /// Nothing runs from or inside `path`; an unreadable process table counts
    /// as busy.
    pub(super) fn idle(&self, path: &Path) -> bool {
        self.running(&ProcessMatcher {
            names: &[],
            argv: &[],
            under: &[path.to_path_buf()],
        }) == Some(false)
    }

    /// Validate every root before inspecting it. One unsafe root makes a
    /// command's scope unknowable, so the whole set is rejected rather than
    /// quietly narrowed to the roots that happened to be safe. Roots that do
    /// not exist are dropped.
    pub(super) fn validate(&self, paths: Vec<PathBuf>) -> Option<Vec<PathBuf>> {
        let home = self.home.as_deref()?;
        let mut roots = Vec::new();
        for path in paths {
            match roots::validate_user_cache_root(&path, home) {
                roots::UserCacheRoot::Safe(path) => {
                    if roots.contains(&path) {
                        return None;
                    }
                    roots.push(path);
                }
                roots::UserCacheRoot::Missing => {}
                roots::UserCacheRoot::Unsafe(_) => return None,
            }
        }
        Some(roots)
    }
}

/// Keep a complete root set for scope validation while measuring each nested
/// tree only once (Composer's child caches live under its `cache-dir`).
pub(super) fn non_overlapping_roots(roots: &[PathBuf]) -> Vec<PathBuf> {
    roots
        .iter()
        .filter(|root| {
            !roots
                .iter()
                .any(|other| other != *root && root.starts_with(other))
        })
        .cloned()
        .collect()
}

/// How a scanned row's size is established.
#[derive(Clone, Copy)]
pub(super) enum Sizing {
    /// Snapshot the contents; cleaning removes exactly what was snapshotted.
    Removal,
    /// Walk the roots; an owner command does the cleaning.
    Walk,
    /// The owner command reported the size.
    Reported(u64),
    /// The roots hold more than the cache, so the row advertises the command
    /// without a size.
    Unsized,
}

/// Validate `paths` and build the row for them, or warn when they cannot be
/// validated. Rows with nothing to clean are omitted.
pub(super) fn scan_roots(
    ctx: &Ctx,
    tool: &'static Tool,
    paths: Option<Vec<PathBuf>>,
    sizing: Sizing,
) -> Option<DevCache> {
    let Some(roots) = paths.and_then(|paths| ctx.validate(paths)) else {
        ctx.warn(tool.name);
        return None;
    };
    let action_roots = non_overlapping_roots(&roots);
    let (size, held) = match sizing {
        Sizing::Removal => {
            let Some((size, snapshots)) = snapshot(&action_roots) else {
                ctx.warn(tool.name);
                return None;
            };
            (size, Held::Measured(snapshots))
        }
        Sizing::Walk => (bytes_in(&action_roots), Held::Nothing),
        Sizing::Reported(size) => (size, Held::Nothing),
        Sizing::Unsized => {
            return (!roots.is_empty())
                .then(|| DevCache::new(tool, 0, roots, action_roots, Held::Nothing));
        }
    };
    (size > 0).then(|| DevCache::new(tool, size, roots, action_roots, held))
}

fn snapshot(action_roots: &[PathBuf]) -> Option<(u64, Vec<MeasuredContents>)> {
    let snapshots = action_roots
        .iter()
        .map(|root| MeasuredContents::scan(root).ok())
        .collect::<Option<Vec<_>>>()?;
    let size = snapshots
        .iter()
        .try_fold(0u64, |total, snapshot| total.checked_add(snapshot.bytes()))?;
    Some((size, snapshots))
}

pub(super) fn bytes_in(roots: &[PathBuf]) -> u64 {
    roots.iter().map(|path| removal::dir_size(path)).sum()
}

/// Remove the snapshotted entries that `remove` still accepts. A row without a
/// snapshot (its cleaning mode changed since the scan) is left alone.
pub(super) fn clean_measured(
    c: &mut DevCache,
    ctx: &Ctx,
    mut remove: impl FnMut(&Path, &Metadata) -> bool,
) -> u64 {
    let Held::Measured(snapshots) = std::mem::replace(&mut c.held, Held::Nothing) else {
        ctx.warn(c.name);
        return 0;
    };
    snapshots
        .into_iter()
        .map(|snapshot| snapshot.remove_selected(&mut remove))
        .sum()
}

/// One command an owner tool runs.
pub(super) struct Invocation<'a> {
    pub(super) program: &'a str,
    pub(super) args: &'a [&'a str],
}

/// Run owner commands for `rows`, but only while the roots `current` resolves
/// to are still the ones scanned. Returns the bytes freed from the rows' roots.
///
/// The commands' output is captured, so each one is announced, and each row
/// gets a result line.
///
/// The scope is checked once, before the first command: a command may remove
/// its own root, which would make a re-check between commands fail for the rest
/// of one planned sequence. A failed or timed-out command leaves the outcome
/// unknown, so later commands do not run and nothing is credited.
pub(super) fn run_owner(
    rows: &[&DevCache],
    ctx: &Ctx,
    current: Option<Vec<PathBuf>>,
    commands: &[Invocation<'_>],
    envs: &[(&str, &Path)],
) -> u64 {
    if !scope_matches(rows, ctx, current) {
        ctx.warn(rows[0].name);
        return 0;
    }
    let before: Vec<u64> = rows.iter().map(|row| bytes_in(&row.action_roots)).collect();
    let name = rows[0].name;
    let failed = commands.iter().find_map(|command| {
        let program = Path::new(command.program)
            .file_name()
            .map_or(command.program.into(), |file| file.to_string_lossy());
        let line = format!("{program} {}", command.args.join(" "));
        output::info(&format!("Cleaning {name}: {line}"));
        // Keeps helper chatter out of JSON output; verbose mode still shows it.
        let ok = exec::run_quiet_user(command.program, command.args, exec::OWNER_TIMEOUT, envs);
        (!ok).then_some(line)
    });
    if let Some(line) = failed {
        output::error(&format!("{name}: `{line}` failed"));
        return 0;
    }
    rows.iter()
        .zip(before)
        .map(|(row, before)| {
            let freed = before.saturating_sub(bytes_in(&row.action_roots));
            if freed > 0 {
                output::success(&format!("{}: {}", row.name, output::format_size(freed)));
            } else if row.size > 0 {
                output::info(&format!("{}: nothing freed", row.name));
            } else {
                // A row without a size still says that its cleanup ran.
                output::success(&format!("{}: cleaned (size not measured)", row.name));
            }
            freed
        })
        .sum()
}

/// The scanned roots and the currently resolved roots are the same set, and
/// every root the rows act on is among them.
fn scope_matches(rows: &[&DevCache], ctx: &Ctx, current: Option<Vec<PathBuf>>) -> bool {
    let Some(current) = current.and_then(|paths| ctx.validate(paths)) else {
        return false;
    };
    let scanned = &rows[0].roots;
    scanned.len() == current.len()
        && scanned.iter().all(|root| current.contains(root))
        && rows
            .iter()
            .all(|row| row.action_roots.iter().all(|root| current.contains(root)))
}

#[cfg(test)]
pub(super) mod tests {
    use super::*;
    use crate::test_support::{block, write_executable};
    use std::fs;
    use tempfile::TempDir;

    pub(in crate::dev) static TEST_TOOL: Tool = Tool {
        name: "fixture",
        skip_name: "fixture",
        note: "",
        redownload: false,
        busy: None,
        kind: super::super::Kind::Remove(|| None),
    };

    /// A context whose home is a fresh directory inside `base`, with a fixed
    /// process answer.
    pub(in crate::dev) fn ctx(
        base: &TempDir,
        running: fn(&ProcessMatcher<'_>) -> Option<bool>,
    ) -> Ctx {
        let home = base.path().join("home");
        fs::create_dir_all(&home).unwrap();
        let mut ctx = Ctx::new(false, running);
        ctx.home = Some(home);
        ctx
    }

    #[expect(
        clippy::unnecessary_wraps,
        reason = "the signature is fixed by the function pointer it is used as"
    )]
    pub(in crate::dev) fn idle(_: &ProcessMatcher<'_>) -> Option<bool> {
        Some(false)
    }

    pub(in crate::dev) fn cache_in(base: &TempDir, name: &str, files: &[(&str, &[u8])]) -> PathBuf {
        let root = base.path().join(name);
        for (file, contents) in files {
            let path = root.join(file);
            fs::create_dir_all(path.parent().unwrap()).unwrap();
            fs::write(path, contents).unwrap();
        }
        root
    }

    #[test]
    fn validation_rejects_the_whole_set_when_one_root_is_unsafe() {
        let base = tempfile::tempdir().unwrap();
        let ctx = ctx(&base, idle);
        let good = cache_in(&base, "good", &[("a", b"x")]);
        let canonical = fs::canonicalize(&good).unwrap();

        assert_eq!(
            ctx.validate(vec![good.clone()]),
            Some(vec![canonical.clone()])
        );
        assert_eq!(
            ctx.validate(vec![good.clone(), base.path().join("missing")]),
            Some(vec![canonical]),
            "a missing root is dropped"
        );
        assert_eq!(
            ctx.validate(vec![good.clone(), PathBuf::from("/tmp")]),
            None
        );
        assert_eq!(
            ctx.validate(vec![good.clone(), good]),
            None,
            "duplicate roots"
        );
    }

    #[test]
    fn nested_roots_are_measured_once() {
        let base = tempfile::tempdir().unwrap();
        let ctx = ctx(&base, idle);
        let cache = cache_in(&base, "composer", &[("files/archive", b"package")]);
        let neighbor = cache_in(&base, "project", &[("composer.json", b"keep")]);

        let mut row = scan_roots(
            &ctx,
            &TEST_TOOL,
            Some(vec![cache.clone(), cache.join("files")]),
            Sizing::Removal,
        )
        .unwrap();
        assert_eq!(row.size, block());
        assert_eq!(clean_measured(&mut row, &ctx, |_, _| true), block());
        assert!(!cache.join("files").exists());
        assert!(neighbor.join("composer.json").exists());
    }

    #[test]
    fn scanning_skips_missing_and_empty_roots() {
        let base = tempfile::tempdir().unwrap();
        let ctx = ctx(&base, idle);
        let empty = cache_in(&base, "empty", &[]);
        fs::create_dir_all(&empty).unwrap();
        for sizing in [Sizing::Removal, Sizing::Walk] {
            let missing = Some(vec![base.path().join("missing")]);
            assert!(scan_roots(&ctx, &TEST_TOOL, missing, sizing).is_none());
        }
        assert!(scan_roots(&ctx, &TEST_TOOL, Some(vec![empty.clone()]), Sizing::Removal).is_none());
        assert!(scan_roots(&ctx, &TEST_TOOL, Some(vec![empty]), Sizing::Walk).is_none());
    }

    #[test]
    fn measured_removal_refuses_a_replaced_entry() {
        let base = tempfile::tempdir().unwrap();
        let ctx = ctx(&base, idle);
        let cache = cache_in(&base, "cache", &[("entry", b"five!")]);
        let mut row =
            scan_roots(&ctx, &TEST_TOOL, Some(vec![cache.clone()]), Sizing::Removal).unwrap();
        fs::rename(cache.join("entry"), cache.join("old")).unwrap();
        fs::write(cache.join("entry"), b"replacement").unwrap();

        assert_eq!(clean_measured(&mut row, &ctx, |_, _| true), 0);
        assert!(cache.join("entry").exists() && cache.join("old").exists());
    }

    #[test]
    fn measured_removal_needs_a_snapshot() {
        let base = tempfile::tempdir().unwrap();
        let ctx = ctx(&base, idle);
        let cache = cache_in(&base, "cache", &[("entry", b"data")]);
        let mut row =
            scan_roots(&ctx, &TEST_TOOL, Some(vec![cache.clone()]), Sizing::Walk).unwrap();

        assert_eq!(clean_measured(&mut row, &ctx, |_, _| true), 0);
        assert!(cache.join("entry").exists());
    }

    fn owner_row(base: &TempDir, ctx: &Ctx) -> (DevCache, PathBuf) {
        let cache = cache_in(base, "cache", &[("entry", b"cache")]);
        let row = scan_roots(ctx, &TEST_TOOL, Some(vec![cache.clone()]), Sizing::Walk).unwrap();
        (row, fs::canonicalize(cache).unwrap())
    }

    #[test]
    fn owner_commands_stop_at_the_first_failure() {
        let base = tempfile::tempdir().unwrap();
        let ctx = ctx(&base, idle);
        let (row, cache) = owner_row(&base, &ctx);
        let tool = base.path().join("fake-owner");
        write_executable(
            &tool,
            "#!/bin/sh\ncase \"$1\" in fail) exit 7 ;; mutate) : > \"$2\" ;; esac\n",
        );
        let marker = base.path().join("later-command-ran");
        let marker_arg = marker.to_str().unwrap();
        let program = tool.to_str().unwrap();
        let commands = [
            Invocation {
                program,
                args: &["fail"],
            },
            Invocation {
                program,
                args: &["mutate", marker_arg],
            },
        ];

        assert_eq!(
            run_owner(&[&row], &ctx, Some(vec![cache]), &commands, &[]),
            0
        );
        assert!(
            !marker.exists(),
            "a later command ran after the owner failed"
        );
    }

    #[test]
    fn owner_commands_run_only_while_the_scope_is_unchanged() {
        let base = tempfile::tempdir().unwrap();
        let ctx = ctx(&base, idle);
        let (row, cache) = owner_row(&base, &ctx);
        let other = cache_in(&base, "other", &[("keep", b"x")]);
        let tool = base.path().join("fake-owner");
        write_executable(&tool, "#!/bin/sh\n/bin/rm -rf \"$1\"/*\n");
        let program = tool.to_str().unwrap();
        let args = [cache.to_str().unwrap()];
        let commands = [Invocation {
            program,
            args: &args,
        }];

        for current in [
            None,
            Some(vec![fs::canonicalize(&other).unwrap()]),
            Some(vec![cache.clone(), fs::canonicalize(&other).unwrap()]),
        ] {
            assert_eq!(run_owner(&[&row], &ctx, current, &commands, &[]), 0);
            assert!(cache.join("entry").exists(), "ran against a changed scope");
        }
        assert_eq!(
            run_owner(&[&row], &ctx, Some(vec![cache.clone()]), &commands, &[]),
            block()
        );
        assert!(!cache.join("entry").exists());
    }
}
