//! AI coding agents' caches: Codex logs and marketplace staging, and
//! opencode's provider cache and snapshot repositories.

use std::cell::Cell;
use std::ffi::OsStr;
use std::fs::Metadata;
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime};

use super::paths::tool_home;
use super::scope::{self, Ctx};
use super::{Busy, DevCache, Held, Kind, Stale, Tool};
use crate::removal::MeasuredContents;
use crate::roots;

const DAY: Duration = Duration::from_secs(24 * 60 * 60);
const CODEX_LOG_RETENTION: Duration = Duration::from_secs(30 * 24 * 60 * 60);
const CODEX_STAGING_RETENTION: Duration = DAY;
const OPENCODE_SNAPSHOT_RETENTION: Duration = Duration::from_secs(30 * 24 * 60 * 60);

/// `$CODEX_HOME`, else `~/.codex`.
pub(super) fn codex_home() -> Option<PathBuf> {
    tool_home("CODEX_HOME", ".codex")
}

fn older_than(metadata: &Metadata, now: SystemTime, retention: Duration) -> bool {
    metadata
        .modified()
        .ok()
        .and_then(|modified| now.duration_since(modified).ok())
        .is_some_and(|age| age > retention)
}

fn stale_codex_log(name: &OsStr, metadata: &Metadata, now: SystemTime) -> bool {
    metadata.is_file()
        && !name.to_string_lossy().contains(".sqlite")
        && older_than(metadata, now, CODEX_LOG_RETENTION)
}

fn stale_codex_marketplace_upgrade(name: &OsStr, metadata: &Metadata, now: SystemTime) -> bool {
    metadata.is_dir()
        && !metadata.file_type().is_symlink()
        && name.as_encoded_bytes().starts_with(b"marketplace-upgrade-")
        && older_than(metadata, now, CODEX_STAGING_RETENTION)
}

const CODEX_BUSY: Busy = Busy {
    names: &["codex"],
    argv: &[],
    under_roots: false,
};

pub(super) static CODEX_LOGS: Tool = Tool {
    name: "codex logs",
    skip_name: "codex",
    note: "logs older than 30 days",
    redownload: false,
    busy: Some(CODEX_BUSY),
    kind: Kind::Selected {
        root: || codex_home().map(|home| home.join("log")),
        stale: stale_codex_log,
    },
};

pub(super) static CODEX_STAGING: Tool = Tool {
    name: "codex marketplace staging",
    skip_name: "codex",
    note: "abandoned upgrades older than 24 hours",
    redownload: false,
    busy: Some(Busy {
        under_roots: true,
        ..CODEX_BUSY
    }),
    kind: Kind::Selected {
        root: || codex_home().map(|home| home.join(".tmp/marketplaces/.staging")),
        stale: stale_codex_marketplace_upgrade,
    },
};

pub(super) static OPENCODE: Tool = Tool {
    name: "opencode",
    skip_name: "opencode",
    note: "re-download provider packages",
    redownload: true,
    busy: Some(Busy {
        names: &["opencode"],
        argv: &[],
        under_roots: false,
    }),
    kind: Kind::Remove(|| roots::xdg_cache_join("opencode").map(|path| vec![path])),
};

pub(super) static OPENCODE_SNAPSHOTS: Tool = Tool {
    name: "opencode snapshots",
    skip_name: "opencode",
    note: "orphaned or idle 30+ days",
    redownload: false,
    busy: None,
    kind: Kind::Snapshots(|| roots::xdg_data_join("opencode/snapshot")),
};

