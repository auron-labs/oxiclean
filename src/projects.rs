//! Safe, opt-in cleanup of stale Cargo project artifacts.
//!
//! This module deliberately owns the strict filesystem rules for project
//! cleanup. The existing system and developer cache cleaners are intentionally
//! more forgiving and are not used here.

use serde::Serialize;
use std::ffi::{OsStr, OsString};
use std::fmt;
use std::fs::{self, DirEntry, Metadata};
use std::io;
use std::os::unix::fs::MetadataExt;
use std::path::{Component, Path, PathBuf};
use std::process::Command;
use std::time::{Duration, SystemTime};

const SECONDS_PER_DAY: u64 = 86_400;
const VCS_ADMIN_DIRS: &[&str] = &[".git", ".hg", ".svn", ".jj", ".bzr", "_darcs"];

/// Parse the CLI's positive, ASCII whole-day age value.
pub fn parse_min_age(value: &str) -> Result<u64, String> {
    if value.is_empty()
        || value.as_bytes().first() == Some(&b'0')
        || value.bytes().any(|byte| !byte.is_ascii_digit())
    {
        return Err("must be a positive ASCII whole number of days".to_string());
    }
    let days = value
        .parse::<u64>()
        .map_err(|_| "must be an unsigned whole number of days".to_string())?;
    if days > u64::MAX / SECONDS_PER_DAY {
        return Err(format!(
            "must be no greater than {}",
            u64::MAX / SECONDS_PER_DAY
        ));
    }
    Ok(days)
}

/// Configuration for one project cleanup run.
#[derive(Debug, Clone)]
pub struct ProjectsConfig {
    pub root: PathBuf,
    pub min_age_days: u64,
    pub dry_run: bool,
}

impl ProjectsConfig {
    pub fn new(root: impl AsRef<Path>, min_age_days: u64, dry_run: bool) -> Self {
        Self {
            root: root.as_ref().to_path_buf(),
            min_age_days,
            dry_run,
        }
    }

    fn threshold(&self) -> Result<Duration, ProjectsError> {
        if self.min_age_days == 0 || self.min_age_days > u64::MAX / SECONDS_PER_DAY {
            return Err(ProjectsError::InvalidAge(self.min_age_days));
        }
        Ok(Duration::from_secs(self.min_age_days * SECONDS_PER_DAY))
    }
}

/// A candidate's final action state.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum CandidateStatus {
    Removed,
    WouldRemove,
    Recent,
    Skipped,
    Failed,
    Disappeared,
}

/// Reasons used by candidate records and scan warnings.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum CandidateReason {
    NewerThanThreshold,
    TrackedByGit,
    ArtifactGuardFailed,
    Unreadable,
    ChangedDuringScan,
    NestedMount,
    ReadOnlyMount,
    NotOwned,
    GitCheckFailed,
    IncompleteScan,
    DeletionFailed,
    CandidateDisappeared,
}

impl fmt::Display for CandidateReason {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let name = match self {
            Self::NewerThanThreshold => "newer_than_threshold",
            Self::TrackedByGit => "tracked_by_git",
            Self::ArtifactGuardFailed => "artifact_guard_failed",
            Self::Unreadable => "unreadable",
            Self::ChangedDuringScan => "changed_during_scan",
            Self::NestedMount => "nested_mount",
            Self::ReadOnlyMount => "read_only_mount",
            Self::NotOwned => "not_owned",
            Self::GitCheckFailed => "git_check_failed",
            Self::IncompleteScan => "incomplete_scan",
            Self::DeletionFailed => "deletion_failed",
            Self::CandidateDisappeared => "candidate_disappeared",
        };
        f.write_str(name)
    }
}

/// Aggregate project operation status.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum ProjectStatus {
    Ok,
    Incomplete,
    Failed,
}

/// The filesystem can disappear benignly or become unsafe to reason about.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum FsState<T> {
    Present(T),
    Missing,
    Uncertain,
}

/// A stable, root-relative report record.
#[derive(Debug, Clone, Serialize)]
pub struct ProjectCandidate {
    pub path: String,
    pub status: CandidateStatus,
    pub age_days: Option<u64>,
    pub threshold_days: u64,
    pub bytes: u64,
    pub reason: Option<CandidateReason>,

    #[serde(skip)]
    path_abs: PathBuf,
    #[serde(skip)]
    parent_abs: PathBuf,
    #[serde(skip)]
    project_marker: Option<PathBuf>,
    #[serde(skip)]
    identity: Option<FileIdentity>,
    #[serde(skip)]
    parent_identity: Option<FileIdentity>,
    #[serde(skip)]
    mount: Option<MountState>,
    #[serde(skip)]
    eligible: bool,
}

/// A warning is always rendered relative to the canonical projects root by
/// the later CLI packet.
#[derive(Debug, Clone, Serialize)]
pub struct ProjectWarning {
    pub path: String,
    pub reason: CandidateReason,
}

/// The domain report consumed by the later human and JSON output packet.
#[derive(Debug, Clone, Serialize)]
pub struct ProjectsReport {
    pub root: String,
    pub min_age_days: u64,
    pub status: ProjectStatus,
    pub candidates: Vec<ProjectCandidate>,
    pub warnings: Vec<ProjectWarning>,
}

impl ProjectsReport {
    /// Bytes represented by this run's action records.
    pub fn bytes(&self) -> u64 {
        self.candidates
            .iter()
            .filter(|candidate| {
                matches!(
                    candidate.status,
                    CandidateStatus::Removed | CandidateStatus::WouldRemove
                )
            })
            .map(|candidate| candidate.bytes)
            .sum()
    }
}

/// A filesystem activity timestamp and the bytes observed while walking it.
#[derive(Debug, Clone, Copy)]
pub struct Activity {
    pub latest: SystemTime,
    pub bytes: u64,
}

/// The result of Git's tracked-file check.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum GitEligibility {
    Tracked,
    Untracked,
    NotRepository,
}

/// The mount identity and writability observed for a candidate.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MountState {
    pub mount_id: u64,
    pub device: u64,
    pub mount_point: PathBuf,
    pub writable: bool,
}

/// User-input failures happen before a report exists.
#[derive(Debug)]
pub enum ProjectsError {
    InvalidAge(u64),
    InvalidRoot(String),
}

impl fmt::Display for ProjectsError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::InvalidAge(days) => write!(f, "project minimum age is out of range (got {days})"),
            Self::InvalidRoot(message) => write!(f, "invalid projects root: {message}"),
        }
    }
}

impl std::error::Error for ProjectsError {}

/// Resolve, canonicalize, and validate the user-supplied traversal boundary.
pub fn resolve_projects_root(input: impl AsRef<Path>) -> Result<PathBuf, ProjectsError> {
    let expanded = expand_tilde(input.as_ref())?;
    let absolute = if expanded.is_absolute() {
        expanded
    } else {
        std::env::current_dir()
            .map_err(|error| invalid_root(format!("cannot resolve current directory: {error}")))?
            .join(expanded)
    };

    let canonical = fs::canonicalize(&absolute).map_err(|error| {
        invalid_root(format!(
            "cannot canonicalize {}: {error}",
            absolute.display()
        ))
    })?;
    let metadata = fs::symlink_metadata(&canonical).map_err(|error| {
        invalid_root(format!("cannot inspect {}: {error}", canonical.display()))
    })?;
    if !metadata.file_type().is_dir() {
        return Err(invalid_root(format!(
            "{} is not a directory",
            canonical.display()
        )));
    }
    let entries = fs::read_dir(&canonical).map_err(|error| {
        invalid_root(format!("{} is not readable: {error}", canonical.display()))
    })?;
    for entry in entries {
        entry.map_err(|error| {
            invalid_root(format!("{} is not readable: {error}", canonical.display()))
        })?;
    }

    if is_protected_root(&canonical) {
        return Err(invalid_root(format!(
            "{} is a protected root",
            canonical.display()
        )));
    }

    Ok(canonical)
}

/// Discover Cargo artifact paths under an already canonical root.
pub fn discover(root: &Path) -> Discovery {
    let mounts = MountTable::load();
    discover_with(root, &mounts)
}

/// Discovery output before activity, Git, and deletion decisions are applied.
#[derive(Debug)]
pub struct Discovery {
    pub candidates: Vec<DiscoveredCandidate>,
    pub warnings: Vec<ProjectWarning>,
}

#[derive(Debug, Clone)]
pub struct DiscoveredCandidate {
    pub path: PathBuf,
    pub project_marker: Option<PathBuf>,
}

