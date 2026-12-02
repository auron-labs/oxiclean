//! Deciding whether a discovered candidate may be removed, and re-deciding
//! just before removal. Both decisions run the same safety checks.

use super::activity::{assess, Activity};
use super::discovery::DiscoveredCandidate;
use super::family::ArtifactFamily;
use super::git::{is_landed_worktree, is_merged_worktree, linked_worktree, tracking, Tracking};
use super::inspect::lstat;
use super::logs;
use super::{
    relative_path, CandidateKind, CandidateReason, CandidateStatus, ProjectCandidate,
    ProjectWarning,
};
use crate::mounts::MountTable;
use crate::process::{process_running, ProcessMatcher};
use crate::removal::{is_stale, FileStamp};
use std::fs::{self, Metadata};
use std::io;
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime};

/// What one run knows that every candidate decision needs.
#[derive(Clone, Copy)]
pub(super) struct RunContext<'a> {
    pub(super) root: &'a Path,
    pub(super) threshold_days: u64,
    pub(super) threshold: Duration,
    pub(super) now: SystemTime,
    pub(super) uid: u32,
    pub(super) mounts: &'a MountTable,
}

/// The mount identity and writability observed for a candidate.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct MountState {
    mount_id: u64,
    device: u64,
    mount_point: std::path::PathBuf,
}

pub(super) enum Revalidated {
    Ready(Activity),
    Recent(Activity),
}

/// Decide a discovered candidate. The result is either eligible for the final
/// revalidation or carries the reason it was preserved.
pub(super) fn evaluate_candidate(
    discovered: DiscoveredCandidate,
    context: &RunContext,
    warnings: &mut Vec<ProjectWarning>,
) -> ProjectCandidate {
    let mut candidate = new_candidate(discovered.path, CandidateKind::Artifact, context);
    candidate.project_marker = discovered.project_marker;
    candidate.family = Some(discovered.family);
    if let Err(reason) = evaluate(&mut candidate, discovered.marker_error, context) {
        candidate.reject(reason, context.root, warnings);
    }
    candidate
}

fn new_candidate(path: PathBuf, kind: CandidateKind, context: &RunContext) -> ProjectCandidate {
    let parent_abs = path
        .parent()
        .map_or_else(|| context.root.to_path_buf(), Path::to_path_buf);
    ProjectCandidate {
        path: relative_path(context.root, &path),
        kind,
        status: CandidateStatus::Skipped,
        age_days: None,
        threshold_days: context.threshold_days,
        bytes: 0,
        reason: None,
        merged_worktree: false,
        path_abs: path,
        parent_abs,
        project_marker: None,
        family: None,
        worktree_main: None,
        identity: None,
        parent_identity: None,
        mount: None,
        eligible: false,
    }
}

/// Decide a directory holding a `.git` file. `None` unless it is a linked
/// worktree that is unlocked, clean, landed on the default branch and unused;
/// anything else is not a worktree candidate and its artifacts are judged on
/// their own.
pub(super) fn evaluate_worktree(
    path: PathBuf,
    context: &RunContext,
    warnings: &mut Vec<ProjectWarning>,
) -> Option<ProjectCandidate> {
    let main = removable_worktree_main(&path)?;
    let mut candidate = new_candidate(path, CandidateKind::Worktree, context);
    candidate.worktree_main = Some(main);
    if let Err(reason) = evaluate_worktree_dir(&mut candidate, context) {
        candidate.reject(reason, context.root, warnings);
    }
    Some(candidate)
}

fn evaluate_worktree_dir(
    candidate: &mut ProjectCandidate,
    context: &RunContext,
) -> Result<(), CandidateReason> {
    let metadata = lstat(&candidate.path_abs)?.ok_or(CandidateReason::CandidateDisappeared)?;
    let (identity, parent_identity) = check_location(candidate, &metadata, context)?;
    let (mount, activity) = assess_worktree_dir(candidate, context)?;
    candidate.identity = Some(identity);
    candidate.parent_identity = Some(parent_identity);
    candidate.mount = Some(mount);

    candidate.record_activity(activity, context.now);
    if is_stale(context.now, activity.latest, context.threshold) {
        candidate.status = CandidateStatus::WouldRemove;
        candidate.eligible = true;
    } else {
        candidate.status = CandidateStatus::Recent;
        candidate.reason = Some(CandidateReason::NewerThanThreshold);
    }
    Ok(())
}

