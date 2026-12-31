//! Superseded releases of agent harness installs (Codex's app-server daemon,
//! T3's runtime, Claude Code): each keeps old versions beside the ones it can
//! still select, and a release is removable only when nothing can select or
//! be running from it.

use std::ffi::{OsStr, OsString};
use std::fs::{File, Metadata, OpenOptions};
use std::os::unix::fs::{MetadataExt, PermissionsExt};
use std::path::{Path, PathBuf};

use super::agents::codex_home;
use super::paths::tool_home;
use super::scope::Ctx;
use super::{DevCache, Held, Kind, Tool};
use crate::removal::{FileIdentity, MeasuredContents};
use crate::{output, roots};

/// An agent harness install that keeps superseded releases beside the ones
/// it can still select.
pub(super) struct ReleaseLayout {
    pub(super) root: fn() -> Option<PathBuf>,
    releases_dir: &'static str,
    /// Releases the harness may still select, or `None` when its pointers
    /// cannot be read completely.
    keep_set: fn(root: &Path, releases: &Path) -> Option<Vec<OsString>>,
    /// Whether a directory entry is a complete release.
    is_release: fn(&Path, &Metadata) -> bool,
    /// The installer serialises itself through `install.lock`; the row holds it
    /// from scan to cleanup.
    install_lock: bool,
}

struct InstallLock {
    file: File,
    path: PathBuf,
    identity: FileIdentity,
}

/// Everything scanned that cleanup must find unchanged.
pub(super) struct ReleaseState {
    snapshot: MeasuredContents,
    lock: Option<InstallLock>,
    root_identity: FileIdentity,
    releases_identity: FileIdentity,
    keep: Vec<OsString>,
    candidates: Vec<(PathBuf, FileIdentity)>,
}

static CODEX_DAEMON_LAYOUT: ReleaseLayout = ReleaseLayout {
    root: || codex_home().map(|home| home.join("packages/app-server-daemon")),
    releases_dir: "releases",
    keep_set: codex_daemon_keep_set,
    is_release: is_codex_release,
    install_lock: true,
};

static T3_RUNTIME_LAYOUT: ReleaseLayout = ReleaseLayout {
    root: || tool_home("T3CODE_HOME", ".t3").map(|home| home.join("runtime")),
    releases_dir: "versions",
    keep_set: t3_runtime_keep_set,
    is_release: is_t3_runtime_version,
    install_lock: false,
};

static T3_LOCAL_BUILDS_LAYOUT: ReleaseLayout = ReleaseLayout {
    root: || tool_home("T3CODE_LOCAL_PREFIX", ".t3code"),
    releases_dir: "builds",
    keep_set: t3_local_builds_keep_set,
    is_release: is_t3_local_build,
    install_lock: true,
};

static CLAUDE_LAYOUT: ReleaseLayout = ReleaseLayout {
    // `claude_keep_set` derives `~/.local` from this root.
    root: || roots::home_join(".local/share/claude"),
    releases_dir: "versions",
    keep_set: claude_keep_set,
    is_release: is_claude_version,
    install_lock: false,
};

pub(super) static CODEX_DAEMON: Tool = Tool {
    name: "codex daemon releases",
    skip_name: "codex",
    note: "superseded releases",
    redownload: false,
    busy: None,
    kind: Kind::Releases(&CODEX_DAEMON_LAYOUT),
};

pub(super) static T3_RUNTIME: Tool = Tool {
    name: "t3 runtime versions",
    skip_name: "t3",
    note: "superseded releases",
    redownload: false,
    busy: None,
    kind: Kind::Releases(&T3_RUNTIME_LAYOUT),
};

pub(super) static T3_LOCAL_BUILDS: Tool = Tool {
    name: "t3 local builds",
    skip_name: "t3",
    note: "superseded releases",
    redownload: false,
    busy: None,
    kind: Kind::Releases(&T3_LOCAL_BUILDS_LAYOUT),
};