/// Find the nearest Cargo marker at or above a directory.
pub fn nearest_marker(path: &Path) -> Option<PathBuf> {
    let mut current = Some(path);
    while let Some(directory) = current {
        if cargo_marker(directory) {
            return Some(directory.join("Cargo.toml"));
        }
        current = directory.parent();
    }
    None
}

/// Return the artifact family supported by this packet.
pub fn artifact_family(name: &OsStr) -> Option<&'static str> {
    (name == OsStr::new("target")).then_some("cargo")
}

/// Read metadata without following a symlink and preserve filesystem state.
pub fn metadata_state(path: &Path) -> FsState<Metadata> {
    match fs::symlink_metadata(path) {
        Ok(metadata) => FsState::Present(metadata),
        Err(error) if error.kind() == io::ErrorKind::NotFound => FsState::Missing,
        Err(_) => FsState::Uncertain,
    }
}

/// Assess a path's newest activity without following symlinks.
pub fn assess_activity(path: &Path) -> FsState<Activity> {
    let mounts = match MountTable::load() {
        FsState::Present(mounts) => mounts,
        FsState::Missing | FsState::Uncertain => return FsState::Uncertain,
    };
    match assess_activity_with(path, path, &mounts) {
        Ok(activity) => FsState::Present(activity),
        Err(ActivityFailure::Missing) => FsState::Missing,
        Err(ActivityFailure::Uncertain(_)) => FsState::Uncertain,
    }
}

/// Check Git eligibility using the exact tracked-descendant pathspec.
pub fn git_eligibility(candidate: &Path) -> FsState<GitEligibility> {
    git_eligibility_inner(candidate, None)
}

/// Return the mount state for a path using the current Linux mount table.
pub fn mount_state(path: &Path) -> FsState<MountState> {
    let mounts = match MountTable::load() {
        FsState::Present(mounts) => mounts,
        FsState::Missing | FsState::Uncertain => return FsState::Uncertain,
    };
    mounts.state_for(path)
}

/// Run discovery, safety checks, immediate revalidation, and optional removal.
pub fn run(config: &ProjectsConfig) -> Result<ProjectsReport, ProjectsError> {
    let _ = config.threshold()?;
    let root = resolve_projects_root(&config.root)?;
    run_at_resolved_inner(config, &root, SystemTime::now())
}

/// Deterministic form used by the domain tests and by callers that already
/// captured the command time.
pub fn run_at(config: &ProjectsConfig, now: SystemTime) -> Result<ProjectsReport, ProjectsError> {
    let _ = config.threshold()?;
    let root = resolve_projects_root(&config.root)?;
    run_at_resolved_inner(config, &root, now)
}

/// Run with a root that was already resolved and validated by the caller.
pub(crate) fn run_at_resolved(
    config: &ProjectsConfig,
    root: &Path,
    now: SystemTime,
) -> Result<ProjectsReport, ProjectsError> {
    let _ = config.threshold()?;
    run_at_resolved_inner(config, root, now)
}

/// The sole deletion primitive for project artifacts.
fn delete_candidate(path: &Path) -> io::Result<()> {
    fs::remove_dir_all(path)
}

fn run_at_resolved_inner(
    config: &ProjectsConfig,
    root: &Path,
    now: SystemTime,
) -> Result<ProjectsReport, ProjectsError> {
    let threshold = config.threshold()?;
    let invoking_uid = current_uid();
    let mounts = MountTable::load();
    let discovery = discover_with(root, &mounts);

    let mut report = ProjectsReport {
        root: root.display().to_string(),
        min_age_days: config.min_age_days,
        status: ProjectStatus::Ok,
        candidates: Vec::new(),
        warnings: discovery.warnings,
    };

    for discovered in discovery.candidates {
        let mut candidate = evaluate_candidate(
            discovered,
            root,
            config.min_age_days,
            threshold,
            now,
            invoking_uid,
            &mounts,
            &mut report.warnings,
        );

        if candidate.eligible {
            match revalidate_candidate(&candidate, root, now, threshold, invoking_uid) {
                Revalidation::Ready(activity) => {
                    candidate.age_days = Some(age_days(now, activity.latest));
                    candidate.bytes = activity.bytes;
                    if config.dry_run {
                        candidate.status = CandidateStatus::WouldRemove;
                        candidate.reason = None;
                    } else {
                        match delete_candidate(&candidate.path_abs) {
                            Ok(()) => {
                                candidate.status = CandidateStatus::Removed;
                                candidate.reason = None;
                            }
                            Err(error) if error.kind() == io::ErrorKind::NotFound => {
                                candidate.status = CandidateStatus::Disappeared;
                                candidate.reason = Some(CandidateReason::CandidateDisappeared);
                                candidate.bytes = 0;
                            }
                            Err(_) => {
                                candidate.status = CandidateStatus::Failed;
                                candidate.reason = Some(CandidateReason::DeletionFailed);
                                add_warning(
                                    &mut report.warnings,
                                    root,
                                    &candidate.path_abs,
                                    CandidateReason::DeletionFailed,
                                );
                            }
                        }
                    }
                }
                Revalidation::Recent(activity) => {
                    candidate.status = CandidateStatus::Recent;
                    candidate.reason = Some(CandidateReason::NewerThanThreshold);
                    candidate.age_days = Some(age_days(now, activity.latest));
                    candidate.bytes = activity.bytes;
                }
                Revalidation::Skipped(reason, warning) => {
                    candidate.status = CandidateStatus::Skipped;
                    candidate.reason = Some(reason);
                    if warning {
                        add_warning(&mut report.warnings, root, &candidate.path_abs, reason);
                    }
                }
                Revalidation::Disappeared => {
                    candidate.status = CandidateStatus::Disappeared;
                    candidate.reason = Some(CandidateReason::CandidateDisappeared);
                    candidate.bytes = 0;
                }
            }
        }

        report.candidates.push(candidate);
    }

    report.status = if report
        .candidates
        .iter()
        .any(|candidate| candidate.status == CandidateStatus::Failed)
    {
        ProjectStatus::Failed
    } else if report
        .warnings
        .iter()
        .any(|warning| warning.reason != CandidateReason::ArtifactGuardFailed)
        || report.candidates.iter().any(|candidate| {
            matches!(
                candidate.reason,
                Some(
                    CandidateReason::Unreadable
                        | CandidateReason::ChangedDuringScan
                        | CandidateReason::NestedMount
                        | CandidateReason::ReadOnlyMount
                        | CandidateReason::NotOwned
                        | CandidateReason::GitCheckFailed
                        | CandidateReason::IncompleteScan
                )
            )
        })
    {
        ProjectStatus::Incomplete
    } else {
        ProjectStatus::Ok
    };

    Ok(report)
}