/// The worktree sits on a writable mount and can be fully measured.
fn assess_worktree_dir(
    candidate: &ProjectCandidate,
    context: &RunContext,
) -> Result<(MountState, Activity), CandidateReason> {
    let mount = mount_state(context.mounts, &candidate.path_abs)?;
    let activity = assess(&candidate.path_abs, context.root, context.mounts)?
        .ok_or(CandidateReason::CandidateDisappeared)?;
    Ok((mount, activity))
}

/// The main worktree of the repository `path` is a removable linked worktree
/// of. A process using the tree, or one that cannot be ruled out, blocks it.
fn removable_worktree_main(path: &Path) -> Option<PathBuf> {
    let linked = linked_worktree(path)?;
    if linked.locked || !is_landed_worktree(path) {
        return None;
    }
    let in_use = process_running(&ProcessMatcher {
        names: &[],
        argv: &[],
        under: &[path.to_path_buf()],
    });
    (in_use == Some(false)).then_some(linked.main)
}

fn evaluate(
    candidate: &mut ProjectCandidate,
    marker_error: Option<CandidateReason>,
    context: &RunContext,
) -> Result<(), CandidateReason> {
    let metadata = lstat(&candidate.path_abs)?.ok_or(CandidateReason::CandidateDisappeared)?;
    if let Some(reason) = marker_error {
        return Err(reason);
    }
    if metadata.file_type().is_symlink() {
        return Err(CandidateReason::Symlink);
    }
    if !metadata.is_dir() {
        return Err(CandidateReason::ArtifactGuardFailed);
    }
    candidate.marker()?;

    let (identity, parent_identity) = check_location(candidate, &metadata, context)?;
    let (mount, activity) = check_contents(candidate, context)?;
    candidate.identity = Some(identity);
    candidate.parent_identity = Some(parent_identity);
    candidate.mount = Some(mount);

    candidate.record_activity(activity, context.now);
    let stale = is_stale(context.now, activity.latest, context.threshold);
    // A log directory is never removed whole, so a merged worktree does not
    // exempt its recent logs from the age rule.
    candidate.merged_worktree = !stale
        && candidate.family != Some(ArtifactFamily::LaravelLogs)
        && is_merged_worktree(&candidate.parent_abs);
    if stale || candidate.merged_worktree {
        candidate.status = CandidateStatus::WouldRemove;
        candidate.eligible = true;
    } else {
        candidate.status = CandidateStatus::Recent;
        candidate.reason = Some(CandidateReason::NewerThanThreshold);
    }
    Ok(())
}

/// Re-run every check against the live filesystem and confirm nothing the
/// evaluation relied on has changed since.
pub(super) fn revalidate_candidate(
    candidate: &ProjectCandidate,
    context: &RunContext,
) -> Result<Revalidated, CandidateReason> {
    let mounts = MountTable::load().ok_or(CandidateReason::IncompleteScan)?;
    let context = RunContext {
        mounts: &mounts,
        ..*context
    };

    let metadata = lstat(&candidate.path_abs)?.ok_or(CandidateReason::CandidateDisappeared)?;
    let (identity, parent_identity) = check_location(candidate, &metadata, &context)?;
    if candidate.identity != Some(identity) || candidate.parent_identity != Some(parent_identity) {
        return Err(CandidateReason::ChangedDuringScan);
    }
    let is_worktree = candidate.kind == CandidateKind::Worktree;
    if is_worktree {
        if removable_worktree_main(&candidate.path_abs) != candidate.worktree_main {
            return Err(CandidateReason::ChangedDuringScan);
        }
    } else {
        let marker = candidate
            .family()?
            .nearest_marker(&candidate.path_abs, context.root)?;
        if marker != candidate.project_marker {
            return Err(CandidateReason::ArtifactGuardFailed);
        }
    }

    let (mount, activity) = if is_worktree {
        assess_worktree_dir(candidate, &context)?
    } else {
        check_contents(candidate, &context)?
    };
    if candidate.mount.as_ref() != Some(&mount) {
        return Err(CandidateReason::ChangedDuringScan);
    }
    if is_stale(context.now, activity.latest, context.threshold)
        || (candidate.merged_worktree && is_merged_worktree(&candidate.parent_abs))
    {
        Ok(Revalidated::Ready(activity))
    } else {
        Ok(Revalidated::Recent(activity))
    }
}

