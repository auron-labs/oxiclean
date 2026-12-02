//! Git facts about a candidate, read through the bounded user-command runner.

use super::inspect::{lstat, VCS_ADMIN_DIRS};
use crate::exec::{self, UserCommandOutput};
use std::collections::HashSet;
use std::ffi::{OsStr, OsString};
use std::fs;
use std::os::unix::ffi::OsStringExt;
use std::path::{Path, PathBuf};
use std::time::Duration;

const GIT_TIMEOUT: Duration = Duration::from_secs(30);
/// Removing a worktree deletes its whole tree, build output included.
const WORKTREE_REMOVE_TIMEOUT: Duration = Duration::from_secs(600);

/// Whether a candidate holds files Git tracks.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Tracking {
    Tracked,
    /// Not in a repository, or in one that tracks nothing under the candidate.
    Untracked,
    /// Git could not answer, so the candidate must be preserved.
    Uncertain,
}

/// Run `git -C <directory> <args>` with a deadline and a stable locale.
fn git<S: AsRef<OsStr>>(directory: &Path, args: &[S]) -> Option<UserCommandOutput> {
    let mut full: Vec<&OsStr> = vec!["-C".as_ref(), directory.as_os_str()];
    full.extend(args.iter().map(AsRef::as_ref));
    exec::run_user_command("git", &full, GIT_TIMEOUT, &[("LC_ALL", Path::new("C"))])
}

/// Stdout of a successful `git` run, trimmed.
fn git_stdout(directory: &Path, args: &[&str]) -> Option<String> {
    let output = git(directory, args).filter(|output| output.success)?;
    String::from_utf8(output.stdout)
        .ok()
        .map(|stdout| stdout.trim().to_string())
}

/// Whether anything under `candidate` is tracked. `marker` is the project
/// manifest that owns it and bounds the search for foreign VCS directories.
pub(super) fn tracking(candidate: &Path, marker: &Path) -> Tracking {
    let Some(toplevel) = git(candidate, &["rev-parse", "--show-toplevel"]) else {
        return Tracking::Uncertain;
    };

    if !toplevel.success {
        // Git's explicit diagnostic is the determinate non-repository result.
        // A repository marker that cannot be opened or parsed stays uncertain.
        let not_repository = String::from_utf8_lossy(&toplevel.stderr)
            .to_ascii_lowercase()
            .contains("fatal: not a git repository");
        return match vcs_admin_present(candidate, marker) {
            Some(false) if not_repository => Tracking::Untracked,
            _ => Tracking::Uncertain,
        };
    }

    let Ok(worktree) = String::from_utf8(toplevel.stdout) else {
        return Tracking::Uncertain;
    };
    let (Ok(worktree), Ok(candidate)) = (
        fs::canonicalize(worktree.trim()),
        fs::canonicalize(candidate),
    ) else {
        return Tracking::Uncertain;
    };
    let Ok(relative) = candidate.strip_prefix(&worktree) else {
        return Tracking::Uncertain;
    };
    if relative.as_os_str().is_empty() {
        return Tracking::Uncertain;
    }
    let mut pathspec = relative.as_os_str().to_os_string();
    pathspec.push("/");

    let args: [&OsStr; 6] = [
        "--literal-pathspecs".as_ref(),
        "ls-files".as_ref(),
        "--cached".as_ref(),
        "--error-unmatch".as_ref(),
        "-z".as_ref(),
        "--".as_ref(),
    ];
    let mut args = args.to_vec();
    args.push(&pathspec);
    let Some(files) = git(&worktree, &args) else {
        return Tracking::Uncertain;
    };
    // `--error-unmatch` exits 1 when nothing under the pathspec is tracked.
    if !files.stdout.is_empty() {
        Tracking::Tracked
    } else if files.success || files.code == Some(1) {
        Tracking::Untracked
    } else {
        Tracking::Uncertain
    }
}