#[allow(clippy::too_many_arguments)]
fn evaluate_candidate(
    discovered: DiscoveredCandidate,
    root: &Path,
    threshold_days: u64,
    threshold: Duration,
    now: SystemTime,
    invoking_uid: Option<u32>,
    mounts: &FsState<MountTable>,
    warnings: &mut Vec<ProjectWarning>,
) -> ProjectCandidate {
    let parent_abs = discovered
        .path
        .parent()
        .map(Path::to_path_buf)
        .unwrap_or_else(|| root.to_path_buf());
    let mut candidate = ProjectCandidate {
        path: relative_path(root, &discovered.path),
        status: CandidateStatus::Skipped,
        age_days: None,
        threshold_days,
        bytes: 0,
        reason: None,
        path_abs: discovered.path.clone(),
        parent_abs,
        project_marker: discovered.project_marker,
        identity: None,
        parent_identity: None,
        mount: None,
        eligible: false,
    };

    let metadata = match fs::symlink_metadata(&candidate.path_abs) {
        Ok(metadata) => metadata,
        Err(error) if error.kind() == io::ErrorKind::NotFound => {
            candidate.status = CandidateStatus::Disappeared;
            candidate.reason = Some(CandidateReason::CandidateDisappeared);
            return candidate;
        }
        Err(_) => {
            return skip_candidate(candidate, CandidateReason::Unreadable, true, root, warnings)
        }
    };

    if !metadata.file_type().is_dir() {
        return skip_candidate(
            candidate,
            CandidateReason::ArtifactGuardFailed,
            false,
            root,
            warnings,
        );
    }
    if candidate.project_marker.is_none() {
        return skip_candidate(
            candidate,
            CandidateReason::ArtifactGuardFailed,
            false,
            root,
            warnings,
        );
    }

    let canonical = match fs::canonicalize(&candidate.path_abs) {
        Ok(canonical) => canonical,
        Err(error) if error.kind() == io::ErrorKind::NotFound => {
            candidate.status = CandidateStatus::Disappeared;
            candidate.reason = Some(CandidateReason::CandidateDisappeared);
            return candidate;
        }
        Err(_) => {
            return skip_candidate(
                candidate,
                CandidateReason::IncompleteScan,
                true,
                root,
                warnings,
            )
        }
    };
    if canonical != candidate.path_abs || !strictly_below(&canonical, root) {
        return skip_candidate(
            candidate,
            CandidateReason::ChangedDuringScan,
            true,
            root,
            warnings,
        );
    }

    let parent_metadata = match fs::symlink_metadata(&candidate.parent_abs) {
        Ok(metadata) => metadata,
        Err(_) => {
            return skip_candidate(candidate, CandidateReason::Unreadable, true, root, warnings)
        }
    };
    if !parent_metadata.file_type().is_dir()
        || !within_root(&candidate.parent_abs, root)
        || invoking_uid.is_none()
    {
        return skip_candidate(
            candidate,
            if invoking_uid.is_none() {
                CandidateReason::IncompleteScan
            } else {
                CandidateReason::ChangedDuringScan
            },
            true,
            root,
            warnings,
        );
    }
    let uid = invoking_uid.expect("checked above");
    if metadata.uid() != uid || parent_metadata.uid() != uid {
        return skip_candidate(candidate, CandidateReason::NotOwned, true, root, warnings);
    }

    candidate.identity = Some(FileIdentity::from(&metadata));
    candidate.parent_identity = Some(FileIdentity::from(&parent_metadata));

    let mount = match mounts {
        FsState::Present(mounts) => match mounts.state_for(&candidate.path_abs) {
            FsState::Present(mount) if !mount.writable => {
                return skip_candidate(
                    candidate,
                    CandidateReason::ReadOnlyMount,
                    true,
                    root,
                    warnings,
                )
            }
            FsState::Present(mount) => mount,
            FsState::Missing | FsState::Uncertain => {
                return skip_candidate(
                    candidate,
                    CandidateReason::IncompleteScan,
                    true,
                    root,
                    warnings,
                )
            }
        },
        FsState::Missing | FsState::Uncertain => {
            return skip_candidate(
                candidate,
                CandidateReason::IncompleteScan,
                true,
                root,
                warnings,
            )
        }
    };
    candidate.mount = Some(mount);

    match git_eligibility_inner(&candidate.path_abs, candidate.project_marker.as_deref()) {
        FsState::Present(GitEligibility::Tracked) => {
            return skip_candidate(
                candidate,
                CandidateReason::TrackedByGit,
                false,
                root,
                warnings,
            )
        }
        FsState::Present(GitEligibility::Untracked | GitEligibility::NotRepository) => {}
        FsState::Missing | FsState::Uncertain => {
            return skip_candidate(
                candidate,
                CandidateReason::GitCheckFailed,
                true,
                root,
                warnings,
            )
        }
    }

    let mounts = match mounts {
        FsState::Present(mounts) => mounts,
        FsState::Missing | FsState::Uncertain => {
            return skip_candidate(
                candidate,
                CandidateReason::IncompleteScan,
                true,
                root,
                warnings,
            )
        }
    };
    match assess_activity_with(&candidate.path_abs, root, mounts) {
        Ok(activity) if is_stale(now, activity.latest, threshold) => {
            candidate.status = CandidateStatus::WouldRemove;
            candidate.age_days = Some(age_days(now, activity.latest));
            candidate.bytes = activity.bytes;
            candidate.eligible = true;
        }
        Ok(activity) => {
            candidate.status = CandidateStatus::Recent;
            candidate.reason = Some(CandidateReason::NewerThanThreshold);
            candidate.age_days = Some(age_days(now, activity.latest));
            candidate.bytes = activity.bytes;
        }
        Err(ActivityFailure::Missing) => {
            candidate.status = CandidateStatus::Disappeared;
            candidate.reason = Some(CandidateReason::CandidateDisappeared);
            candidate.bytes = 0;
        }
        Err(ActivityFailure::Uncertain(reason)) => {
            candidate = skip_candidate(candidate, reason, true, root, warnings)
        }
    }

    candidate
}

fn revalidate_candidate(
    candidate: &ProjectCandidate,
    root: &Path,
    now: SystemTime,
    threshold: Duration,
    invoking_uid: Option<u32>,
) -> Revalidation {
    let canonical = match fs::canonicalize(&candidate.path_abs) {
        Ok(canonical) => canonical,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Revalidation::Disappeared,
        Err(_) => return Revalidation::Skipped(CandidateReason::IncompleteScan, true),
    };
    if canonical != candidate.path_abs || !strictly_below(&canonical, root) {
        return Revalidation::Skipped(CandidateReason::ChangedDuringScan, true);
    }

    let metadata = match fs::symlink_metadata(&candidate.path_abs) {
        Ok(metadata) => metadata,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Revalidation::Disappeared,
        Err(_) => return Revalidation::Skipped(CandidateReason::Unreadable, true),
    };
    let parent_metadata = match fs::symlink_metadata(&candidate.parent_abs) {
        Ok(metadata) => metadata,
        Err(_) => return Revalidation::Skipped(CandidateReason::Unreadable, true),
    };
    if !metadata.file_type().is_dir()
        || !parent_metadata.file_type().is_dir()
        || candidate.path_abs.parent() != Some(candidate.parent_abs.as_path())
        || !within_root(&candidate.parent_abs, root)
    {
        return Revalidation::Skipped(CandidateReason::ChangedDuringScan, true);
    }
    if candidate.identity != Some(FileIdentity::from(&metadata))
        || candidate.parent_identity != Some(FileIdentity::from(&parent_metadata))
    {
        return Revalidation::Skipped(CandidateReason::ChangedDuringScan, true);
    }
    let uid = match invoking_uid {
        Some(uid) => uid,
        None => return Revalidation::Skipped(CandidateReason::IncompleteScan, true),
    };
    if metadata.uid() != uid || parent_metadata.uid() != uid {
        return Revalidation::Skipped(CandidateReason::NotOwned, true);
    }

    let marker = match nearest_marker_within(candidate.path_abs.parent(), root) {
        Ok(marker) => marker,
        Err(reason) => return Revalidation::Skipped(reason, true),
    };
    if marker != candidate.project_marker {
        return Revalidation::Skipped(CandidateReason::ArtifactGuardFailed, false);
    }

    match git_eligibility_inner(&candidate.path_abs, candidate.project_marker.as_deref()) {
        FsState::Present(GitEligibility::Tracked) => {
            return Revalidation::Skipped(CandidateReason::TrackedByGit, false)
        }
        FsState::Present(GitEligibility::Untracked | GitEligibility::NotRepository) => {}
        FsState::Missing | FsState::Uncertain => {
            return Revalidation::Skipped(CandidateReason::GitCheckFailed, true)
        }
    }

    let mounts = match MountTable::load() {
        FsState::Present(mounts) => mounts,
        FsState::Missing | FsState::Uncertain => {
            return Revalidation::Skipped(CandidateReason::IncompleteScan, true)
        }
    };
    let mount = match mounts.state_for(&candidate.path_abs) {
        FsState::Present(mount) => mount,
        FsState::Missing | FsState::Uncertain => {
            return Revalidation::Skipped(CandidateReason::IncompleteScan, true)
        }
    };
    if !mount.writable {
        return Revalidation::Skipped(CandidateReason::ReadOnlyMount, true);
    }
    if candidate.mount.as_ref() != Some(&mount) {
        return Revalidation::Skipped(CandidateReason::ChangedDuringScan, true);
    }

    match assess_activity_with(&candidate.path_abs, root, &mounts) {
        Ok(activity) if is_stale(now, activity.latest, threshold) => Revalidation::Ready(activity),
        Ok(activity) => Revalidation::Recent(activity),
        Err(ActivityFailure::Missing) => Revalidation::Disappeared,
        Err(ActivityFailure::Uncertain(reason)) => Revalidation::Skipped(reason, true),
    }
}

enum Revalidation {
    Ready(Activity),
    Recent(Activity),
    Skipped(CandidateReason, bool),
    Disappeared,
}

