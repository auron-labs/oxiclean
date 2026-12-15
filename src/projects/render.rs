//! Human-readable rendering of a projects report. The JSON form is the
//! report's `Serialize` output.

use super::{
    CandidateKind, CandidateReason, CandidateStatus, ProjectCandidate, ProjectStatus,
    ProjectsReport,
};
use crate::output;
use std::collections::BTreeMap;

pub(crate) fn print_report(report: &ProjectsReport) {
    output::section("Projects");
    let verbose = output::is_verbose() && !output::is_quiet();
    print_actions(report, verbose);
    for candidate in &report.candidates {
        print_other(candidate, verbose);
    }

    let recent = report
        .candidates
        .iter()
        .filter(|candidate| candidate.status == CandidateStatus::Recent)
        .count();
    let excluded = report
        .candidates
        .iter()
        .filter(|candidate| candidate.is_excluded())
        .count();
    let mut kept = Vec::new();
    if recent > 0 {
        kept.push(format!(
            "{recent} {} newer than {} {} kept",
            plural(recent as u64, "artifact"),
            report.min_age_days,
            plural(report.min_age_days, "day"),
        ));
    }
    if excluded > 0 {
        kept.push(format!("{excluded} excluded by safety rules"));
    }
    if !kept.is_empty() {
        output::info(&kept.join("; "));
    }
    for line in project_warning_lines(report, verbose) {
        output::warning(&line);
    }
    if !verbose && (!kept.is_empty() || !report.warnings.is_empty()) {
        output::info("Use --verbose for details");
    }

    if report.status == ProjectStatus::Ok
        && !report
            .candidates
            .iter()
            .any(|candidate| candidate.status.is_action())
    {
        output::success("No stale project artifacts found");
    }
}

/// The removals (or dry-run removals): one headline, then a row per project,
/// or a row per candidate with `--verbose`.
fn print_actions(report: &ProjectsReport, verbose: bool) {
    let acted: Vec<_> = report
        .candidates
        .iter()
        .filter(|candidate| candidate.status.is_action())
        .collect();
    if acted.is_empty() {
        return;
    }
    let dry_run = acted
        .iter()
        .any(|candidate| candidate.status == CandidateStatus::WouldRemove);
    let worktrees = acted
        .iter()
        .filter(|candidate| candidate.kind == CandidateKind::Worktree)
        .count();
    let artifacts = acted.len() - worktrees;
    let mut what = Vec::new();
    if artifacts > 0 {
        what.push(format!(
            "{artifacts} {}",
            plural(artifacts as u64, "artifact")
        ));
    }
    if worktrees > 0 {
        what.push(format!(
            "{worktrees} {}",
            plural(worktrees as u64, "worktree")
        ));
    }
    let (verb, freed) = if dry_run {
        ("Would remove", "would free")
    } else {
        ("Removed", "freed")
    };
    output::success(&format!(
        "{verb} {} — {freed} {}",
        what.join(" and "),
        output::format_size(report.bytes())
    ));

    if verbose {
        for candidate in acted {
            output::detail(&format!(
                "{} — {}, {}",
                candidate.path,
                action_note(candidate),
                output::format_size(candidate.bytes)
            ));
        }
        return;
    }

    let mut projects = BTreeMap::<&str, (usize, u64)>::new();
    for candidate in acted {
        let entry = projects.entry(project_of(&candidate.path)).or_default();
        entry.0 += 1;
        entry.1 += candidate.bytes;
    }
    let mut rows: Vec<_> = projects.into_iter().collect();
    rows.sort_by(|a, b| b.1 .1.cmp(&a.1 .1).then(a.0.cmp(b.0)));
    let width = rows.iter().map(|(name, _)| name.len()).max().unwrap_or(0);
    for (name, (count, bytes)) in rows {
        output::detail(&format!(
            "{name:width$}  {count:>4} {:9}  {:>10}",
            plural(count as u64, "item"),
            output::format_size(bytes),
        ));
    }
}

/// Why an acted-on candidate went: a merged worktree, or idle past the threshold.
fn action_note(candidate: &ProjectCandidate) -> String {
    if candidate.kind == CandidateKind::Worktree {
        "merged worktree".to_string()
    } else if candidate.merged_worktree {
        "inside a merged worktree".to_string()
    } else {
        idle_note(candidate)
    }
}

fn idle_note(candidate: &ProjectCandidate) -> String {
    match candidate.age_days {
        Some(age) => format!("idle {age}d (threshold {}d)", candidate.threshold_days),
        None => format!("threshold {}d", candidate.threshold_days),
    }
}

