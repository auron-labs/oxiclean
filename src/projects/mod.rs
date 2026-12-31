//! Safe, opt-in cleanup of stale project artifacts.
//!
//! This module deliberately owns the strict filesystem rules for project
//! cleanup. The existing system and developer cache cleaners are intentionally
//! more forgiving and are not used here.

mod activity;
mod discovery;
mod evaluate;
mod family;
mod git;
mod inspect;
mod logs;
mod render;

use crate::cli::RunOptions;
use crate::mounts::MountTable;
use crate::removal::FileStamp;
use crate::roots;
use activity::{age_days, Activity};
use evaluate::{
    evaluate_candidate, evaluate_worktree, revalidate_candidate, MountState, Revalidated,
    RunContext,
};
use family::ArtifactFamily;
use serde::Serialize;
use std::fmt;
use std::fs;
use std::io;
use std::path::{Component, Path, PathBuf};
use std::time::{Duration, SystemTime};

pub(crate) use render::print_report;

const SECONDS_PER_DAY: u64 = 86_400;

/// Parse the CLI's positive, ASCII whole-day age value. The upper bound keeps
/// the threshold in seconds from overflowing.
pub(crate) fn parse_min_age(value: &str) -> Result<u64, String> {
    const MAX_DAYS: u64 = u64::MAX / SECONDS_PER_DAY;
    let well_formed = !value.starts_with('0') && value.bytes().all(|byte| byte.is_ascii_digit());
    value
        .parse::<u64>()
        .ok()
        .filter(|days| well_formed && (1..=MAX_DAYS).contains(days))
        .ok_or_else(|| format!("must be a whole number of days from 1 to {MAX_DAYS}"))
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum CandidateStatus {
    Removed,
    WouldRemove,
    Recent,
    Skipped,
    Failed,
    Disappeared,
}

impl CandidateStatus {
    /// The candidate was removed, or would be on a dry run.
    pub(crate) fn is_action(self) -> bool {
        matches!(self, Self::Removed | Self::WouldRemove)
    }
}

/// Reasons used by candidate records and scan warnings. The `Display` form is
/// the JSON form.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, strum::Display)]
#[cfg_attr(test, derive(strum::EnumIter))]
#[serde(rename_all = "snake_case")]
#[strum(serialize_all = "snake_case")]
pub(crate) enum CandidateReason {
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
    WorktreeRemoveRefused,
}

impl CandidateReason {
    /// A rule that always excludes the candidate, as opposed to uncertainty
    /// that makes the scan incomplete and so deserves a warning.
    pub(crate) fn is_deterministic_exclusion(self) -> bool {
        matches!(
            self,
            Self::TrackedByGit | Self::ArtifactGuardFailed | Self::Symlink
        )
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum ProjectStatus {
    Ok,
    Incomplete,
    Failed,
}

/// What a candidate record removes.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum CandidateKind {
    /// A rebuildable artifact directory inside a project.
    Artifact,
    /// A whole linked Git worktree, removed through `git worktree remove`.
    Worktree,
}

impl CandidateKind {
    #[expect(
        clippy::trivially_copy_pass_by_ref,
        reason = "serde passes the field by reference"
    )]
    fn is_artifact(&self) -> bool {
        *self == Self::Artifact
    }
}

/// A stable, root-relative report record.
#[derive(Debug, Clone, Serialize)]
pub(crate) struct ProjectCandidate {
    path: String,
    /// Omitted for artifacts so existing records keep their shape.
    #[serde(skip_serializing_if = "CandidateKind::is_artifact")]
    kind: CandidateKind,
    status: CandidateStatus,
    age_days: Option<u64>,
    threshold_days: u64,
    bytes: u64,
    reason: Option<CandidateReason>,
    /// Removable before the age threshold because its linked Git worktree is
    /// already merged into the default branch.
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    merged_worktree: bool,

    #[serde(skip)]
    path_abs: PathBuf,
    #[serde(skip)]
    parent_abs: PathBuf,
    #[serde(skip)]
    project_marker: Option<PathBuf>,
    /// `None` for a worktree, which no artifact family describes.
    #[serde(skip)]
    family: Option<ArtifactFamily>,
    /// The repository's main worktree, for a worktree candidate.
    #[serde(skip)]
    worktree_main: Option<PathBuf>,
    #[serde(skip)]
    identity: Option<FileStamp>,
    #[serde(skip)]
    parent_identity: Option<FileStamp>,
    #[serde(skip)]
    mount: Option<MountState>,
    #[serde(skip)]
    eligible: bool,
}