fn skip_candidate(
    mut candidate: ProjectCandidate,
    reason: CandidateReason,
    warning: bool,
    root: &Path,
    warnings: &mut Vec<ProjectWarning>,
) -> ProjectCandidate {
    candidate.status = CandidateStatus::Skipped;
    candidate.reason = Some(reason);
    candidate.eligible = false;
    if warning {
        add_warning(warnings, root, &candidate.path_abs, reason);
    }
    candidate
}

fn discover_with(root: &Path, mounts: &FsState<MountTable>) -> Discovery {
    let mut discovery = Discovery {
        candidates: Vec::new(),
        warnings: Vec::new(),
    };
    if !matches!(mounts, FsState::Present(_)) {
        add_warning(
            &mut discovery.warnings,
            root,
            root,
            CandidateReason::IncompleteScan,
        );
        return discovery;
    }
    walk_directory(root, root, None, mounts, &mut discovery);
    discovery
}

fn walk_directory(
    directory: &Path,
    root: &Path,
    inherited_marker: Option<PathBuf>,
    mounts: &FsState<MountTable>,
    discovery: &mut Discovery,
) {
    let before = match fs::symlink_metadata(directory) {
        Ok(metadata) => metadata,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return,
        Err(_) => {
            add_warning(
                &mut discovery.warnings,
                root,
                directory,
                CandidateReason::Unreadable,
            );
            return;
        }
    };
    if !before.file_type().is_dir() {
        return;
    }

    let marker = match cargo_marker_state(directory) {
        FsState::Present(true) => Some(directory.join("Cargo.toml")),
        FsState::Present(false) | FsState::Missing => inherited_marker,
        FsState::Uncertain => {
            add_warning(
                &mut discovery.warnings,
                root,
                directory,
                CandidateReason::Unreadable,
            );
            return;
        }
    };

    let entries = match fs::read_dir(directory) {
        Ok(entries) => entries,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return,
        Err(_) => {
            add_warning(
                &mut discovery.warnings,
                root,
                directory,
                CandidateReason::Unreadable,
            );
            return;
        }
    };

    for entry in entries {
        let entry = match entry {
            Ok(entry) => entry,
            Err(error) if error.kind() == io::ErrorKind::NotFound => continue,
            Err(_) => {
                add_warning(
                    &mut discovery.warnings,
                    root,
                    directory,
                    CandidateReason::Unreadable,
                );
                continue;
            }
        };
        inspect_entry(&entry, root, &marker, mounts, discovery);
    }

    match fs::symlink_metadata(directory) {
        Ok(after) if FileIdentity::from(&before) != FileIdentity::from(&after) => {
            add_warning(
                &mut discovery.warnings,
                root,
                directory,
                CandidateReason::ChangedDuringScan,
            );
        }
        Ok(_) => {}
        Err(error) if error.kind() == io::ErrorKind::NotFound => {}
        Err(_) => add_warning(
            &mut discovery.warnings,
            root,
            directory,
            CandidateReason::Unreadable,
        ),
    }
}

fn inspect_entry(
    entry: &DirEntry,
    root: &Path,
    marker: &Option<PathBuf>,
    mounts: &FsState<MountTable>,
    discovery: &mut Discovery,
) {
    let path = entry.path();
    let name = entry.file_name();
    let metadata = match fs::symlink_metadata(&path) {
        Ok(metadata) => metadata,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return,
        Err(_) => {
            add_warning(
                &mut discovery.warnings,
                root,
                &path,
                CandidateReason::Unreadable,
            );
            return;
        }
    };

    if VCS_ADMIN_DIRS
        .iter()
        .any(|directory| name.as_os_str() == OsStr::new(directory))
    {
        return;
    }

    if artifact_family(name.as_os_str()).is_some() {
        if is_nested_mountpoint(root, &path, mounts) {
            add_warning(
                &mut discovery.warnings,
                root,
                &path,
                CandidateReason::NestedMount,
            );
            return;
        }
        discovery.candidates.push(DiscoveredCandidate {
            path,
            project_marker: marker.clone(),
        });
        return;
    }

    if metadata.file_type().is_symlink() || !metadata.file_type().is_dir() {
        return;
    }
    if is_nested_mountpoint(root, &path, mounts) {
        add_warning(
            &mut discovery.warnings,
            root,
            &path,
            CandidateReason::NestedMount,
        );
        return;
    }

    walk_directory(&path, root, marker.clone(), mounts, discovery);
}

fn assess_activity_with(
    path: &Path,
    boundary: &Path,
    mounts: &MountTable,
) -> Result<Activity, ActivityFailure> {
    assess_activity_path(path, boundary, mounts)
}