/// The candidate is still the same directory directly inside the projects
/// root's tree, owned by the invoking user together with its parent. Returns
/// the identity stamps of the candidate and its parent.
fn check_location(
    candidate: &ProjectCandidate,
    metadata: &Metadata,
    context: &RunContext,
) -> Result<(FileStamp, FileStamp), CandidateReason> {
    let canonical = match fs::canonicalize(&candidate.path_abs) {
        Ok(canonical) => canonical,
        Err(error) if error.kind() == io::ErrorKind::NotFound => {
            return Err(CandidateReason::CandidateDisappeared)
        }
        Err(_) => return Err(CandidateReason::IncompleteScan),
    };
    if canonical != candidate.path_abs || !strictly_below(&canonical, context.root) {
        return Err(CandidateReason::ChangedDuringScan);
    }

    let parent_metadata = lstat(&candidate.parent_abs)?.ok_or(CandidateReason::Unreadable)?;
    if !metadata.is_dir()
        || !parent_metadata.is_dir()
        || !within_root(&candidate.parent_abs, context.root)
    {
        return Err(CandidateReason::ChangedDuringScan);
    }
    if metadata.uid() != context.uid || parent_metadata.uid() != context.uid {
        return Err(CandidateReason::NotOwned);
    }
    Ok((FileStamp::from(metadata), FileStamp::from(&parent_metadata)))
}

/// The candidate sits on a writable mount, has the generated shape its family
/// requires, holds nothing Git tracks, and can be fully measured.
fn check_contents(
    candidate: &ProjectCandidate,
    context: &RunContext,
) -> Result<(MountState, Activity), CandidateReason> {
    let marker = candidate.marker()?;
    let mount = mount_state(context.mounts, &candidate.path_abs)?;

    if !candidate.family()?.has_generated_shape(
        &candidate.path_abs,
        marker,
        context.root,
        context.mounts,
    )? {
        return Err(CandidateReason::ArtifactGuardFailed);
    }
    if candidate.family()? == ArtifactFamily::LaravelLogs {
        return Ok((
            mount,
            logs::stale_activity(&candidate.path_abs, marker, context)?,
        ));
    }
    match tracking(&candidate.path_abs, marker) {
        Tracking::Tracked => return Err(CandidateReason::TrackedByGit),
        Tracking::Uncertain => return Err(CandidateReason::GitCheckFailed),
        Tracking::Untracked => {}
    }
    let activity = assess(&candidate.path_abs, context.root, context.mounts)?
        .ok_or(CandidateReason::CandidateDisappeared)?;
    Ok((mount, activity))
}

/// The mount backing `path`. Unknown mount facts and read-only mounts both
/// preserve the candidate.
fn mount_state(mounts: &MountTable, path: &Path) -> Result<MountState, CandidateReason> {
    let entry = mounts
        .covering(path)
        .ok_or(CandidateReason::IncompleteScan)?;
    let writable = entry.writable.ok_or(CandidateReason::IncompleteScan)?;
    let device = fs::symlink_metadata(path)
        .map_err(|_| CandidateReason::IncompleteScan)?
        .dev();
    if !writable {
        return Err(CandidateReason::ReadOnlyMount);
    }
    Ok(MountState {
        mount_id: entry.id,
        device,
        mount_point: entry.mount_point.clone(),
    })
}

fn strictly_below(path: &Path, root: &Path) -> bool {
    path != root && path.starts_with(root)
}