/// A scan problem, reported relative to the canonical projects root.
#[derive(Debug, Clone, Serialize)]
pub(crate) struct ProjectWarning {
    path: String,
    reason: CandidateReason,
}

#[derive(Debug, Clone, Serialize)]
pub(crate) struct ProjectsReport {
    root: String,
    min_age_days: u64,
    pub(crate) status: ProjectStatus,
    candidates: Vec<ProjectCandidate>,
    warnings: Vec<ProjectWarning>,
}

impl ProjectsReport {
    /// Bytes represented by this run's action records.
    pub(crate) fn bytes(&self) -> u64 {
        self.candidates
            .iter()
            .filter(|candidate| candidate.status.is_action())
            .map(|candidate| candidate.bytes)
            .sum()
    }

    /// The report for a projects root that failed validation. It has no
    /// canonical root, so the user's spelling is kept and the scan is marked
    /// incomplete.
    pub(crate) fn for_invalid_root(requested_root: &Path, min_age_days: u64) -> Self {
        Self {
            root: requested_root.to_string_lossy().into_owned(),
            min_age_days,
            status: ProjectStatus::Incomplete,
            candidates: Vec::new(),
            warnings: vec![ProjectWarning {
                path: ".".to_string(),
                reason: CandidateReason::IncompleteScan,
            }],
        }
    }
}

/// The user-supplied projects root failed validation.
#[derive(Debug)]
pub(crate) struct InvalidRoot(String);

impl fmt::Display for InvalidRoot {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "invalid projects root: {}", self.0)
    }
}

/// Resolve, canonicalize, and validate the user-supplied traversal boundary.
pub(crate) fn resolve_projects_root(input: impl AsRef<Path>) -> Result<PathBuf, InvalidRoot> {
    let expanded = expand_tilde(input.as_ref())?;
    let absolute = if expanded.is_absolute() {
        expanded
    } else {
        std::env::current_dir()
            .map_err(|error| InvalidRoot(format!("cannot resolve current directory: {error}")))?
            .join(expanded)
    };

    let canonical = fs::canonicalize(&absolute).map_err(|error| {
        InvalidRoot(format!(
            "cannot canonicalize {}: {error}",
            absolute.display()
        ))
    })?;
    let metadata = fs::symlink_metadata(&canonical)
        .map_err(|error| InvalidRoot(format!("cannot inspect {}: {error}", canonical.display())))?;
    if !metadata.is_dir() {
        return Err(InvalidRoot(format!(
            "{} is not a directory",
            canonical.display()
        )));
    }
    let not_readable =
        |error: io::Error| InvalidRoot(format!("{} is not readable: {error}", canonical.display()));
    for entry in fs::read_dir(&canonical).map_err(not_readable)? {
        entry.map_err(not_readable)?;
    }

    if roots::is_protected_projects_root(&canonical) {
        return Err(InvalidRoot(format!(
            "{} is a protected root",
            canonical.display()
        )));
    }

    Ok(canonical)
}

fn expand_tilde(input: &Path) -> Result<PathBuf, InvalidRoot> {
    let mut components = input.components();
    if matches!(
        components.next(),
        Some(Component::Normal(name)) if name == "~"
    ) {
        let home = roots::home_dir().ok_or_else(|| InvalidRoot("$HOME is not set".to_string()))?;
        return Ok(home.join(components.as_path()));
    }
    Ok(input.to_path_buf())
}

