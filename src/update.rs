//! Self-update: `oxiclean --update`.
//!
//! Checks GitHub for a newer release, shows its notes, and (with consent)
//! swaps the running binary for the new one.
//!
//! * **Never self-update a package-manager install.** If pacman/dpkg owns the
//!   binary, updating in place corrupts their file database and gets clobbered
//!   on the next system upgrade. We detect this and point at the right command.
//! * **Atomic replacement, ETXTBSY-safe.** You cannot open a *running*
//!   executable for writing (Linux returns ETXTBSY), so `cp`/`install` would
//!   fail. The only safe swap is `rename(2)` over the target — we copy the new
//!   binary to a temp file *in the same directory* and rename it into place.
//! * **Verify before trusting.** The download must be a real ELF and must run
//!   `--version` reporting the expected release, which also proves the libc
//!   flavour matched.

use std::ffi::OsStr;
use std::fs::{self, File, Metadata, OpenOptions};
use std::io::{self, Read};
use std::os::unix::fs::{MetadataExt, OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::time::Duration;

use colored::Colorize;
use rustix::fs::{openat, renameat, unlinkat, AtFlags, Mode, OFlags, CWD};
use semver::Version;
use serde::Deserialize;
use tempfile::TempDir;

use crate::exec;
use crate::output::{self, outln};
use crate::removal::FileIdentity;
use crate::roots::effective_uid;

const REPO: &str = "auron-labs/oxiclean";

/// Generous for a cold start of a freshly downloaded binary; `--version` itself is instant.
const VERIFY_TIMEOUT: Duration = Duration::from_secs(10);
const API_TIMEOUT: Duration = Duration::from_secs(30);
const DOWNLOAD_TIMEOUT: Duration = Duration::from_secs(300);

#[derive(Clone, Deserialize)]
struct Release {
    tag_name: String,
    body: Option<String>,
}

fn parse_version(s: &str) -> Option<Version> {
    Version::parse(s.trim().trim_start_matches('v')).ok()
}

/// True only if `latest` is strictly newer than `current`; unparseable input
/// never claims an update is available.
fn is_newer(current: &str, latest: &str) -> bool {
    match (parse_version(current), parse_version(latest)) {
        (Some(current), Some(latest)) => latest > current,
        _ => false,
    }
}

/// Only the four architecture/libc pairs published by the release workflow
/// have prebuilt assets (using the same names as the installer).
fn release_asset_name(arch: &str, libc: &str) -> Option<String> {
    match (arch, libc) {
        ("x86_64" | "aarch64", "gnu" | "musl") => Some(format!("oxiclean-{arch}-linux-{libc}")),
        _ => None,
    }
}

/// Follows the host's loader rather than this binary's own libc, so a musl
/// host gets the musl asset. Defaults to `gnu` when no musl loader is present.
fn detect_libc() -> &'static str {
    if let Ok(entries) = fs::read_dir("/lib") {
        for e in entries.flatten() {
            if let Some(name) = e.file_name().to_str() {
                if name.starts_with("libc.musl-") || name.starts_with("ld-musl-") {
                    return "musl";
                }
            }
        }
    }
    "gnu"
}

fn is_elf(path: &Path) -> bool {
    let mut buf = [0u8; 4];
    File::open(path)
        .and_then(|mut f| f.read_exact(&mut buf))
        .map(|_| buf == [0x7f, b'E', b'L', b'F'])
        .unwrap_or(false)
}

/// Result of asking a package manager whether it owns a path.
enum Ownership {
    /// The package manager owns this file — do not self-update.
    Owned,
    /// The package manager is installed and cleanly reports it does not own it.
    NotOwned,
    /// The tool isn't installed at all — it simply can't own anything here.
    Absent,
    /// The tool is installed but the query errored (locked/corrupt DB,
    /// unexpected exit) — we genuinely can't tell, so fail closed.
    Errored,
}