/// A row for the entries of `root` that `stale` selects. A selection of
/// zero-byte entries still makes a row, since removing them is still work.
pub(super) fn scan_selected(
    ctx: &Ctx,
    tool: &'static Tool,
    root: Option<PathBuf>,
    stale: Stale,
) -> Option<DevCache> {
    let Some(roots) = root.and_then(|root| ctx.validate(vec![root])) else {
        ctx.warn(tool.name);
        return None;
    };
    let root = roots.first()?;
    let selected = Cell::new(false);
    let Ok(snapshot) = MeasuredContents::scan_selected(root, |entry, metadata| {
        let hit = stale(entry, metadata, ctx.now);
        selected.set(selected.get() || hit);
        hit
    }) else {
        ctx.warn(tool.name);
        return None;
    };
    selected.get().then(|| {
        DevCache::new(
            tool,
            snapshot.bytes(),
            roots.clone(),
            roots,
            Held::Measured(vec![snapshot]),
        )
    })
}

/// Removes only entries that are still selected when they are reached.
pub(super) fn clean_selected(c: &mut DevCache, ctx: &Ctx, stale: Stale) -> u64 {
    scope::clean_measured(c, ctx, |path, metadata| {
        stale(path.file_name().unwrap_or_default(), metadata, ctx.now)
    })
}

/// opencode keeps one git repository per project worktree under
/// `snapshot/<project>/<worktree>` for undo. A repository is prunable once
/// its worktree is gone, or after a month without a new snapshot.
fn prunable_opencode_snapshot(repo: &Path, metadata: &Metadata, now: SystemTime) -> bool {
    if !metadata.is_dir() || metadata.file_type().is_symlink() {
        return false;
    }
    let Ok(config) = std::fs::read_to_string(repo.join("config")) else {
        return false;
    };
    let Some(worktree) = config
        .lines()
        .find_map(|line| line.trim().strip_prefix("worktree = "))
        .map(Path::new)
        .filter(|worktree| worktree.is_absolute())
    else {
        return false;
    };
    match std::fs::symlink_metadata(worktree) {
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return true,
        Err(_) => return false,
        Ok(_) => {}
    }
    ["", "index", "HEAD"]
        .iter()
        .filter_map(|name| {
            std::fs::symlink_metadata(repo.join(name))
                .ok()?
                .modified()
                .ok()
        })
        .max()
        .and_then(|last_used| now.duration_since(last_used).ok())
        .is_some_and(|age| age > OPENCODE_SNAPSHOT_RETENTION)
}

pub(super) fn scan_snapshots(
    ctx: &Ctx,
    tool: &'static Tool,
    root: Option<PathBuf>,
) -> Option<DevCache> {
    let Some(roots) = root.and_then(|root| ctx.validate(vec![root])) else {
        ctx.warn(tool.name);
        return None;
    };
    let snapshot_root = roots.first()?;
    let mut projects = Vec::new();
    for entry in std::fs::read_dir(snapshot_root).ok()? {
        let entry = entry.ok()?;
        let metadata = std::fs::symlink_metadata(entry.path()).ok()?;
        if metadata.is_dir() && !metadata.file_type().is_symlink() {
            projects.push(entry.path());
        }
    }
    projects.sort();

    let mut action_roots = Vec::new();
    let mut snapshots = Vec::new();
    for project in projects {
        let Ok(snapshot) = MeasuredContents::scan_selected(&project, |repo, metadata| {
            prunable_opencode_snapshot(&project.join(repo), metadata, ctx.now)
        }) else {
            ctx.warn(tool.name);
            return None;
        };
        if snapshot.bytes() > 0 {
            action_roots.push(project);
            snapshots.push(snapshot);
        }
    }
    let size = snapshots.iter().map(MeasuredContents::bytes).sum();
    (size > 0).then(|| {
        DevCache::new(
            tool,
            size,
            action_roots.clone(),
            action_roots,
            Held::Measured(snapshots),
        )
    })
}

