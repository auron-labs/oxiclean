// ═══════════════════════════════════════════════════
//  Self-update — `oxiclean --update`
// ═══════════════════════════════════════════════════
//
// Checks GitHub for a newer release, shows its notes, and (with consent)
// swaps the running binary for the new one.
//
// Hard rules baked in here:
//
// * **Never self-update a package-manager install.** If pacman/dpkg owns the
//   binary, updating in place corrupts their file database and gets clobbered
//   on the next system upgrade. We detect this and point at the right command.
// * **Atomic replacement, ETXTBSY-safe.** You cannot open a *running*
//   executable for writing (Linux returns ETXTBSY), so `cp`/`install` would
//   fail. The only safe swap is `rename(2)` over the target — we copy the new
//   binary to a temp file *in the same directory* and rename it into place.
// * **Verify before trusting.** The download must be a real ELF and must run
//   `--version` reporting the expected release, which also proves the libc
//   flavour matched.

use std::fs::{self, File, Metadata, OpenOptions};
use std::io::{self, Read};
use std::os::unix::fs::{DirBuilderExt, MetadataExt, OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

use colored::Colorize;
use serde::Deserialize;

use crate::utils;

const REPO: &str = "auron-labs/oxiclean";
const API_LATEST: &str = "https://api.github.com/repos/auron-labs/oxiclean/releases/latest";

#[derive(Clone, Deserialize)]
struct Release {
    tag_name: String,
    body: Option<String>,
}

// ── pure, testable helpers ──────────────────────────

/// Parse `1.4.2` or `v1.4.2` into `(major, minor, patch)`.
fn parse_version(s: &str) -> Option<(u64, u64, u64)> {
    let s = s.trim().trim_start_matches('v');
    let mut it = s.split('.');
    let major = it.next()?.parse().ok()?;
    let minor = it.next()?.parse().ok()?;
    let patch = it
        .next()
        .unwrap_or("0")
        .chars()
        .take_while(|c| c.is_ascii_digit())
        .collect::<String>()
        .parse()
        .unwrap_or(0);
    Some((major, minor, patch))
}

/// True only if `latest` is strictly newer than `current`.
fn is_newer(current: &str, latest: &str) -> bool {
    match (parse_version(current), parse_version(latest)) {
        (Some(c), Some(l)) => l > c,
        _ => false,
    }
}

/// Map the compile-time target arch to a release-asset token, or `None` for
/// architectures we don't publish prebuilt binaries for.
fn asset_arch() -> Option<&'static str> {
    match std::env::consts::ARCH {
        "x86_64" => Some("x86_64"),
        "aarch64" => Some("aarch64"),
        _ => None,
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

/// Detect libc by looking for the musl loader file — pure `std::fs`, no shell,
/// nothing non-POSIX. Defaults to `gnu` when no musl loader is present.
fn detect_libc() -> &'static str {
    if let Ok(entries) = std::fs::read_dir("/lib") {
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

/// The first four bytes of every ELF file are `0x7F E L F`.
fn is_elf(path: &Path) -> bool {
    use std::io::Read;
    let mut buf = [0u8; 4];
    std::fs::File::open(path)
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
    let Some(tool_path) = utils::resolve_trusted(tool) else {
        return Ownership::Absent;
    };
    match Command::new(&tool_path)
        .args(args)
        .arg(exe)
        .env("PATH", utils::trusted_path())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
    {
        Ok(s) if s.success() => Ownership::Owned,
        Ok(s) if s.code() == Some(1) => Ownership::NotOwned,
        _ => Ownership::Errored,
    }
}

/// If a system package manager owns `exe` — or is installed but its query
/// failed — return the command the user should run instead. `None` means every
/// package manager present cleanly disowned the binary, so self-update is safe.
fn managed_by(exe: &Path) -> Option<String> {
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

// ── networking ──────────────────────────────────────

fn user_agent() -> String {
    format!("oxiclean/{}", env!("CARGO_PKG_VERSION"))
}

fn fetch_latest() -> Result<Release, String> {
    let mut resp = ureq::get(API_LATEST)
        .header("User-Agent", &user_agent())
        .header("Accept", "application/vnd.github+json")
        .call()
        .map_err(|e| e.to_string())?;
    resp.body_mut()
        .read_json::<Release>()
        .map_err(|e| e.to_string())
}

fn download(url: &str, file: &mut File) -> Result<(), String> {
    let mut resp = ureq::get(url)
        .header("User-Agent", &user_agent())
        .call()
        .map_err(|e| e.to_string())?;
    let mut reader = resp.body_mut().as_reader();
    std::io::copy(&mut reader, file).map_err(|e| e.to_string())?;
    Ok(())
}

fn set_exec(path: &Path) -> std::io::Result<()> {
    use std::os::unix::fs::PermissionsExt;
    let mut perms = std::fs::metadata(path)?.permissions();
    perms.set_mode(0o755);
    std::fs::set_permissions(path, perms)
}

fn identity(meta: &Metadata) -> (u64, u64) {
    (meta.dev(), meta.ino())
}

fn random_suffix() -> io::Result<String> {
    let mut bytes = [0u8; 16];
    File::open("/dev/urandom")?.read_exact(&mut bytes)?;
    Ok(bytes.iter().map(|byte| format!("{byte:02x}")).collect())
}

fn private_directory(base: &Path) -> io::Result<StagedBinary> {
    for _ in 0..16 {
        let dir = base.join(format!("oxiclean-update.{}", random_suffix()?));
        match fs::DirBuilder::new().mode(0o700).create(&dir) {
            Ok(()) => {
                let meta = fs::symlink_metadata(&dir)?;
                return Ok(StagedBinary {
                    dir,
                    id: identity(&meta),
                    file_id: None,
                });
            }
            Err(error) if error.kind() == io::ErrorKind::AlreadyExists => continue,
            Err(error) => return Err(error),
        }
    }
    Err(io::Error::new(
        io::ErrorKind::AlreadyExists,
        "update staging collisions",
    ))
}

fn unchanged_dir(dir: &Path, id: (u64, u64)) -> bool {
    fs::symlink_metadata(dir).is_ok_and(|meta| meta.is_dir() && identity(&meta) == id)
}

fn effective_uid() -> io::Result<u32> {
    let status = fs::read_to_string("/proc/self/status")?;
    status
        .lines()
        .find_map(|line| line.strip_prefix("Uid:"))
        .and_then(|uids| uids.split_whitespace().nth(1))
        .and_then(|uid| uid.parse().ok())
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidData, "missing effective UID"))
}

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

fn checked_parent(dir: &Path, id: (u64, u64)) -> Result<(), String> {
    if unchanged_dir(dir, id) {
        Ok(())
    } else {
        Err("target parent changed".to_string())
    }
}

fn checked_writable_parent(dir: &Path, id: (u64, u64), uid: u32) -> Result<(), String> {
    let meta = fs::symlink_metadata(dir).map_err(|e| e.to_string())?;
    if !meta.is_dir() || identity(&meta) != id {
        return Err("target parent changed".to_string());
    }
    if parent_policy(&meta, uid)? {
        Ok(())
    } else {
        Err("target parent is not writable by this user".to_string())
    }
}

fn rename_writable(
    tmp: &Path,
    target: &Path,
    dir: &Path,
    id: (u64, u64),
    uid: u32,
) -> Result<(), String> {
    checked_writable_parent(dir, id, uid)?;
    fs::rename(tmp, target).map_err(|e| e.to_string())
}

/// Replace `target` with `new_bin` atomically and ETXTBSY-safe: copy into a
/// sibling temp file in `target`'s own directory, then `rename` over the
/// target. When the directory needs root, do the same three steps in one
/// privileged shell call so the swap is still a single atomic rename.
fn replace_binary(new_bin: &Path, target: &Path) -> Result<(), String> {
    let dir = target.parent().unwrap_or_else(|| Path::new("/"));
    let meta = fs::symlink_metadata(dir).map_err(|e| e.to_string())?;
    let id = identity(&meta);
    if parent_policy(&meta, effective_uid().map_err(|e| e.to_string())?)? {
        return replace_writable(new_bin, target, dir, id);
    }
    checked_parent(dir, id)?;
    let priv_ = crate::detect::find_privilege();
    let script = privileged_script(new_bin, target, &meta, 0)?;
    let sh = utils::resolve_trusted("sh").ok_or("trusted shell unavailable")?;
    if utils::elevate(priv_, &sh, &["-c", &script]) {
        Ok(())
    } else {
        Err("privileged install failed".to_string())
    }
}

fn replace_writable(
    new_bin: &Path,
    target: &Path,
    dir: &Path,
    id: (u64, u64),
) -> Result<(), String> {
    let handle = File::open(dir).map_err(|e| e.to_string())?;
    let handle_meta = handle.metadata().map_err(|e| e.to_string())?;
    if identity(&handle_meta) != id {
        return Err("target parent changed".to_string());
    }
    let uid = effective_uid().map_err(|e| e.to_string())?;
    if !parent_policy(&handle_meta, uid)? {
        return Err("target parent is not writable by this user".to_string());
    }
    // All file operations use the open directory, not a path that can be swapped
    // between validation and rename.
    use std::os::fd::AsRawFd;
    let anchored = PathBuf::from(format!("/proc/self/fd/{}", handle.as_raw_fd()));
    let name = target.file_name().ok_or("missing target name")?;
    for _ in 0..16 {
        checked_writable_parent(dir, id, uid)?;
        let tmp = anchored.join(format!(
            ".oxiclean.new.{}",
            random_suffix().map_err(|e| e.to_string())?
        ));
        let mut file = match OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o700)
            .open(&tmp)
        {
            Ok(file) => file,
            Err(error) if error.kind() == io::ErrorKind::AlreadyExists => continue,
            Err(error) => return Err(error.to_string()),
        };
        let file_id = identity(&file.metadata().map_err(|e| e.to_string())?);
        let result = (|| {
            checked_writable_parent(dir, id, uid)?;
            let mut source = File::open(new_bin).map_err(|e| e.to_string())?;
            io::copy(&mut source, &mut file).map_err(|e| e.to_string())?;
            file.set_permissions(fs::Permissions::from_mode(0o755))
                .map_err(|e| e.to_string())?;
            rename_writable(&tmp, &anchored.join(name), dir, id, uid)
        })();
        if result.is_err()
            && checked_writable_parent(dir, id, uid).is_ok()
            && fs::symlink_metadata(&tmp)
                .is_ok_and(|meta| meta.is_file() && identity(&meta) == file_id)
        {
            let _ = fs::remove_file(&tmp);
        }
        return result;
    }
    Err("update sibling collisions".to_string())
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
        path = shell_quote(&utils::trusted_path()),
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

// ── entry point ─────────────────────────────────────

#[derive(Clone)]
enum VerificationError {
    NotElf,
    Version(String),
}

/// The operations needed to perform an update transaction. Staging stays an
/// implementation detail so tests can exercise the transaction without
/// creating or replacing files.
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

struct StagedBinary {
    dir: PathBuf,
    id: (u64, u64),
    file_id: Option<(u64, u64)>,
}

impl StagedBinary {
    fn path(&self) -> PathBuf {
        self.dir.join("binary")
    }

    fn create_file(&mut self) -> io::Result<File> {
        if !unchanged_dir(&self.dir, self.id) {
            return Err(io::Error::other("update staging directory changed"));
        }
        let file = OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o700)
            .open(self.path())?;
        let meta = file.metadata()?;
        if !meta.is_file() {
            return Err(io::Error::other("update staging is not a regular file"));
        }
        self.file_id = Some(identity(&meta));
        Ok(file)
    }
}

impl Drop for StagedBinary {
    fn drop(&mut self) {
        if !unchanged_dir(&self.dir, self.id) {
            return;
        }
        let path = self.path();
        if self.file_id.is_some_and(|id| {
            fs::symlink_metadata(&path).is_ok_and(|meta| meta.is_file() && identity(&meta) == id)
        }) {
            let _ = fs::remove_file(path);
        }
        let _ = fs::remove_dir(&self.dir);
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
        let arch = asset_arch()?;
        release_asset_name(arch, detect_libc())
    }

    fn download(&mut self, url: &str) -> Result<Self::StagedArtifact, String> {
        let mut artifact = private_directory(&std::env::temp_dir()).map_err(|e| e.to_string())?;
        let mut file = artifact.create_file().map_err(|e| e.to_string())?;
        download(url, &mut file)?;
        Ok(artifact)
    }

    fn verify(
        &mut self,
        artifact: &Self::StagedArtifact,
        expected_version: &str,
    ) -> Result<(), VerificationError> {
        if !is_elf(&artifact.path()) {
            return Err(VerificationError::NotElf);
        }
        let _ = set_exec(&artifact.path());

        let got = Command::new(artifact.path())
            .arg("--version")
            .output()
            .ok()
            .map(|output| String::from_utf8_lossy(&output.stdout).trim().to_string())
            .unwrap_or_default();
        if got.contains(expected_version) {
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

/// Run the `--update` flow. Returns a process exit code.
pub fn run(yes: bool) -> i32 {
    run_with_backend(&mut SystemUpdateBackend, yes)
}

fn run_with_backend<B: UpdateBackend>(backend: &mut B, yes: bool) -> i32 {
    let current = env!("CARGO_PKG_VERSION");

    let exe = match backend.discover_executable() {
        Ok(p) => p,
        Err(e) => {
            utils::error(&format!("cannot locate own binary: {e}"));
            return 1;
        }
    };

    if let Some(cmd) = backend.managed_by(&exe) {
        utils::section("Update");
        utils::info(&format!(
            "Installed by a package manager ({})",
            exe.display()
        ));
        utils::info(&format!("Update it with:  {}", cmd.bold()));
        return 0;
    }

    utils::section("Update");
    let release = match backend.fetch_latest() {
        Ok(r) => r,
        Err(e) => {
            utils::error(&format!("couldn't check for updates ({e})"));
            return 1;
        }
    };
    let latest = release.tag_name.trim_start_matches('v').to_string();

    if !is_newer(current, &latest) {
        utils::success(&format!("You're on the latest version ({current})"));
        return 0;
    }

    println!(
        "  {} {} {} {}",
        "Update available:".bold(),
        current.yellow(),
        "→".dimmed(),
        latest.green().bold()
    );
    let notes = release.body.as_deref().unwrap_or("").trim();
    if !notes.is_empty() && !utils::is_quiet() {
        println!();
        for line in notes.lines() {
            println!("  {line}");
        }
        println!();
    }

    if !yes && !utils::confirm(&format!("Upgrade to {latest}? [y/N]:")) {
        utils::info("Update cancelled");
        return 0;
    }

    let asset = match backend.select_asset() {
        Some(asset) => asset,
        None => {
            utils::error(&format!(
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

    utils::info(&format!("Downloading {asset}..."));
    let artifact = match backend.download(&url) {
        Ok(artifact) => artifact,
        Err(e) => {
            utils::error(&format!("download failed ({e})"));
            return 1;
        }
    };
    if let Err(error) = backend.verify(&artifact, &latest) {
        match error {
            VerificationError::NotElf => {
                utils::error("downloaded file is not a valid Linux binary");
            }
            VerificationError::Version(got) => {
                utils::error(&format!(
                    "downloaded binary failed its self-check (expected {latest}, got '{got}') — libc mismatch?"
                ));
            }
        }
        return 1;
    }
    utils::success(&format!("Verified {latest}"));

    utils::info(&format!("Installing to {}...", exe.display()));
    if let Err(e) = backend.replace(&artifact, &exe) {
        utils::error(&format!("install failed ({e})"));
        return 1;
    }

    utils::success(&format!("Updated {current} → {latest}"));
    0
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;

    #[test]
    fn test_secure_staging_creation_and_cleanup() {
        let mut stage = private_directory(&std::env::temp_dir()).unwrap();
        let dir = stage.dir.clone();
        assert_eq!(fs::symlink_metadata(&dir).unwrap().mode() & 0o777, 0o700);
        let mut file = stage.create_file().unwrap();
        assert!(file.metadata().unwrap().is_file());
        assert_eq!(file.metadata().unwrap().mode() & 0o777, 0o700);
        file.write_all(b"original").unwrap();
        assert!(stage.create_file().is_err());
        assert_eq!(fs::read(stage.path()).unwrap(), b"original");
        drop(file);
        drop(stage);
        assert!(!dir.exists());
    }

    #[test]
    fn test_secure_staging_does_not_delete_replaced_paths() {
        let mut stage = private_directory(&std::env::temp_dir()).unwrap();
        let original_file = stage.create_file().unwrap();
        let path = stage.path();
        fs::remove_file(&path).unwrap();
        fs::write(&path, b"replacement").unwrap();
        let dir = stage.dir.clone();
        drop(stage);
        assert_eq!(fs::read(&path).unwrap(), b"replacement");
        drop(original_file);
        fs::remove_file(&path).unwrap();
        fs::remove_dir(&dir).unwrap();

        let mut stage = private_directory(&std::env::temp_dir()).unwrap();
        drop(stage.create_file().unwrap());
        let original = stage.dir.clone();
        let moved = original.with_extension("moved");
        fs::rename(&original, &moved).unwrap();
        fs::create_dir(&original).unwrap();
        fs::write(original.join("sentinel"), b"keep").unwrap();
        drop(stage);
        assert_eq!(fs::read(original.join("sentinel")).unwrap(), b"keep");
        fs::remove_file(original.join("sentinel")).unwrap();
        fs::remove_dir(original).unwrap();
        fs::remove_file(moved.join("binary")).unwrap();
        fs::remove_dir(moved).unwrap();
    }

    #[test]
    fn test_target_parent_policy_owner_and_mode() {
        let stage = private_directory(&std::env::temp_dir()).unwrap();
        let uid = effective_uid().unwrap();
        let meta = fs::metadata(&stage.dir).unwrap();
        assert_eq!(parent_policy(&meta, uid), Ok(true));
        assert!(parent_policy(&meta, uid.wrapping_add(1)).is_err());
        fs::set_permissions(&stage.dir, fs::Permissions::from_mode(0o777)).unwrap();
        assert!(parent_policy(&fs::metadata(&stage.dir).unwrap(), uid).is_err());
        assert!(privileged_script(
            Path::new("/unused/source"),
            &stage.dir.join("target"),
            &fs::metadata(&stage.dir).unwrap(),
            uid,
        )
        .is_err());
        fs::set_permissions(&stage.dir, fs::Permissions::from_mode(0o500)).unwrap();
        assert!(parent_policy(&fs::metadata(&stage.dir).unwrap(), uid).is_err());
        fs::set_permissions(&stage.dir, fs::Permissions::from_mode(0o700)).unwrap();
    }

    #[test]
    fn test_replace_binary_writable_and_identity() {
        let stage = private_directory(&std::env::temp_dir()).unwrap();
        let source = stage.dir.join("source");
        let target = stage.dir.join("target");
        fs::write(&source, b"new").unwrap();
        fs::write(&target, b"old").unwrap();
        replace_binary(&source, &target).unwrap();
        assert_eq!(fs::read(&target).unwrap(), b"new");
        assert_eq!(fs::metadata(&target).unwrap().mode() & 0o777, 0o755);
        let id = identity(&fs::metadata(&stage.dir).unwrap());
        assert!(checked_parent(&stage.dir, id).is_ok());
        assert!(checked_parent(&stage.dir, (id.0, id.1.wrapping_add(1))).is_err());
        fs::set_permissions(&stage.dir, fs::Permissions::from_mode(0o777)).unwrap();
        assert!(replace_binary(&source, &target).is_err());
        assert_eq!(fs::read(&target).unwrap(), b"new");
        fs::set_permissions(&stage.dir, fs::Permissions::from_mode(0o700)).unwrap();
        fs::remove_file(source).unwrap();
        fs::remove_file(target).unwrap();
    }

    #[test]
    fn test_replace_writable_rejects_parent_mode_change_before_rename() {
        let stage = private_directory(&std::env::temp_dir()).unwrap();
        let target = stage.dir.join("target");
        let sibling = stage.dir.join("sibling");
        fs::write(&target, b"old").unwrap();
        fs::write(&sibling, b"new").unwrap();
        let id = identity(&fs::metadata(&stage.dir).unwrap());
        let uid = effective_uid().unwrap();
        assert!(checked_writable_parent(&stage.dir, id, uid).is_ok());
        fs::set_permissions(&stage.dir, fs::Permissions::from_mode(0o777)).unwrap();
        assert_eq!(identity(&fs::metadata(&stage.dir).unwrap()), id);
        assert!(rename_writable(&sibling, &target, &stage.dir, id, uid).is_err());
        assert_eq!(fs::read(&target).unwrap(), b"old");
        assert_eq!(fs::read(&sibling).unwrap(), b"new");
        fs::set_permissions(&stage.dir, fs::Permissions::from_mode(0o700)).unwrap();
    }

    #[test]
    fn test_replace_binary_privileged_script_without_escalation() {
        let stage = private_directory(&std::env::temp_dir()).unwrap();
        let source = stage.dir.join("source");
        let target = stage.dir.join("target");
        fs::write(&source, b"new").unwrap();
        fs::write(&target, b"old").unwrap();
        let parent = fs::metadata(&stage.dir).unwrap();
        assert!(
            privileged_script(&source, &target, &parent, parent.uid().wrapping_add(1)).is_err()
        );
        let script =
            privileged_script(&source, &target, &parent, effective_uid().unwrap()).unwrap();
        let sh = utils::resolve_trusted("sh").unwrap();
        assert!(Command::new(sh)
            .args(["-c", &script])
            .status()
            .unwrap()
            .success());
        assert_eq!(fs::read(&target).unwrap(), b"new");
        assert_eq!(fs::metadata(&target).unwrap().mode() & 0o777, 0o755);
        fs::remove_file(source).unwrap();
        fs::remove_file(target).unwrap();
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

    #[test]
    fn test_transaction_executable_discovery_failure() {
        let mut backend = RecordingBackend::new();
        backend.executable = Err("not found".to_string());

        assert_eq!(run_with_backend(&mut backend, true), 1);
        assert!(backend.calls.is_empty());
    }

    #[test]
    fn test_transaction_managed_install() {
        let mut backend = RecordingBackend::new();
        backend.ownership = Some("sudo package-manager update oxiclean".to_string());

        assert_eq!(run_with_backend(&mut backend, true), 0);
        assert_eq!(backend.calls, vec![TransactionCall::Ownership]);
    }

    #[test]
    fn test_transaction_latest_version() {
        let mut backend = RecordingBackend::new();
        backend.release = Ok(Release {
            tag_name: env!("CARGO_PKG_VERSION").to_string(),
            body: None,
        });

        assert_eq!(run_with_backend(&mut backend, true), 0);
        assert_eq!(
            backend.calls,
            vec![TransactionCall::Ownership, TransactionCall::Fetch]
        );
    }

    #[test]
    fn test_transaction_fetch_failure() {
        let mut backend = RecordingBackend::new();
        backend.release = Err("unavailable".to_string());

        assert_eq!(run_with_backend(&mut backend, true), 1);
        assert_eq!(
            backend.calls,
            vec![TransactionCall::Ownership, TransactionCall::Fetch]
        );
    }

    #[test]
    fn test_transaction_unsupported_host() {
        let mut backend = RecordingBackend::new();
        backend.asset = None;

        assert_eq!(run_with_backend(&mut backend, true), 1);
        assert_eq!(
            backend.calls,
            vec![
                TransactionCall::Ownership,
                TransactionCall::Fetch,
                TransactionCall::Asset,
            ]
        );
    }

    #[test]
    fn test_transaction_download_failure() {
        let mut backend = RecordingBackend::new();
        backend.download = Err("unavailable".to_string());

        assert_eq!(run_with_backend(&mut backend, true), 1);
        assert_eq!(
            backend.calls,
            vec![
                TransactionCall::Ownership,
                TransactionCall::Fetch,
                TransactionCall::Asset,
                TransactionCall::Download,
            ]
        );
    }

    #[test]
    fn test_transaction_verification_failure() {
        let mut backend = RecordingBackend::new();
        backend.verification = Err(VerificationError::Version("wrong".to_string()));

        assert_eq!(run_with_backend(&mut backend, true), 1);
        assert_eq!(
            backend.calls,
            vec![
                TransactionCall::Ownership,
                TransactionCall::Fetch,
                TransactionCall::Asset,
                TransactionCall::Download,
                TransactionCall::Verify,
            ]
        );
    }

    #[test]
    fn test_transaction_replacement_failure() {
        let mut backend = RecordingBackend::new();
        backend.replacement = Err("permission denied".to_string());

        assert_eq!(run_with_backend(&mut backend, true), 1);
        assert_eq!(
            backend.calls,
            vec![
                TransactionCall::Ownership,
                TransactionCall::Fetch,
                TransactionCall::Asset,
                TransactionCall::Download,
                TransactionCall::Verify,
                TransactionCall::Replace,
            ]
        );
    }

    #[test]
    fn test_transaction_success() {
        let mut backend = RecordingBackend::new();

        assert_eq!(run_with_backend(&mut backend, true), 0);
        assert_eq!(
            backend.calls,
            vec![
                TransactionCall::Ownership,
                TransactionCall::Fetch,
                TransactionCall::Asset,
                TransactionCall::Download,
                TransactionCall::Verify,
                TransactionCall::Replace,
            ]
        );
    }

    #[test]
    fn test_parse_version() {
        assert_eq!(parse_version("1.4.2"), Some((1, 4, 2)));
        assert_eq!(parse_version("v1.4.2"), Some((1, 4, 2)));
        assert_eq!(parse_version(" 1.4.2 "), Some((1, 4, 2)));
        assert_eq!(parse_version("1.4"), Some((1, 4, 0)));
        assert_eq!(parse_version("2.0.0"), Some((2, 0, 0)));
        assert_eq!(parse_version("garbage"), None);
        assert_eq!(parse_version(""), None);
    }

    #[test]
    fn test_is_newer() {
        assert!(is_newer("1.4.1", "1.4.2"));
        assert!(is_newer("1.4.2", "1.5.0"));
        assert!(is_newer("1.9.9", "2.0.0"));
        assert!(!is_newer("1.4.2", "1.4.2"));
        assert!(!is_newer("1.4.2", "1.4.1"));
        assert!(!is_newer("2.0.0", "1.9.9"));
        // Unparseable input must never claim an update is available.
        assert!(!is_newer("1.4.2", "garbage"));
    }

    #[test]
    fn test_asset_arch_is_supported_on_this_host() {
        // CI and dev machines are x86_64 or aarch64 — both must map.
        assert!(asset_arch().is_some());
    }

    #[test]
    fn test_release_asset_name() {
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
    fn test_detect_libc_is_stable() {
        let a = detect_libc();
        assert!(a == "musl" || a == "gnu");
        assert_eq!(a, detect_libc());
    }

    #[test]
    fn test_is_elf() {
        let dir = std::env::temp_dir();
        let good = dir.join(format!("oxiclean_elf_good.{}", std::process::id()));
        let bad = dir.join(format!("oxiclean_elf_bad.{}", std::process::id()));
        std::fs::write(&good, [0x7f, b'E', b'L', b'F', 0, 0]).unwrap();
        std::fs::write(&bad, b"#!/bin/sh\n").unwrap();
        assert!(is_elf(&good));
        assert!(!is_elf(&bad));
        let _ = std::fs::remove_file(&good);
        let _ = std::fs::remove_file(&bad);
    }

    #[test]
    fn test_shell_quote_escapes() {
        assert_eq!(shell_quote("/usr/local/bin/x"), "'/usr/local/bin/x'");
        assert_eq!(shell_quote("a'b"), "'a'\\''b'");
    }

    #[test]
    fn test_query_owner_absent_tool() {
        // A tool that isn't installed can't own anything — Absent, so
        // managed_by skips it rather than blocking self-update.
        let r = query_owner(
            "definitely-not-a-real-pm-xyz",
            &["-Qo"],
            Path::new("/bin/sh"),
        );
        assert!(matches!(r, Ownership::Absent));
    }

    #[test]
    fn test_query_owner_clean_not_owned() {
        // `false` exits 1 for any args — stands in for a package manager
        // cleanly reporting "no package owns this". Must be NotOwned, not
        // Errored, so a genuinely-unmanaged binary can still self-update.
        if utils::which("false") {
            let r = query_owner("false", &[], Path::new("/tmp/whatever"));
            assert!(matches!(r, Ownership::NotOwned));
        }
    }

    #[test]
    fn test_query_owner_unexpected_exit_is_errored() {
        // An installed tool exiting with neither 0 (owned) nor 1 (cleanly
        // not-owned) must be Errored, so managed_by fails closed.
        if utils::which("sh") {
            let r = query_owner("sh", &["-c", "exit 2 #"], Path::new("/tmp/x"));
            assert!(matches!(r, Ownership::Errored));
        }
    }
}
