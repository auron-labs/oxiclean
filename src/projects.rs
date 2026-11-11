//! Safe, opt-in cleanup of stale project artifacts.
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
const CARGO_FAMILY: &str = "cargo";
const CMAKE_FAMILY: &str = "cmake";
const CMAKE_OR_MESON_FAMILY: &str = "cmake_or_meson";
const NODE_FAMILY: &str = "node";
const PYTHON_FAMILY: &str = "python";
const NODE_OR_PYTHON_FAMILY: &str = "node_or_python";
const DOTNET_FAMILY: &str = "dotnet";
const COMPOSER_FAMILY: &str = "composer";
const GRADLE_FAMILY: &str = "gradle";
const TERRAGRUNT_FAMILY: &str = "terragrunt";
const DART_FAMILY: &str = "dart";
const ZIG_FAMILY: &str = "zig";
const SWIFT_FAMILY: &str = "swift";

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
    Symlink,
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
            Self::Symlink => "symlink",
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

impl CandidateReason {
    pub(crate) fn is_deterministic_exclusion(self) -> bool {
        matches!(
            self,
            Self::TrackedByGit | Self::ArtifactGuardFailed | Self::Symlink
        )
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
    /// Removable before the age threshold because its linked Git worktree is
    /// already merged into the default branch.
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub merged_worktree: bool,

    #[serde(skip)]
    path_abs: PathBuf,
    #[serde(skip)]
    parent_abs: PathBuf,
    #[serde(skip)]
    project_marker: Option<PathBuf>,
    #[serde(skip)]
    family: &'static str,
    #[serde(skip)]
    marker_error: Option<CandidateReason>,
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

/// Discover allowlisted project artifact paths under an already canonical root.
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
    family: &'static str,
    marker_error: Option<CandidateReason>,
}

/// Return the exact artifact family supported by this packet.
pub fn artifact_family(name: &OsStr) -> Option<&'static str> {
    match name.to_str()? {
        "target" => Some(CARGO_FAMILY),
        "build" => Some(CMAKE_OR_MESON_FAMILY),
        ".cxx" => Some(CMAKE_FAMILY),
        "node_modules" | ".next" | ".nuxt" | ".output" | ".turbo" | ".parcel-cache"
        | ".angular" | ".svelte-kit" | ".astro" | "coverage" | ".expo" => Some(NODE_FAMILY),
        "venv" | ".venv" | ".pytest_cache" | ".mypy_cache" | ".tox" | ".nox" | "__pycache__" => {
            Some(PYTHON_FAMILY)
        }
        "dist" => Some(NODE_OR_PYTHON_FAMILY),
        "bin" | "obj" => Some(DOTNET_FAMILY),
        "vendor" => Some(COMPOSER_FAMILY),
        ".gradle" => Some(GRADLE_FAMILY),
        ".terragrunt-cache" => Some(TERRAGRUNT_FAMILY),
        ".dart_tool" => Some(DART_FAMILY),
        ".zig-cache" | "zig-out" => Some(ZIG_FAMILY),
        ".build" => Some(SWIFT_FAMILY),
        _ => None,
    }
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

/// Deterministic form used by the domain tests and by callers that already
/// captured the command time.
pub fn run_at(config: &ProjectsConfig, now: SystemTime) -> Result<ProjectsReport, ProjectsError> {
    let _ = config.threshold()?;
    let root = resolve_projects_root(&config.root)?;
    run_at_resolved(config, &root, now)
}

/// Run with a root that was already resolved and validated by the caller.
pub(crate) fn run_at_resolved(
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
                        match fs::remove_dir_all(&candidate.path_abs) {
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
        merged_worktree: false,
        path_abs: discovered.path.clone(),
        parent_abs,
        project_marker: discovered.project_marker,
        family: discovered.family,
        marker_error: discovered.marker_error,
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

    if let Some(reason) = candidate.marker_error {
        return skip_candidate(candidate, reason, true, root, warnings);
    }
    if metadata.file_type().is_symlink() {
        return skip_candidate(candidate, CandidateReason::Symlink, false, root, warnings);
    }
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
    match candidate.family {
        DOTNET_FAMILY => match generated_shape_guard(
            &candidate.path_abs,
            candidate.project_marker.as_deref(),
            root,
            mounts,
        ) {
            Ok(true) => {}
            Ok(false) => {
                return skip_candidate(
                    candidate,
                    CandidateReason::ArtifactGuardFailed,
                    false,
                    root,
                    warnings,
                )
            }
            Err(reason) => return skip_candidate(candidate, reason, true, root, warnings),
        },
        CMAKE_OR_MESON_FAMILY => match immediate_generated_shape_guard(&candidate.path_abs) {
            Ok(true) => {}
            Ok(false) => {
                return skip_candidate(
                    candidate,
                    CandidateReason::ArtifactGuardFailed,
                    false,
                    root,
                    warnings,
                )
            }
            Err(reason) => return skip_candidate(candidate, reason, true, root, warnings),
        },
        _ => {}
    }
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
    match assess_activity_with(&candidate.path_abs, root, mounts) {
        Ok(activity) => {
            candidate.age_days = Some(age_days(now, activity.latest));
            candidate.bytes = activity.bytes;
            let stale = is_stale(now, activity.latest, threshold);
            candidate.merged_worktree = !stale && is_merged_worktree(&candidate.parent_abs);
            if stale || candidate.merged_worktree {
                candidate.status = CandidateStatus::WouldRemove;
                candidate.eligible = true;
            } else {
                candidate.status = CandidateStatus::Recent;
                candidate.reason = Some(CandidateReason::NewerThanThreshold);
            }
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

    let marker = match nearest_marker_for_family(
        candidate.path_abs.parent(),
        Some(root),
        candidate.family,
    ) {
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

    let activity = match assess_activity_with(&candidate.path_abs, root, &mounts) {
        Ok(activity) => activity,
        Err(ActivityFailure::Missing) => return Revalidation::Disappeared,
        Err(ActivityFailure::Uncertain(reason)) => return Revalidation::Skipped(reason, true),
    };
    match candidate.family {
        DOTNET_FAMILY => {
            match generated_shape_guard(&candidate.path_abs, marker.as_deref(), root, &mounts) {
                Ok(true) => {}
                Ok(false) => {
                    return Revalidation::Skipped(CandidateReason::ArtifactGuardFailed, false)
                }
                Err(reason) => return Revalidation::Skipped(reason, true),
            }
        }
        CMAKE_OR_MESON_FAMILY => match immediate_generated_shape_guard(&candidate.path_abs) {
            Ok(true) => {}
            Ok(false) => return Revalidation::Skipped(CandidateReason::ArtifactGuardFailed, false),
            Err(reason) => return Revalidation::Skipped(reason, true),
        },
        _ => {}
    }
    if is_stale(now, activity.latest, threshold)
        || (candidate.merged_worktree && is_merged_worktree(&candidate.parent_abs))
    {
        Revalidation::Ready(activity)
    } else {
        Revalidation::Recent(activity)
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
    walk_directory(root, root, mounts, &mut discovery);
    discovery
}

fn walk_directory(
    directory: &Path,
    root: &Path,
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

    let read_dir = match fs::read_dir(directory) {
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

    let mut entries = Vec::new();
    for entry in read_dir {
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
        entries.push(entry);
    }
    entries.sort_by_key(|entry| entry.file_name());
    for entry in entries {
        inspect_entry(&entry, root, mounts, discovery);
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
    mounts: &FsState<MountTable>,
    discovery: &mut Discovery,
) {
    let path = entry.path();
    let name = entry.file_name();
    if VCS_ADMIN_DIRS
        .iter()
        .any(|directory| name.as_os_str() == OsStr::new(directory))
        || prune_discovery_subtree(&path, root)
    {
        return;
    }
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

    if !metadata.file_type().is_dir() && !metadata.file_type().is_symlink() {
        return;
    }

    if let Some(family) = artifact_family(name.as_os_str()) {
        if is_nested_mountpoint(root, &path, mounts) {
            add_warning(
                &mut discovery.warnings,
                root,
                &path,
                CandidateReason::NestedMount,
            );
            return;
        }
        let (project_marker, marker_error) =
            match nearest_marker_for_family(path.parent(), Some(root), family) {
                Ok(marker) => (marker, None),
                Err(reason) => (None, Some(reason)),
            };
        // A known artifact basename is a traversal boundary, even without a
        // supporting marker. Unrelated names are not report candidates, but
        // uncertainty must still be evaluated and reported rather than hidden.
        if project_marker.is_none() && marker_error.is_none() {
            return;
        }
        discovery.candidates.push(DiscoveredCandidate {
            path,
            project_marker,
            family,
            marker_error,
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

    walk_directory(&path, root, mounts, discovery);
}

/// Leave cache and bundled dependency trees untouched during project discovery.
/// Only entries below the selected root are checked; activity assessment and
/// final revalidation deliberately do not use this pruning policy.
fn prune_discovery_subtree(path: &Path, root: &Path) -> bool {
    let relative = match path.strip_prefix(root) {
        Ok(relative) => relative,
        Err(_) => return false,
    };
    matches!(
        path.file_name().and_then(OsStr::to_str),
        Some(".cache" | ".vscode-test" | "Pods")
    ) || relative.ends_with("tmp/bun-cache")
        || relative.ends_with(".tmp-go/gomodcache")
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
        .arg("--literal-pathspecs")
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

/// A clean linked worktree whose commit already landed on the default branch
/// holds finished work, so its build output is removable however recently it
/// was built. A worktree still at a default-branch tip is treated as new work.
fn is_merged_worktree(directory: &Path) -> bool {
    let git = |args: &[&str]| -> Option<String> {
        let output = Command::new("git")
            .env("LC_ALL", "C")
            .arg("-C")
            .arg(directory)
            .args(args)
            .output()
            .ok()?;
        if !output.status.success() {
            return None;
        }
        String::from_utf8(output.stdout)
            .ok()
            .map(|stdout| stdout.trim().to_string())
    };

    let Some(dirs) = git(&[
        "rev-parse",
        "--path-format=absolute",
        "--git-dir",
        "--git-common-dir",
    ]) else {
        return false;
    };
    let mut dirs = dirs.lines();
    let (Some(git_dir), Some(common_dir)) = (dirs.next(), dirs.next()) else {
        return false;
    };
    if git_dir == common_dir {
        return false;
    }
    let Some(head) = git(&["rev-parse", "--verify", "--quiet", "HEAD^{commit}"]) else {
        return false;
    };

    let default_refs = match git(&["symbolic-ref", "--quiet", "refs/remotes/origin/HEAD"])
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
            git(&[
                "rev-parse",
                "--verify",
                "--quiet",
                &format!("{reference}^{{commit}}"),
            ])
            .map(|tip| (reference.as_str(), tip))
        })
        .collect();
    if tips.is_empty() || tips.iter().any(|(_, tip)| *tip == head) {
        return false;
    }
    tips.iter()
        .any(|(reference, _)| git(&["merge-base", "--is-ancestor", &head, reference]).is_some())
        && git(&["status", "--porcelain", "--untracked-files=normal"])
            .is_some_and(|status| status.is_empty())
}

/// `cargo-sweep` keeps running past long builds of large workspaces.
const CARGO_SWEEP_TIMEOUT: Duration = Duration::from_secs(30 * 60);

#[derive(Debug, PartialEq, Eq)]
pub enum CargoSweep {
    NotInstalled,
    Failed,
    /// Bytes cargo-sweep reported as removed (or removable in a dry run).
    Swept(u64),
}

/// Trim build output older than the threshold inside Cargo target directories
/// that are still in use, through `cargo-sweep` when it is installed.
pub fn sweep_cargo_targets(root: &Path, min_age_days: u64, dry_run: bool) -> CargoSweep {
    if !crate::utils::which("cargo-sweep") {
        return CargoSweep::NotInstalled;
    }
    let Some(root) = root.to_str() else {
        return CargoSweep::Failed;
    };
    let days = min_age_days.to_string();
    // `--hidden` reaches projects under dot-directories such as `.worktrees`.
    let mut args = vec!["sweep", "--recursive", "--hidden", "--time", &days];
    if dry_run {
        args.push("--dry-run");
    }
    args.push(root);
    match crate::utils::capture_user("cargo-sweep", &args, CARGO_SWEEP_TIMEOUT) {
        Some(output) => CargoSweep::Swept(parse_cargo_sweep_bytes(&output)),
        None => CargoSweep::Failed,
    }
}

/// Sum cargo-sweep's per-target lines, e.g. `[INFO] Cleaned 1.50 GiB from "…"`.
fn parse_cargo_sweep_bytes(output: &str) -> u64 {
    output
        .lines()
        .filter_map(|line| {
            let (_, rest) = line
                .split_once("Would clean: ")
                .or_else(|| line.split_once("Cleaned "))?;
            let (amount, _) = rest.split_once(" from ")?;
            if amount == "nothing" {
                return Some(0);
            }
            let (number, unit) = amount.split_once(' ')?;
            let exponent = ["B", "KiB", "MiB", "GiB", "TiB"]
                .iter()
                .position(|known| *known == unit)?;
            let number = number.parse::<f64>().ok()?;
            (number.is_finite() && number >= 0.0)
                .then(|| (number * 1024f64.powi(exponent as i32)).round() as u64)
        })
        .sum()
}

fn vcs_admin_present(path: &Path, project_marker: Option<&Path>) -> Option<bool> {
    // Do not let unrelated VCS markers in an ancestor of the temp root affect
    // this project. A discovered candidate supplies its project boundary;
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

fn nearest_marker_for_family(
    path: Option<&Path>,
    root: Option<&Path>,
    family: &str,
) -> Result<Option<PathBuf>, CandidateReason> {
    let mut current = path;
    while let Some(directory) = current {
        if let Some(root) = root {
            if !directory.starts_with(root) {
                return Ok(None);
            }
        }
        match marker_in_directory(directory, family)? {
            MarkerMatch::Found(marker) => return Ok(Some(marker)),
            MarkerMatch::Ambiguous => return Ok(None),
            MarkerMatch::None => {}
        }
        if root == Some(directory) {
            break;
        }
        current = directory.parent();
    }
    Ok(None)
}

enum MarkerMatch {
    Found(PathBuf),
    Ambiguous,
    None,
}

fn marker_in_directory(directory: &Path, family: &str) -> Result<MarkerMatch, CandidateReason> {
    match family {
        CARGO_FAMILY => marker_file(directory, "Cargo.toml"),
        NODE_FAMILY => marker_file(directory, "package.json"),
        PYTHON_FAMILY => {
            for name in ["pyproject.toml", "setup.py", "setup.cfg"] {
                if let MarkerMatch::Found(marker) = marker_file(directory, name)? {
                    return Ok(MarkerMatch::Found(marker));
                }
            }
            Ok(MarkerMatch::None)
        }
        DOTNET_FAMILY => dotnet_marker(directory),
        CMAKE_FAMILY => marker_file(directory, "CMakeLists.txt"),
        CMAKE_OR_MESON_FAMILY => {
            let cmake = marker_file(directory, "CMakeLists.txt")?;
            let meson = marker_file(directory, "meson.build")?;
            match (cmake, meson) {
                (MarkerMatch::Found(marker), _) => Ok(MarkerMatch::Found(marker)),
                (MarkerMatch::None, MarkerMatch::Found(marker)) => Ok(MarkerMatch::Found(marker)),
                (MarkerMatch::None, MarkerMatch::None) => Ok(MarkerMatch::None),
                (MarkerMatch::Ambiguous, _) | (_, MarkerMatch::Ambiguous) => {
                    Ok(MarkerMatch::Ambiguous)
                }
            }
        }
        COMPOSER_FAMILY => marker_file(directory, "composer.json"),
        GRADLE_FAMILY => {
            for name in [
                "settings.gradle",
                "settings.gradle.kts",
                "build.gradle",
                "build.gradle.kts",
            ] {
                if let MarkerMatch::Found(marker) = marker_file(directory, name)? {
                    return Ok(MarkerMatch::Found(marker));
                }
            }
            Ok(MarkerMatch::None)
        }
        TERRAGRUNT_FAMILY => marker_file(directory, "terragrunt.hcl"),
        DART_FAMILY => marker_file(directory, "pubspec.yaml"),
        ZIG_FAMILY => marker_file(directory, "build.zig"),
        SWIFT_FAMILY => marker_file(directory, "Package.swift"),
        NODE_OR_PYTHON_FAMILY => {
            let node = marker_in_directory(directory, NODE_FAMILY)?;
            let python = marker_in_directory(directory, PYTHON_FAMILY)?;
            match (node, python) {
                // A same-directory Node marker is the stable identity choice.
                (MarkerMatch::Found(marker), MarkerMatch::Found(_)) => {
                    Ok(MarkerMatch::Found(marker))
                }
                (MarkerMatch::Found(marker), MarkerMatch::None)
                | (MarkerMatch::None, MarkerMatch::Found(marker)) => Ok(MarkerMatch::Found(marker)),
                (MarkerMatch::None, MarkerMatch::None) => Ok(MarkerMatch::None),
                (MarkerMatch::Ambiguous, _) | (_, MarkerMatch::Ambiguous) => {
                    Ok(MarkerMatch::Ambiguous)
                }
            }
        }
        _ => Ok(MarkerMatch::None),
    }
}

fn dotnet_marker(directory: &Path) -> Result<MarkerMatch, CandidateReason> {
    let entries = match fs::read_dir(directory) {
        Ok(entries) => entries,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(MarkerMatch::None),
        Err(_) => return Err(CandidateReason::Unreadable),
    };
    let mut markers = Vec::new();
    for entry in entries {
        let entry = match entry {
            Ok(entry) => entry,
            Err(error) if error.kind() == io::ErrorKind::NotFound => continue,
            Err(_) => return Err(CandidateReason::Unreadable),
        };
        let name = entry.file_name();
        if !is_dotnet_marker(name.as_os_str()) {
            continue;
        }
        let path = entry.path();
        match fs::symlink_metadata(&path) {
            Ok(metadata) if metadata.file_type().is_file() => markers.push(path),
            Ok(_) => {}
            Err(error) if error.kind() == io::ErrorKind::NotFound => {}
            Err(_) => return Err(CandidateReason::Unreadable),
        }
    }
    markers.sort();
    match markers.as_slice() {
        [] => Ok(MarkerMatch::None),
        [marker] => Ok(MarkerMatch::Found(marker.clone())),
        _ => Ok(MarkerMatch::Ambiguous),
    }
}

fn is_dotnet_marker(name: &OsStr) -> bool {
    let name = match name.to_str() {
        Some(name) => name,
        None => return false,
    };
    [".csproj", ".fsproj", ".vbproj"]
        .iter()
        .copied()
        .any(|extension| {
            name.strip_suffix(extension)
                .is_some_and(|stem| !stem.is_empty())
        })
}

fn generated_shape_guard(
    path: &Path,
    marker: Option<&Path>,
    boundary: &Path,
    mounts: &MountTable,
) -> Result<bool, CandidateReason> {
    let marker = match marker {
        Some(marker) => marker,
        None => return Ok(false),
    };
    let marker_name = match marker.file_name().and_then(OsStr::to_str) {
        Some(name) => name,
        None => return Ok(false),
    };
    let extension = [".csproj", ".fsproj", ".vbproj"]
        .iter()
        .copied()
        .find(|extension| marker_name.ends_with(*extension));
    let stem = match extension.and_then(|extension| marker_name.strip_suffix(extension)) {
        Some(stem) if !stem.is_empty() => stem,
        _ => return Ok(false),
    };
    let artifact = match path.file_name().and_then(OsStr::to_str) {
        Some("bin") => "bin",
        Some("obj") => "obj",
        _ => return Ok(false),
    };
    let expected = if artifact == "obj" {
        vec![
            "project.assets.json".to_string(),
            format!("{marker_name}.nuget.g.props"),
            format!("{marker_name}.nuget.g.targets"),
        ]
    } else {
        [".dll", ".exe", ".pdb", ".deps.json", ".runtimeconfig.json"]
            .iter()
            .map(|suffix| format!("{stem}{suffix}"))
            .collect()
    };
    let mut found = false;
    scan_generated_shape(path, boundary, mounts, &expected, &mut found)?;
    Ok(found)
}

fn immediate_generated_shape_guard(path: &Path) -> Result<bool, CandidateReason> {
    let mut found = false;
    for name in ["CMakeCache.txt", "build.ninja"] {
        match fs::symlink_metadata(path.join(name)) {
            Ok(metadata) if metadata.file_type().is_file() => found = true,
            Ok(_) => {}
            Err(error) if error.kind() == io::ErrorKind::NotFound => {}
            Err(_) => return Err(CandidateReason::Unreadable),
        }
    }
    Ok(found)
}

fn scan_generated_shape(
    directory: &Path,
    boundary: &Path,
    mounts: &MountTable,
    expected: &[String],
    found: &mut bool,
) -> Result<(), CandidateReason> {
    let before = match fs::symlink_metadata(directory) {
        Ok(metadata) => metadata,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(()),
        Err(_) => return Err(CandidateReason::Unreadable),
    };
    if !before.file_type().is_dir() || before.file_type().is_symlink() {
        return Ok(());
    }
    if mounts.contains_nested_mount(boundary, directory) {
        return Err(CandidateReason::NestedMount);
    }
    let read_dir = match fs::read_dir(directory) {
        Ok(entries) => entries,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(()),
        Err(_) => return Err(CandidateReason::Unreadable),
    };
    let mut entries = Vec::new();
    for entry in read_dir {
        let entry = match entry {
            Ok(entry) => entry,
            Err(error) if error.kind() == io::ErrorKind::NotFound => continue,
            Err(_) => return Err(CandidateReason::Unreadable),
        };
        entries.push(entry);
    }
    entries.sort_by_key(|entry| entry.file_name());
    for entry in entries {
        let name = entry.file_name();
        if VCS_ADMIN_DIRS
            .iter()
            .any(|directory| name.as_os_str() == OsStr::new(directory))
        {
            continue;
        }
        let child = entry.path();
        let child_before = match fs::symlink_metadata(&child) {
            Ok(metadata) => metadata,
            Err(error) if error.kind() == io::ErrorKind::NotFound => continue,
            Err(_) => return Err(CandidateReason::Unreadable),
        };
        if child_before.file_type().is_file()
            && name
                .to_str()
                .is_some_and(|name| expected.iter().any(|item| item.as_str() == name))
        {
            *found = true;
        } else if child_before.file_type().is_dir() && !child_before.file_type().is_symlink() {
            if mounts.contains_nested_mount(boundary, &child) {
                return Err(CandidateReason::NestedMount);
            }
            scan_generated_shape(&child, boundary, mounts, expected, found)?;
        }
        match fs::symlink_metadata(&child) {
            Ok(child_after)
                if FileIdentity::from(&child_before) != FileIdentity::from(&child_after) =>
            {
                return Err(CandidateReason::ChangedDuringScan)
            }
            Ok(_) => {}
            Err(error) if error.kind() == io::ErrorKind::NotFound => {}
            Err(_) => return Err(CandidateReason::Unreadable),
        }
    }
    match fs::symlink_metadata(directory) {
        Ok(after) if FileIdentity::from(&before) != FileIdentity::from(&after) => {
            Err(CandidateReason::ChangedDuringScan)
        }
        Ok(_) => Ok(()),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(()),
        Err(_) => Err(CandidateReason::Unreadable),
    }
}

fn marker_file(directory: &Path, name: &str) -> Result<MarkerMatch, CandidateReason> {
    match fs::symlink_metadata(directory.join(name)) {
        Ok(metadata) if metadata.file_type().is_file() => {
            Ok(MarkerMatch::Found(directory.join(name)))
        }
        Ok(_) => Ok(MarkerMatch::None),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(MarkerMatch::None),
        Err(_) => Err(CandidateReason::Unreadable),
    }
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

    fn marker_project(root: &Path, relative: &str, marker: &str) -> PathBuf {
        let project = root.join(relative);
        fs::create_dir_all(&project).unwrap();
        fs::write(project.join(marker), "fixture").unwrap();
        project
    }

    fn old_dotnet_artifact(
        project: &Path,
        marker: &str,
        artifact: &str,
        evidence: &str,
    ) -> PathBuf {
        let artifact_path = project.join(artifact);
        fs::create_dir_all(artifact_path.join("nested")).unwrap();
        let evidence_path = artifact_path.join("nested").join(evidence);
        fs::write(&evidence_path, "generated").unwrap();
        assert!(Command::new("touch")
            .args(["-d", "2000-01-01", "--"])
            .arg(&evidence_path)
            .arg(artifact_path.join("nested"))
            .arg(&artifact_path)
            .status()
            .unwrap()
            .success());
        assert!(project.join(marker).is_file());
        artifact_path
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
        assert_eq!(discovery.candidates.len(), 2);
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
        assert!(!discovery
            .candidates
            .iter()
            .any(|candidate| candidate.path == root.join("unknown/target")));
        assert!(root.join("unknown/target").exists());
        let _ = fs::remove_dir_all(root);
    }

    #[test]
    fn artifact_family_has_only_the_exact_node_and_python_names() {
        for name in [
            "node_modules",
            ".next",
            ".nuxt",
            ".output",
            ".turbo",
            ".parcel-cache",
            ".angular",
            ".svelte-kit",
            ".astro",
            "coverage",
            ".expo",
        ] {
            assert_eq!(artifact_family(OsStr::new(name)), Some(NODE_FAMILY));
        }
        for name in [
            "venv",
            ".venv",
            ".pytest_cache",
            ".mypy_cache",
            ".tox",
            ".nox",
            "__pycache__",
        ] {
            assert_eq!(artifact_family(OsStr::new(name)), Some(PYTHON_FAMILY));
        }
        assert_eq!(
            artifact_family(OsStr::new("dist")),
            Some(NODE_OR_PYTHON_FAMILY)
        );
        for name in [
            "node-modules",
            "node_modules.bak",
            "pytest_cache",
            "__pycache__.bak",
        ] {
            assert_eq!(artifact_family(OsStr::new(name)), None);
        }
    }

    #[test]
    fn artifact_family_has_exact_composer_gradle_and_terragrunt_names() {
        for (name, family) in [
            ("vendor", COMPOSER_FAMILY),
            (".gradle", GRADLE_FAMILY),
            (".terragrunt-cache", TERRAGRUNT_FAMILY),
        ] {
            assert_eq!(artifact_family(OsStr::new(name)), Some(family));
        }
        for name in ["Vendor", "vendor.bak", ".gradle.bak", "terragrunt-cache"] {
            assert_eq!(artifact_family(OsStr::new(name)), None);
        }
    }

    #[test]
    fn artifact_family_has_exact_dart_zig_and_swift_names() {
        for (name, family) in [
            (".dart_tool", DART_FAMILY),
            (".zig-cache", ZIG_FAMILY),
            ("zig-out", ZIG_FAMILY),
            (".build", SWIFT_FAMILY),
        ] {
            assert_eq!(artifact_family(OsStr::new(name)), Some(family));
        }
        for name in [
            "dart_tool",
            ".dart_tool.bak",
            "zig-cache",
            "zig-out.bak",
            ".Build",
        ] {
            assert_eq!(artifact_family(OsStr::new(name)), None);
        }
    }

    #[test]
    fn artifact_family_has_exact_cmake_and_meson_names() {
        assert_eq!(
            artifact_family(OsStr::new("build")),
            Some(CMAKE_OR_MESON_FAMILY)
        );
        assert_eq!(artifact_family(OsStr::new(".cxx")), Some(CMAKE_FAMILY));
        for name in [
            "Build",
            "build.bak",
            ".cxx.bak",
            "CMakeLists.txt",
            "meson.build",
        ] {
            assert_eq!(artifact_family(OsStr::new(name)), None);
        }
    }

    #[test]
    fn discovery_uses_nearest_cmake_or_meson_marker_and_cmake_only_cxx() {
        let root = temp_root("cmake_meson_ownership");
        let cmake = marker_project(&root, "cmake", "CMakeLists.txt");
        let cmake_build = cmake.join("build");
        let cmake_cxx = cmake.join(".cxx");
        fs::create_dir(&cmake_build).unwrap();
        fs::create_dir(&cmake_cxx).unwrap();

        let nested_meson = marker_project(&cmake, "meson", "meson.build");
        let nested_build = nested_meson.join("build");
        let nested_cxx = nested_meson.join(".cxx");
        fs::create_dir(&nested_build).unwrap();
        fs::create_dir(&nested_cxx).unwrap();

        let meson = marker_project(&root, "meson", "meson.build");
        let meson_build = meson.join("build");
        let meson_cxx = meson.join(".cxx");
        fs::create_dir(&meson_build).unwrap();
        fs::create_dir(&meson_cxx).unwrap();

        let markerless = root.join("markerless");
        let markerless_build = markerless.join("build");
        fs::create_dir_all(&markerless_build).unwrap();
        let near_miss_cmake = marker_project(&root, "near-miss-cmake", "CMakeLists.txt.bak");
        let near_miss_cmake_build = near_miss_cmake.join("build");
        fs::create_dir(&near_miss_cmake_build).unwrap();
        let near_miss_meson = marker_project(&root, "near-miss-meson", "meson.build.bak");
        let near_miss_meson_build = near_miss_meson.join("build");
        fs::create_dir(&near_miss_meson_build).unwrap();

        let discovery = discover(&root);
        let marker = |path: &Path| {
            discovery
                .candidates
                .iter()
                .find(|candidate| candidate.path == path)
                .and_then(|candidate| candidate.project_marker.as_deref())
        };
        assert_eq!(
            marker(&cmake_build),
            Some(cmake.join("CMakeLists.txt").as_path())
        );
        assert_eq!(
            marker(&cmake_cxx),
            Some(cmake.join("CMakeLists.txt").as_path())
        );
        assert_eq!(
            marker(&nested_build),
            Some(nested_meson.join("meson.build").as_path())
        );
        assert_eq!(
            marker(&nested_cxx),
            Some(cmake.join("CMakeLists.txt").as_path())
        );
        assert_eq!(
            marker(&meson_build),
            Some(meson.join("meson.build").as_path())
        );
        assert_eq!(marker(&meson_cxx), None);
        assert_eq!(marker(&markerless_build), None);
        assert_eq!(marker(&near_miss_cmake_build), None);
        assert_eq!(marker(&near_miss_meson_build), None);
        assert!(!discovery
            .candidates
            .iter()
            .any(|candidate| candidate.path == meson_cxx));

        let _ = fs::remove_dir_all(root);
    }

    #[test]
    fn build_guard_requires_exact_immediate_generated_evidence() {
        for (label, marker_name, evidence, nested) in [
            (
                "cmake-cache",
                "CMakeLists.txt",
                Some("CMakeCache.txt"),
                false,
            ),
            ("meson-ninja", "meson.build", Some("build.ninja"), false),
            ("meson-missing", "meson.build", None, false),
            (
                "nested-cmake-cache",
                "CMakeLists.txt",
                Some("CMakeCache.txt"),
                true,
            ),
            ("missing", "CMakeLists.txt", None, false),
        ] {
            let root = temp_root(&format!("build_guard_{label}"));
            let project = marker_project(&root, "project", marker_name);
            let build = project.join("build");
            fs::create_dir(&build).unwrap();
            if let Some(evidence) = evidence {
                let evidence_path = if nested {
                    let nested_dir = build.join("nested");
                    fs::create_dir(&nested_dir).unwrap();
                    nested_dir.join(evidence)
                } else {
                    build.join(evidence)
                };
                fs::write(evidence_path, "generated").unwrap();
            }

            let report = run_at(&ProjectsConfig::new(&root, 7, true), stale_now()).unwrap();
            let candidate = report
                .candidates
                .iter()
                .find(|candidate| candidate.path == "project/build")
                .unwrap();
            if nested {
                assert_eq!(candidate.status, CandidateStatus::Skipped, "{label}");
                assert_eq!(
                    candidate.reason,
                    Some(CandidateReason::ArtifactGuardFailed),
                    "{label}"
                );
            } else if evidence.is_some() {
                assert_eq!(candidate.status, CandidateStatus::WouldRemove, "{label}");
                assert_eq!(candidate.reason, None, "{label}");
            } else {
                assert_eq!(candidate.status, CandidateStatus::Skipped, "{label}");
                assert_eq!(
                    candidate.reason,
                    Some(CandidateReason::ArtifactGuardFailed),
                    "{label}"
                );
            }
            assert!(build.exists());
            let _ = fs::remove_dir_all(root);
        }
    }

    #[test]
    fn build_guard_uncertainty_is_reported_and_preserved() {
        use std::os::unix::fs::PermissionsExt;

        if current_uid() == Some(0) {
            return;
        }
        let root = temp_root("build_guard_uncertainty");
        let project = marker_project(&root, "project", "CMakeLists.txt");
        let build = project.join("build");
        fs::create_dir(&build).unwrap();
        fs::set_permissions(&build, fs::Permissions::from_mode(0o000)).unwrap();

        let result = run_at(&ProjectsConfig::new(&root, 7, true), stale_now());
        fs::set_permissions(&build, fs::Permissions::from_mode(0o755)).unwrap();
        let report = result.unwrap();
        let candidate = report
            .candidates
            .iter()
            .find(|candidate| candidate.path == "project/build")
            .unwrap();
        assert_eq!(candidate.status, CandidateStatus::Skipped);
        assert_eq!(candidate.reason, Some(CandidateReason::Unreadable));
        assert_eq!(report.status, ProjectStatus::Incomplete);
        assert!(report.warnings.iter().any(|warning| {
            warning.path == "project/build" && warning.reason == CandidateReason::Unreadable
        }));
        assert!(build.exists());
        let _ = fs::remove_dir_all(root);
    }

    #[test]
    fn build_generated_shape_is_revalidated_before_action() {
        let root = temp_root("build_guard_revalidation");
        let project = marker_project(&root, "project", "CMakeLists.txt");
        let build = project.join("build");
        let evidence = build.join("CMakeCache.txt");
        fs::create_dir(&build).unwrap();
        fs::write(&evidence, "generated").unwrap();
        let now = stale_now();
        let mounts = MountTable::load();
        let discovered = discover_with(&root, &mounts).candidates.pop().unwrap();
        let mut warnings = Vec::new();
        let mut candidate = evaluate_candidate(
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

        fs::remove_file(evidence).unwrap();
        assert!(Command::new("touch")
            .args(["-d", "2000-01-01", "--"])
            .arg(&build)
            .status()
            .unwrap()
            .success());
        candidate.identity = Some(FileIdentity::from(&fs::symlink_metadata(&build).unwrap()));

        assert!(matches!(
            revalidate_candidate(
                &candidate,
                &root,
                now,
                Duration::from_secs(7 * SECONDS_PER_DAY),
                current_uid(),
            ),
            Revalidation::Skipped(CandidateReason::ArtifactGuardFailed, false)
        ));
        let _ = fs::remove_dir_all(root);
    }

    #[test]
    fn artifact_family_has_exact_dotnet_names() {
        assert_eq!(artifact_family(OsStr::new("bin")), Some(DOTNET_FAMILY));
        assert_eq!(artifact_family(OsStr::new("obj")), Some(DOTNET_FAMILY));
        for name in ["Bin", "obj.bak", "bin-old"] {
            assert_eq!(artifact_family(OsStr::new(name)), None);
        }
    }

    #[test]
    fn discovery_supports_dotnet_markers_and_excludes_solution_files() {
        let root = temp_root("dotnet_discovery");
        let cases = [
            ("csharp", "App.csproj"),
            ("fsharp", "Lib.fsproj"),
            ("visual-basic", "Legacy.vbproj"),
        ];
        for (relative, marker) in cases.iter().copied() {
            let project = marker_project(&root, relative, marker);
            fs::create_dir(project.join("bin")).unwrap();
            fs::create_dir(project.join("obj")).unwrap();
        }
        let solution = marker_project(&root, "solution", "App.sln");
        fs::create_dir(solution.join("bin")).unwrap();
        fs::create_dir(solution.join("obj")).unwrap();
        let markerless = root.join("markerless");
        fs::create_dir_all(markerless.join("bin")).unwrap();
        fs::create_dir_all(markerless.join("obj")).unwrap();
        let near_miss = marker_project(&root, "near-miss", "App.csproj.bak");
        fs::create_dir(near_miss.join("bin")).unwrap();
        fs::create_dir(near_miss.join("obj")).unwrap();

        let discovery = discover(&root);
        for (relative, marker) in cases.iter().copied() {
            let project = root.join(relative);
            for artifact in ["bin", "obj"] {
                let candidate = discovery
                    .candidates
                    .iter()
                    .find(|candidate| candidate.path == project.join(artifact))
                    .unwrap_or_else(|| panic!("missing {relative}/{artifact}"));
                assert_eq!(candidate.family, DOTNET_FAMILY);
                assert_eq!(candidate.project_marker, Some(project.join(marker)));
            }
        }
        for project in [solution, markerless, near_miss] {
            for artifact in ["bin", "obj"] {
                assert!(!discovery
                    .candidates
                    .iter()
                    .any(|candidate| candidate.path == project.join(artifact)));
                assert!(project.join(artifact).exists());
            }
        }
        let _ = fs::remove_dir_all(root);
    }

    #[test]
    fn dotnet_generated_shape_matrix_requires_exact_marker_stems_and_extensions() {
        for (label, marker, artifact, evidence, valid) in [
            ("csproj-bin-dll", "App.csproj", "bin", "App.dll", true),
            ("csproj-bin-exe", "App.csproj", "bin", "App.exe", true),
            ("csproj-bin-pdb", "App.csproj", "bin", "App.pdb", true),
            (
                "csproj-bin-deps",
                "App.csproj",
                "bin",
                "App.deps.json",
                true,
            ),
            (
                "csproj-bin-runtime",
                "App.csproj",
                "bin",
                "App.runtimeconfig.json",
                true,
            ),
            (
                "fsproj-obj-assets",
                "Lib.fsproj",
                "obj",
                "project.assets.json",
                true,
            ),
            (
                "vbproj-obj-targets",
                "Legacy.vbproj",
                "obj",
                "Legacy.vbproj.nuget.g.targets",
                true,
            ),
            (
                "fsproj-obj-props",
                "Lib.fsproj",
                "obj",
                "Lib.fsproj.nuget.g.props",
                true,
            ),
            (
                "fsproj-obj-targets",
                "Lib.fsproj",
                "obj",
                "Lib.fsproj.nuget.g.targets",
                true,
            ),
            (
                "csproj-obj-props",
                "App.csproj",
                "obj",
                "App.csproj.nuget.g.props",
                true,
            ),
            (
                "csproj-obj-targets",
                "App.csproj",
                "obj",
                "App.csproj.nuget.g.targets",
                true,
            ),
            (
                "vbproj-obj-props",
                "Legacy.vbproj",
                "obj",
                "Legacy.vbproj.nuget.g.props",
                true,
            ),
            ("wrong-bin-stem", "App.csproj", "bin", "Other.dll", false),
            ("wrong-bin-suffix", "App.csproj", "bin", "App.json", false),
            (
                "wrong-obj-stem",
                "App.csproj",
                "obj",
                "Other.csproj.nuget.g.props",
                false,
            ),
            (
                "wrong-obj-extension",
                "App.csproj",
                "obj",
                "App.fsproj.nuget.g.props",
                false,
            ),
            (
                "wrong-obj-suffix",
                "App.csproj",
                "obj",
                "App.csproj.nuget.g.props.bak",
                false,
            ),
        ] {
            let root = temp_root(&format!("dotnet_shape_{label}"));
            let project = marker_project(&root, "project", marker);
            let artifact_path = old_dotnet_artifact(&project, marker, artifact, evidence);
            let report = run_at(&ProjectsConfig::new(&root, 7, true), stale_now()).unwrap();
            let candidate = report
                .candidates
                .iter()
                .find(|candidate| candidate.path == format!("project/{artifact}"))
                .unwrap();
            if valid {
                assert_eq!(candidate.status, CandidateStatus::WouldRemove, "{label}");
                assert_eq!(candidate.reason, None, "{label}");
            } else {
                assert_eq!(candidate.status, CandidateStatus::Skipped, "{label}");
                assert_eq!(
                    candidate.reason,
                    Some(CandidateReason::ArtifactGuardFailed),
                    "{label}"
                );
            }
            assert!(artifact_path.exists());
            let _ = fs::remove_dir_all(root);
        }
    }

    #[test]
    fn dotnet_nested_markers_own_artifacts_and_markerless_paths_are_pruned() {
        let root = temp_root("dotnet_nested_ownership");
        let outer = marker_project(&root, "outer", "App.csproj");
        let outer_bin = old_dotnet_artifact(&outer, "App.csproj", "bin", "App.dll");
        let nested = marker_project(&outer, "nested", "Lib.fsproj");
        let nested_obj = old_dotnet_artifact(&nested, "Lib.fsproj", "obj", "project.assets.json");
        let markerless = root.join("markerless");
        let markerless_bin = markerless.join("bin");
        fs::create_dir_all(&markerless_bin).unwrap();

        let discovery = discover(&root);
        assert_eq!(
            discovery
                .candidates
                .iter()
                .find(|candidate| candidate.path == outer_bin)
                .and_then(|candidate| candidate.project_marker.as_deref()),
            Some(outer.join("App.csproj").as_path())
        );
        assert_eq!(
            discovery
                .candidates
                .iter()
                .find(|candidate| candidate.path == nested_obj)
                .and_then(|candidate| candidate.project_marker.as_deref()),
            Some(nested.join("Lib.fsproj").as_path())
        );

        let report = run_at(&ProjectsConfig::new(&root, 7, true), stale_now()).unwrap();
        assert!(!report
            .candidates
            .iter()
            .any(|candidate| candidate.path == "markerless/bin"));
        assert_eq!(report.status, ProjectStatus::Ok);
        assert!(outer_bin.exists() && nested_obj.exists() && markerless_bin.exists());
        let _ = fs::remove_dir_all(root);
    }

    #[test]
    fn discovery_supports_exact_composer_gradle_and_terragrunt_markers() {
        let root = temp_root("composer_gradle_terragrunt_families");
        let cases = [
            ("composer", "composer.json", "vendor", COMPOSER_FAMILY),
            (
                "gradle-settings",
                "settings.gradle",
                ".gradle",
                GRADLE_FAMILY,
            ),
            (
                "gradle-settings-kts",
                "settings.gradle.kts",
                ".gradle",
                GRADLE_FAMILY,
            ),
            ("gradle-build", "build.gradle", ".gradle", GRADLE_FAMILY),
            (
                "gradle-build-kts",
                "build.gradle.kts",
                ".gradle",
                GRADLE_FAMILY,
            ),
            (
                "terragrunt",
                "terragrunt.hcl",
                ".terragrunt-cache",
                TERRAGRUNT_FAMILY,
            ),
        ];
        for (relative, marker, artifact, family) in cases {
            let project = marker_project(&root, relative, marker);
            fs::create_dir(project.join(artifact)).unwrap();
            let candidate = discover(&root)
                .candidates
                .into_iter()
                .find(|candidate| candidate.path == project.join(artifact))
                .unwrap_or_else(|| panic!("missing candidate {relative}/{artifact}"));
            assert_eq!(candidate.family, family);
            assert_eq!(candidate.project_marker, Some(project.join(marker)));
        }

        let unowned_vendor = root.join("unowned/vendor");
        fs::create_dir_all(&unowned_vendor).unwrap();
        let discovery = discover(&root);
        assert!(!discovery
            .candidates
            .iter()
            .any(|candidate| candidate.path == unowned_vendor));

        let report = run_at(&ProjectsConfig::new(&root, 7, true), stale_now()).unwrap();
        assert!(!report
            .candidates
            .iter()
            .any(|candidate| candidate.path == "unowned/vendor"));
        assert!(unowned_vendor.exists());
        let _ = fs::remove_dir_all(root);
    }

    #[test]
    fn discovery_uses_nearest_marker_for_nested_mixed_new_families() {
        let root = temp_root("nested_mixed_new_families");
        let composer = marker_project(&root, "workspace", "composer.json");
        fs::create_dir(composer.join("vendor")).unwrap();
        let gradle = marker_project(&composer, "gradle", "build.gradle.kts");
        fs::create_dir(gradle.join(".gradle")).unwrap();
        let terragrunt = marker_project(&gradle, "terragrunt", "terragrunt.hcl");
        fs::create_dir(terragrunt.join(".terragrunt-cache")).unwrap();
        let nested_composer = marker_project(&gradle, "composer", "composer.json");
        fs::create_dir(nested_composer.join("vendor")).unwrap();

        let discovery = discover(&root);
        let marker = |path: &Path| {
            discovery
                .candidates
                .iter()
                .find(|candidate| candidate.path == path)
                .and_then(|candidate| candidate.project_marker.as_deref())
        };
        assert_eq!(
            marker(&composer.join("vendor")),
            Some(composer.join("composer.json").as_path())
        );
        assert_eq!(
            marker(&gradle.join(".gradle")),
            Some(gradle.join("build.gradle.kts").as_path())
        );
        assert_eq!(
            marker(&terragrunt.join(".terragrunt-cache")),
            Some(terragrunt.join("terragrunt.hcl").as_path())
        );
        assert_eq!(
            marker(&nested_composer.join("vendor")),
            Some(nested_composer.join("composer.json").as_path())
        );
        let _ = fs::remove_dir_all(root);
    }

    #[test]
    fn discovery_supports_exact_node_python_markers_and_artifacts() {
        let root = temp_root("node_python_families");
        let node = marker_project(&root, "node", "package.json");
        let node_artifacts = [
            "node_modules",
            "dist",
            ".next",
            ".nuxt",
            ".output",
            ".turbo",
            ".parcel-cache",
            ".angular",
            ".svelte-kit",
            ".astro",
            "coverage",
            ".expo",
        ];
        for artifact in node_artifacts.iter().copied() {
            fs::create_dir(node.join(artifact)).unwrap();
        }

        let python_artifacts = [
            "venv",
            ".venv",
            ".pytest_cache",
            ".mypy_cache",
            ".tox",
            ".nox",
            "__pycache__",
            "dist",
        ];
        let python_projects: Vec<_> = ["pyproject.toml", "setup.py", "setup.cfg"]
            .into_iter()
            .enumerate()
            .map(|(index, marker)| {
                (
                    marker_project(&root, &format!("python-{index}"), marker),
                    marker,
                )
            })
            .collect();
        for (project, _) in &python_projects {
            for artifact in python_artifacts.iter().copied() {
                fs::create_dir(project.join(artifact)).unwrap();
            }
        }

        let discovery = discover(&root);
        for artifact in node_artifacts.iter().copied() {
            let candidate = discovery
                .candidates
                .iter()
                .find(|candidate| candidate.path == node.join(artifact))
                .unwrap_or_else(|| panic!("missing Node candidate {artifact}"));
            assert_eq!(
                candidate.project_marker.as_deref(),
                Some(node.join("package.json").as_path())
            );
        }
        for (project, marker) in &python_projects {
            for artifact in python_artifacts.iter().copied() {
                let candidate = discovery
                    .candidates
                    .iter()
                    .find(|candidate| candidate.path == project.join(artifact))
                    .unwrap_or_else(|| panic!("missing Python candidate {artifact}"));
                assert_eq!(
                    candidate.project_marker.as_deref(),
                    Some(project.join(marker).as_path())
                );
            }
        }
        let _ = fs::remove_dir_all(root);
    }

    #[test]
    fn discovery_supports_exact_dart_zig_and_swift_markers_and_artifacts() {
        let root = temp_root("dart_zig_swift_families");
        for (relative, marker, family, artifact) in [
            ("dart", "pubspec.yaml", DART_FAMILY, ".dart_tool"),
            ("zig-cache-project", "build.zig", ZIG_FAMILY, ".zig-cache"),
            ("zig-out-project", "build.zig", ZIG_FAMILY, "zig-out"),
            ("swift", "Package.swift", SWIFT_FAMILY, ".build"),
        ] {
            let project = marker_project(&root, relative, marker);
            fs::create_dir(project.join(artifact)).unwrap();

            let discovery = discover(&root);
            let candidate_path = project.join(artifact);
            let candidate = discovery
                .candidates
                .iter()
                .find(|candidate| candidate.path == candidate_path)
                .unwrap_or_else(|| panic!("missing candidate {relative}/{artifact}"));
            assert_eq!(candidate.family, family);
            assert_eq!(candidate.project_marker, Some(project.join(marker)));
        }
        let _ = fs::remove_dir_all(root);
    }

    #[test]
    fn discovery_preserves_markerless_artifacts_and_uses_nearest_mixed_ownership() {
        let root = temp_root("nested_mixed_dart_zig_swift");
        let outer_dart = marker_project(&root, "outer", "pubspec.yaml");
        let outer_dart_tool = outer_dart.join(".dart_tool");
        fs::create_dir(&outer_dart_tool).unwrap();
        let outer_build = outer_dart.join(".build");
        fs::create_dir(&outer_build).unwrap();

        let nested_dart = marker_project(&outer_dart, "nested", "pubspec.yaml");
        let nested_dart_tool = nested_dart.join(".dart_tool");
        fs::create_dir(&nested_dart_tool).unwrap();
        let nested_zig = marker_project(&nested_dart, "zig", "build.zig");
        let nested_zig_cache = nested_zig.join(".zig-cache");
        let nested_zig_out = nested_zig.join("zig-out");
        fs::create_dir(&nested_zig_cache).unwrap();
        fs::create_dir(&nested_zig_out).unwrap();
        let nested_swift = marker_project(&nested_zig, "swift", "Package.swift");
        let nested_swift_build = nested_swift.join(".build");
        fs::create_dir(&nested_swift_build).unwrap();

        let unowned = root.join("unowned");
        for artifact in [".dart_tool", ".zig-cache", "zig-out", ".build"] {
            fs::create_dir_all(unowned.join(artifact)).unwrap();
        }

        let discovery = discover(&root);
        let marker = |path: &Path| {
            discovery
                .candidates
                .iter()
                .find(|candidate| candidate.path == path)
                .and_then(|candidate| candidate.project_marker.as_deref())
        };
        assert_eq!(
            marker(&outer_dart_tool),
            Some(outer_dart.join("pubspec.yaml").as_path())
        );
        assert_eq!(marker(&outer_build), None);
        assert_eq!(
            marker(&nested_dart_tool),
            Some(nested_dart.join("pubspec.yaml").as_path())
        );
        assert_eq!(
            marker(&nested_zig_cache),
            Some(nested_zig.join("build.zig").as_path())
        );
        assert_eq!(
            marker(&nested_zig_out),
            Some(nested_zig.join("build.zig").as_path())
        );
        assert_eq!(
            marker(&nested_swift_build),
            Some(nested_swift.join("Package.swift").as_path())
        );
        for artifact in [".dart_tool", ".zig-cache", "zig-out", ".build"] {
            assert_eq!(marker(&unowned.join(artifact)), None);
        }

        let report = run_at(&ProjectsConfig::new(&root, 7, true), stale_now()).unwrap();
        for path in [
            "outer/.build",
            "unowned/.dart_tool",
            "unowned/.zig-cache",
            "unowned/zig-out",
            "unowned/.build",
        ] {
            assert!(
                !report
                    .candidates
                    .iter()
                    .any(|candidate| candidate.path == path),
                "unexpected candidate {path}"
            );
            assert!(root.join(path).exists());
        }
        assert_eq!(
            report
                .candidates
                .iter()
                .find(|candidate| candidate.path == "outer/nested/zig/swift/.build")
                .map(|candidate| candidate.status),
            Some(CandidateStatus::WouldRemove)
        );
        let _ = fs::remove_dir_all(root);
    }

    #[test]
    fn new_family_git_check_failures_preserve_candidates() {
        let root = temp_root("new_family_git_failure");
        for (relative, marker, artifact) in [
            ("dart", "pubspec.yaml", ".dart_tool"),
            ("zig-cache", "build.zig", ".zig-cache"),
            ("zig-out-project", "build.zig", "zig-out"),
            ("swift", "Package.swift", ".build"),
        ] {
            let project = marker_project(&root, relative, marker);
            let artifact = project.join(artifact);
            fs::create_dir(&artifact).unwrap();
            fs::create_dir(artifact.join(".git")).unwrap();
        }

        let report = run_at(&ProjectsConfig::new(&root, 7, true), stale_now()).unwrap();
        assert_eq!(report.status, ProjectStatus::Incomplete);
        assert_eq!(report.candidates.len(), 4);
        for candidate in &report.candidates {
            assert_eq!(candidate.status, CandidateStatus::Skipped);
            assert_eq!(candidate.reason, Some(CandidateReason::GitCheckFailed));
            assert!(candidate.path_abs.exists());
        }
        let _ = fs::remove_dir_all(root);
    }

    #[test]
    fn report_preserves_sorted_discovery_order() {
        let root = temp_root("discovery_order");
        let python = marker_project(&root, "a-python", "setup.cfg");
        for artifact in [".pytest_cache", "venv"] {
            fs::create_dir(python.join(artifact)).unwrap();
        }
        let node = marker_project(&root, "z-node", "package.json");
        for artifact in ["node_modules", "dist", ".next"] {
            fs::create_dir(node.join(artifact)).unwrap();
        }

        let expected = vec![
            "a-python/.pytest_cache".to_string(),
            "a-python/venv".to_string(),
            "z-node/.next".to_string(),
            "z-node/dist".to_string(),
            "z-node/node_modules".to_string(),
        ];
        let discovery = discover(&root);
        let discovery_paths = discovery
            .candidates
            .iter()
            .map(|candidate| relative_path(&root, &candidate.path))
            .collect::<Vec<_>>();
        assert_eq!(discovery_paths, expected);

        let report = run_at(&ProjectsConfig::new(&root, 7, true), stale_now()).unwrap();
        let report_paths = report
            .candidates
            .iter()
            .map(|candidate| candidate.path.clone())
            .collect::<Vec<_>>();
        assert_eq!(report_paths, expected);
        let _ = fs::remove_dir_all(root);
    }

    #[test]
    fn discovery_uses_nearest_family_marker_for_nested_mixed_projects_and_dist() {
        let root = temp_root("mixed_node_python");
        let outer_node = marker_project(&root, "outer", "package.json");
        fs::create_dir(outer_node.join("dist")).unwrap();
        fs::create_dir(outer_node.join("node_modules")).unwrap();

        let nested_python = marker_project(&outer_node, "python", "setup.py");
        fs::create_dir(nested_python.join("dist")).unwrap();
        fs::create_dir(nested_python.join(".venv")).unwrap();

        let nested_node = marker_project(&nested_python, "node", "package.json");
        fs::create_dir(nested_node.join("dist")).unwrap();
        fs::create_dir(nested_node.join(".next")).unwrap();

        let unowned_dist = root.join("dist");
        fs::create_dir(&unowned_dist).unwrap();

        let discovery = discover(&root);
        let marker = |path: &Path| {
            discovery
                .candidates
                .iter()
                .find(|candidate| candidate.path == path)
                .and_then(|candidate| candidate.project_marker.as_deref())
        };
        assert_eq!(
            marker(&outer_node.join("dist")),
            Some(outer_node.join("package.json").as_path())
        );
        assert_eq!(
            marker(&nested_python.join("dist")),
            Some(nested_python.join("setup.py").as_path())
        );
        assert_eq!(
            marker(&nested_node.join("dist")),
            Some(nested_node.join("package.json").as_path())
        );
        assert_eq!(marker(&unowned_dist), None);
        assert_eq!(
            discovery
                .candidates
                .iter()
                .filter(|candidate| candidate.path == unowned_dist)
                .count(),
            0
        );
        let report = run_at(&ProjectsConfig::new(&root, 7, true), stale_now()).unwrap();
        assert!(!report
            .candidates
            .iter()
            .any(|candidate| candidate.path == "dist"));
        assert!(unowned_dist.exists());
        let _ = fs::remove_dir_all(root);
    }

    #[test]
    fn dist_with_both_markers_uses_node_marker_for_identity_and_revalidation() {
        let root = temp_root("shared_dist");
        let _outer = marker_project(&root, "outer", "package.json");
        let project = marker_project(&root, "outer/project", "package.json");
        let node_marker = project.join("package.json");
        fs::write(project.join("setup.cfg"), "fixture").unwrap();
        let dist = project.join("dist");
        fs::create_dir(&dist).unwrap();

        let discovery = discover(&root);
        assert_eq!(
            discovery
                .candidates
                .iter()
                .find(|candidate| candidate.path == dist)
                .and_then(|candidate| candidate.project_marker.as_deref()),
            Some(node_marker.as_path())
        );
        let report = run_at(&ProjectsConfig::new(&root, 7, true), stale_now()).unwrap();
        assert_eq!(report.candidates.len(), 1);
        assert_eq!(report.candidates[0].path, "outer/project/dist");
        assert_eq!(report.candidates[0].status, CandidateStatus::WouldRemove);
        assert_eq!(report.candidates[0].reason, None);
        assert!(dist.exists());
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
    fn marker_lookup_uncertainty_is_not_hidden_by_a_symlink_exclusion() {
        let root = temp_root("uncertain_link_marker");
        let outside = temp_root("uncertain_link_target");
        let link = root.join("target");
        std::os::unix::fs::symlink(&outside, &link).unwrap();
        let mut warnings = Vec::new();
        let candidate = evaluate_candidate(
            DiscoveredCandidate {
                path: link.clone(),
                project_marker: None,
                family: CARGO_FAMILY,
                marker_error: Some(CandidateReason::Unreadable),
            },
            &root,
            7,
            Duration::from_secs(7 * 86400),
            SystemTime::now(),
            current_uid(),
            &MountTable::load(),
            &mut warnings,
        );
        assert_eq!(candidate.status, CandidateStatus::Skipped);
        assert_eq!(candidate.reason, Some(CandidateReason::Unreadable));
        assert_eq!(warnings.len(), 1);
        assert_eq!(warnings[0].path, "target");
        assert!(link.is_symlink() && outside.exists());
        fs::remove_dir_all(root).unwrap();
        fs::remove_dir_all(outside).unwrap();
    }

    #[test]
    fn discovery_exclusions_do_not_hide_activity_inside_a_candidate() {
        let root = temp_root("complete_activity");
        let project = cargo_project(&root, "app");
        let target = project.join("target");
        let now = SystemTime::now();
        let future = now + Duration::from_secs(86400);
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
            fs::File::open(path).unwrap().set_modified(future).unwrap();
        }
        let activity = assess_activity(&target);
        assert!(
            matches!(activity, FsState::Present(Activity { latest, bytes: 30 }) if latest == future)
        );
        let report = run_at(&ProjectsConfig::new(&root, 7, true), now).unwrap();
        assert_eq!(report.candidates.len(), 1);
        assert_eq!(report.candidates[0].status, CandidateStatus::Recent);
        assert!(target.join(".cache/recent").exists());
        fs::remove_dir_all(root).unwrap();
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
    fn git_check_treats_magic_and_punctuation_leading_paths_as_literal() {
        let root = temp_root("git_literal_pathspec");
        let magic_project = cargo_project(&root, ":(top)app");
        let tracked = magic_project.join("target");
        fs::create_dir(&tracked).unwrap();
        fs::write(tracked.join("tracked.bin"), "tracked").unwrap();

        let punctuation_project = cargo_project(&root, "!app");
        let untracked = punctuation_project.join("target");
        fs::create_dir(&untracked).unwrap();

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
            .arg("--literal-pathspecs")
            .args(["add", ":(top)app/target/tracked.bin"])
            .status()
            .unwrap()
            .success());

        assert_eq!(
            git_eligibility(&tracked),
            FsState::Present(GitEligibility::Tracked)
        );
        assert_eq!(
            git_eligibility(&untracked),
            FsState::Present(GitEligibility::Untracked)
        );
        let _ = fs::remove_dir_all(root);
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
    fn family_marker_changes_are_rejected_during_final_revalidation() {
        for (label, marker, artifact, replacement_marker) in [
            ("node", "package.json", "node_modules", None),
            ("python", "pyproject.toml", ".venv", Some("setup.cfg")),
        ] {
            let root = temp_root(&format!("marker_revalidation_{label}"));
            let project = marker_project(&root, "project", marker);
            let artifact_path = project.join(artifact);
            fs::create_dir(&artifact_path).unwrap();
            let now = stale_now();
            let mounts = MountTable::load();
            let discovered = discover_with(&root, &mounts)
                .candidates
                .into_iter()
                .find(|candidate| candidate.path == artifact_path)
                .unwrap();
            let mut warnings = Vec::new();
            let mut candidate = evaluate_candidate(
                discovered,
                &root,
                7,
                Duration::from_secs(7 * SECONDS_PER_DAY),
                now,
                current_uid(),
                &mounts,
                &mut warnings,
            );
            assert!(candidate.eligible, "{label} candidate should be eligible");

            fs::remove_file(project.join(marker)).unwrap();
            if let Some(replacement_marker) = replacement_marker {
                fs::write(project.join(replacement_marker), "fixture").unwrap();
            }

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

            candidate.parent_identity = Some(FileIdentity::from(
                &fs::symlink_metadata(&candidate.parent_abs).unwrap(),
            ));
            assert!(matches!(
                revalidate_candidate(
                    &candidate,
                    &root,
                    now,
                    Duration::from_secs(7 * SECONDS_PER_DAY),
                    current_uid(),
                ),
                Revalidation::Skipped(CandidateReason::ArtifactGuardFailed, false)
            ));
            let _ = fs::remove_dir_all(root);
        }
    }

    #[test]
    fn dotnet_generated_shape_is_revalidated_before_action() {
        let root = temp_root("dotnet_guard_revalidation");
        let project = marker_project(&root, "project", "App.csproj");
        let bin = old_dotnet_artifact(&project, "App.csproj", "bin", "App.dll");
        let evidence = bin.join("nested/App.dll");
        let now = stale_now();
        let mounts = MountTable::load();
        let discovered = discover_with(&root, &mounts).candidates.pop().unwrap();
        let mut warnings = Vec::new();
        let mut candidate = evaluate_candidate(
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

        fs::remove_file(evidence).unwrap();
        assert!(Command::new("touch")
            .args(["-d", "2000-01-01", "--"])
            .arg(bin.join("nested"))
            .arg(&bin)
            .status()
            .unwrap()
            .success());
        candidate.identity = Some(FileIdentity::from(&fs::symlink_metadata(&bin).unwrap()));

        assert!(matches!(
            revalidate_candidate(
                &candidate,
                &root,
                now,
                Duration::from_secs(7 * SECONDS_PER_DAY),
                current_uid(),
            ),
            Revalidation::Skipped(CandidateReason::ArtifactGuardFailed, false)
        ));
        let _ = fs::remove_dir_all(root);
    }

    #[test]
    fn dotnet_guard_traversal_uncertainty_is_reported() {
        use std::os::unix::fs::PermissionsExt;

        if current_uid() == Some(0) {
            return;
        }
        let root = temp_root("dotnet_guard_uncertainty");
        let project = marker_project(&root, "project", "App.csproj");
        let obj = project.join("obj");
        fs::create_dir_all(obj.join("unreadable")).unwrap();
        fs::write(obj.join("App.csproj.nuget.g.props"), "generated").unwrap();
        fs::set_permissions(obj.join("unreadable"), fs::Permissions::from_mode(0o000)).unwrap();

        let report = run_at(&ProjectsConfig::new(&root, 7, true), stale_now()).unwrap();
        let candidate = report
            .candidates
            .iter()
            .find(|candidate| candidate.path == "project/obj")
            .unwrap();
        assert_eq!(candidate.status, CandidateStatus::Skipped);
        assert_eq!(candidate.reason, Some(CandidateReason::Unreadable));
        assert_eq!(report.status, ProjectStatus::Incomplete);

        fs::set_permissions(obj.join("unreadable"), fs::Permissions::from_mode(0o755)).unwrap();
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
            run_at(&ProjectsConfig::new(&root, 0, true), SystemTime::now()),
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

    #[test]
    fn merged_linked_worktree_artifacts_are_removable_before_the_age_threshold() {
        let root = temp_root("merged_worktree");
        let repo = root.join("repo");
        fs::create_dir(&repo).unwrap();
        let git = |dir: &Path, args: &[&str]| {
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
        };
        git(&repo, &["init", "-q", "-b", "main"]);
        fs::write(
            repo.join("Cargo.toml"),
            "[package]\nname = \"fixture\"\nversion = \"0.1.0\"\n",
        )
        .unwrap();
        fs::write(repo.join(".gitignore"), "target/\n.worktrees/\n").unwrap();
        git(&repo, &["add", "."]);
        git(&repo, &["commit", "-q", "-m", "init"]);

        let worktrees = repo.join(".worktrees");
        let add_worktree = |name: &str| {
            let worktree = worktrees.join(name);
            git(
                &repo,
                &[
                    "worktree",
                    "add",
                    "-q",
                    "-b",
                    name,
                    worktree.to_str().unwrap(),
                ],
            );
            fs::create_dir_all(worktree.join("target/debug")).unwrap();
            fs::write(worktree.join("target/debug/out"), "artifact").unwrap();
            worktree
        };
        for name in ["merged", "dirty"] {
            let worktree = add_worktree(name);
            fs::write(worktree.join("change.txt"), name).unwrap();
            git(&worktree, &["add", "change.txt"]);
            git(&worktree, &["commit", "-q", "-m", name]);
            git(
                &repo,
                &[
                    "merge",
                    "-q",
                    "--no-ff",
                    "-m",
                    &format!("merge {name}"),
                    name,
                ],
            );
        }
        fs::write(worktrees.join("dirty/change.txt"), "edited").unwrap();
        // Created at the current default-branch tip: new work, not finished work.
        add_worktree("fresh");

        let report = run_at(&ProjectsConfig::new(&root, 7, true), SystemTime::now()).unwrap();
        let outcome = |name: &str| {
            report
                .candidates
                .iter()
                .find(|candidate| candidate.path == format!("repo/.worktrees/{name}/target"))
                .map(|candidate| (candidate.status, candidate.merged_worktree))
                .unwrap()
        };
        assert_eq!(outcome("merged"), (CandidateStatus::WouldRemove, true));
        assert_eq!(outcome("dirty"), (CandidateStatus::Recent, false));
        assert_eq!(outcome("fresh"), (CandidateStatus::Recent, false));
        let _ = fs::remove_dir_all(root);
    }

    #[test]
    fn cargo_sweep_output_is_summed_per_target() {
        let output = "[INFO] Searching recursively for Rust project folders\n\
            [INFO] Cleaned 1.50 GiB from \"/a/target\"\n\
            [INFO] Cleaned nothing from \"/b/target\"\n\
            [INFO] Total amount: 1.50 GiB\n";
        assert_eq!(parse_cargo_sweep_bytes(output), 1_610_612_736);
        assert_eq!(
            parse_cargo_sweep_bytes("[INFO] Would clean: 2.00 KiB from \"/a/target\""),
            2048
        );
        assert_eq!(
            parse_cargo_sweep_bytes("[ERROR] Failed to clean \"/a/target\""),
            0
        );
    }
}