/// Names Git tracks directly in `directory`, or `None` if Git cannot say.
pub(super) fn tracked_names(directory: &Path) -> Option<HashSet<OsString>> {
    let output = git(directory, &["ls-files", "--cached", "-z"]).filter(|output| output.success)?;
    Some(
        output
            .stdout
            .split(|byte| *byte == 0)
            .filter(|name| !name.is_empty())
            .map(|name| OsString::from_vec(name.to_vec()))
            .collect(),
    )
}

/// A clean linked worktree whose commit already landed on the default branch
/// holds finished work, so its build output is removable however recently it
/// was built. A worktree still at a default-branch tip is treated as new work.
pub(super) fn is_merged_worktree(directory: &Path) -> bool {
    is_clean_and_landed(directory, false)
}

/// Like [`is_merged_worktree`], but a worktree sitting at a default-branch tip
/// also counts: it holds no work of its own, and callers gate on idleness.
pub(super) fn is_landed_worktree(directory: &Path) -> bool {
    is_clean_and_landed(directory, true)
}

fn is_clean_and_landed(directory: &Path, allow_tip: bool) -> bool {
    let Some(dirs) = git_stdout(
        directory,
        &[
            "rev-parse",
            "--path-format=absolute",
            "--git-dir",
            "--git-common-dir",
        ],
    ) else {
        return false;
    };
    let mut dirs = dirs.lines();
    let (Some(git_dir), Some(common_dir)) = (dirs.next(), dirs.next()) else {
        return false;
    };
    if git_dir == common_dir {
        return false;
    }
    let Some(head) = git_stdout(
        directory,
        &["rev-parse", "--verify", "--quiet", "HEAD^{commit}"],
    ) else {
        return false;
    };

    // Without a recorded origin/HEAD, fall back to the conventional names.
    let default_refs = match git_stdout(
        directory,
        &["symbolic-ref", "--quiet", "refs/remotes/origin/HEAD"],
    )
    .as_deref()
    .and_then(|target| target.strip_prefix("refs/remotes/origin/"))
    {
        Some(branch) => vec![
            format!("refs/remotes/origin/{branch}"),
            format!("refs/heads/{branch}"),
        ],
        None => vec![
            "refs/heads/main".to_string(),
            "refs/heads/master".to_string(),
        ],
    };
    let tips: Vec<(&str, String)> = default_refs
        .iter()
        .filter_map(|reference| {
            git_stdout(
                directory,
                &[
                    "rev-parse",
                    "--verify",
                    "--quiet",
                    &format!("{reference}^{{commit}}"),
                ],
            )
            .map(|tip| (reference.as_str(), tip))
        })
        .collect();
    if tips.is_empty() || (!allow_tip && tips.iter().any(|(_, tip)| *tip == head)) {
        return false;
    }
    tips.iter().any(|(reference, _)| {
        git_stdout(
            directory,
            &["merge-base", "--is-ancestor", &head, reference],
        )
        .is_some()
    }) && git_stdout(
        directory,
        &["status", "--porcelain", "--untracked-files=normal"],
    )
    .is_some_and(|status| status.is_empty())
}

/// A linked worktree as the main repository sees it.
pub(super) struct LinkedWorktree {
    /// The main worktree's directory.
    pub(super) main: PathBuf,
    pub(super) locked: bool,
}

/// What `git worktree list` says about `directory` when it is a linked
/// worktree of a non-bare repository; `None` for a main worktree, a bare
/// repository, or when Git cannot say.
pub(super) fn linked_worktree(directory: &Path) -> Option<LinkedWorktree> {
    let listing = git_stdout(directory, &["worktree", "list", "--porcelain"])?;
    let canonical = fs::canonicalize(directory).ok()?;
    let mut records = listing.split("\n\n").map(|record| {
        let path = record
            .lines()
            .find_map(|line| line.strip_prefix("worktree "));
        let flag = |name: &str| {
            record
                .lines()
                .any(|line| line == name || line.starts_with(&format!("{name} ")))
        };
        (path.map(PathBuf::from), flag("bare"), flag("locked"))
    });
    let (Some(main), false, _) = records.next()? else {
        return None;
    };
    let locked = records.find_map(|(path, _, locked)| {
        let path = fs::canonicalize(path?).ok()?;
        (path == canonical).then_some(locked)
    })?;
    Some(LinkedWorktree { main, locked })
}

