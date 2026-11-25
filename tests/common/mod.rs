//! Fixtures shared by the CLI integration tests.

use std::ffi::OsStr;
use std::fs;
use std::ops::Deref;
use std::path::{Path, PathBuf};
use std::process::Command;

use tempfile::TempDir;

mod fixtures;
pub use fixtures::*;

/// A scratch directory removed on drop, usable wherever a `&Path` is.
pub struct Root(TempDir);

impl Deref for Root {
    type Target = Path;

    fn deref(&self) -> &Path {
        self.0.path()
    }
}

impl AsRef<Path> for Root {
    fn as_ref(&self) -> &Path {
        self
    }
}

impl AsRef<OsStr> for Root {
    fn as_ref(&self) -> &OsStr {
        self.0.path().as_os_str()
    }
}

pub fn temp_root() -> Root {
    Root(tempfile::tempdir().unwrap())
}

/// Writes the fake `name` script into `root/bin` and returns that directory.
pub fn fake_tool(root: &Path, name: &str, script: &str) -> PathBuf {
    let bin = root.join("bin");
    write_executable(&bin.join(name), script);
    bin
}

pub const NO_ENVS: [(&str, &str); 0] = [];

/// The binary under test with a cleared environment: `HOME` and the XDG
/// directories under `root/home`, `PATH=path`, plus `envs`.
pub fn isolated_command<K, V>(
    root: &Path,
    path: &Path,
    envs: impl IntoIterator<Item = (K, V)>,
) -> Command
where
    K: AsRef<OsStr>,
    V: AsRef<OsStr>,
{
    let home = root.join("home");
    fs::create_dir_all(&home).unwrap();
    let mut command = Command::new(env!("CARGO_BIN_EXE_oxiclean"));
    command
        .env_clear()
        .env("HOME", &home)
        .env("PATH", path)
        .env("XDG_CACHE_HOME", home.join(".cache"))
        .env("XDG_DATA_HOME", home.join(".local/share"))
        .envs(envs);
    command
}

/// `project/name/artifact`, aged so it passes the minimum-age check.
pub fn old_artifact(project: &Path, name: &str) -> PathBuf {
    let artifact = project.join(name);
    fs::create_dir_all(&artifact).unwrap();
    fs::write(artifact.join("artifact"), b"fixture artifact").unwrap();
    make_old(&[&artifact.join("artifact"), &artifact]);
    artifact
}

/// `project/build/<evidence>`: a generated build tree guarded by its evidence file.
pub fn old_guarded_build(project: &Path, evidence: &str) -> PathBuf {
    let build = project.join("build");
    fs::create_dir_all(&build).unwrap();
    fs::write(build.join(evidence), b"generated build").unwrap();
    make_old(&[&build.join(evidence), &build]);
    build
}