pub(super) static CLAUDE: Tool = Tool {
    name: "claude versions",
    skip_name: "claude",
    note: "superseded releases",
    redownload: false,
    busy: None,
    kind: Kind::Releases(&CLAUDE_LAYOUT),
};

fn is_hidden(path: &Path) -> bool {
    path.file_name()
        .is_some_and(|name| name.as_encoded_bytes().starts_with(b"."))
}

fn is_plain_file(path: &Path) -> bool {
    std::fs::symlink_metadata(path)
        .is_ok_and(|metadata| metadata.is_file() && !metadata.file_type().is_symlink())
}

/// The release a pointer names, if it is a real entry directly inside
/// `releases`.
fn release_pointer(releases: &Path, path: &Path) -> Option<OsString> {
    if !path.is_absolute() || path.parent() != Some(releases) {
        return None;
    }
    let metadata = std::fs::symlink_metadata(path).ok()?;
    if metadata.file_type().is_symlink() || !(metadata.is_dir() || metadata.is_file()) {
        return None;
    }
    path.file_name().map(OsStr::to_os_string)
}

fn codex_daemon_keep_set(root: &Path, releases: &Path) -> Option<Vec<OsString>> {
    let current = root.join("current");
    let current_link = std::fs::symlink_metadata(&current).ok()?;
    if !current_link.file_type().is_symlink() {
        return None;
    }
    let mut keep = vec![release_pointer(
        releases,
        &std::fs::read_link(current).ok()?,
    )?];

    let version = std::fs::read_to_string(root.join("auto-update-version")).ok()?;
    if version.is_empty() || version.contains('\n') || version.contains('\r') {
        return None;
    }
    keep.push(release_pointer(releases, &releases.join(version))?);

    match std::fs::read_to_string(root.join("selection-history")) {
        Ok(contents) => {
            let mut lines: Vec<&str> = contents.lines().collect();
            lines.pop_if(|line| is_stamp_of(line, &current_link));
            for line in lines {
                if line.is_empty() {
                    return None;
                }
                keep.push(release_pointer(releases, &releases.join(line))?);
            }
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
        Err(_) => return None,
    }
    keep.sort();
    keep.dedup();
    Some(keep)
}

/// Codex may end its selection history with the device, inode and timestamp of
/// the `current` link the history was written for. A stamp of any other link
/// means the history is out of date.
fn is_stamp_of(line: &str, link: &Metadata) -> bool {
    line.strip_prefix(&format!("{} {} ", link.dev(), link.ino()))
        .is_some_and(|seconds| seconds.parse::<i64>().is_ok())
}

fn is_codex_release(path: &Path, metadata: &Metadata) -> bool {
    metadata.is_dir()
        && !metadata.file_type().is_symlink()
        && !is_hidden(path)
        && is_plain_file(&path.join("codex-package.json"))
}

fn json_strings<'a>(value: &'a serde_json::Value, out: &mut Vec<&'a str>) {
    match value {
        serde_json::Value::String(text) => out.push(text),
        serde_json::Value::Array(items) => items.iter().for_each(|item| json_strings(item, out)),
        serde_json::Value::Object(fields) => {
            fields.values().for_each(|item| json_strings(item, out));
        }
        _ => {}
    }
}

/// T3's service launcher records the running version in `service-state.json`;
/// an update in flight names its source and target versions there as well.
fn t3_runtime_keep_set(root: &Path, releases: &Path) -> Option<Vec<OsString>> {
    let state: serde_json::Value =
        serde_json::from_str(&std::fs::read_to_string(root.join("service-state.json")).ok()?)
            .ok()?;
    let active = state.get("activeVersion")?.as_str()?;
    let mut keep = vec![release_pointer(releases, &releases.join(active))?];
    let mut named = Vec::new();
    json_strings(&state, &mut named);
    keep.extend(
        named
            .into_iter()
            .filter(|name| !name.is_empty())
            .filter_map(|name| release_pointer(releases, &releases.join(name))),
    );
    keep.sort();
    keep.dedup();
    Some(keep)
}