/// Candidates that were kept, skipped or failed. Only failures print without `--verbose`.
fn print_other(candidate: &ProjectCandidate, verbose: bool) {
    let reason = candidate.reason.unwrap_or(CandidateReason::IncompleteScan);
    match candidate.status {
        CandidateStatus::Failed => output::error(&format!(
            "{} — could not be removed ({})",
            candidate.path,
            output::format_size(candidate.bytes)
        )),
        CandidateStatus::Recent if verbose => output::skip(&format!(
            "{} — kept, {}",
            candidate.path,
            idle_note(candidate)
        )),
        CandidateStatus::Skipped if verbose && candidate.is_excluded() => output::skip(&format!(
            "{} — excluded: {}",
            candidate.path,
            reason_text(reason)
        )),
        CandidateStatus::Skipped if verbose => output::warning(&format!(
            "{} — left in place: {}",
            candidate.path,
            reason_text(reason)
        )),
        // A race that removes the candidate is benign and has no action line.
        _ => {}
    }
}

fn plural(count: u64, noun: &str) -> String {
    if count == 1 {
        noun.to_string()
    } else {
        format!("{noun}s")
    }
}

/// The top-level directory under the projects root that owns `path`.
fn project_of(path: &str) -> &str {
    path.split('/').next().unwrap_or(path)
}

fn reason_text(reason: CandidateReason) -> &'static str {
    match reason {
        CandidateReason::NewerThanThreshold => "newer than the age threshold",
        CandidateReason::TrackedByGit => "tracked by git",
        CandidateReason::ArtifactGuardFailed => "not recognised as a generated artifact",
        CandidateReason::Symlink => "symlink",
        CandidateReason::Unreadable => "unreadable",
        CandidateReason::ChangedDuringScan => "changed during the scan",
        CandidateReason::NestedMount => "contains a nested mount",
        CandidateReason::ReadOnlyMount => "on a read-only mount",
        CandidateReason::NotOwned => "not owned by you",
        CandidateReason::GitCheckFailed => "git check failed",
        CandidateReason::IncompleteScan => "scan incomplete",
        CandidateReason::DeletionFailed => "deletion failed",
        CandidateReason::CandidateDisappeared => "disappeared during the run",
        CandidateReason::WorktreeRemoveRefused => "git refused to remove the worktree",
    }
}

/// Collapse human warning chatter without changing the detailed JSON report.
fn project_warning_lines(report: &ProjectsReport, verbose: bool) -> Vec<String> {
    let mut groups = BTreeMap::<String, (CandidateReason, Vec<&str>)>::new();
    for warning in &report.warnings {
        if warning.reason == CandidateReason::DeletionFailed
            || (verbose
                && report.candidates.iter().any(|candidate| {
                    candidate.status == CandidateStatus::Skipped
                        && candidate.path == warning.path
                        && candidate.reason == Some(warning.reason)
                }))
        {
            continue;
        }
        let (_, paths) = groups
            .entry(warning.reason.to_string())
            .or_insert((warning.reason, Vec::new()));
        if !paths.contains(&warning.path.as_str()) {
            paths.push(&warning.path);
        }
    }
    let mut lines = Vec::new();
    for (reason, paths) in groups.into_values() {
        let reason = reason_text(reason);
        if verbose || paths.len() == 1 {
            for path in paths {
                lines.push(format!("{path} left in place: {reason}"));
            }
            continue;
        }
        let mut projects: Vec<&str> = paths.iter().map(|path| project_of(path)).collect();
        projects.sort_unstable();
        projects.dedup();
        let listed = projects
            .iter()
            .take(3)
            .copied()
            .collect::<Vec<_>>()
            .join(", ");
        let more = match projects.len().saturating_sub(3) {
            0 => String::new(),
            extra => format!(" and {extra} more"),
        };
        lines.push(format!(
            "{} paths left in place: {reason} ({listed}{more})",
            paths.len()
        ));
    }
    lines
}

#[cfg(test)]
mod tests {
    use super::super::ProjectWarning;
    use super::*;

    #[test]
    fn project_warnings_group_by_reason_and_name_projects_without_losing_details() {
        let mut report = ProjectsReport {
            root: "/fixture".to_string(),
            min_age_days: 7,
            status: ProjectStatus::Incomplete,
            candidates: Vec::new(),
            warnings: Vec::new(),
        };
        for path in [
            "alpha/storage/1",
            "alpha/storage/2",
            "beta/storage/1",
            "gamma/storage/1",
            "delta/storage/1",
            "alpha/storage/1",
        ] {
            report.warnings.push(ProjectWarning {
                path: path.to_string(),
                reason: CandidateReason::Unreadable,
            });
        }
        report.warnings.push(ProjectWarning {
            path: "alpha/storage/1".to_string(),
            reason: CandidateReason::ChangedDuringScan,
        });
        let lines = project_warning_lines(&report, false);
        assert_eq!(lines.len(), 2);
        assert!(lines.contains(
            &"5 paths left in place: unreadable (alpha, beta, delta and 1 more)".to_string()
        ));
        assert!(
            lines.contains(&"alpha/storage/1 left in place: changed during the scan".to_string())
        );
        assert_eq!(project_warning_lines(&report, true).len(), 6);
        assert_eq!(
            report.warnings.len(),
            7,
            "human grouping must not alter JSON records"
        );
    }
}
