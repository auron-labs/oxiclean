//! Fixtures shared by the inline unit-test modules.

use std::path::{Path, PathBuf};

// Shared with the CLI integration tests.
#[path = "../tests/common/fixtures.rs"]
mod fixtures;
pub(crate) use fixtures::{
    block, busy_process, git, on_disk, permissions_enforced, write_executable, ModeGuard,
};

const ISOLATED_DIR: &str = "OXICLEAN_ISOLATED_DIR";
const ISOLATED_CASE: &str = "OXICLEAN_ISOLATED_CASE";

/// Where [`isolated_output`] finds the calling test.
pub(crate) enum Isolated {
    /// The case ran in a child that succeeded; carries the child's stdout.
    Parent(String),
    /// This is the child running the requested case; carries its scratch directory.
    Child(PathBuf),
    /// This is a child running a different case.
    Skipped,
}

/// Runs one case of the calling test in a child process with a cleared
/// environment, for tests that depend on `HOME`, `PATH` or tool variables.
///
/// `test` is `concat!(module_path!(), "::<fn name>")`; a test with several
/// cases calls this once per case, in a loop. In the parent this creates a
/// scratch directory, lets `setup` populate it and name the child's
/// environment, fails if the child fails, and returns `None`. The child runs
/// the whole test again: for the matching `case` it returns the parent's
/// directory and the test body carries on, for the others it returns `None`.
pub(crate) fn isolated(
    test: &str,
    case: &str,
    setup: impl FnOnce(&Path) -> Vec<(&'static str, std::ffi::OsString)>,
) -> Option<PathBuf> {
    match isolated_output(test, case, setup) {
        Isolated::Child(dir) => Some(dir),
        Isolated::Parent(_) | Isolated::Skipped => None,
    }
}

/// [`isolated`] for tests that also inspect the child's stdout.
pub(crate) fn isolated_output(
    test: &str,
    case: &str,
    setup: impl FnOnce(&Path) -> Vec<(&'static str, std::ffi::OsString)>,
) -> Isolated {
    if let Some(dir) = std::env::var_os(ISOLATED_DIR) {
        return if std::env::var(ISOLATED_CASE).as_deref() == Ok(case) {
            Isolated::Child(dir.into())
        } else {
            Isolated::Skipped
        };
    }
    let dir = tempfile::tempdir().unwrap();
    let envs = setup(dir.path());
    let name = test.split_once("::").expect("module path").1;
    let output = std::process::Command::new(std::env::current_exe().unwrap())
        .args(["--exact", name, "--nocapture"])
        .env_clear()
        .envs(envs)
        .env(ISOLATED_DIR, dir.path())
        .env(ISOLATED_CASE, case)
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "isolated {name} ({case}) failed\nstdout:\n{}\nstderr:\n{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    Isolated::Parent(String::from_utf8_lossy(&output.stdout).into_owned())
}

/// Fixtures for the project-cleanup tests.
pub(crate) mod projects {
    use crate::mounts::MountTable;
    use std::fs;
    use std::path::{Path, PathBuf};
    use tempfile::TempDir;

    /// A temp dir plus its canonical path, which project roots must be.
    pub(crate) fn canonical_tempdir() -> (TempDir, PathBuf) {
        let dir = tempfile::tempdir().unwrap();
        let path = fs::canonicalize(dir.path()).unwrap();
        (dir, path)
    }

    pub(crate) use super::fixtures::{
        cargo_project, make_old, marker_project, old_dotnet_artifact,
    };

    /// A mount table with one writable (`Some(true)`), read-only (`Some(false)`)
    /// or indeterminate (`None`) entry per `(mount point, writable)` pair.
    pub(crate) fn mount_table(mounts: &[(&Path, Option<bool>)]) -> MountTable {
        let text: String = mounts
            .iter()
            .enumerate()
            .map(|(index, (mount_point, writable))| {
                let (options, super_options) = match writable {
                    Some(true) => ("rw", "rw"),
                    Some(false) => ("ro", "ro"),
                    None => ("rw", "relatime"),
                };
                format!(
                    "{id} 0 0:{id} / {} {options} - tmpfs tmpfs {super_options}\n",
                    mount_point.display(),
                    id = index + 1
                )
            })
            .collect::<Vec<_>>()
            .concat();
        MountTable::parse(&text).unwrap()
    }
}