fn is_t3_runtime_version(path: &Path, metadata: &Metadata) -> bool {
    metadata.is_dir()
        && !metadata.file_type().is_symlink()
        && !is_hidden(path)
        && is_plain_file(&path.join(".install-complete"))
}

/// A finished build, named `<date>-<time>-<commit>`; the installer stages one
/// as `<name>.partial`.
fn is_t3_local_build(path: &Path, metadata: &Metadata) -> bool {
    let digits =
        |part: &str, len| part.len() == len && part.bytes().all(|byte| byte.is_ascii_digit());
    metadata.is_dir()
        && path
            .file_name()
            .and_then(OsStr::to_str)
            .is_some_and(|name| match *name.splitn(3, '-').collect::<Vec<_>>() {
                [date, time, commit] => {
                    digits(date, 8) && digits(time, 6) && !commit.ends_with(".partial")
                }
                _ => false,
            })
        && is_plain_file(&path.join("bin.mjs"))
}

/// `current` selects the active build. The one before it stays for rolling
/// back, and the newest one in case `current` was itself rolled back. Build
/// names start with their timestamp, so they sort by age.
fn t3_local_builds_keep_set(root: &Path, releases: &Path) -> Option<Vec<OsString>> {
    let current = release_pointer(releases, &std::fs::read_link(root.join("current")).ok()?)?;
    let mut builds = Vec::new();
    for entry in std::fs::read_dir(releases).ok()? {
        let entry = entry.ok()?;
        let metadata = std::fs::symlink_metadata(entry.path()).ok()?;
        if is_t3_local_build(&entry.path(), &metadata) {
            builds.push(entry.file_name());
        }
    }
    let previous = builds.iter().filter(|name| **name < current).max().cloned();
    let newest = builds.into_iter().max();
    let mut keep: Vec<_> = [Some(current), previous, newest]
        .into_iter()
        .flatten()
        .collect();
    keep.sort();
    keep.dedup();
    Some(keep)
}