/// Ask `tool` (with `args`) whether it owns `exe`. `pacman -Qo` and `dpkg -S`
/// both exit 0 when owned and exit 1 when they cleanly don't own the path.
/// An installed tool exiting some other way is `Errored` (fail closed); a tool
/// that isn't installed is `Absent` (it can't be managing this binary).
///
/// Resolved through a trusted system path rather than `$PATH`. This query is a
/// safety gate — a shadowed `pacman` that simply exits 1 would report
/// `NotOwned`, and we would then overwrite a package-manager-owned binary and
/// corrupt its database. A tool we cannot resolve to a trusted location is
/// `Absent`, matching "not installed".
fn query_owner(tool: &str, args: &[&str], exe: &Path) -> Ownership {
    let mut query: Vec<&OsStr> = args.iter().map(OsStr::new).collect();
    query.push(exe.as_os_str());
    match exec::status_trusted(tool, &query) {
        Ok(s) if s.success() => Ownership::Owned,
        Ok(s) if s.code() == Some(1) => Ownership::NotOwned,
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ownership::Absent,
        _ => Ownership::Errored,
    }
}

/// If a system package manager owns `exe` — or is installed but its query
/// failed — return the command the user should run instead. `None` means every
/// package manager present cleanly disowned the binary, so self-update is safe.
pub(crate) fn managed_by(exe: &Path) -> Option<String> {
    // Each probe's ownership tool exits 0 when it owns the path and 1 when it
    // cleanly doesn't — the exact contract `query_owner` relies on. We include
    // pacman, dpkg, and rpm because those are the ecosystems oxiclean is (or
    // could realistically be) packaged for. apk and xbps are deliberately
    // *excluded*: their "not owned" exit codes aren't reliably 1 (so a clean
    // miss could be misread as Errored and needlessly block a legitimate
    // self-update), `xbps-query -o` is a pattern/regex search rather than an
    // exact-path lookup, and there is no oxiclean package for either distro to
    // guard against. Add them only once a real package exists and their exit
    // semantics are verified.
    let probes: &[(&str, &[&str], &str)] = &[
        (
            "pacman",
            &["-Qo"],
            "paru -Syu oxiclean   (or: sudo pacman -Syu)",
        ),
        (
            "dpkg",
            &["-S"],
            "sudo apt update && sudo apt install --only-upgrade oxiclean",
        ),
        ("rpm", &["-qf"], "sudo dnf upgrade oxiclean"),
    ];
    for (tool, args, cmd) in probes {
        match query_owner(tool, args, exe) {
            Ownership::Owned => return Some(cmd.to_string()),
            Ownership::Errored => {
                return Some(format!(
                    "your package manager ({tool} query failed — refusing to overwrite a possibly-managed binary)"
                ))
            }
            Ownership::NotOwned | Ownership::Absent => {}
        }
    }
    None
}

fn user_agent() -> String {
    format!("oxiclean/{}", env!("CARGO_PKG_VERSION"))
}

/// An HTTPS-only request, redirects included, that gives up after `within`.
fn get(url: &str, within: Duration) -> ureq::RequestBuilder<ureq::typestate::WithoutBody> {
    ureq::get(url)
        .header("User-Agent", &user_agent())
        .config()
        .https_only(true)
        .max_redirects(5)
        .timeout_global(Some(within))
        .build()
}

fn fetch_latest() -> Result<Release, String> {
    let url = format!("https://api.github.com/repos/{REPO}/releases/latest");
    let mut resp = get(&url, API_TIMEOUT)
        .header("Accept", "application/vnd.github+json")
        .call()
        .map_err(|e| e.to_string())?;
    resp.body_mut()
        .read_json::<Release>()
        .map_err(|e| e.to_string())
}

fn download(url: &str, file: &mut File) -> Result<(), String> {
    let mut resp = get(url, DOWNLOAD_TIMEOUT)
        .call()
        .map_err(|e| e.to_string())?;
    let mut reader = resp.body_mut().as_reader();
    io::copy(&mut reader, file).map_err(|e| e.to_string())?;
    Ok(())
}

/// A directory is a safe place to swap a binary into when it is a real
/// directory nobody else can write to. `Ok(true)`: we own it and can write
/// (replace directly). `Ok(false)`: root owns it (replace through the
/// privilege helper). Anything else is refused.
fn parent_policy(meta: &Metadata, uid: u32) -> Result<bool, String> {
    if !meta.is_dir() || meta.mode() & 0o022 != 0 {
        return Err("unsafe target parent permissions".to_string());
    }
    if meta.uid() == uid && meta.mode() & 0o300 == 0o300 {
        return Ok(true);
    }
    if meta.uid() == 0 {
        return Ok(false);
    }
    Err("unsafe target parent owner".to_string())
}