/// Scan `root` (already validated by [`resolve_projects_root`]), then remove
/// or, on a dry run, report each stale candidate.
pub(crate) fn run(
    min_age_days: u64,
    opts: RunOptions,
    root: &Path,
    now: SystemTime,
) -> ProjectsReport {
    let mut report = ProjectsReport {
        root: root.display().to_string(),
        min_age_days,
        status: ProjectStatus::Ok,
        candidates: Vec::new(),
        warnings: Vec::new(),
    };
    let Some(mounts) = MountTable::load() else {
        add_warning(
            &mut report.warnings,
            root,
            root,
            CandidateReason::IncompleteScan,
        );
        report.status = ProjectStatus::Incomplete;
        return report;
    };

    let context = RunContext {
        root,
        threshold_days: min_age_days,
        threshold: Duration::from_secs(min_age_days * SECONDS_PER_DAY),
        now,
        uid: roots::effective_uid(),
        mounts: &mounts,
    };
    let discovery = discovery::discover(root, &mounts);
    report.warnings = discovery.warnings;

    // Worktrees go first so the artifacts inside a removed one are not listed
    // and counted a second time.
    let mut claimed = Vec::new();
    for path in discovery.worktrees {
        let Some(mut candidate) = evaluate_worktree(path, &context, &mut report.warnings) else {
            continue;
        };
        if candidate.eligible {
            settle(&mut candidate, opts.dry_run, &context, &mut report.warnings);
        }
        if candidate.status.is_action() {
            claimed.push(candidate.path_abs.clone());
        }
        report.candidates.push(candidate);
    }

    let unclaimed = discovery
        .candidates
        .into_iter()
        .filter(|discovered| !claimed.iter().any(|path| discovered.path.starts_with(path)));
    for discovered in unclaimed {
        let mut candidate = evaluate_candidate(discovered, &context, &mut report.warnings);
        if candidate.eligible {
            settle(&mut candidate, opts.dry_run, &context, &mut report.warnings);
        }
        report.candidates.push(candidate);
    }

    report.status = if report
        .candidates
        .iter()
        .any(|candidate| candidate.status == CandidateStatus::Failed)
    {
        ProjectStatus::Failed
    } else if report.warnings.is_empty() {
        ProjectStatus::Ok
    } else {
        ProjectStatus::Incomplete
    };
    report
}

/// Revalidate an eligible candidate immediately before acting on it, then
/// remove it, or record that it would be removed on a dry run.
fn settle(
    candidate: &mut ProjectCandidate,
    dry_run: bool,
    context: &RunContext,
    warnings: &mut Vec<ProjectWarning>,
) {
    match revalidate_candidate(candidate, context) {
        Err(reason) => candidate.reject(reason, context.root, warnings),
        Ok(Revalidated::Recent(activity)) => {
            candidate.record_activity(activity, context.now);
            candidate.status = CandidateStatus::Recent;
            candidate.reason = Some(CandidateReason::NewerThanThreshold);
        }
        Ok(Revalidated::Ready(activity)) => {
            candidate.record_activity(activity, context.now);
            if dry_run {
                candidate.status = CandidateStatus::WouldRemove;
                candidate.reason = None;
            } else {
                candidate.remove(context, warnings);
            }
        }
    }
}

impl ProjectCandidate {
    /// Skipped by a rule that always excludes it, not by uncertainty.
    pub(crate) fn is_excluded(&self) -> bool {
        self.status == CandidateStatus::Skipped
            && self
                .reason
                .is_some_and(CandidateReason::is_deterministic_exclusion)
    }

    /// The owning project manifest; a candidate without one is never removable.
    fn marker(&self) -> Result<&Path, CandidateReason> {
        self.project_marker
            .as_deref()
            .ok_or(CandidateReason::ArtifactGuardFailed)
    }

    fn family(&self) -> Result<ArtifactFamily, CandidateReason> {
        self.family.ok_or(CandidateReason::ArtifactGuardFailed)
    }

    fn record_activity(&mut self, activity: Activity, now: SystemTime) {
        self.age_days = Some(age_days(now, activity.latest));
        self.bytes = activity.bytes;
    }

    /// Preserve the candidate. A vanished candidate is benign; a deterministic
    /// exclusion is expected; anything else leaves the scan incomplete and
    /// earns a warning.
    fn reject(&mut self, reason: CandidateReason, root: &Path, warnings: &mut Vec<ProjectWarning>) {
        self.eligible = false;
        self.reason = Some(reason);
        if reason == CandidateReason::CandidateDisappeared {
            self.status = CandidateStatus::Disappeared;
            self.bytes = 0;
            return;
        }
        self.status = CandidateStatus::Skipped;
        if !reason.is_deterministic_exclusion() {
            add_warning(warnings, root, &self.path_abs, reason);
        }
    }