/// Claude Code's native installer keeps each version as a single executable in
/// `~/.local/share/claude/versions` and selects one through the
/// `~/.local/bin/claude` symlink; running sessions hold locks under
/// `~/.local/state/claude/locks`.
fn claude_keep_set(root: &Path, releases: &Path) -> Option<Vec<OsString>> {
    // The release root is always `<home>/.local/share/claude`.
    let local = root.parent()?.parent()?;
    let launcher = local.join("bin/claude");
    if !std::fs::symlink_metadata(&launcher)
        .ok()?
        .file_type()
        .is_symlink()
    {
        return None;
    }
    let current = release_pointer(releases, &std::fs::read_link(launcher).ok()?)?;
    let current_modified = std::fs::symlink_metadata(releases.join(&current))
        .ok()?
        .modified()
        .ok()?;
    let mut keep = vec![current];

    match std::fs::read_dir(local.join("state/claude/locks")) {
        Ok(entries) => {
            for entry in entries {
                let name = entry.ok()?.file_name();
                let version = name.to_str()?.strip_suffix(".lock")?.split('#').next()?;
                if version.is_empty() {
                    return None;
                }
                keep.push(OsString::from(version));
            }
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
        Err(_) => return None,
    }
    // A version newer than the selected one is an update not yet switched to.
    for entry in std::fs::read_dir(releases).ok()? {
        let entry = entry.ok()?;
        if std::fs::symlink_metadata(entry.path())
            .ok()?
            .modified()
            .ok()?
            > current_modified
        {
            keep.push(entry.file_name());
        }
    }
    keep.sort();
    keep.dedup();
    Some(keep)
}

fn is_claude_version(path: &Path, metadata: &Metadata) -> bool {
    metadata.is_file()
        && !metadata.file_type().is_symlink()
        && !is_hidden(path)
        && metadata.permissions().mode() & 0o111 != 0
}

/// Whether `path` exists at all; an entry that cannot be inspected counts as
/// existing.
fn path_entry_exists(path: &Path) -> bool {
    match std::fs::symlink_metadata(path) {
        Ok(_) => true,
        Err(error) => error.kind() != std::io::ErrorKind::NotFound,
    }
}

/// Take Codex's installer lock, or `None` while an install is in progress.
fn acquire_install_lock(root: &Path) -> Option<InstallLock> {
    if path_entry_exists(&root.join("install.lock.d")) {
        return None;
    }
    let path = root.join("install.lock");
    let metadata = std::fs::symlink_metadata(&path).ok()?;
    if !metadata.is_file() || metadata.file_type().is_symlink() {
        return None;
    }
    let file = OpenOptions::new().read(true).write(true).open(&path).ok()?;
    let identity = FileIdentity::from_metadata(&metadata);
    if file.try_lock().is_err() || FileIdentity::from_metadata(&file.metadata().ok()?) != identity {
        return None;
    }
    Some(InstallLock {
        file,
        path,
        identity,
    })
}

pub(super) fn scan(
    ctx: &Ctx,
    tool: &'static Tool,
    layout: &'static ReleaseLayout,
    root: Option<PathBuf>,
) -> Option<DevCache> {
    let root = root?;
    let releases = root.join(layout.releases_dir);
    let Some(roots) = ctx.validate(vec![root, releases]) else {
        ctx.warn(tool.name);
        return None;
    };
    let [root, releases] = roots.as_slice() else {
        return None;
    };
    let lock = if layout.install_lock {
        Some(acquire_install_lock(root)?)
    } else {
        None
    };

    let keep = (layout.keep_set)(root, releases)?;
    let mut candidates = Vec::new();
    for entry in std::fs::read_dir(releases).ok()? {
        let entry = entry.ok()?;
        let metadata = std::fs::symlink_metadata(entry.path()).ok()?;
        if (layout.is_release)(&entry.path(), &metadata)
            && !keep.contains(&entry.file_name())
            && ctx.idle(&entry.path())
        {
            candidates.push((entry.path(), FileIdentity::from_metadata(&metadata)));
        }
    }
    if candidates.is_empty() {
        return None;
    }
    let candidate_names: Vec<_> = candidates
        .iter()
        .filter_map(|(path, _)| path.file_name().map(OsStr::to_os_string))
        .collect();
    let snapshot = MeasuredContents::scan_selected(releases, |name, _| {
        candidate_names.contains(&name.to_os_string())
    })
    .ok()?;
    let size = snapshot.bytes();
    if size == 0 {
        return None;
    }
    let state = ReleaseState {
        snapshot,
        lock,
        root_identity: FileIdentity::from_metadata(&std::fs::symlink_metadata(root).ok()?),
        releases_identity: FileIdentity::from_metadata(&std::fs::symlink_metadata(releases).ok()?),
        keep,
        candidates,
    };
    Some(DevCache::new(
        tool,
        size,
        roots.clone(),
        vec![releases.clone()],
        Held::Releases(Box::new(state)),
    ))
}

/// Remove the scanned releases, provided nothing that decides which releases
/// are removable has changed since the scan: the installer lock, the root
/// directories, the keep set, and each candidate's identity and idleness.
pub(super) fn clean(c: &mut DevCache, ctx: &Ctx, layout: &ReleaseLayout) -> u64 {
    let Held::Releases(state) = std::mem::replace(&mut c.held, Held::Nothing) else {
        ctx.warn(c.name);
        return 0;
    };
    let [root, releases] = c.roots.as_slice() else {
        ctx.warn(c.name);
        return 0;
    };
    let lock_unchanged = state.lock.as_ref().is_none_or(|lock| {
        !path_entry_exists(&root.join("install.lock.d"))
            && lock.identity.is_at(&lock.path)
            && lock
                .file
                .metadata()
                .is_ok_and(|metadata| FileIdentity::from_metadata(&metadata) == lock.identity)
    });
    let unchanged = lock_unchanged
        && state.root_identity.is_at(root)
        && state.releases_identity.is_at(releases)
        && (layout.keep_set)(root, releases).is_some_and(|keep| keep == state.keep)
        && state.candidates.iter().all(|(path, identity)| {
            std::fs::symlink_metadata(path).is_ok_and(|metadata| {
                FileIdentity::from_metadata(&metadata) == *identity
                    && (layout.is_release)(path, &metadata)
            }) && ctx.idle(path)
        });
    if !unchanged {
        output::skip(&format!("{} changed or are in use — skipped", c.name));
        return 0;
    }
    state.snapshot.remove()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::process::ProcessMatcher;
    use crate::test_support::{block, busy_process};
    use std::fs::{self, File, FileTimes};
    use std::os::unix::fs::symlink;
    use std::time::{Duration, SystemTime};
    use tempfile::TempDir;

    /// A release is busy while it contains a `busy` file.
    #[expect(
        clippy::unnecessary_wraps,
        reason = "the signature is fixed by the function pointer it is used as"
    )]
    fn busy_marker(matcher: &ProcessMatcher<'_>) -> Option<bool> {
        Some(matcher.under.iter().any(|path| path.join("busy").exists()))
    }

    fn ctx_in(base: &TempDir) -> Ctx {
        let mut ctx = Ctx::new(false, busy_marker);
        let home = base.path().join("home");
        fs::create_dir_all(&home).unwrap();
        ctx.home = Some(home);
        ctx
    }

    struct CodexDaemon {
        base: TempDir,
        ctx: Ctx,
        root: PathBuf,
        releases: PathBuf,
    }

    impl CodexDaemon {
        fn new() -> Self {
            let base = tempfile::tempdir().unwrap();
            let root = base.path().join("codex/packages/app-server-daemon");
            let releases = root.join("releases");
            for release in ["r1", "r2", "r3", "r4", ".staging.x"] {
                fs::create_dir_all(releases.join(release)).unwrap();
                fs::write(releases.join(release).join("codex-package.json"), b"x").unwrap();
            }
            fs::write(root.join("install.lock"), b"").unwrap();
            fs::write(root.join("auto-update-version"), b"r3").unwrap();
            fs::write(root.join("selection-history"), b"r4\nr2\n").unwrap();
            symlink(releases.join("r4"), root.join("current")).unwrap();
            let ctx = ctx_in(&base);
            Self {
                base,
                ctx,
                root,
                releases,
            }
        }

        fn scan(&self) -> Option<DevCache> {
            scan(
                &self.ctx,
                &CODEX_DAEMON,
                &CODEX_DAEMON_LAYOUT,
                Some(self.root.clone()),
            )
        }
    }

    #[test]
    fn codex_daemon_prunes_only_unretained_real_release() {
        let fixture = CodexDaemon::new();
        let outside = fixture.base.path().join("outside-release");
        fs::create_dir(&outside).unwrap();
        symlink(&outside, fixture.releases.join("linked-release")).unwrap();
        fs::create_dir(fixture.releases.join("unmarked-release")).unwrap();

        let mut cache = fixture.scan().expect("r1 is eligible");
        assert_eq!(cache.size, block());
        assert_eq!(crate::dev::clean_row(&mut cache, &fixture.ctx), block());
        assert!(!fixture.releases.join("r1").exists());
        for kept in [
            "r2",
            "r3",
            "r4",
            ".staging.x",
            "linked-release",
            "unmarked-release",
        ] {
            assert!(fixture.releases.join(kept).exists(), "removed {kept}");
        }
        assert!(outside.exists());
    }

    #[test]
    fn codex_daemon_skips_invalid_pointers_and_lock_states() {
        for invalid_current in ["dangling", "outside"] {
            let fixture = CodexDaemon::new();
            fs::remove_file(fixture.root.join("current")).unwrap();
            let target = if invalid_current == "dangling" {
                fixture.releases.join("missing")
            } else {
                fixture.base.path().join("outside")
            };
            if invalid_current == "outside" {
                fs::create_dir(&target).unwrap();
            }
            symlink(target, fixture.root.join("current")).unwrap();
            assert!(
                fixture.scan().is_none(),
                "accepted {invalid_current} current"
            );
        }

        let fixture = CodexDaemon::new();
        fs::write(fixture.root.join("auto-update-version"), b"../outside").unwrap();
        assert!(fixture.scan().is_none(), "accepted outside marker pointer");

        let fixture = CodexDaemon::new();
        fs::write(fixture.root.join("selection-history"), b"r4\nmissing\n").unwrap();
        assert!(
            fixture.scan().is_none(),
            "accepted dangling history pointer"
        );

        let fixture = CodexDaemon::new();
        fs::remove_file(fixture.root.join("install.lock")).unwrap();
        assert!(fixture.scan().is_none(), "no installer lock file");

        let fixture = CodexDaemon::new();
        fs::create_dir(fixture.root.join("install.lock.d")).unwrap();
        assert!(fixture.scan().is_none(), "install in progress");

        let fixture = CodexDaemon::new();
        let held = OpenOptions::new()
            .read(true)
            .write(true)
            .open(fixture.root.join("install.lock"))
            .unwrap();
        held.try_lock().unwrap();
        assert!(fixture.scan().is_none(), "lock held elsewhere");
    }

    #[test]
    fn codex_daemon_history_may_end_with_a_stamp_of_the_current_link() {
        let fixture = CodexDaemon::new();
        let link = fs::symlink_metadata(fixture.root.join("current")).unwrap();
        let history = |inode: u64| {
            fs::write(
                fixture.root.join("selection-history"),
                format!("r4\nr2\n{} {inode} {}\n", link.dev(), link.mtime()),
            )
            .unwrap();
        };

        history(link.ino() + 1);
        assert!(fixture.scan().is_none(), "accepted a stale stamp");

        history(link.ino());
        let mut cache = fixture.scan().expect("r1 is eligible");
        assert_eq!(crate::dev::clean_row(&mut cache, &fixture.ctx), block());
        assert!(!fixture.releases.join("r1").exists());
        assert!(fixture.releases.join("r2").exists());
    }

    #[test]
    fn codex_daemon_running_candidate_is_not_selected() {
        let fixture = CodexDaemon::new();
        fs::write(fixture.releases.join("r1/busy"), b"").unwrap();
        assert!(fixture.scan().is_none());
        assert!(fixture.releases.join("r1").exists());
    }

    #[test]
    fn codex_daemon_process_running_from_a_release_keeps_it() {
        let mut fixture = CodexDaemon::new();
        fixture.ctx.running = crate::process::process_running;

        let child = busy_process(fixture.releases.join("r1/bin/codex"), &[]);
        assert!(fixture.scan().is_none(), "a running release was selected");
        assert!(fixture.releases.join("r1").exists());

        drop(child);
        fixture.ctx.running = busy_marker;
        assert!(
            fixture.scan().is_some(),
            "r1 is eligible once nothing runs from it"
        );
    }

    #[test]
    fn codex_daemon_rechecks_pointers_roots_and_lock() {
        for changed in ["pointer", "release-root", "lock"] {
            let fixture = CodexDaemon::new();
            let mut cache = fixture.scan().unwrap();
            match changed {
                "pointer" => fs::write(fixture.root.join("auto-update-version"), b"r2").unwrap(),
                "release-root" => {
                    fs::rename(&fixture.releases, fixture.root.join("old-releases")).unwrap();
                    fs::create_dir(&fixture.releases).unwrap();
                }
                "lock" => {
                    fs::remove_file(fixture.root.join("install.lock")).unwrap();
                    fs::write(fixture.root.join("install.lock"), b"").unwrap();
                }
                _ => unreachable!(),
            }
            assert_eq!(
                crate::dev::clean_row(&mut cache, &fixture.ctx),
                0,
                "cleaned after {changed} changed"
            );
            let r1 = if changed == "release-root" {
                fixture.root.join("old-releases/r1")
            } else {
                fixture.releases.join("r1")
            };
            assert!(r1.exists());
        }
    }

    #[test]
    fn codex_daemon_rechecks_candidate_activity_before_cleanup() {
        let fixture = CodexDaemon::new();
        let mut cache = fixture.scan().unwrap();
        fs::write(fixture.releases.join("r1/busy"), b"").unwrap();
        assert_eq!(crate::dev::clean_row(&mut cache, &fixture.ctx), 0);
        assert!(fixture.releases.join("r1").exists());
    }

    #[test]
    fn codex_daemon_row_holds_the_installer_lock_until_dropped() {
        let fixture = CodexDaemon::new();
        let cache = fixture.scan().unwrap();
        let contender = OpenOptions::new()
            .read(true)
            .write(true)
            .open(fixture.root.join("install.lock"))
            .unwrap();
        assert!(contender.try_lock().is_err());

        drop(cache);
        // A child of a parallel test may briefly inherit the locked fd between
        // fork and exec.
        let deadline = std::time::Instant::now() + Duration::from_secs(1);
        loop {
            match contender.try_lock() {
                Ok(()) => break,
                Err(std::fs::TryLockError::WouldBlock) if std::time::Instant::now() < deadline => {
                    std::thread::sleep(Duration::from_millis(10));
                }
                Err(error) => panic!("installer lock was not released: {error}"),
            }
        }
    }

    #[test]
    fn t3_runtime_keeps_versions_named_by_service_state() {
        let base = tempfile::tempdir().unwrap();
        let ctx = ctx_in(&base);
        let root = base.path().join("t3/runtime");
        let versions = root.join("versions");
        for version in ["0.1.0", "0.1.5", "0.1.6", "0.2.0", "incomplete"] {
            fs::create_dir_all(versions.join(version)).unwrap();
            fs::write(versions.join(version).join("t3"), b"x").unwrap();
            if version != "incomplete" {
                fs::write(versions.join(version).join(".install-complete"), b"").unwrap();
            }
        }
        fs::write(
            root.join("service-state.json"),
            r#"{"protocol":3,"activeVersion":"0.1.6","pending":{"targetVersion":"0.2.0"}}"#,
        )
        .unwrap();
        let scan = || scan(&ctx, &T3_RUNTIME, &T3_RUNTIME_LAYOUT, Some(root.clone()));

        let mut cache = scan().expect("superseded t3 versions are eligible");
        assert_eq!(cache.size, 2 * block());
        assert_eq!(crate::dev::clean_row(&mut cache, &ctx), 2 * block());
        for removed in ["0.1.0", "0.1.5"] {
            assert!(!versions.join(removed).exists(), "kept {removed}");
        }
        for kept in ["0.1.6", "0.2.0", "incomplete"] {
            assert!(versions.join(kept).exists(), "removed {kept}");
        }

        fs::create_dir_all(versions.join("0.0.9")).unwrap();
        fs::write(versions.join("0.0.9/.install-complete"), b"").unwrap();
        fs::write(root.join("service-state.json"), r#"{"protocol":3}"#).unwrap();
        assert!(scan().is_none(), "accepted state without an active version");
    }

    #[test]
    fn t3_local_builds_keep_current_previous_and_newest() {
        let base = tempfile::tempdir().unwrap();
        let ctx = ctx_in(&base);
        let root = base.path().canonicalize().unwrap().join(".t3code");
        let builds = root.join("builds");
        let [oldest, previous, current, newest, partial, unrelated] = [
            "20261201-090000-aaaaaaaaaaa",
            "20261202-090000-bbbbbbbbbbb-dirty",
            "20261203-090000-ccccccccccc",
            "20261204-090000-ddddddddddd",
            "20261130-090000-eeeeeeeeeee.partial",
            "notes",
        ];
        for name in [oldest, previous, current, newest, partial, unrelated] {
            fs::create_dir_all(builds.join(name)).unwrap();
            fs::write(builds.join(name).join("bin.mjs"), b"x").unwrap();
        }
        fs::write(root.join("install.lock"), b"").unwrap();
        symlink(builds.join(current), root.join("current")).unwrap();
        let scan = || {
            scan(
                &ctx,
                &T3_LOCAL_BUILDS,
                &T3_LOCAL_BUILDS_LAYOUT,
                Some(root.clone()),
            )
        };

        let mut cache = scan().expect("the oldest build is superseded");
        assert_eq!(cache.size, block());
        assert_eq!(crate::dev::clean_row(&mut cache, &ctx), block());
        drop(cache);
        assert!(!builds.join(oldest).exists());
        for kept in [previous, current, newest, partial, unrelated] {
            assert!(builds.join(kept).exists(), "removed {kept}");
        }

        fs::create_dir_all(builds.join(oldest)).unwrap();
        fs::write(builds.join(oldest).join("bin.mjs"), b"x").unwrap();
        fs::remove_file(root.join("current")).unwrap();
        assert!(scan().is_none(), "pruned without a current build");

        symlink(builds.join(current), root.join("current")).unwrap();
        fs::remove_file(root.join("install.lock")).unwrap();
        let installing = File::create(root.join("install.lock")).unwrap();
        installing.try_lock().unwrap();
        assert!(scan().is_none(), "pruned during an install");
    }

    #[test]
    fn claude_keeps_selected_locked_and_newer_versions() {
        let base = tempfile::tempdir().unwrap();
        let ctx = ctx_in(&base);
        let local = base.path().join(".local");
        let root = local.join("share/claude");
        let versions = root.join("versions");
        let locks = local.join("state/claude/locks");
        fs::create_dir_all(&versions).unwrap();
        fs::create_dir_all(&locks).unwrap();
        fs::create_dir_all(local.join("bin")).unwrap();
        let day = Duration::from_hours(24);
        let now = SystemTime::now();
        for (version, age_days) in [("1.0.0", 4), ("1.0.1", 3), ("1.0.2", 2), ("1.0.3", 1)] {
            let path = versions.join(version);
            fs::write(&path, b"x").unwrap();
            fs::set_permissions(&path, fs::Permissions::from_mode(0o755)).unwrap();
            File::open(&path)
                .unwrap()
                .set_times(FileTimes::new().set_modified(now - day * age_days))
                .unwrap();
        }
        fs::write(versions.join("notes"), b"not a release").unwrap();
        fs::write(locks.join("1.0.0#4242.lock"), b"").unwrap();
        let launcher = local.join("bin/claude");
        symlink(versions.join("1.0.2"), &launcher).unwrap();
        let scan = || scan(&ctx, &CLAUDE, &CLAUDE_LAYOUT, Some(root.clone()));

        let mut cache = scan().expect("1.0.1 is superseded and unlocked");
        assert_eq!(cache.size, block());
        assert_eq!(crate::dev::clean_row(&mut cache, &ctx), block());
        assert!(!versions.join("1.0.1").exists());
        for kept in ["1.0.0", "1.0.2", "1.0.3", "notes"] {
            assert!(versions.join(kept).exists(), "removed {kept}");
        }

        fs::remove_file(&launcher).unwrap();
        fs::write(versions.join("0.9.0"), b"x").unwrap();
        fs::set_permissions(versions.join("0.9.0"), fs::Permissions::from_mode(0o755)).unwrap();
        assert!(scan().is_none(), "pruned without a selected version");
    }
}