pub(super) fn clean_snapshots(c: &mut DevCache, ctx: &Ctx) -> u64 {
    scope::clean_measured(c, ctx, |repo, metadata| {
        prunable_opencode_snapshot(repo, metadata, ctx.now)
            // opencode drives each snapshot repository with `git --git-dir <repo>`.
            && ctx.idle(repo)
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::dev::scope::tests::{ctx, idle};
    use crate::test_support::{block, isolated};
    use std::fs::{self, File, FileTimes};
    use std::os::unix::fs::symlink;
    use tempfile::TempDir;

    fn set_modified(path: &Path, modified: SystemTime) {
        File::open(path)
            .unwrap()
            .set_times(FileTimes::new().set_modified(modified))
            .unwrap();
    }

    fn hours_before(now: SystemTime, hours: u64) -> SystemTime {
        now - Duration::from_secs(hours * 60 * 60)
    }

    fn scan_logs(ctx: &Ctx, logs: &Path) -> Option<DevCache> {
        scan_selected(ctx, &CODEX_LOGS, Some(logs.to_path_buf()), stale_codex_log)
    }

    #[test]
    fn codex_logs_are_shallow_age_gated_and_state_safe() {
        let base = TempDir::new().unwrap();
        let mut ctx = ctx(&base, idle);
        ctx.now = SystemTime::UNIX_EPOCH + Duration::from_secs(4_000_000_000);
        let codex_home = base.path().join("relocated-codex");
        let logs = codex_home.join("log");
        fs::create_dir_all(logs.join("nested")).unwrap();
        fs::create_dir_all(codex_home.join("sessions")).unwrap();
        let outside = base.path().join("outside.log");

        let old = logs.join("codex-login.log");
        let boundary = logs.join("exactly-30-days.log");
        let recent = logs.join("recent.log");
        let sqlite = logs.join("legacy.sqlite-backup");
        let nested = logs.join("nested/old.log");
        let linked = logs.join("linked.log");
        for (path, contents) in [
            (&old, b"old".as_slice()),
            (&boundary, b"boundary".as_slice()),
            (&recent, b"recent".as_slice()),
            (&sqlite, b"sqlite".as_slice()),
            (&nested, b"nested".as_slice()),
            (&outside, b"outside".as_slice()),
        ] {
            fs::write(path, contents).unwrap();
        }
        symlink(&outside, &linked).unwrap();
        for state in [
            "logs_2.sqlite",
            "sessions/session.jsonl",
            "auth.json",
            "config.toml",
        ] {
            fs::write(codex_home.join(state), b"state").unwrap();
        }
        for (path, days) in [
            (&old, 31),
            (&sqlite, 31),
            (&nested, 31),
            (&outside, 31),
            (&boundary, 30),
            (&recent, 29),
        ] {
            set_modified(path, ctx.now - Duration::from_secs(days * 24 * 60 * 60));
        }

        let mut scanned = scan_logs(&ctx, &logs).expect("a 31-day-old log is selected");
        assert_eq!(scanned.size, block());
        assert_eq!(clean_selected(&mut scanned, &ctx, stale_codex_log), block());
        assert!(!old.exists());
        for preserved in [
            &boundary,
            &recent,
            &sqlite,
            &nested,
            &linked,
            &outside,
            &codex_home.join("logs_2.sqlite"),
            &codex_home.join("sessions/session.jsonl"),
            &codex_home.join("auth.json"),
            &codex_home.join("config.toml"),
        ] {
            assert!(preserved.exists(), "removed {}", preserved.display());
        }
    }

    #[test]
    fn codex_marketplace_staging_selects_only_old_upgrade_dirs() {
        let base = TempDir::new().unwrap();
        let mut ctx = ctx(&base, idle);
        ctx.now = SystemTime::UNIX_EPOCH + Duration::from_secs(4_000_000_000);
        let codex_home = base.path().join("relocated-codex");
        let staging = codex_home.join(".tmp/marketplaces/.staging");
        let ages = [
            ("marketplace-upgrade-old", 25),
            ("marketplace-upgrade-boundary", 24),
            ("marketplace-upgrade-recent", 23),
            ("marketplace-add-old", 25),
            ("unrelated", 25),
        ];
        for (name, age) in ages {
            fs::create_dir_all(staging.join(name)).unwrap();
            fs::write(staging.join(name).join("data"), name.as_bytes()).unwrap();
            set_modified(&staging.join(name), hours_before(ctx.now, age));
        }
        let outside = base.path().join("outside");
        fs::create_dir(&outside).unwrap();
        symlink(&outside, staging.join("marketplace-upgrade-linked")).unwrap();
        let backup = codex_home.join(".tmp/marketplaces/marketplace-backup-keep");
        let live = codex_home.join("marketplaces/live");
        fs::create_dir_all(&backup).unwrap();
        fs::create_dir_all(&live).unwrap();

        let mut cache = scan_selected(
            &ctx,
            &CODEX_STAGING,
            Some(staging.clone()),
            stale_codex_marketplace_upgrade,
        )
        .expect("old upgrade staging is selected");
        assert_eq!(cache.name, "codex marketplace staging");
        assert!(!cache.needs_redownload);

        // The busy guard applies to processes running from the staging tree.
        ctx.running = |_| Some(true);
        assert_eq!(crate::dev::clean_row(&mut cache, &ctx), 0);
        assert!(staging.join("marketplace-upgrade-old").exists());

        ctx.running = |_| Some(false);
        assert_eq!(crate::dev::clean_row(&mut cache, &ctx), block());
        assert!(!staging.join("marketplace-upgrade-old").exists());
        for kept in [
            staging.join("marketplace-upgrade-boundary"),
            staging.join("marketplace-upgrade-recent"),
            staging.join("marketplace-add-old"),
            staging.join("unrelated"),
            staging.join("marketplace-upgrade-linked"),
            backup,
            live,
            outside,
        ] {
            assert!(kept.exists(), "removed {}", kept.display());
        }
    }

    #[test]
    fn codex_marketplace_staging_rechecks_age_before_removing() {
        let base = TempDir::new().unwrap();
        let mut ctx = ctx(&base, idle);
        ctx.now = SystemTime::UNIX_EPOCH + Duration::from_secs(4_000_000_000);
        let staging = base.path().join("codex/.tmp/marketplaces/.staging");
        let candidate = staging.join("marketplace-upgrade-old");
        fs::create_dir_all(&candidate).unwrap();
        fs::write(candidate.join("data"), b"staged").unwrap();
        set_modified(&candidate, hours_before(ctx.now, 25));
        let mut cache = scan_selected(
            &ctx,
            &CODEX_STAGING,
            Some(staging),
            stale_codex_marketplace_upgrade,
        )
        .unwrap();

        set_modified(&candidate, hours_before(ctx.now, 23));
        assert_eq!(crate::dev::clean_row(&mut cache, &ctx), 0);
        assert!(candidate.exists(), "newly active staging was removed");
    }

    #[test]
    fn opencode_snapshots_prune_orphaned_and_idle_repositories_only() {
        let base = TempDir::new().unwrap();
        let ctx = ctx(&base, idle);
        let snapshot = base.path().join("data/opencode/snapshot");
        let live = base.path().join("live");
        fs::create_dir_all(&live).unwrap();
        let repo = |project: &str, name: &str, worktree: Option<&Path>, age: Duration| {
            let path = snapshot.join(project).join(name);
            fs::create_dir_all(path.join("objects")).unwrap();
            fs::write(path.join("index"), b"index").unwrap();
            fs::write(path.join("HEAD"), b"ref: refs/heads/main\n").unwrap();
            if let Some(worktree) = worktree {
                fs::write(
                    path.join("config"),
                    format!(
                        "[core]\n\tbare = false\n\tworktree = {}\n",
                        worktree.display()
                    ),
                )
                .unwrap();
            }
            for entry in ["index", "HEAD", ""] {
                set_modified(&path.join(entry), ctx.now - age);
            }
            path
        };
        let fresh = Duration::from_secs(60);
        let idle_for = Duration::from_secs(40 * 24 * 60 * 60);
        let orphan = repo("p1", "orphan", Some(&base.path().join("missing")), fresh);
        let active = repo("p1", "active", Some(&live), fresh);
        let stale = repo("p2", "stale", Some(&live), idle_for);
        let unknown = repo("p3", "unknown", None, idle_for);

        let mut cache = scan_snapshots(&ctx, &OPENCODE_SNAPSHOTS, Some(snapshot.clone()))
            .expect("orphaned and idle snapshots are eligible");
        assert_eq!(
            cache.action_roots,
            [snapshot.join("p1"), snapshot.join("p2")]
        );
        let size = cache.size;
        assert_eq!(crate::dev::clean_row(&mut cache, &ctx), size);
        assert!(!orphan.exists() && !stale.exists());
        assert!(active.exists() && unknown.exists());
    }

    #[test]
    fn opencode_snapshots_in_use_are_kept() {
        let base = TempDir::new().unwrap();
        let mut ctx = ctx(&base, idle);
        let snapshot = base.path().join("data/opencode/snapshot");
        let repo = snapshot.join("p1/orphan");
        fs::create_dir_all(&repo).unwrap();
        fs::write(
            repo.join("config"),
            format!("worktree = {}\n", base.path().join("missing").display()),
        )
        .unwrap();
        let mut cache = scan_snapshots(&ctx, &OPENCODE_SNAPSHOTS, Some(snapshot)).unwrap();

        ctx.running = |matcher| {
            assert_eq!(matcher.under.len(), 1, "scoped to the repository");
            Some(true)
        };
        assert_eq!(crate::dev::clean_row(&mut cache, &ctx), 0);
        assert!(repo.exists());
    }

    #[test]
    fn opencode_cache_follows_xdg_cache_home_and_nothing_else() {
        for custom_xdg in [false, true] {
            let Some(root) = isolated(
                concat!(
                    module_path!(),
                    "::opencode_cache_follows_xdg_cache_home_and_nothing_else"
                ),
                if custom_xdg { "custom" } else { "default" },
                |root| {
                    fs::create_dir_all(root.join("home")).unwrap();
                    let mut envs = vec![("HOME", root.join("home").into())];
                    if custom_xdg {
                        envs.push(("XDG_CACHE_HOME", root.join("custom-cache").into()));
                    }
                    envs
                },
            ) else {
                continue;
            };
            let default_cache = root.join("home/.cache/opencode");
            let custom_cache = root.join("custom-cache/opencode");
            let (cache, other) = if std::env::var_os("XDG_CACHE_HOME").is_some() {
                (&custom_cache, &default_cache)
            } else {
                (&default_cache, &custom_cache)
            };
            let cached_file = cache.join("npm/provider/package");
            let sibling = cache.parent().unwrap().join("sibling/keep");
            let preserved = [
                sibling.clone(),
                other.join("keep"),
                root.join("data/opencode/opencode.db"),
                root.join("data/opencode/auth.json"),
                root.join("home/.config/opencode/config.json"),
            ];
            for path in preserved.iter().chain([&cached_file]) {
                fs::create_dir_all(path.parent().unwrap()).unwrap();
                fs::write(path, b"12345678").unwrap();
            }

            let mut ctx = Ctx::new(true, |_| Some(false));
            let mut row = OPENCODE
                .kind
                .scan(&OPENCODE, &ctx)
                .pop()
                .expect("opencode row");
            assert_eq!(row.roots.as_slice(), std::slice::from_ref(cache));
            assert!(row.needs_redownload);

            ctx.deep = false;
            assert_eq!(crate::dev::clean_row(&mut row, &ctx), 0, "needs --deep");
            ctx.deep = true;
            assert_eq!(crate::dev::clean_row(&mut row, &ctx), block());
            assert_eq!(fs::read_dir(cache).unwrap().count(), 0);
            for kept in preserved {
                assert!(kept.exists(), "removed {}", kept.display());
            }
        }
    }
}