    fn remove(&mut self, context: &RunContext, warnings: &mut Vec<ProjectWarning>) {
        let root = context.root;
        if self.family == Some(ArtifactFamily::LaravelLogs) {
            self.remove_stale_logs(context, warnings);
            return;
        }
        if let (CandidateKind::Worktree, Some(main)) = (self.kind, &self.worktree_main) {
            if git::remove_worktree(main, &self.path_abs) {
                self.status = CandidateStatus::Removed;
                self.reason = None;
            } else {
                self.reject(CandidateReason::WorktreeRemoveRefused, root, warnings);
            }
            return;
        }
        match fs::remove_dir_all(&self.path_abs) {
            Ok(()) => {
                self.status = CandidateStatus::Removed;
                self.reason = None;
            }
            Err(error) if error.kind() == io::ErrorKind::NotFound => {
                self.status = CandidateStatus::Disappeared;
                self.reason = Some(CandidateReason::CandidateDisappeared);
                self.bytes = 0;
            }
            Err(_) => {
                self.status = CandidateStatus::Failed;
                self.reason = Some(CandidateReason::DeletionFailed);
                add_warning(
                    warnings,
                    root,
                    &self.path_abs,
                    CandidateReason::DeletionFailed,
                );
            }
        }
    }
}

impl ProjectCandidate {
    /// Remove only the stale log files; the directory itself stays.
    fn remove_stale_logs(&mut self, context: &RunContext, warnings: &mut Vec<ProjectWarning>) {
        let freed = self
            .marker()
            .and_then(|marker| logs::remove_stale(&self.path_abs, marker, context));
        match freed {
            Err(reason) => self.reject(reason, context.root, warnings),
            Ok(freed) if freed == 0 && self.bytes > 0 => {
                self.status = CandidateStatus::Failed;
                self.reason = Some(CandidateReason::DeletionFailed);
                add_warning(
                    warnings,
                    context.root,
                    &self.path_abs,
                    CandidateReason::DeletionFailed,
                );
            }
            Ok(freed) => {
                self.status = CandidateStatus::Removed;
                self.reason = None;
                self.bytes = freed;
            }
        }
    }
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

/// `path` relative to `root` with `/` separators, or `.` for the root itself.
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

#[cfg(test)]
mod tests {
    use super::discovery::tests::discover_live;
    use super::*;
    use crate::test_support::projects::{canonical_tempdir, cargo_project, marker_project};
    use crate::test_support::{git, permissions_enforced, ModeGuard};
    use std::os::unix::fs::MetadataExt;

    pub(super) fn stale_now() -> SystemTime {
        SystemTime::now() + Duration::from_secs(8 * SECONDS_PER_DAY)
    }

    pub(super) fn run_report(root: &Path, dry_run: bool, now: SystemTime) -> ProjectsReport {
        let opts = RunOptions {
            dry_run,
            ..RunOptions::default()
        };
        run(7, opts, root, now)
    }

    /// A dry run seven days past every fixture's activity.
    pub(super) fn dry_run_report(root: &Path) -> ProjectsReport {
        run_report(root, true, stale_now())
    }

    #[test]
    fn root_rules_expand_tilde_and_reject_protected_roots() {
        if let Some(home) = roots::home_dir() {
            assert_eq!(
                expand_tilde(Path::new("~/fixture")).unwrap(),
                home.join("fixture")
            );
        }
        assert!(resolve_projects_root("~")
            .unwrap_err()
            .to_string()
            .contains("protected"));
        assert!(resolve_projects_root("/").is_err());
        let (_dir, base) = canonical_tempdir();
        assert!(resolve_projects_root(base.join("missing")).is_err());
    }

    #[test]
    fn candidate_reason_display_matches_its_json_form() {
        use strum::IntoEnumIterator;
        for reason in CandidateReason::iter() {
            assert_eq!(
                serde_json::to_value(reason).unwrap(),
                serde_json::Value::String(reason.to_string())
            );
        }
    }

    #[test]
    fn dry_run_revalidates_but_never_deletes() {
        let (_root_dir, root) = canonical_tempdir();
        let project = cargo_project(&root, "project");
        let target = project.join("target");
        fs::create_dir(&target).unwrap();
        fs::write(target.join("artifact"), vec![0u8; 16]).unwrap();
        let report = dry_run_report(&root);
        assert_eq!(report.status, ProjectStatus::Ok);
        assert_eq!(report.candidates.len(), 1);
        assert_eq!(report.candidates[0].status, CandidateStatus::WouldRemove);
        assert!(target.exists());
        assert_eq!(report.bytes(), report.candidates[0].bytes);
    }

