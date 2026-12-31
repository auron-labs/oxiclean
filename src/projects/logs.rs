//! Stale Laravel log files directly inside `storage/logs`. The directory stays
//! (Laravel needs it and it usually holds a tracked `.gitignore`); only regular
//! `*.log` files that are individually old, owned and untracked are removed.

use super::activity::Activity;
use super::evaluate::RunContext;
use super::git::{tracked_names, tracking, Tracking};
use super::CandidateReason;
use crate::removal::{is_stale, MeasuredContents};
use std::cell::Cell;
use std::ffi::OsStr;
use std::fs::Metadata;
use std::os::unix::fs::MetadataExt;
use std::path::Path;
use std::time::SystemTime;

/// The stale log files, as `Activity` where `latest` is the newest of them
/// (`context.now`, which is never stale, when there are none).
pub(super) fn stale_activity(
    logs: &Path,
    marker: &Path,
    context: &RunContext,
) -> Result<Activity, CandidateReason> {
    let (snapshot, latest) = scan(logs, marker, context)?;
    Ok(Activity {
        latest: latest.unwrap_or(context.now),
        bytes: snapshot.bytes(),
    })
}

/// Remove the stale logs, rechecking each file's metadata immediately before.
/// Returns the bytes freed.
pub(super) fn remove_stale(
    logs: &Path,
    marker: &Path,
    context: &RunContext,
) -> Result<u64, CandidateReason> {
    let (snapshot, _) = scan(logs, marker, context)?;
    Ok(snapshot.remove_selected(|path, metadata| {
        path.file_name()
            .is_some_and(|name| is_stale_log(name, metadata, context))
    }))
}

fn scan(
    logs: &Path,
    marker: &Path,
    context: &RunContext,
) -> Result<(MeasuredContents, Option<SystemTime>), CandidateReason> {
    let tracked = match tracking(logs, marker) {
        Tracking::Untracked => std::collections::HashSet::default(),
        Tracking::Tracked => tracked_names(logs).ok_or(CandidateReason::GitCheckFailed)?,
        Tracking::Uncertain => return Err(CandidateReason::GitCheckFailed),
    };
    let latest = Cell::new(None::<SystemTime>);
    let snapshot = MeasuredContents::scan_selected(logs, |name, metadata| {
        let selected = !tracked.contains(name) && is_stale_log(name, metadata, context);
        if selected {
            latest.set(latest.get().max(metadata.modified().ok()));
        }
        selected
    })
    .map_err(|_| CandidateReason::Unreadable)?;
    Ok((snapshot, latest.get()))
}

fn is_stale_log(name: &OsStr, metadata: &Metadata, context: &RunContext) -> bool {
    Path::new(name).extension() == Some(OsStr::new("log"))
        && metadata.is_file()
        && metadata.uid() == context.uid
        && metadata
            .modified()
            .is_ok_and(|modified| is_stale(context.now, modified, context.threshold))
}

#[cfg(test)]
mod tests {
    use crate::projects::tests::{dry_run_report, run_report, stale_now};
    use crate::projects::CandidateStatus;
    use crate::test_support::projects::{canonical_tempdir, make_old, marker_project};
    use crate::test_support::{block, git};
    use std::fs;
    use std::os::unix::fs::symlink;
    use std::path::{Path, PathBuf};
    use std::time::SystemTime;

    /// A Laravel project whose `storage/logs` holds `files`, all aged.
    fn laravel(root: &Path, files: &[&str]) -> PathBuf {
        let project = marker_project(root, "app", "artisan");
        fs::write(project.join("composer.json"), "{}").unwrap();
        let logs = project.join("storage/logs");
        fs::create_dir_all(&logs).unwrap();
        for name in files {
            fs::write(logs.join(name), "0123456789").unwrap();
            make_old(&[&logs.join(name)]);
        }
        logs
    }

    #[test]
    fn only_stale_untracked_log_files_are_removed_and_the_directory_stays() {
        let (_dir, root) = canonical_tempdir();
        let logs = laravel(
            &root,
            &["laravel-2020-01-01.log", "worker.log", "notes.txt"],
        );
        fs::write(logs.join(".gitignore"), "*\n").unwrap();
        fs::create_dir(logs.join("nested.log")).unwrap();
        fs::write(logs.join("nested.log/inner.log"), "x").unwrap();
        symlink(logs.join("worker.log"), logs.join("link.log")).unwrap();
        let fresh = logs.join("laravel-today.log");
        fs::write(&fresh, "fresh").unwrap();
        let tracked_repo = logs.parent().unwrap().parent().unwrap();
        git(tracked_repo, &["init", "-q", "-b", "main"]);
        git(tracked_repo, &["add", "-f", "storage/logs/.gitignore"]);

        let now = SystemTime::now();
        let report = run_report(&root, true, now);
        assert_eq!(report.candidates.len(), 1);
        let candidate = &report.candidates[0];
        assert_eq!(candidate.path, "app/storage/logs");
        assert_eq!(candidate.status, CandidateStatus::WouldRemove);
        assert_eq!(candidate.bytes, 2 * block());

        let report = run_report(&root, false, now);
        assert_eq!(report.candidates[0].status, CandidateStatus::Removed);
        assert!(!logs.join("laravel-2020-01-01.log").exists());
        assert!(!logs.join("worker.log").exists());
        for kept in [
            "laravel-today.log",
            "notes.txt",
            ".gitignore",
            "nested.log/inner.log",
        ] {
            assert!(logs.join(kept).exists(), "{kept}");
        }
        assert!(logs.join("link.log").is_symlink());
    }

    #[test]
    fn a_tracked_log_file_and_non_laravel_directories_are_kept() {
        let (_dir, root) = canonical_tempdir();
        let logs = laravel(&root, &["tracked.log", "other.log"]);
        let project = logs.parent().unwrap().parent().unwrap();
        git(project, &["init", "-q", "-b", "main"]);
        git(project, &["add", "storage/logs/tracked.log"]);
        let plain = marker_project(&root, "plain", "composer.json");
        fs::create_dir_all(plain.join("storage/logs")).unwrap();
        fs::write(plain.join("storage/logs/a.log"), "x").unwrap();
        make_old(&[&plain.join("storage/logs/a.log")]);

        let report = dry_run_report(&root);
        assert_eq!(report.candidates.len(), 1);
        assert_eq!(report.candidates[0].bytes, block());
        run_report(&root, false, stale_now());
        assert!(logs.join("tracked.log").exists());
        assert!(!logs.join("other.log").exists());
        assert!(plain.join("storage/logs/a.log").exists());
    }

    #[test]
    fn a_directory_with_no_stale_logs_is_retained() {
        let (_dir, root) = canonical_tempdir();
        let logs = laravel(&root, &[]);
        fs::write(logs.join(".gitignore"), "*\n").unwrap();
        let report = dry_run_report(&root);
        assert_eq!(report.candidates[0].status, CandidateStatus::Recent);
        assert!(logs.join(".gitignore").exists());
    }
}