fn assess_activity_path(
    path: &Path,
    boundary: &Path,
    mounts: &MountTable,
) -> Result<Activity, ActivityFailure> {
    if path != boundary && mounts.contains_nested_mount(boundary, path) {
        return Err(ActivityFailure::Uncertain(CandidateReason::NestedMount));
    }

    let before = match fs::symlink_metadata(path) {
        Ok(metadata) => metadata,
        Err(error) if error.kind() == io::ErrorKind::NotFound => {
            return Err(ActivityFailure::Missing)
        }
        Err(_) => return Err(ActivityFailure::Uncertain(CandidateReason::Unreadable)),
    };
    let mut latest = modified(&before)?;
    let mut bytes = if before.file_type().is_dir() {
        0
    } else {
        before.len()
    };

    if before.file_type().is_dir() && !before.file_type().is_symlink() {
        let entries = match fs::read_dir(path) {
            Ok(entries) => entries,
            Err(error) if error.kind() == io::ErrorKind::NotFound => {
                return Err(ActivityFailure::Missing)
            }
            Err(_) => return Err(ActivityFailure::Uncertain(CandidateReason::Unreadable)),
        };
        for entry in entries {
            let entry = match entry {
                Ok(entry) => entry,
                Err(error) if error.kind() == io::ErrorKind::NotFound => continue,
                Err(_) => return Err(ActivityFailure::Uncertain(CandidateReason::Unreadable)),
            };
            let child = entry.path();
            let child_before = match fs::symlink_metadata(&child) {
                Ok(metadata) => metadata,
                Err(error) if error.kind() == io::ErrorKind::NotFound => continue,
                Err(_) => return Err(ActivityFailure::Uncertain(CandidateReason::Unreadable)),
            };
            if child_before.file_type().is_dir() && mounts.contains_nested_mount(boundary, &child) {
                return Err(ActivityFailure::Uncertain(CandidateReason::NestedMount));
            }

            let child_activity =
                if child_before.file_type().is_dir() && !child_before.file_type().is_symlink() {
                    match assess_activity_path(&child, boundary, mounts) {
                        Ok(activity) => Some(activity),
                        Err(ActivityFailure::Missing) => None,
                        Err(error) => return Err(error),
                    }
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

            match fs::symlink_metadata(&child) {
                Ok(child_after)
                    if FileIdentity::from(&child_before) != FileIdentity::from(&child_after) =>
                {
                    return Err(ActivityFailure::Uncertain(
                        CandidateReason::ChangedDuringScan,
                    ));
                }
                Ok(_) => {}
                Err(error) if error.kind() == io::ErrorKind::NotFound => {}
                Err(_) => return Err(ActivityFailure::Uncertain(CandidateReason::Unreadable)),
            }
        }
    }

    match fs::symlink_metadata(path) {
        Ok(after) if FileIdentity::from(&before) != FileIdentity::from(&after) => Err(
            ActivityFailure::Uncertain(CandidateReason::ChangedDuringScan),
        ),
        Ok(_) => Ok(Activity { latest, bytes }),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Err(ActivityFailure::Missing),
        Err(_) => Err(ActivityFailure::Uncertain(CandidateReason::Unreadable)),
    }
}

enum ActivityFailure {
    Missing,
    Uncertain(CandidateReason),
}

fn modified(metadata: &Metadata) -> Result<SystemTime, ActivityFailure> {
    metadata
        .modified()
        .map_err(|_| ActivityFailure::Uncertain(CandidateReason::Unreadable))
}

fn is_stale(now: SystemTime, latest: SystemTime, threshold: Duration) -> bool {
    now.duration_since(latest)
        .map(|age| age >= threshold)
        .unwrap_or(false)
}

fn age_days(now: SystemTime, latest: SystemTime) -> u64 {
    now.duration_since(latest)
        .map(|age| age.as_secs() / SECONDS_PER_DAY)
        .unwrap_or(0)
}

fn git_eligibility_inner(
    candidate: &Path,
    project_marker: Option<&Path>,
) -> FsState<GitEligibility> {
    let output = match Command::new("git")
        .env("LC_ALL", "C")
        .arg("-C")
        .arg(candidate)
        .args(["rev-parse", "--show-toplevel"])
        .output()
    {
        Ok(output) => output,
        Err(_) => return FsState::Uncertain,
    };

    if !output.status.success() {
        let has_admin = match vcs_admin_present(candidate, project_marker) {
            Some(value) => value,
            None => return FsState::Uncertain,
        };
        // Git's explicit diagnostic is the determinate non-repository result.
        // A repository marker that cannot be opened or parsed remains uncertain.
        let stderr = String::from_utf8_lossy(&output.stderr).to_ascii_lowercase();
        let not_repository = stderr.contains("fatal: not a git repository");
        if !has_admin && not_repository {
            return FsState::Present(GitEligibility::NotRepository);
        }
        return FsState::Uncertain;
    }

    let worktree = match std::str::from_utf8(&output.stdout) {
        Ok(worktree) => worktree.trim().to_string(),
        Err(_) => return FsState::Uncertain,
    };
    if worktree.is_empty() {
        return FsState::Uncertain;
    }
    let worktree = match fs::canonicalize(worktree) {
        Ok(worktree) => worktree,
        Err(_) => return FsState::Uncertain,
    };
    let candidate = match fs::canonicalize(candidate) {
        Ok(candidate) => candidate,
        Err(_) => return FsState::Uncertain,
    };
    let relative = match candidate.strip_prefix(&worktree) {
        Ok(relative) if !relative.as_os_str().is_empty() => relative,
        _ => return FsState::Uncertain,
    };
    let mut pathspec: OsString = relative.as_os_str().to_os_string();
    pathspec.push("/");

    let files = match Command::new("git")
        .env("LC_ALL", "C")
        .arg("-C")
        .arg(&worktree)
        .args(["ls-files", "--cached", "--error-unmatch", "-z", "--"])
        .arg(&pathspec)
        .output()
    {
        Ok(output) => output,
        Err(_) => return FsState::Uncertain,
    };
    if !files.stdout.is_empty() {
        return FsState::Present(GitEligibility::Tracked);
    }
    if files.status.success() || files.status.code() == Some(1) {
        FsState::Present(GitEligibility::Untracked)
    } else {
        FsState::Uncertain
    }
}

fn vcs_admin_present(path: &Path, project_marker: Option<&Path>) -> Option<bool> {
    // Do not let unrelated VCS markers in an ancestor of the temp root affect
    // this project. A discovered candidate supplies its Cargo project boundary;
    // standalone checks only need to inspect the path itself.
    let boundary = project_marker
        .and_then(Path::parent)
        .filter(|boundary| path.starts_with(*boundary));
    let mut current = Some(path);
    while let Some(directory) = current {
        for admin_dir in VCS_ADMIN_DIRS {
            match fs::symlink_metadata(directory.join(admin_dir)) {
                Ok(_) => return Some(true),
                Err(error) if error.kind() == io::ErrorKind::NotFound => {}
                Err(_) => return None,
            }
        }
        if boundary.is_none() || Some(directory) == boundary {
            break;
        }
        current = directory.parent();
    }
    Some(false)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct FileIdentity {
    device: u64,
    inode: u64,
    ctime: i64,
    ctime_nsec: i64,
    mode: u32,
    uid: u32,
    kind: FileKind,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum FileKind {
    Directory,
    File,
    Symlink,
    Other,
}

impl From<&Metadata> for FileIdentity {
    fn from(metadata: &Metadata) -> Self {
        let file_type = metadata.file_type();
        let kind = if file_type.is_dir() {
            FileKind::Directory
        } else if file_type.is_file() {
            FileKind::File
        } else if file_type.is_symlink() {
            FileKind::Symlink
        } else {
            FileKind::Other
        };
        Self {
            device: metadata.dev(),
            inode: metadata.ino(),
            ctime: metadata.ctime(),
            ctime_nsec: metadata.ctime_nsec(),
            mode: metadata.mode(),
            uid: metadata.uid(),
            kind,
        }
    }
}

#[derive(Debug, Clone)]
struct MountTable {
    entries: Vec<MountEntry>,
}

#[derive(Debug, Clone)]
struct MountEntry {
    id: u64,
    mount_point: PathBuf,
    writable: Option<bool>,
}

impl MountTable {
    fn load() -> FsState<Self> {
        let text = match fs::read_to_string("/proc/self/mountinfo") {
            Ok(text) => text,
            Err(_) => return FsState::Uncertain,
        };
        let mut entries = Vec::new();
        for line in text.lines() {
            let fields: Vec<&str> = line.split_whitespace().collect();
            let separator = match fields.iter().position(|field| *field == "-") {
                Some(separator) => separator,
                None => return FsState::Uncertain,
            };
            if fields.len() <= separator + 3 || fields.len() < 6 {
                return FsState::Uncertain;
            }
            let id = match fields[0].parse() {
                Ok(id) => id,
                Err(_) => return FsState::Uncertain,
            };
            let mount_point = match unescape_mountinfo(fields[4]) {
                Some(path) => PathBuf::from(path),
                None => return FsState::Uncertain,
            };
            let writable = mount_writable(fields[5], fields[separator + 3]);
            entries.push(MountEntry {
                id,
                mount_point,
                writable,
            });
        }
        if entries.is_empty() {
            FsState::Uncertain
        } else {
            FsState::Present(Self { entries })
        }
    }

    fn state_for(&self, path: &Path) -> FsState<MountState> {
        let entry = match self
            .entries
            .iter()
            .filter(|entry| path.starts_with(&entry.mount_point))
            .max_by_key(|entry| entry.mount_point.components().count())
        {
            Some(entry) => entry,
            None => return FsState::Uncertain,
        };
        let writable = match entry.writable {
            Some(writable) => writable,
            None => return FsState::Uncertain,
        };
        let device = match fs::symlink_metadata(path) {
            Ok(metadata) => metadata.dev(),
            Err(error) if error.kind() == io::ErrorKind::NotFound => return FsState::Missing,
            Err(_) => return FsState::Uncertain,
        };
        FsState::Present(MountState {
            mount_id: entry.id,
            device,
            mount_point: entry.mount_point.clone(),
            writable,
        })
    }

    /// True only when `path` itself is a nested mountpoint, for traversal.
    fn is_nested_mountpoint(&self, root: &Path, path: &Path) -> bool {
        strictly_below(path, root) && self.entries.iter().any(|entry| entry.mount_point == path)
    }

    /// True when `path` is a nested mountpoint or contains one, for safety checks.
    fn contains_nested_mount(&self, root: &Path, path: &Path) -> bool {
        strictly_below(path, root)
            && self
                .entries
                .iter()
                .any(|entry| entry.mount_point.starts_with(path))
    }
}

fn is_nested_mountpoint(root: &Path, path: &Path, mounts: &FsState<MountTable>) -> bool {
    match mounts {
        FsState::Present(mounts) => mounts.is_nested_mountpoint(root, path),
        FsState::Missing | FsState::Uncertain => false,
    }
}

fn mount_writable(per_mount_options: &str, super_options: &str) -> Option<bool> {
    let options = [per_mount_options, super_options];
    if options
        .iter()
        .any(|value| value.split(',').any(|option| option == "ro"))
    {
        Some(false)
    } else if options
        .iter()
        .all(|value| value.split(',').any(|option| option == "rw"))
    {
        Some(true)
    } else {
        None
    }
}

fn unescape_mountinfo(value: &str) -> Option<String> {
    let mut output = Vec::with_capacity(value.len());
    let bytes = value.as_bytes();
    let mut index = 0;
    while index < bytes.len() {
        if bytes[index] == b'\\' {
            if index + 3 >= bytes.len()
                || !bytes[index + 1].is_ascii_digit()
                || !bytes[index + 2].is_ascii_digit()
                || !bytes[index + 3].is_ascii_digit()
            {
                return None;
            }
            let octal = &value[index + 1..index + 4];
            let byte = u8::from_str_radix(octal, 8).ok()?;
            output.push(byte);
            index += 4;
        } else {
            output.push(bytes[index]);
            index += 1;
        }
    }
    String::from_utf8(output).ok()
}

fn cargo_marker(directory: &Path) -> bool {
    cargo_marker_state(directory) == FsState::Present(true)
}

fn cargo_marker_state(directory: &Path) -> FsState<bool> {
    match fs::symlink_metadata(directory.join("Cargo.toml")) {
        Ok(metadata) => FsState::Present(metadata.file_type().is_file()),
        Err(error) if error.kind() == io::ErrorKind::NotFound => FsState::Present(false),
        Err(_) => FsState::Uncertain,
    }
}

fn nearest_marker_within(
    path: Option<&Path>,
    root: &Path,
) -> Result<Option<PathBuf>, CandidateReason> {
    let mut current = path;
    while let Some(directory) = current {
        if !directory.starts_with(root) {
            return Ok(None);
        }
        match cargo_marker_state(directory) {
            FsState::Present(true) => return Ok(Some(directory.join("Cargo.toml"))),
            FsState::Present(false) | FsState::Missing => {}
            FsState::Uncertain => return Err(CandidateReason::Unreadable),
        }
        if directory == root {
            break;
        }
        current = directory.parent();
    }
    Ok(None)
}

fn strictly_below(path: &Path, root: &Path) -> bool {
    path != root && path.starts_with(root)
}

fn within_root(path: &Path, root: &Path) -> bool {
    path == root || strictly_below(path, root)
}

fn relative_path(root: &Path, path: &Path) -> String {
    let relative = path.strip_prefix(root).unwrap_or(path);
    if relative.as_os_str().is_empty() {
        return ".".to_string();
    }
    relative
        .components()
        .map(|component| component.as_os_str().to_string_lossy().into_owned())
        .collect::<Vec<_>>()
        .join("/")
}

fn add_warning(
    warnings: &mut Vec<ProjectWarning>,
    root: &Path,
    path: &Path,
    reason: CandidateReason,
) {
    let warning = ProjectWarning {
        path: relative_path(root, path),
        reason,
    };
    if !warnings
        .iter()
        .any(|existing| existing.path == warning.path && existing.reason == warning.reason)
    {
        warnings.push(warning);
    }
}

fn current_uid() -> Option<u32> {
    let status = fs::read_to_string("/proc/self/status").ok()?;
    status.lines().find_map(|line| {
        let value = line.strip_prefix("Uid:")?.split_whitespace().next()?;
        value.parse().ok()
    })
}

fn expand_tilde(input: &Path) -> Result<PathBuf, ProjectsError> {
    let mut components = input.components();
    if matches!(
        components.next(),
        Some(Component::Normal(name)) if name == OsStr::new("~")
    ) {
        let home =
            std::env::var_os("HOME").ok_or_else(|| invalid_root("$HOME is not set".to_string()))?;
        return Ok(PathBuf::from(home).join(components.as_path()));
    }
    Ok(input.to_path_buf())
}

fn is_protected_root(root: &Path) -> bool {
    if root == Path::new("/") {
        return true;
    }
    if std::env::var_os("HOME")
        .and_then(|home| fs::canonicalize(home).ok())
        .as_deref()
        == Some(root)
    {
        return true;
    }
    [
        "/etc",
        "/dev",
        "/proc",
        "/sys",
        "/run",
        "/boot",
        "/bin",
        "/sbin",
        "/lib",
        "/lib64",
        "/usr/bin",
        "/usr/sbin",
        "/usr/lib",
        "/var/log",
        "/var/cache",
        "/var/lib",
        "/var/spool",
        "/root",
        "/lost+found",
    ]
    .iter()
    .any(|protected| root.starts_with(Path::new(*protected)))
}

fn invalid_root(message: String) -> ProjectsError {
    ProjectsError::InvalidRoot(message)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicU64, Ordering};

    static NEXT_TEMP: AtomicU64 = AtomicU64::new(0);

    fn temp_root(label: &str) -> PathBuf {
        let id = NEXT_TEMP.fetch_add(1, Ordering::Relaxed);
        let root = std::env::temp_dir().join(format!(
            "oxiclean_projects_{label}_{}_{}",
            std::process::id(),
            id
        ));
        let _ = fs::remove_dir_all(&root);
        fs::create_dir_all(&root).unwrap();
        fs::canonicalize(root).unwrap()
    }

    fn cargo_project(root: &Path, relative: &str) -> PathBuf {
        let project = root.join(relative);
        fs::create_dir_all(&project).unwrap();
        fs::write(
            project.join("Cargo.toml"),
            "[package]\nname = \"fixture\"\nversion = \"0.1.0\"\n",
        )
        .unwrap();
        project
    }

    fn stale_now() -> SystemTime {
        SystemTime::now() + Duration::from_secs(8 * SECONDS_PER_DAY)
    }

    #[test]
    fn root_rules_expand_tilde_and_reject_protected_roots() {
        if let Some(home) = std::env::var_os("HOME") {
            assert_eq!(
                expand_tilde(Path::new("~/fixture")).unwrap(),
                PathBuf::from(home).join("fixture")
            );
        }
        assert!(resolve_projects_root("~")
            .unwrap_err()
            .to_string()
            .contains("protected"));
        assert!(resolve_projects_root("/").is_err());
        assert!(resolve_projects_root("~/oxiclean_missing_projects_fixture").is_err());
    }

    #[test]
    fn discovery_uses_nearest_cargo_marker_and_prunes_unknown_target() {
        let root = temp_root("discovery");
        let outer = cargo_project(&root, "outer");
        fs::create_dir(outer.join("target")).unwrap();
        let nested = cargo_project(&outer, "nested");
        fs::create_dir(nested.join("target")).unwrap();
        fs::create_dir_all(root.join("unknown/target")).unwrap();
        fs::create_dir_all(outer.join("target/nested/Cargo.toml")).unwrap();

        let discovery = discover(&root);
        assert_eq!(discovery.candidates.len(), 3);
        assert_eq!(
            discovery
                .candidates
                .iter()
                .find(|candidate| candidate.path == outer.join("target"))
                .and_then(|candidate| candidate.project_marker.as_ref()),
            Some(&outer.join("Cargo.toml"))
        );
        assert_eq!(
            discovery
                .candidates
                .iter()
                .find(|candidate| candidate.path == nested.join("target"))
                .and_then(|candidate| candidate.project_marker.as_ref()),
            Some(&nested.join("Cargo.toml"))
        );
        assert_eq!(
            discovery
                .candidates
                .iter()
                .find(|candidate| candidate.path == root.join("unknown/target"))
                .and_then(|candidate| candidate.project_marker.as_ref()),
            None
        );
        let _ = fs::remove_dir_all(root);
    }

    #[test]
    fn discovery_traverses_hidden_dirs_and_prunes_symlinks_and_vcs_dirs() {
        let root = temp_root("discovery_edges");
        let hidden = cargo_project(&root, ".hidden/project");
        fs::create_dir(hidden.join("target")).unwrap();

        let outside = temp_root("symlink_target");
        let linked_project = cargo_project(&outside, "linked");
        fs::create_dir(linked_project.join("target")).unwrap();
        std::os::unix::fs::symlink(&outside, root.join("linked")).unwrap();

        fs::create_dir_all(root.join("repo/.git/build/target")).unwrap();
        fs::write(
            root.join("repo/Cargo.toml"),
            "[package]\nname = \"repo\"\nversion = \"0.1.0\"\n",
        )
        .unwrap();
        fs::write(root.join("repo/.git/Cargo.toml"), "not a project").unwrap();
        fs::write(root.join("repo/.git/build/Cargo.toml"), "not a project").unwrap();

        let discovery = discover(&root);
        assert!(discovery
            .candidates
            .iter()
            .any(|candidate| candidate.path == hidden.join("target")));
        assert!(!discovery
            .candidates
            .iter()
            .any(|candidate| candidate.path.starts_with(root.join("linked"))));
        assert!(!discovery
            .candidates
            .iter()
            .any(|candidate| candidate.path.starts_with(root.join("repo/.git"))));

        let _ = fs::remove_dir_all(root);
        let _ = fs::remove_dir_all(outside);
    }

    #[test]
    fn synthetic_mounts_continue_ancestor_traversal_but_prune_mounted_subtrees() {
        let root = temp_root("mount_discovery");
        let project = cargo_project(&root, "repo");
        fs::create_dir(project.join("target")).unwrap();
        fs::create_dir_all(project.join("vendor/target")).unwrap();
        let vendor = project.join("vendor");
        let mounts = FsState::Present(MountTable {
            entries: vec![MountEntry {
                id: 1,
                mount_point: vendor.clone(),
                writable: Some(true),
            }],
        });

        let discovery = discover_with(&root, &mounts);
        assert!(discovery
            .candidates
            .iter()
            .any(|candidate| candidate.path == project.join("target")));
        assert!(!discovery
            .candidates
            .iter()
            .any(|candidate| candidate.path.starts_with(&vendor)));
        assert!(discovery.warnings.iter().any(|warning| {
            warning.path == relative_path(&root, &vendor)
                && warning.reason == CandidateReason::NestedMount
        }));

        let similarly_named = root.join("repository");
        let component_mounts = MountTable {
            entries: vec![MountEntry {
                id: 2,
                mount_point: similarly_named,
                writable: Some(true),
            }],
        };
        assert!(!component_mounts.is_nested_mountpoint(&root, &root.join("repo")));
        assert!(!component_mounts.contains_nested_mount(&root, &root.join("repo")));

        let _ = fs::remove_dir_all(root);
    }

    #[test]
    fn exact_mountpoint_is_pruned_but_nested_mount_candidate_is_skipped() {
        let root = temp_root("mount_candidate");
        let project = cargo_project(&root, "repo");
        let target = project.join("target");
        let mounted = target.join("mounted");
        fs::create_dir_all(&mounted).unwrap();
        let mount_table = MountTable {
            entries: vec![
                MountEntry {
                    id: 1,
                    mount_point: root.clone(),
                    writable: Some(true),
                },
                MountEntry {
                    id: 2,
                    mount_point: mounted,
                    writable: Some(true),
                },
            ],
        };
        let mounts = FsState::Present(mount_table.clone());

        let Discovery {
            candidates,
            mut warnings,
        } = discover_with(&root, &mounts);
        assert_eq!(candidates.len(), 1);
        assert_eq!(candidates[0].path, target);
        assert!(warnings.is_empty());
        let candidate = evaluate_candidate(
            candidates.into_iter().next().unwrap(),
            &root,
            7,
            Duration::from_secs(7 * SECONDS_PER_DAY),
            stale_now(),
            current_uid(),
            &mounts,
            &mut warnings,
        );
        assert_eq!(candidate.status, CandidateStatus::Skipped);
        assert_eq!(candidate.reason, Some(CandidateReason::NestedMount));
        assert!(warnings.iter().any(|warning| {
            warning.path == relative_path(&root, &target)
                && warning.reason == CandidateReason::NestedMount
        }));
        assert!(matches!(
            assess_activity_with(&target, &root, &mount_table),
            Err(ActivityFailure::Uncertain(CandidateReason::NestedMount))
        ));

        let exact_mount_table = MountTable {
            entries: vec![MountEntry {
                id: 2,
                mount_point: target.clone(),
                writable: Some(true),
            }],
        };
        let exact_discovery = discover_with(&root, &FsState::Present(exact_mount_table.clone()));
        assert!(exact_discovery.candidates.is_empty());
        assert!(exact_discovery.warnings.iter().any(|warning| {
            warning.path == relative_path(&root, &target)
                && warning.reason == CandidateReason::NestedMount
        }));
        assert!(matches!(
            assess_activity_with(&target, &root, &exact_mount_table),
            Err(ActivityFailure::Uncertain(CandidateReason::NestedMount))
        ));

        let _ = fs::remove_dir_all(root);
    }

    #[test]
    fn activity_reports_future_and_exact_cutoff_as_recent_and_stale() {
        let root = temp_root("activity");
        fs::write(root.join("entry"), "data").unwrap();
        let activity = match assess_activity(&root) {
            FsState::Present(activity) => activity,
            _ => panic!("fixture activity should be present"),
        };
        let threshold = Duration::from_secs(7 * SECONDS_PER_DAY);
        assert!(!is_stale(
            SystemTime::UNIX_EPOCH,
            activity.latest,
            threshold
        ));
        let cutoff = activity.latest + threshold;
        assert!(is_stale(cutoff, activity.latest, threshold));
        assert_eq!(age_days(SystemTime::UNIX_EPOCH, activity.latest), 0);
        let _ = fs::remove_dir_all(root);
    }

    #[test]
    fn filesystem_state_distinguishes_present_missing_and_uncertain() {
        let root = temp_root("state");
        assert!(matches!(metadata_state(&root), FsState::Present(_)));
        assert!(matches!(
            metadata_state(&root.join("missing")),
            FsState::Missing
        ));
        assert!(matches!(
            metadata_state(Path::new("\0")),
            FsState::Uncertain
        ));
        let _ = fs::remove_dir_all(root);
    }

    #[test]
    fn mountinfo_unescape_preserves_utf8_bytes() {
        assert_eq!(
            unescape_mountinfo("/mnt/na\\303\\257ve\\040dir"),
            Some("/mnt/naïve dir".to_string())
        );
    }

    #[test]
    fn git_check_distinguishes_tracked_untracked_not_repo_and_failure() {
        let root = temp_root("git");
        let project = cargo_project(&root, "project");
        let candidate = project.join("target");
        fs::create_dir(&candidate).unwrap();
        fs::write(candidate.join("tracked.bin"), "tracked").unwrap();
        assert!(Command::new("git")
            .arg("-C")
            .arg(&root)
            .args(["init", "-q"])
            .status()
            .unwrap()
            .success());
        assert!(Command::new("git")
            .arg("-C")
            .arg(&root)
            .args(["add", "project/target/tracked.bin"])
            .status()
            .unwrap()
            .success());
        assert_eq!(
            git_eligibility(&candidate),
            FsState::Present(GitEligibility::Tracked)
        );
        let untracked = project.join("untracked");
        fs::create_dir(&untracked).unwrap();
        fs::write(untracked.join("artifact"), "untracked").unwrap();
        assert_eq!(
            git_eligibility(&untracked),
            FsState::Present(GitEligibility::Untracked)
        );
        let outside = temp_root("not_repo");
        assert_eq!(
            git_eligibility(&outside),
            FsState::Present(GitEligibility::NotRepository)
        );
        let foreign = temp_root("foreign_vcs");
        fs::create_dir(foreign.join(".hg")).unwrap();
        assert_eq!(git_eligibility(&foreign), FsState::Uncertain);
        let _ = fs::remove_dir_all(root);
        let _ = fs::remove_dir_all(outside);
        let _ = fs::remove_dir_all(foreign);
    }

    #[test]
    fn mount_state_is_known_for_a_normal_temp_directory() {
        let root = temp_root("mount");
        match mount_state(&root) {
            FsState::Present(mount) => assert!(mount.writable),
            other => panic!("unexpected mount state: {other:?}"),
        }
        let _ = fs::remove_dir_all(root);
    }

    #[test]
    fn synthetic_read_only_and_unknown_mounts_preserve_candidates() {
        for (writable, reason) in [
            (Some(false), CandidateReason::ReadOnlyMount),
            (None, CandidateReason::IncompleteScan),
        ] {
            let root = temp_root(&format!("mount_state_{reason}"));
            let project = cargo_project(&root, "project");
            let target = project.join("target");
            fs::create_dir(&target).unwrap();
            let mounts = FsState::Present(MountTable {
                entries: vec![MountEntry {
                    id: 1,
                    mount_point: root.clone(),
                    writable,
                }],
            });
            let discovered = discover_with(&root, &mounts).candidates.pop().unwrap();
            let mut warnings = Vec::new();
            let candidate = evaluate_candidate(
                discovered,
                &root,
                7,
                Duration::from_secs(7 * SECONDS_PER_DAY),
                stale_now(),
                current_uid(),
                &mounts,
                &mut warnings,
            );
            assert_eq!(candidate.status, CandidateStatus::Skipped);
            assert_eq!(candidate.reason, Some(reason));
            assert!(warnings.iter().any(|warning| warning.reason == reason));
            assert!(target.exists());
            let _ = fs::remove_dir_all(root);
        }
    }

    #[test]
    fn evaluate_candidate_rejects_a_different_invoking_uid() {
        let root = temp_root("ownership");
        let project = cargo_project(&root, "project");
        let target = project.join("target");
        fs::create_dir(&target).unwrap();
        let mounts = FsState::Present(MountTable {
            entries: vec![MountEntry {
                id: 1,
                mount_point: root.clone(),
                writable: Some(true),
            }],
        });
        let discovered = discover_with(&root, &mounts).candidates.pop().unwrap();
        let uid = fs::symlink_metadata(&target).unwrap().uid();
        let different_uid = uid.checked_add(1).unwrap_or(0);
        assert_ne!(different_uid, uid);
        let mut warnings = Vec::new();
        let candidate = evaluate_candidate(
            discovered,
            &root,
            7,
            Duration::from_secs(7 * SECONDS_PER_DAY),
            stale_now(),
            Some(different_uid),
            &mounts,
            &mut warnings,
        );
        assert_eq!(candidate.status, CandidateStatus::Skipped);
        assert_eq!(candidate.reason, Some(CandidateReason::NotOwned));
        assert!(warnings
            .iter()
            .any(|warning| warning.reason == CandidateReason::NotOwned));
        let _ = fs::remove_dir_all(root);
    }

    #[test]
    fn dry_run_revalidates_but_never_deletes() {
        let root = temp_root("dry_run");
        let project = cargo_project(&root, "project");
        let target = project.join("target");
        fs::create_dir(&target).unwrap();
        fs::write(target.join("artifact"), vec![0u8; 16]).unwrap();
        let report = run_at(&ProjectsConfig::new(&root, 7, true), stale_now()).unwrap();
        assert_eq!(report.status, ProjectStatus::Ok);
        assert_eq!(report.candidates.len(), 1);
        assert_eq!(report.candidates[0].status, CandidateStatus::WouldRemove);
        assert!(target.exists());
        assert_eq!(report.bytes(), report.candidates[0].bytes);
        let _ = fs::remove_dir_all(root);
    }

    #[test]
    fn final_revalidation_accepts_an_unchanged_candidate() {
        let root = temp_root("identity_unchanged");
        let project = cargo_project(&root, "project");
        let target = project.join("target");
        fs::create_dir(&target).unwrap();
        fs::write(target.join("artifact"), b"artifact").unwrap();
        let now = stale_now();
        let mounts = MountTable::load();
        let discovered = discover_with(&root, &mounts).candidates.pop().unwrap();
        let mut warnings = Vec::new();
        let candidate = evaluate_candidate(
            discovered,
            &root,
            7,
            Duration::from_secs(7 * SECONDS_PER_DAY),
            now,
            current_uid(),
            &mounts,
            &mut warnings,
        );
        assert!(candidate.eligible);
        assert!(matches!(
            revalidate_candidate(
                &candidate,
                &root,
                now,
                Duration::from_secs(7 * SECONDS_PER_DAY),
                current_uid(),
            ),
            Revalidation::Ready(_)
        ));
        let _ = fs::remove_dir_all(root);
    }

    #[test]
    fn final_revalidation_treats_a_removed_candidate_as_disappeared() {
        let root = temp_root("identity_disappeared");
        let project = cargo_project(&root, "project");
        let target = project.join("target");
        fs::create_dir(&target).unwrap();
        fs::write(target.join("artifact"), b"artifact").unwrap();
        let now = stale_now();
        let mounts = MountTable::load();
        let discovered = discover_with(&root, &mounts).candidates.pop().unwrap();
        let mut warnings = Vec::new();
        let candidate = evaluate_candidate(
            discovered,
            &root,
            7,
            Duration::from_secs(7 * SECONDS_PER_DAY),
            now,
            current_uid(),
            &mounts,
            &mut warnings,
        );
        assert!(candidate.eligible);
        fs::remove_dir_all(&target).unwrap();
        assert!(matches!(
            revalidate_candidate(
                &candidate,
                &root,
                now,
                Duration::from_secs(7 * SECONDS_PER_DAY),
                current_uid(),
            ),
            Revalidation::Disappeared
        ));
        let _ = fs::remove_dir_all(root);
    }

    #[test]
    fn final_revalidation_rejects_a_replaced_candidate_identity() {
        let root = temp_root("identity");
        let project = cargo_project(&root, "project");
        let target = project.join("target");
        fs::create_dir(&target).unwrap();
        fs::write(target.join("artifact"), b"artifact").unwrap();
        let now = stale_now();
        let mounts = MountTable::load();
        let discovered = discover_with(&root, &mounts).candidates.pop().unwrap();
        let mut warnings = Vec::new();
        let candidate = evaluate_candidate(
            discovered,
            &root,
            7,
            Duration::from_secs(7 * SECONDS_PER_DAY),
            now,
            current_uid(),
            &mounts,
            &mut warnings,
        );
        assert!(candidate.eligible);
        fs::remove_dir_all(&target).unwrap();
        fs::create_dir(&target).unwrap();
        assert!(matches!(
            revalidate_candidate(
                &candidate,
                &root,
                now,
                Duration::from_secs(7 * SECONDS_PER_DAY),
                current_uid(),
            ),
            Revalidation::Skipped(CandidateReason::ChangedDuringScan, true)
        ));
        let _ = fs::remove_dir_all(root);
    }

    #[test]
    fn git_check_failure_marks_the_report_incomplete_and_preserves_target() {
        let root = temp_root("report_incomplete");
        let project = cargo_project(&root, "project");
        let target = project.join("target");
        fs::create_dir_all(target.join(".hg")).unwrap();
        let report = run_at(&ProjectsConfig::new(&root, 7, true), stale_now()).unwrap();
        assert_eq!(report.status, ProjectStatus::Incomplete);
        assert_eq!(report.candidates[0].status, CandidateStatus::Skipped);
        assert_eq!(
            report.candidates[0].reason,
            Some(CandidateReason::GitCheckFailed)
        );
        assert!(target.exists());
        let _ = fs::remove_dir_all(root);
    }

    #[test]
    fn stale_cargo_target_is_removed_with_standard_recursive_delete() {
        let root = temp_root("delete");
        let project = cargo_project(&root, "project");
        let target = project.join("target");
        fs::create_dir(&target).unwrap();
        fs::write(target.join("artifact"), b"artifact").unwrap();
        let report = run_at(&ProjectsConfig::new(&root, 7, false), stale_now()).unwrap();
        assert_eq!(report.candidates[0].status, CandidateStatus::Removed);
        assert!(!target.exists());
        assert!(report.bytes() > 0);
        let _ = fs::remove_dir_all(root);
    }

    #[test]
    fn deletion_failure_does_not_stop_later_candidates() {
        use std::os::unix::fs::PermissionsExt;

        if current_uid() == Some(0) {
            return;
        }

        let root = temp_root("delete_continues");
        let first_project = cargo_project(&root, "first");
        let first_target = first_project.join("target");
        fs::create_dir(&first_target).unwrap();
        fs::write(first_target.join("artifact"), b"first").unwrap();
        let second_project = cargo_project(&root, "second");
        let second_target = second_project.join("target");
        fs::create_dir(&second_target).unwrap();
        fs::write(second_target.join("artifact"), b"second").unwrap();

        let original_mode = fs::symlink_metadata(&first_project).unwrap().mode() & 0o7777;
        fs::set_permissions(&first_project, fs::Permissions::from_mode(0o500)).unwrap();
        let result = run_at(&ProjectsConfig::new(&root, 7, false), stale_now());
        fs::set_permissions(&first_project, fs::Permissions::from_mode(original_mode)).unwrap();
        let report = result.unwrap();

        let first_candidate = report
            .candidates
            .iter()
            .find(|candidate| candidate.path == "first/target")
            .unwrap();
        assert_eq!(first_candidate.status, CandidateStatus::Failed);
        assert_eq!(
            first_candidate.reason,
            Some(CandidateReason::DeletionFailed)
        );
        assert!(first_target.exists());
        assert_eq!(
            report
                .candidates
                .iter()
                .find(|candidate| candidate.path == "second/target")
                .map(|candidate| candidate.status),
            Some(CandidateStatus::Removed)
        );
        assert!(!second_target.exists());
        assert_eq!(report.status, ProjectStatus::Failed);
        assert!(report.warnings.iter().any(|warning| {
            warning.path == "first/target" && warning.reason == CandidateReason::DeletionFailed
        }));

        let _ = fs::remove_dir_all(root);
    }

    #[test]
    fn invalid_age_is_rejected_before_a_run() {
        let root = temp_root("age");
        assert!(matches!(
            run(&ProjectsConfig::new(&root, 0, true)),
            Err(ProjectsError::InvalidAge(0))
        ));
        let _ = fs::remove_dir_all(root);
    }

    #[test]
    fn cli_age_parser_accepts_only_positive_ascii_days_in_duration_range() {
        assert_eq!(parse_min_age("1"), Ok(1));
        assert_eq!(parse_min_age("7"), Ok(7));
        for value in ["", "0", "07", "-1", "+1", "1.5", "١"] {
            assert!(
                parse_min_age(value).is_err(),
                "accepted invalid age {value:?}"
            );
        }
        assert!(parse_min_age(&(u64::MAX / SECONDS_PER_DAY + 1).to_string()).is_err());
    }
}