/// Replace `target` with `new_bin` atomically and ETXTBSY-safe: copy into a
/// sibling temp file in `target`'s own directory, then `rename` over the
/// target. When the directory needs root, do the same three steps in one
/// privileged shell call so the swap is still a single atomic rename.
fn replace_binary(new_bin: &Path, target: &Path) -> Result<(), String> {
    let dir = target.parent().ok_or("missing target parent")?;
    let meta = fs::symlink_metadata(dir).map_err(|e| e.to_string())?;
    let id = FileIdentity::from_metadata(&meta);
    if parent_policy(&meta, effective_uid())? {
        return replace_writable(new_bin, target, dir, id);
    }
    if !id.is_at(dir) {
        return Err("target parent changed".to_string());
    }
    let script = privileged_script(new_bin, target, &meta, 0)?;
    let sh = exec::resolve_trusted("sh").ok_or("trusted shell unavailable")?;
    if exec::elevated(&sh, &["-c", &script]) {
        Ok(())
    } else {
        Err("privileged install failed".to_string())
    }
}

/// Stage and rename entirely through an open handle on the target directory,
/// so a path swapped after validation cannot redirect either step. The
/// directory is writable only by us (see [`parent_policy`]), so a fixed
/// temp name cannot collide with anyone else's file.
fn replace_writable(
    new_bin: &Path,
    target: &Path,
    dir: &Path,
    id: FileIdentity,
) -> Result<(), String> {
    let name = target.file_name().ok_or("missing target name")?;
    let handle = openat(
        CWD,
        dir,
        OFlags::RDONLY | OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC,
        Mode::empty(),
    )
    .map(File::from)
    .map_err(|e| io::Error::from(e).to_string())?;
    let uid = effective_uid();
    let check_parent = || -> Result<(), String> {
        let meta = handle.metadata().map_err(|e| e.to_string())?;
        if FileIdentity::from_metadata(&meta) != id {
            return Err("target parent changed".to_string());
        }
        if parent_policy(&meta, uid)? {
            Ok(())
        } else {
            Err("target parent is not writable by this user".to_string())
        }
    };
    check_parent()?;

    let tmp_name = format!(".oxiclean.new.{}", std::process::id());
    let _ = unlinkat(&handle, &tmp_name, AtFlags::empty());
    let result = (|| {
        let mut file = File::from(
            openat(
                &handle,
                &tmp_name,
                OFlags::WRONLY | OFlags::CREATE | OFlags::EXCL | OFlags::NOFOLLOW | OFlags::CLOEXEC,
                Mode::from_raw_mode(0o700),
            )
            .map_err(|e| io::Error::from(e).to_string())?,
        );
        let mut source = File::open(new_bin).map_err(|e| e.to_string())?;
        io::copy(&mut source, &mut file).map_err(|e| e.to_string())?;
        file.set_permissions(fs::Permissions::from_mode(0o755))
            .map_err(|e| e.to_string())?;
        check_parent()?;
        renameat(&handle, &tmp_name, &handle, name).map_err(|e| io::Error::from(e).to_string())
    })();
    if result.is_err() {
        let _ = unlinkat(&handle, &tmp_name, AtFlags::empty());
    }
    result
}

fn privileged_script(
    new_bin: &Path,
    target: &Path,
    parent: &Metadata,
    expected_uid: u32,
) -> Result<String, String> {
    if parent_policy(parent, expected_uid).is_err() || parent.uid() != expected_uid {
        return Err("unsafe privileged target parent".to_string());
    }
    let dir = target.parent().ok_or("missing target parent")?;
    let name = target.file_name().ok_or("missing target name")?;
    let expected = format!(
        "{}:{}:{}:{:o}",
        parent.dev(),
        parent.ino(),
        expected_uid,
        parent.mode() & 0o7777
    );
    Ok(format!(
        "set -e; export PATH={path}; cd -- {dir}; [ \"$(stat -c '%d:%i:%u:%a' .)\" = {expected} ]; tmp=$(mktemp ./.oxiclean.new.XXXXXXXXXX); trap 'rm -f -- \"$tmp\"' EXIT; cp -- {src} \"$tmp\"; chmod 755 \"$tmp\"; [ \"$(stat -c '%d:%i:%u:%a' .)\" = {expected} ]; mv -f -- \"$tmp\" {dst}",
        path = shell_quote(&exec::trusted_path()),
        dir = shell_quote(&dir.to_string_lossy()),
        expected = shell_quote(&expected),
        src = shell_quote(&new_bin.to_string_lossy()),
        dst = shell_quote(&name.to_string_lossy()),
    ))
}