    #[test]
    fn stale_cargo_target_is_removed_with_standard_recursive_delete() {
        let (_root_dir, root) = canonical_tempdir();
        let project = cargo_project(&root, "project");
        let target = project.join("target");
        fs::create_dir(&target).unwrap();
        fs::write(target.join("artifact"), b"artifact").unwrap();
        let report = run_report(&root, false, stale_now());
        assert_eq!(report.candidates[0].status, CandidateStatus::Removed);
        assert!(!target.exists());
        assert!(report.bytes() > 0);
    }

    #[test]
    fn deletion_failure_does_not_stop_later_candidates() {
        if !permissions_enforced() {
            return;
        }

        let (_root_dir, root) = canonical_tempdir();
        let first_project = cargo_project(&root, "first");
        let first_target = first_project.join("target");
        fs::create_dir(&first_target).unwrap();
        fs::write(first_target.join("artifact"), b"first").unwrap();
        let second_project = cargo_project(&root, "second");
        let second_target = second_project.join("target");
        fs::create_dir(&second_target).unwrap();
        fs::write(second_target.join("artifact"), b"second").unwrap();

        let original_mode = fs::symlink_metadata(&first_project).unwrap().mode() & 0o7777;
        let locked = ModeGuard::set(&first_project, 0o500, original_mode);
        let report = run_report(&root, false, stale_now());
        drop(locked);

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
    }

    #[test]
    fn new_family_git_check_failures_preserve_candidates() {
        let (_root_dir, root) = canonical_tempdir();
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

        let report = dry_run_report(&root);
        assert_eq!(report.status, ProjectStatus::Incomplete);
        assert_eq!(report.candidates.len(), 4);
        for candidate in &report.candidates {
            assert_eq!(candidate.status, CandidateStatus::Skipped);
            assert_eq!(candidate.reason, Some(CandidateReason::GitCheckFailed));
            assert!(candidate.path_abs.exists());
        }
    }

    #[test]
    fn report_preserves_sorted_discovery_order() {
        let (_root_dir, root) = canonical_tempdir();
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
        let discovery = discover_live(&root);
        let discovery_paths = discovery
            .candidates
            .iter()
            .map(|candidate| relative_path(&root, &candidate.path))
            .collect::<Vec<_>>();
        assert_eq!(discovery_paths, expected);

        let report = dry_run_report(&root);
        let report_paths = report
            .candidates
            .iter()
            .map(|candidate| candidate.path.clone())
            .collect::<Vec<_>>();
        assert_eq!(report_paths, expected);
    }

    #[test]
    fn git_check_failure_marks_the_report_incomplete_and_preserves_target() {
        let (_root_dir, root) = canonical_tempdir();
        let project = cargo_project(&root, "project");
        let target = project.join("target");
        fs::create_dir_all(target.join(".hg")).unwrap();
        let report = dry_run_report(&root);
        assert_eq!(report.status, ProjectStatus::Incomplete);
        assert_eq!(report.candidates[0].status, CandidateStatus::Skipped);
        assert_eq!(
            report.candidates[0].reason,
            Some(CandidateReason::GitCheckFailed)
        );
        assert!(target.exists());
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
        let (_root_dir, root) = canonical_tempdir();
        let repo = root.join("repo");
        fs::create_dir(&repo).unwrap();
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

        let report = run_report(&root, true, SystemTime::now());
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
    }

    /// A repository with `.worktrees/` and `target/` ignored and one initial commit.
    fn worktree_repo(root: &Path) -> PathBuf {
        let repo = root.join("repo");
        fs::create_dir(&repo).unwrap();
        git(&repo, &["init", "-q", "-b", "main"]);
        fs::write(repo.join(".gitignore"), ".worktrees/\ntarget/\n").unwrap();
        git(&repo, &["add", "."]);
        git(&repo, &["commit", "-q", "-m", "init"]);
        repo
    }

    /// A linked worktree holding one commit, merged into `main` when `merged`.
    fn worktree_with_commit(repo: &Path, name: &str, merged: bool) -> PathBuf {
        let worktree = repo.join(".worktrees").join(name);
        git(
            repo,
            &[
                "worktree",
                "add",
                "-q",
                "-b",
                name,
                worktree.to_str().unwrap(),
            ],
        );
        fs::write(worktree.join("change.txt"), name).unwrap();
        git(&worktree, &["add", "change.txt"]);
        git(&worktree, &["commit", "-q", "-m", name]);
        if merged {
            git(repo, &["merge", "-q", "--no-ff", "-m", "merge", name]);
        }
        fs::create_dir_all(worktree.join("target")).unwrap();
        fs::write(worktree.join("target/out"), "artifact").unwrap();
        worktree
    }

