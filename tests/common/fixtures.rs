//! Fixtures shared by the CLI integration tests and the inline unit tests
//! (included by `src/test_support.rs` through a `#[path]` module), so it must
//! not refer to either crate.
#![allow(dead_code)]

use std::ffi::OsStr;
use std::fs::{self, File};
use std::io::Write;
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::MetadataExt;
use std::os::unix::fs::PermissionsExt;
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant, SystemTime};

/// Writes `contents` to `path` (creating parent directories) and marks it executable.
///
/// A child process does the writing: a file open for writing in this process can
/// be inherited by a child another thread is starting, and running it at that
/// moment fails with ETXTBSY.
pub fn write_executable(path: &Path, contents: &str) {
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    let mut writer = Command::new("/bin/sh")
        .args(["-c", r#"cat > "$1" && chmod 755 "$1""#, "sh"])
        .arg(path)
        .env("PATH", "/usr/bin:/bin")
        .stdin(Stdio::piped())
        .spawn()
        .unwrap();
    writer
        .stdin
        .take()
        .unwrap()
        .write_all(contents.as_bytes())
        .unwrap();
    let status = writer.wait().unwrap();
    assert!(status.success(), "{} not written: {status}", path.display());
}

/// A child process posing as a running tool (its argv0 and trailing arguments
/// are what `/proc` scans match); killed and reaped when dropped.
pub struct BusyProcess(Child);

impl Drop for BusyProcess {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

/// Spawns `sh` as `argv0` with `args` appended after `-c "read value"`, and
/// returns once `/proc` shows the new argv (before exec it shows the caller's).
pub fn busy_process(argv0: impl AsRef<OsStr>, args: &[&str]) -> BusyProcess {
    let argv0 = argv0.as_ref();
    let child = Command::new("/bin/sh")
        .arg0(argv0)
        .args(["-c", "read value"])
        .args(args)
        .stdin(Stdio::piped())
        .spawn()
        .unwrap();
    let process = BusyProcess(child);
    let cmdline = format!("/proc/{}/cmdline", process.0.id());
    let deadline = Instant::now() + Duration::from_secs(2);
    while !fs::read(&cmdline)
        .is_ok_and(|bytes| bytes.split(|b| *b == 0).next() == Some(argv0.as_bytes()))
    {
        assert!(Instant::now() < deadline, "child argv not visible in /proc");
        std::thread::sleep(Duration::from_millis(1));
    }
    process
}

/// What `path` itself occupies on disk; a link is not followed.
pub fn on_disk(path: &Path) -> u64 {
    fs::symlink_metadata(path).unwrap().blocks() * 512
}

/// What a small file occupies on the filesystem temporary directories are on.
pub fn block() -> u64 {
    let mut file = tempfile::NamedTempFile::new().unwrap();
    file.write_all(b"x").unwrap();
    file.as_file().metadata().unwrap().blocks() * 512
}

/// Sets the modification time of every path to 2000-01-01, so age checks
/// treat it as long untouched. Pass children before their parent directory.
pub fn make_old(paths: &[&Path]) {
    let old = SystemTime::UNIX_EPOCH + Duration::from_hours(10_957 * 24);
    for path in paths {
        File::open(path).unwrap().set_modified(old).unwrap();
    }
}

/// `relative` under `root` holding a `Cargo.toml`.
pub fn cargo_project(root: &Path, relative: &str) -> PathBuf {
    let project = root.join(relative);
    fs::create_dir_all(&project).unwrap();
    fs::write(
        project.join("Cargo.toml"),
        "[package]\nname = \"fixture\"\nversion = \"0.1.0\"\n",
    )
    .unwrap();
    project
}

/// `relative` under `root` holding an empty manifest named `marker`.
pub fn marker_project(root: &Path, relative: &str, marker: &str) -> PathBuf {
    let project = root.join(relative);
    fs::create_dir_all(&project).unwrap();
    fs::write(project.join(marker), "fixture").unwrap();
    project
}

/// `project/<artifact>/nested/<evidence>`, aged.
pub fn old_dotnet_artifact(project: &Path, artifact: &str, evidence: &str) -> PathBuf {
    let artifact_path = project.join(artifact);
    let nested = artifact_path.join("nested");
    fs::create_dir_all(&nested).unwrap();
    let evidence_path = nested.join(evidence);
    fs::write(&evidence_path, b"generated").unwrap();
    make_old(&[&evidence_path, &nested, &artifact_path]);
    artifact_path
}

/// Runs `git` in `dir`, isolated from the developer's configuration, and
/// fails the test unless it succeeds.
pub fn git(dir: &Path, args: &[&str]) {
    let output = Command::new("git")
        .arg("-C")
        .arg(dir)
        .args([
            "-c",
            "user.name=oxiclean",
            "-c",
            "user.email=oxiclean@example.invalid",
            "-c",
            "commit.gpgsign=false",
            "-c",
            "core.hooksPath=/dev/null",
        ])
        .args(args)
        .output()
        .unwrap();
    assert!(output.status.success(), "git {args:?}: {output:?}");
}

/// Whether this user is held to directory permission bits. Root and processes
/// with `CAP_DAC_OVERRIDE` are not, so tests that provoke failures by revoking
/// permissions cannot work for them; prints a skip notice when they cannot.
#[expect(clippy::print_stderr, reason = "says why a test was skipped")]
pub fn permissions_enforced() -> bool {
    let dir = tempfile::tempdir().unwrap();
    let locked = dir.path().join("locked");
    fs::create_dir(&locked).unwrap();
    fs::set_permissions(&locked, fs::Permissions::from_mode(0o000)).unwrap();
    let enforced = fs::read_dir(&locked).is_err();
    fs::set_permissions(&locked, fs::Permissions::from_mode(0o755)).unwrap();
    if !enforced {
        eprintln!("skipped: directory permissions are not enforced for this user");
    }
    enforced
}

/// Sets `path` to `mode` and restores `restore` on drop, so a failed assertion
/// still leaves a directory the temp-dir cleanup can remove.
pub struct ModeGuard {
    path: PathBuf,
    restore: u32,
}

impl ModeGuard {
    pub fn set(path: &Path, mode: u32, restore: u32) -> Self {
        fs::set_permissions(path, fs::Permissions::from_mode(mode)).unwrap();
        Self {
            path: path.to_path_buf(),
            restore,
        }
    }
}

impl Drop for ModeGuard {
    fn drop(&mut self) {
        let _ = fs::set_permissions(&self.path, fs::Permissions::from_mode(self.restore));
    }
}
