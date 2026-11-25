//! A candidate's newest modification time and total size, measured without
//! following symlinks.

use super::inspect::{lstat, read_entries, recheck};
use super::{CandidateReason, SECONDS_PER_DAY};
use crate::mounts::MountTable;
use std::fs::Metadata;
use std::path::Path;
use std::time::SystemTime;

#[derive(Debug, Clone, Copy)]
pub(super) struct Activity {
    pub(super) latest: SystemTime,
    pub(super) bytes: u64,
}

/// Walk `path` and report its newest mtime and byte total. `Ok(None)` means it
/// vanished. Anything that makes the answer uncertain (a nested mount, an
/// unreadable entry, a change mid-walk) is an `Err` so the candidate is kept.
pub(super) fn assess(
    path: &Path,
    boundary: &Path,
    mounts: &MountTable,
) -> Result<Option<Activity>, CandidateReason> {
    if mounts.contains_nested_mount(boundary, path) {
        return Err(CandidateReason::NestedMount);
    }
    let Some(before) = lstat(path)? else {
        return Ok(None);
    };
    let mut latest = modified(&before)?;
    let mut bytes = if before.is_dir() { 0 } else { before.len() };

    if before.is_dir() {
        let Some(entries) = read_entries(path)? else {
            return Ok(None);
        };
        for entry in entries {
            let child = entry.path();
            let Some(child_before) = lstat(&child)? else {
                continue;
            };
            let child_activity = if child_before.is_dir() {
                assess(&child, boundary, mounts)?
            } else {
                Some(Activity {
                    latest: modified(&child_before)?,
                    bytes: child_before.len(),
                })
            };
            if let Some(activity) = child_activity {
                latest = latest.max(activity.latest);
                bytes = bytes.saturating_add(activity.bytes);
            }
            recheck(&child, &child_before)?;
        }
    }

    Ok(recheck(path, &before)?.then_some(Activity { latest, bytes }))
}

fn modified(metadata: &Metadata) -> Result<SystemTime, CandidateReason> {
    metadata.modified().map_err(|_| CandidateReason::Unreadable)
}

pub(super) fn age_days(now: SystemTime, latest: SystemTime) -> u64 {
    now.duration_since(latest)
        .map_or(0, |age| age.as_secs() / SECONDS_PER_DAY)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::projects::tests::run_report;
    use crate::projects::CandidateStatus;
    use crate::removal::is_stale;
    use crate::test_support::projects::{canonical_tempdir, cargo_project, mount_table};
    use std::fs::{self, File};
    use std::time::Duration;

    const WEEK: Duration = Duration::from_secs(7 * SECONDS_PER_DAY);

    #[test]
    fn staleness_starts_exactly_at_the_threshold_and_never_for_future_activity() {
        let latest = SystemTime::UNIX_EPOCH + Duration::from_secs(1_000);
        assert!(!is_stale(SystemTime::UNIX_EPOCH, latest, WEEK));
        assert!(!is_stale(
            latest + WEEK - Duration::from_secs(1),
            latest,
            WEEK
        ));
        assert!(is_stale(latest + WEEK, latest, WEEK));
        assert_eq!(age_days(SystemTime::UNIX_EPOCH, latest), 0);
        assert_eq!(age_days(latest + WEEK, latest), 7);
        assert_eq!(age_days(latest + WEEK - Duration::from_secs(1), latest), 6);
    }

    #[test]
    fn a_missing_path_has_no_activity() {
        let (_dir, root) = canonical_tempdir();
        let mounts = MountTable::load().unwrap();
        assert!(assess(&root.join("missing"), &root, &mounts)
            .unwrap()
            .is_none());
    }

    #[test]
    fn a_mount_at_or_inside_the_candidate_makes_activity_uncertain() {
        let (_dir, root) = canonical_tempdir();
        let target = cargo_project(&root, "repo").join("target");
        let mounted = target.join("mounted");
        fs::create_dir_all(&mounted).unwrap();

        for mount_point in [&target, &mounted] {
            let mounts = mount_table(&[(mount_point, Some(true))]);
            assert_eq!(
                assess(&target, &root, &mounts).unwrap_err(),
                CandidateReason::NestedMount
            );
        }
    }

    #[test]
    fn discovery_exclusions_do_not_hide_activity_inside_a_candidate() {
        let (_dir, root) = canonical_tempdir();
        let target = cargo_project(&root, "app").join("target");
        let now = SystemTime::now();
        let future = now + Duration::from_secs(SECONDS_PER_DAY);
        for name in [
            ".cache",
            ".vscode-test",
            "Pods",
            "tmp/bun-cache",
            ".tmp-go/gomodcache",
        ] {
            let directory = target.join(name);
            fs::create_dir_all(&directory).unwrap();
            let path = directory.join("recent");
            fs::write(&path, b"recent").unwrap();
            File::open(path).unwrap().set_modified(future).unwrap();
        }

        let mounts = MountTable::load().unwrap();
        let activity = assess(&target, &root, &mounts).unwrap().unwrap();
        assert_eq!((activity.latest, activity.bytes), (future, 30));

        let report = run_report(&root, true, now);
        assert_eq!(report.candidates.len(), 1);
        assert_eq!(report.candidates[0].status, CandidateStatus::Recent);
        assert!(target.join(".cache/recent").exists());
    }
}