    fn git_output(dir: &Path, args: &[&str]) -> String {
        let output = std::process::Command::new("git")
            .arg("-C")
            .arg(dir)
            .args(args)
            .output()
            .unwrap();
        String::from_utf8(output.stdout).unwrap()
    }

    fn worktree_record<'a>(report: &'a ProjectsReport, name: &str) -> Option<&'a ProjectCandidate> {
        let path = format!("repo/.worktrees/{name}");
        report
            .candidates
            .iter()
            .find(|candidate| candidate.path == path)
    }

    #[test]
    fn idle_merged_worktrees_are_removed_whole_without_listing_their_artifacts() {
        let (_root_dir, root) = canonical_tempdir();
        let repo = worktree_repo(&root);
        let merged = worktree_with_commit(&repo, "merged", true);
        // Still at the default-branch tip: no work of its own.
        let tip = repo.join(".worktrees/at-tip");
        git(
            &repo,
            &["worktree", "add", "-q", "--detach", tip.to_str().unwrap()],
        );

        let dry = dry_run_report(&root);
        for name in ["merged", "at-tip"] {
            let record = worktree_record(&dry, name).unwrap();
            assert_eq!(record.status, CandidateStatus::WouldRemove);
            assert_eq!(record.kind, CandidateKind::Worktree);
        }
        assert!(dry.candidates.iter().all(|c| !c.path.ends_with("/target")));
        assert!(merged.exists());

        let report = run_report(&root, false, stale_now());
        assert_eq!(
            worktree_record(&report, "merged").unwrap().status,
            CandidateStatus::Removed
        );
        assert!(!merged.exists() && !tip.exists());
        assert!(report.bytes() > 0);
        // The branch survives and the repository no longer lists the worktree.
        assert!(
            !git_output(&repo, &["branch", "--list", "merged"]).is_empty(),
            "the merged branch is gone"
        );
        assert!(!git_output(&repo, &["worktree", "list"]).contains("merged"));
    }

    #[test]
    fn worktrees_that_are_unmerged_dirty_locked_or_in_use_are_kept() {
        let (_root_dir, root) = canonical_tempdir();
        let repo = worktree_repo(&root);
        worktree_with_commit(&repo, "unmerged", false);
        let dirty = worktree_with_commit(&repo, "dirty", true);
        fs::write(dirty.join("scratch.txt"), "untracked").unwrap();
        let locked = worktree_with_commit(&repo, "locked", true);
        git(&repo, &["worktree", "lock", locked.to_str().unwrap()]);
        let busy = worktree_with_commit(&repo, "busy", true);
        let mut process = std::process::Command::new("sleep")
            .arg("30")
            .current_dir(&busy)
            .spawn()
            .unwrap();

        let report = run_report(&root, false, stale_now());
        process.kill().unwrap();
        process.wait().unwrap();

        for name in ["unmerged", "dirty", "locked", "busy"] {
            assert!(worktree_record(&report, name).is_none(), "{name}");
            assert!(repo.join(".worktrees").join(name).exists(), "{name}");
        }
    }

    #[test]
    fn a_worktree_idle_for_less_than_the_threshold_is_retained() {
        let (_root_dir, root) = canonical_tempdir();
        let repo = worktree_repo(&root);
        let worktree = worktree_with_commit(&repo, "recent", true);

        let report = run_report(&root, false, SystemTime::now());
        let record = worktree_record(&report, "recent").unwrap();
        assert_eq!(record.status, CandidateStatus::Recent);
        assert_eq!(record.kind, CandidateKind::Worktree);
        assert!(worktree.exists());
    }

    #[test]
    fn the_main_worktree_is_never_a_worktree_candidate() {
        let (_root_dir, root) = canonical_tempdir();
        let repo = worktree_repo(&root);
        let side = root.join("side");
        git(
            &repo,
            &[
                "worktree",
                "add",
                "-q",
                "-b",
                "side",
                side.to_str().unwrap(),
            ],
        );
        let report = dry_run_report(&root);
        assert!(report.candidates.iter().all(|c| c.path != "repo"));
        assert!(repo.join(".git").is_dir());
    }
}