/// Single-quote a path for safe use inside the privileged `sh -c` string.
fn shell_quote(s: &str) -> String {
    format!("'{}'", s.replace('\'', "'\\''"))
}

/// `--version` prints `<name> <version>`; require the version token itself so
/// that "1.8.1" is not satisfied by "1.8.10".
fn reports_version(output: &str, expected: &str) -> bool {
    output.split_whitespace().last() == Some(expected)
}

#[derive(Clone)]
enum VerificationError {
    NotElf,
    Version(String),
}

/// The operations needed to perform an update transaction. Staging stays an
/// implementation detail so tests can exercise the transaction's ordering
/// without touching the network or replacing files.
trait UpdateBackend {
    type StagedArtifact;

    fn discover_executable(&mut self) -> Result<PathBuf, String>;
    fn managed_by(&mut self, executable: &Path) -> Option<String>;
    fn fetch_latest(&mut self) -> Result<Release, String>;
    fn select_asset(&mut self) -> Option<String>;
    fn download(&mut self, url: &str) -> Result<Self::StagedArtifact, String>;
    fn verify(
        &mut self,
        artifact: &Self::StagedArtifact,
        expected_version: &str,
    ) -> Result<(), VerificationError>;
    fn replace(&mut self, artifact: &Self::StagedArtifact, executable: &Path)
        -> Result<(), String>;
}

/// A fresh directory in `$TMPDIR` readable only by us; `tempfile` otherwise
/// applies the umask to 0777.
fn private_tempdir(prefix: &str) -> io::Result<TempDir> {
    tempfile::Builder::new()
        .prefix(prefix)
        .permissions(fs::Permissions::from_mode(0o700))
        .tempdir()
}

/// Private (0700) staging directory holding the downloaded binary; removed on drop.
struct StagedBinary(TempDir);

impl StagedBinary {
    fn new() -> io::Result<Self> {
        private_tempdir("oxiclean-update.").map(Self)
    }

    fn path(&self) -> PathBuf {
        self.0.path().join("binary")
    }

    fn create_file(&self) -> io::Result<File> {
        OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o700)
            .open(self.path())
    }
}

struct SystemUpdateBackend;

impl UpdateBackend for SystemUpdateBackend {
    type StagedArtifact = StagedBinary;

    fn discover_executable(&mut self) -> Result<PathBuf, String> {
        std::env::current_exe()
            .and_then(|path| path.canonicalize())
            .map_err(|error| error.to_string())
    }

    fn managed_by(&mut self, executable: &Path) -> Option<String> {
        managed_by(executable)
    }

    fn fetch_latest(&mut self) -> Result<Release, String> {
        fetch_latest()
    }

    fn select_asset(&mut self) -> Option<String> {
        release_asset_name(std::env::consts::ARCH, detect_libc())
    }

    fn download(&mut self, url: &str) -> Result<Self::StagedArtifact, String> {
        let artifact = StagedBinary::new().map_err(|e| e.to_string())?;
        // Dropped before returning: a running binary cannot be opened for writing.
        let mut file = artifact.create_file().map_err(|e| e.to_string())?;
        download(url, &mut file)?;
        Ok(artifact)
    }

    fn verify(
        &mut self,
        artifact: &Self::StagedArtifact,
        expected_version: &str,
    ) -> Result<(), VerificationError> {
        let path = artifact.path();
        if !is_elf(&path) {
            return Err(VerificationError::NotElf);
        }
        let Some(run) =
            exec::run_user_command(&path.to_string_lossy(), &["--version"], VERIFY_TIMEOUT, &[])
        else {
            return Err(VerificationError::Version(
                "could not run --version within the time limit".to_string(),
            ));
        };
        if !run.success {
            let status = run.code.map_or("killed by a signal".to_string(), |code| {
                format!("exit {code}")
            });
            let stderr = String::from_utf8_lossy(&run.stderr);
            let detail = stderr.lines().next().unwrap_or_default();
            return Err(VerificationError::Version(format!("{status}: {detail}")));
        }
        let got = String::from_utf8_lossy(&run.stdout).trim().to_string();
        if reports_version(&got, expected_version) {
            Ok(())
        } else {
            Err(VerificationError::Version(got))
        }
    }