/// Remove a linked worktree with plain `git worktree remove`: Git refuses
/// when the tree is dirty or locked, and that refusal is final.
pub(super) fn remove_worktree(main: &Path, worktree: &Path) -> bool {
    exec::run_user_command(
        "git",
        &[
            "-C".as_ref(),
            main.as_os_str(),
            "worktree".as_ref(),
            "remove".as_ref(),
            "--".as_ref(),
            worktree.as_os_str(),
        ],
        WORKTREE_REMOVE_TIMEOUT,
        &[("LC_ALL", Path::new("C"))],
    )
    .is_some_and(|output| output.success)
}

/// Whether any VCS admin directory sits in `path` or an ancestor up to the
/// directory holding `marker`. `None` when one cannot be inspected.
fn vcs_admin_present(path: &Path, marker: &Path) -> Option<bool> {
    let boundary = marker.parent();
    let mut current = Some(path);
    while let Some(directory) = current {
        for admin_dir in VCS_ADMIN_DIRS {
            match lstat(&directory.join(admin_dir)) {
                Ok(Some(_)) => return Some(true),
                Ok(None) => {}
                Err(_) => return None,
            }
        }
        if Some(directory) == boundary {
            break;
        }
        current = directory.parent();
    }
    Some(false)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_support::git as git_in;
    use crate::test_support::projects::{canonical_tempdir, cargo_project};

    #[test]
    fn tracking_distinguishes_tracked_untracked_unrepositoried_and_unanswerable() {
        let (_dir, root) = canonical_tempdir();
        let project = cargo_project(&root, "project");
        let marker = project.join("Cargo.toml");
        let tracked = project.join("target");
        fs::create_dir(&tracked).unwrap();
        fs::write(tracked.join("tracked.bin"), "tracked").unwrap();
        git_in(&root, &["init", "-q"]);
        git_in(&root, &["add", "project/target/tracked.bin"]);
        assert_eq!(tracking(&tracked, &marker), Tracking::Tracked);

        let untracked = project.join("untracked");
        fs::create_dir(&untracked).unwrap();
        fs::write(untracked.join("artifact"), "untracked").unwrap();
        assert_eq!(tracking(&untracked, &marker), Tracking::Untracked);

        let (_outside_dir, outside) = canonical_tempdir();
        assert_eq!(
            tracking(&outside, &outside.join("Cargo.toml")),
            Tracking::Untracked
        );

        // A foreign VCS directory means Git's "not a repository" is not the
        // whole story.
        let (_foreign_dir, foreign) = canonical_tempdir();
        fs::create_dir(foreign.join(".hg")).unwrap();
        assert_eq!(
            tracking(&foreign, &foreign.join("Cargo.toml")),
            Tracking::Uncertain
        );
    }

    #[test]
    fn tracking_treats_magic_and_punctuation_leading_paths_as_literal() {
        let (_dir, root) = canonical_tempdir();
        let tracked = cargo_project(&root, ":(top)app").join("target");
        fs::create_dir(&tracked).unwrap();
        fs::write(tracked.join("tracked.bin"), "tracked").unwrap();
        let untracked = cargo_project(&root, "!app").join("target");
        fs::create_dir(&untracked).unwrap();

        git_in(&root, &["init", "-q"]);
        git_in(
            &root,
            &["--literal-pathspecs", "add", ":(top)app/target/tracked.bin"],
        );

        assert_eq!(
            tracking(&tracked, &tracked.parent().unwrap().join("Cargo.toml")),
            Tracking::Tracked
        );
        assert_eq!(
            tracking(&untracked, &untracked.parent().unwrap().join("Cargo.toml")),
            Tracking::Untracked
        );
    }
}