fn within_root(path: &Path, root: &Path) -> bool {
    path == root || strictly_below(path, root)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::projects::discovery::discover;
    use crate::projects::family::ArtifactFamily;
    use crate::projects::tests::stale_now;
    use crate::projects::SECONDS_PER_DAY;
    use crate::roots::effective_uid;
    use crate::test_support::projects::{
        canonical_tempdir, cargo_project, make_old, marker_project, mount_table,
        old_dotnet_artifact,
    };
    use std::os::unix::fs::symlink;

    fn context<'a>(root: &'a Path, mounts: &'a MountTable, uid: u32) -> RunContext<'a> {
        RunContext {
            root,
            threshold_days: 7,
            threshold: Duration::from_secs(7 * SECONDS_PER_DAY),
            now: stale_now(),
            uid,
            mounts,
        }
    }

    /// Evaluate the single candidate under `root`.
    fn evaluate_only(
        root: &Path,
        mounts: &MountTable,
        uid: u32,
    ) -> (ProjectCandidate, Vec<ProjectWarning>) {
        let discovered = discover(root, mounts).candidates.pop().unwrap();
        let mut warnings = Vec::new();
        let candidate = evaluate_candidate(discovered, &context(root, mounts, uid), &mut warnings);
        (candidate, warnings)
    }

    fn eligible_cargo_target() -> (tempfile::TempDir, std::path::PathBuf, std::path::PathBuf) {
        let (dir, root) = canonical_tempdir();
        let target = cargo_project(&root, "project").join("target");
        fs::create_dir(&target).unwrap();
        fs::write(target.join("artifact"), b"artifact").unwrap();
        (dir, root, target)
    }

    #[test]
    fn marker_lookup_uncertainty_is_not_hidden_by_a_symlink_exclusion() {
        let (_dir, root) = canonical_tempdir();
        let (_outside_dir, outside) = canonical_tempdir();
        let link = root.join("target");
        symlink(&outside, &link).unwrap();
        let mounts = MountTable::load().unwrap();
        let mut warnings = Vec::new();
        let candidate = evaluate_candidate(
            DiscoveredCandidate {
                path: link.clone(),
                project_marker: None,
                family: ArtifactFamily::Cargo,
                marker_error: Some(CandidateReason::Unreadable),
            },
            &context(&root, &mounts, effective_uid()),
            &mut warnings,
        );
        assert_eq!(candidate.status, CandidateStatus::Skipped);
        assert_eq!(candidate.reason, Some(CandidateReason::Unreadable));
        assert_eq!(warnings.len(), 1);
        assert_eq!(warnings[0].path, "target");
        assert!(link.is_symlink() && outside.exists());
    }

    #[test]
    fn a_mount_inside_the_candidate_preserves_it() {
        let (_dir, root) = canonical_tempdir();
        let target = cargo_project(&root, "repo").join("target");
        let mounted = target.join("mounted");
        fs::create_dir_all(&mounted).unwrap();
        let mounts = mount_table(&[(&root, Some(true)), (&mounted, Some(true))]);

        let (candidate, warnings) = evaluate_only(&root, &mounts, effective_uid());
        assert_eq!(candidate.status, CandidateStatus::Skipped);
        assert_eq!(candidate.reason, Some(CandidateReason::NestedMount));
        assert!(warnings.iter().any(|warning| {
            warning.path == relative_path(&root, &target)
                && warning.reason == CandidateReason::NestedMount
        }));
    }

    #[test]
    fn read_only_and_unknown_mounts_preserve_candidates() {
        for (writable, reason) in [
            (Some(false), CandidateReason::ReadOnlyMount),
            (None, CandidateReason::IncompleteScan),
        ] {
            let (_dir, root, target) = eligible_cargo_target();
            let mounts = mount_table(&[(&root, writable)]);
            let (candidate, warnings) = evaluate_only(&root, &mounts, effective_uid());
            assert_eq!(candidate.status, CandidateStatus::Skipped);
            assert_eq!(candidate.reason, Some(reason));
            assert!(warnings.iter().any(|warning| warning.reason == reason));
            assert!(target.exists());
        }
    }

    #[test]
    fn a_candidate_owned_by_another_uid_is_preserved() {
        let (_dir, root, target) = eligible_cargo_target();
        let mounts = MountTable::load().unwrap();
        let uid = fs::symlink_metadata(&target).unwrap().uid();
        let (candidate, warnings) = evaluate_only(&root, &mounts, uid + 1);
        assert_eq!(candidate.status, CandidateStatus::Skipped);
        assert_eq!(candidate.reason, Some(CandidateReason::NotOwned));
        assert!(warnings
            .iter()
            .any(|warning| warning.reason == CandidateReason::NotOwned));
    }

    #[test]
    fn final_revalidation_accepts_an_unchanged_candidate() {
        let (_dir, root, _target) = eligible_cargo_target();
        let mounts = MountTable::load().unwrap();
        let (candidate, _) = evaluate_only(&root, &mounts, effective_uid());
        assert!(candidate.eligible);
        let outcome = revalidate_candidate(&candidate, &context(&root, &mounts, effective_uid()));
        assert!(matches!(outcome, Ok(Revalidated::Ready(_))));
    }

    #[test]
    fn final_revalidation_treats_a_removed_candidate_as_disappeared() {
        let (_dir, root, target) = eligible_cargo_target();
        let mounts = MountTable::load().unwrap();
        let (candidate, _) = evaluate_only(&root, &mounts, effective_uid());
        fs::remove_dir_all(&target).unwrap();
        let outcome = revalidate_candidate(&candidate, &context(&root, &mounts, effective_uid()));
        assert!(matches!(
            outcome,
            Err(CandidateReason::CandidateDisappeared)
        ));
    }

    #[test]
    fn final_revalidation_rejects_a_replaced_candidate() {
        let (_dir, root, target) = eligible_cargo_target();
        let mounts = MountTable::load().unwrap();
        let (candidate, _) = evaluate_only(&root, &mounts, effective_uid());
        fs::remove_dir_all(&target).unwrap();
        fs::create_dir(&target).unwrap();
        let outcome = revalidate_candidate(&candidate, &context(&root, &mounts, effective_uid()));
        assert!(matches!(outcome, Err(CandidateReason::ChangedDuringScan)));
    }

    #[test]
    fn final_revalidation_rejects_a_changed_project_marker() {
        for (marker, artifact, replacement) in [
            ("package.json", "node_modules", None),
            ("pyproject.toml", ".venv", Some("setup.cfg")),
        ] {
            let (_dir, root) = canonical_tempdir();
            let project = marker_project(&root, "project", marker);
            fs::create_dir(project.join(artifact)).unwrap();
            let mounts = MountTable::load().unwrap();
            let (candidate, _) = evaluate_only(&root, &mounts, effective_uid());
            assert!(candidate.eligible, "{marker} candidate should be eligible");
            let ctx = context(&root, &mounts, effective_uid());

            // Swapping the manifest touches the parent directory, which the
            // identity comparison catches first...
            fs::remove_file(project.join(marker)).unwrap();
            if let Some(replacement) = replacement {
                fs::write(project.join(replacement), "fixture").unwrap();
            }
            assert!(matches!(
                revalidate_candidate(&candidate, &ctx),
                Err(CandidateReason::ChangedDuringScan)
            ));

            // ...and a candidate whose recorded parent stamp is current is
            // still rejected because its owner is no longer the same manifest.
            let mut refreshed = candidate;
            refreshed.parent_identity = Some(FileStamp::from(
                &fs::symlink_metadata(&refreshed.parent_abs).unwrap(),
            ));
            assert!(matches!(
                revalidate_candidate(&refreshed, &ctx),
                Err(CandidateReason::ArtifactGuardFailed)
            ));
        }
    }

    #[test]
    fn final_revalidation_rechecks_the_generated_shape() {
        let (_dir, root) = canonical_tempdir();
        let project = marker_project(&root, "project", "App.csproj");
        let bin = old_dotnet_artifact(&project, "bin", "App.dll");
        let mounts = MountTable::load().unwrap();
        let (mut candidate, _) = evaluate_only(&root, &mounts, effective_uid());
        assert!(candidate.eligible);

        fs::remove_file(bin.join("nested/App.dll")).unwrap();
        make_old(&[&bin.join("nested"), &bin]);
        // Re-stamp so the guard, not the identity comparison, is what rejects it.
        candidate.identity = Some(FileStamp::from(&fs::symlink_metadata(&bin).unwrap()));

        let outcome = revalidate_candidate(&candidate, &context(&root, &mounts, effective_uid()));
        assert!(matches!(outcome, Err(CandidateReason::ArtifactGuardFailed)));
    }

    #[test]
    fn final_revalidation_rechecks_cmake_build_evidence() {
        let (_dir, root) = canonical_tempdir();
        let project = marker_project(&root, "project", "CMakeLists.txt");
        let build = project.join("build");
        fs::create_dir(&build).unwrap();
        fs::write(build.join("CMakeCache.txt"), "generated").unwrap();
        let mounts = MountTable::load().unwrap();
        let (mut candidate, _) = evaluate_only(&root, &mounts, effective_uid());
        assert!(candidate.eligible);

        fs::remove_file(build.join("CMakeCache.txt")).unwrap();
        candidate.identity = Some(FileStamp::from(&fs::symlink_metadata(&build).unwrap()));

        let outcome = revalidate_candidate(&candidate, &context(&root, &mounts, effective_uid()));
        assert!(matches!(outcome, Err(CandidateReason::ArtifactGuardFailed)));
    }
}