    fn replace(
        &mut self,
        artifact: &Self::StagedArtifact,
        executable: &Path,
    ) -> Result<(), String> {
        replace_binary(&artifact.path(), executable)
    }
}
/// One line of release notes, safe to print. They are free text from the
/// network, so what a terminal would act on is dropped and tabs become spaces.
fn sanitize_line(line: &str) -> String {
    line.chars()
        .map(|c| if c == '\t' { ' ' } else { c })
        .filter(|c| !output::is_terminal_hazard(*c))
        .collect()
}

/// Run the `--update` flow. Returns a process exit code.
pub fn run(yes: bool) -> i32 {
    run_with_backend(&mut SystemUpdateBackend, yes)
}

fn run_with_backend<B: UpdateBackend>(backend: &mut B, yes: bool) -> i32 {
    let current = env!("CARGO_PKG_VERSION");

    let exe = match backend.discover_executable() {
        Ok(p) => p,
        Err(e) => {
            output::error(&format!("cannot locate own binary: {e}"));
            return 1;
        }
    };

    if let Some(cmd) = backend.managed_by(&exe) {
        output::section("Update");
        output::info(&format!(
            "Installed by a package manager ({})",
            exe.display()
        ));
        output::info(&format!("Update it with:  {}", cmd.bold()));
        return 0;
    }

    output::section("Update");
    let release = match backend.fetch_latest() {
        Ok(r) => r,
        Err(e) => {
            output::error(&format!("couldn't check for updates ({e})"));
            return 1;
        }
    };
    let latest = release.tag_name.trim_start_matches('v').to_string();

    if !is_newer(current, &latest) {
        output::success(&format!("You're on the latest version ({current})"));
        return 0;
    }

    outln!(
        "  {} {} {} {}",
        "Update available:".bold(),
        current.yellow(),
        "→".dimmed(),
        latest.green().bold()
    );
    let notes = release.body.as_deref().unwrap_or("").trim();
    if !notes.is_empty() && !output::is_quiet() {
        outln!();
        for line in notes.lines() {
            outln!("  {}", sanitize_line(line));
        }
        outln!();
    }

    if !yes && !output::confirm(&format!("Upgrade to {latest}? [y/N]:")) {
        output::info("Update cancelled");
        return 0;
    }

    let asset = match backend.select_asset() {
        Some(asset) => asset,
        None => {
            output::error(&format!(
                "no prebuilt binary for {} — build from source: cargo install --git https://github.com/{REPO}",
                std::env::consts::ARCH
            ));
            return 1;
        }
    };
    let url = format!(
        "https://github.com/{REPO}/releases/download/{}/{asset}",
        release.tag_name
    );

    output::info(&format!("Downloading {asset}..."));
    let artifact = match backend.download(&url) {
        Ok(artifact) => artifact,
        Err(e) => {
            output::error(&format!("download failed ({e})"));
            return 1;
        }
    };
    if let Err(error) = backend.verify(&artifact, &latest) {
        match error {
            VerificationError::NotElf => {
                output::error("downloaded file is not a valid Linux binary");
            }
            VerificationError::Version(got) => {
                output::error(&format!(
                    "downloaded binary failed its self-check (expected {latest}, got '{got}') — libc mismatch?"
                ));
            }
        }
        return 1;
    }
    output::success(&format!("Verified {latest}"));

    output::info(&format!("Installing to {}...", exe.display()));
    if let Err(e) = backend.replace(&artifact, &exe) {
        output::error(&format!("install failed ({e})"));
        return 1;
    }

    output::success(&format!("Updated {current} → {latest}"));
    0
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;

    #[test]
    fn download_refuses_plain_http() {
        let mut file = tempfile::tempfile().unwrap();
        let error = download("http://127.0.0.1:9/oxiclean", &mut file).unwrap_err();
        assert!(error.contains("https"), "{error}");
    }

    /// A private directory for replace/permission tests; reset its mode before
    /// dropping so cleanup works after a test narrows it.
    fn target_dir() -> TempDir {
        private_tempdir("oxiclean-test.").unwrap()
    }

    fn set_mode(path: &Path, mode: u32) {
        fs::set_permissions(path, fs::Permissions::from_mode(mode)).unwrap();
    }

    #[test]
    fn release_note_lines_lose_what_a_terminal_would_act_on() {
        assert_eq!(
            sanitize_line("\tfix\u{1b}[2J \u{202e}ünïcode\u{7}"),
            " fix[2J ünïcode"
        );
    }

    #[test]
    fn staging_is_private_single_use_and_removed_on_drop() {
        let stage = StagedBinary::new().unwrap();
        let dir = stage.0.path().to_path_buf();
        assert_eq!(fs::metadata(&dir).unwrap().mode() & 0o777, 0o700);
        let mut file = stage.create_file().unwrap();
        assert_eq!(file.metadata().unwrap().mode() & 0o777, 0o700);
        file.write_all(b"original").unwrap();
        assert!(stage.create_file().is_err());
        assert_eq!(fs::read(stage.path()).unwrap(), b"original");
        drop(file);
        drop(stage);
        assert!(!dir.exists());
    }

    #[test]
    fn parent_policy_accepts_only_private_owned_or_root_directories() {
        let dir = target_dir();
        let uid = effective_uid();
        let meta = || fs::metadata(dir.path()).unwrap();
        assert_eq!(parent_policy(&meta(), uid), Ok(true));
        assert!(parent_policy(&meta(), uid.wrapping_add(1)).is_err());
        set_mode(dir.path(), 0o777);
        assert!(parent_policy(&meta(), uid).is_err());
        assert!(privileged_script(
            Path::new("/unused/source"),
            &dir.path().join("target"),
            &meta(),
            uid,
        )
        .is_err());
        set_mode(dir.path(), 0o500);
        assert!(parent_policy(&meta(), uid).is_err());
        set_mode(dir.path(), 0o700);
    }

    #[test]
    fn replace_binary_swaps_in_place_with_exec_mode() {
        let dir = target_dir();
        let source = dir.path().join("source");
        let target = dir.path().join("target");
        fs::write(&source, b"new").unwrap();
        fs::write(&target, b"old").unwrap();
        replace_binary(&source, &target).unwrap();
        assert_eq!(fs::read(&target).unwrap(), b"new");
        assert_eq!(fs::metadata(&target).unwrap().mode() & 0o777, 0o755);
        let mut names: Vec<_> = fs::read_dir(dir.path())
            .unwrap()
            .map(|e| e.unwrap().file_name())
            .collect();
        names.sort();
        assert_eq!(names, ["source", "target"]);
    }

    #[test]
    fn replace_binary_refuses_group_writable_parent() {
        let dir = target_dir();
        let source = dir.path().join("source");
        let target = dir.path().join("target");
        fs::write(&source, b"new").unwrap();
        fs::write(&target, b"old").unwrap();
        set_mode(dir.path(), 0o777);
        assert!(replace_binary(&source, &target).is_err());
        assert_eq!(fs::read(&target).unwrap(), b"old");
        set_mode(dir.path(), 0o700);
    }

    #[test]
    fn failed_replace_leaves_target_intact_and_no_stray_temp_file() {
        let dir = target_dir();
        let target = dir.path().join("target");
        fs::write(&target, b"old").unwrap();
        assert!(replace_binary(&dir.path().join("missing"), &target).is_err());
        assert_eq!(fs::read(&target).unwrap(), b"old");
        assert_eq!(fs::read_dir(dir.path()).unwrap().count(), 1);
    }

    #[test]
    fn privileged_script_installs_via_sh_and_rejects_foreign_owner() {
        let dir = target_dir();
        let source = dir.path().join("source");
        let target = dir.path().join("target");
        fs::write(&source, b"new").unwrap();
        fs::write(&target, b"old").unwrap();
        let parent = fs::metadata(dir.path()).unwrap();
        assert!(
            privileged_script(&source, &target, &parent, parent.uid().wrapping_add(1)).is_err()
        );
        let script = privileged_script(&source, &target, &parent, effective_uid()).unwrap();
        let sh = exec::resolve_trusted("sh").unwrap();
        assert!(std::process::Command::new(sh)
            .args(["-c", &script])
            .status()
            .unwrap()
            .success());
        assert_eq!(fs::read(&target).unwrap(), b"new");
        assert_eq!(fs::metadata(&target).unwrap().mode() & 0o777, 0o755);
    }

    #[derive(Clone, Copy, Debug, Eq, PartialEq)]
    enum TransactionCall {
        Ownership,
        Fetch,
        Asset,
        Download,
        Verify,
        Replace,
    }

    struct RecordingBackend {
        executable: Result<PathBuf, String>,
        ownership: Option<String>,
        release: Result<Release, String>,
        asset: Option<String>,
        download: Result<(), String>,
        verification: Result<(), VerificationError>,
        replacement: Result<(), String>,
        calls: Vec<TransactionCall>,
    }

    impl RecordingBackend {
        fn new() -> Self {
            Self {
                executable: Ok(PathBuf::from("/inert/oxiclean")),
                ownership: None,
                release: Ok(Release {
                    tag_name: "v999.0.0".to_string(),
                    body: None,
                }),
                asset: Some("oxiclean-test-linux-gnu".to_string()),
                download: Ok(()),
                verification: Ok(()),
                replacement: Ok(()),
                calls: Vec::new(),
            }
        }
    }

    impl UpdateBackend for RecordingBackend {
        type StagedArtifact = ();

        fn discover_executable(&mut self) -> Result<PathBuf, String> {
            self.executable.clone()
        }

        fn managed_by(&mut self, _executable: &Path) -> Option<String> {
            self.calls.push(TransactionCall::Ownership);
            self.ownership.clone()
        }

        fn fetch_latest(&mut self) -> Result<Release, String> {
            self.calls.push(TransactionCall::Fetch);
            self.release.clone()
        }

        fn select_asset(&mut self) -> Option<String> {
            self.calls.push(TransactionCall::Asset);
            self.asset.clone()
        }

        fn download(&mut self, _url: &str) -> Result<Self::StagedArtifact, String> {
            self.calls.push(TransactionCall::Download);
            self.download.clone()
        }

        fn verify(
            &mut self,
            _artifact: &Self::StagedArtifact,
            _expected_version: &str,
        ) -> Result<(), VerificationError> {
            self.calls.push(TransactionCall::Verify);
            self.verification.clone()
        }

        fn replace(
            &mut self,
            _artifact: &Self::StagedArtifact,
            _executable: &Path,
        ) -> Result<(), String> {
            self.calls.push(TransactionCall::Replace);
            self.replacement.clone()
        }
    }

    /// The exit code follows the first failing stage (a package-managed
    /// install or an up-to-date binary exits 0 without installing), nothing is
    /// downloaded or installed after a failure or for a package-managed
    /// install, and a binary is replaced only after it verified.
    #[test]
    fn transaction_installs_only_a_downloaded_and_verified_binary() {
        use TransactionCall::*;
        type Setup = fn(&mut RecordingBackend);
        // (case, setup, exit code, reaches download, reaches replace)
        let cases: [(&str, Setup, i32, bool, bool); 9] = [
            (
                "no executable",
                |b| b.executable = Err("x".into()),
                1,
                false,
                false,
            ),
            (
                "package managed",
                |b| b.ownership = Some("update it".into()),
                0,
                false,
                false,
            ),
            (
                "already latest",
                |b| {
                    b.release = Ok(Release {
                        tag_name: env!("CARGO_PKG_VERSION").to_string(),
                        body: None,
                    })
                },
                0,
                false,
                false,
            ),
            (
                "fetch fails",
                |b| b.release = Err("x".into()),
                1,
                false,
                false,
            ),
            ("unsupported host", |b| b.asset = None, 1, false, false),
            (
                "download fails",
                |b| b.download = Err("x".into()),
                1,
                true,
                false,
            ),
            (
                "verify fails",
                |b| b.verification = Err(VerificationError::Version("x".into())),
                1,
                true,
                false,
            ),
            (
                "replace fails",
                |b| b.replacement = Err("x".into()),
                1,
                true,
                true,
            ),
            ("success", |_| {}, 0, true, true),
        ];
        for (name, setup, exit, downloads, replaces) in cases {
            let mut backend = RecordingBackend::new();
            setup(&mut backend);
            assert_eq!(run_with_backend(&mut backend, true), exit, "{name}");
            let calls = &backend.calls;
            assert_eq!(calls.contains(&Download), downloads, "{name}: {calls:?}");
            assert_eq!(calls.contains(&Replace), replaces, "{name}: {calls:?}");
            let position = |call| calls.iter().position(|c| *c == call);
            if replaces {
                assert!(position(Verify) < position(Replace), "{name}: {calls:?}");
            }
        }
    }

    #[test]
    fn is_newer_orders_by_semver_including_pre_releases() {
        assert!(is_newer("1.4.1", "1.4.2"));
        assert!(is_newer("1.4.2", "v1.5.0"));
        assert!(is_newer("1.9.9", "2.0.0"));
        assert!(is_newer("1.9.0-rc.1", "1.9.0"));
        assert!(!is_newer("1.9.0", "1.9.0-rc.1"));
        assert!(!is_newer("1.4.2", "1.4.2"));
        assert!(!is_newer("2.0.0", "1.9.9"));
        assert!(!is_newer("1.4.2", "garbage"));
        assert!(!is_newer("garbage", "1.4.2"));
    }

    #[test]
    fn reports_version_requires_the_exact_version_token() {
        assert!(reports_version("oxiclean 1.8.1", "1.8.1"));
        assert!(!reports_version("oxiclean 1.8.10", "1.8.1"));
        assert!(!reports_version("oxiclean 11.8.1", "1.8.1"));
        assert!(!reports_version("", "1.8.1"));
    }

    #[test]
    fn release_asset_name_matches_the_published_pairs() {
        let cases = [
            ("x86_64", "gnu", Some("oxiclean-x86_64-linux-gnu")),
            ("x86_64", "musl", Some("oxiclean-x86_64-linux-musl")),
            ("aarch64", "gnu", Some("oxiclean-aarch64-linux-gnu")),
            ("aarch64", "musl", Some("oxiclean-aarch64-linux-musl")),
            ("amd64", "gnu", None),
            ("arm64", "musl", None),
            ("riscv64", "gnu", None),
            ("", "gnu", None),
            ("x86_64", "glibc", None),
            ("aarch64", "", None),
            ("x86_64", "GNU", None),
        ];
        for (arch, libc, expected) in cases {
            assert_eq!(
                release_asset_name(arch, libc).as_deref(),
                expected,
                "{arch}/{libc}"
            );
        }
    }

    #[test]
    fn is_elf_checks_the_magic_bytes() {
        let dir = tempfile::tempdir().unwrap();
        let good = dir.path().join("good");
        let bad = dir.path().join("bad");
        fs::write(&good, [0x7f, b'E', b'L', b'F', 0, 0]).unwrap();
        fs::write(&bad, b"#!/bin/sh\n").unwrap();
        assert!(is_elf(&good));
        assert!(!is_elf(&bad));
        assert!(!is_elf(&dir.path().join("missing")));
    }

    #[test]
    fn shell_quote_escapes_embedded_quotes() {
        assert_eq!(shell_quote("/usr/local/bin/x"), "'/usr/local/bin/x'");
        assert_eq!(shell_quote("a'b"), "'a'\\''b'");
    }

    // Resolution goes through the trusted directories, so these only need `sh`
    // (which the trusted-resolution tests in exec.rs already require).

    #[test]
    fn query_owner_absent_tool() {
        let r = query_owner(
            "definitely-not-a-real-pm-xyz",
            &["-Qo"],
            Path::new("/bin/sh"),
        );
        assert!(matches!(r, Ownership::Absent));
    }

    #[test]
    fn query_owner_exit_one_is_not_owned() {
        // `exit 1 #` comments out the appended path argument.
        let r = query_owner("sh", &["-c", "exit 1 #"], Path::new("/tmp/x"));
        assert!(matches!(r, Ownership::NotOwned));
    }

    #[test]
    fn query_owner_exit_zero_is_owned() {
        let r = query_owner("sh", &["-c", "exit 0 #"], Path::new("/tmp/x"));
        assert!(matches!(r, Ownership::Owned));
    }

    #[test]
    fn query_owner_unexpected_exit_fails_closed() {
        let r = query_owner("sh", &["-c", "exit 2 #"], Path::new("/tmp/x"));
        assert!(matches!(r, Ownership::Errored));
    }
}
