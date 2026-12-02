//! Human-readable rendering of a projects report. The JSON form is the
//! report's `Serialize` output.

use super::{CandidateKind, CandidateReason, CandidateStatus, ProjectStatus, ProjectsReport};
use crate::output;
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

pub(crate) fn print_report(report: &ProjectsReport) {
    output::section("Projects");
    let verbose = output::is_verbose() && !output::is_quiet();
    for candidate in &report.candidates {
        let age = candidate
            .age_days
            .map(|days| days.to_string())
            .unwrap_or_else(|| "n/a".to_string());
        let reason = candidate.reason.unwrap_or(CandidateReason::IncompleteScan);
        match candidate.status {
            CandidateStatus::Removed if candidate.kind == CandidateKind::Worktree => {
                output::success(&format!(
                    "{} — worktree removed; merged; age={}d; bytes={}",
                    candidate.path, age, candidate.bytes
                ))
            }
            CandidateStatus::WouldRemove if candidate.kind == CandidateKind::Worktree => {
                output::success(&format!(
                    "{} — would remove worktree; merged; age={}d; bytes={}",
                    candidate.path, age, candidate.bytes
                ))
            }
            CandidateStatus::Removed if candidate.merged_worktree => output::success(&format!(
                "{} — removed; merged worktree; bytes={}",
                candidate.path, candidate.bytes
            )),
            CandidateStatus::WouldRemove if candidate.merged_worktree => output::success(&format!(
                "{} — would remove; merged worktree; bytes={}",
                candidate.path, candidate.bytes
            )),
            CandidateStatus::Removed => output::success(&format!(
                "{} — removed; age={}d; threshold={}d; bytes={}",
                candidate.path, age, candidate.threshold_days, candidate.bytes
            )),
            CandidateStatus::WouldRemove => output::success(&format!(
                "{} — would remove; age={}d; threshold={}d; bytes={}",
                candidate.path, age, candidate.threshold_days, candidate.bytes
            )),
            CandidateStatus::Recent if verbose => output::skip(&format!(
                "{} — retained; age={}d; threshold={}d",
                candidate.path, age, candidate.threshold_days
            )),
            CandidateStatus::Skipped if candidate.is_excluded() => {
                if verbose {
                    output::skip(&format!(
                        "{} — skipped; reason={}; age={}; threshold={}d",
                        candidate.path, reason, age, candidate.threshold_days
                    ));
                }
            }
            CandidateStatus::Skipped if verbose => output::warning(&format!(
                "{} — preserved; reason={}; age={}; threshold={}d",
                candidate.path, reason, age, candidate.threshold_days
            )),
            CandidateStatus::Failed => output::error(&format!(
                "{} — deletion failed; reason={}; age={}; threshold={}d; bytes={}",
                candidate.path,
                CandidateReason::DeletionFailed,
                age,
                candidate.threshold_days,
                candidate.bytes
            )),
            // A race that removes the candidate is benign and has no action line.
            CandidateStatus::Disappeared | CandidateStatus::Recent | CandidateStatus::Skipped => {}
        }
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
    if recent + excluded > 0 {
        output::info(&format!(
            "{recent} recent artifacts retained; {excluded} safely excluded"
        ));
    }
    for line in project_warning_lines(report, verbose) {
        output::warning(&line);
    }
    if !verbose && (recent + excluded > 0 || !report.warnings.is_empty()) {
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

/// Collapse human warning chatter without changing the detailed JSON report.
fn project_warning_lines(report: &ProjectsReport, verbose: bool) -> Vec<String> {
    let mut groups = BTreeMap::<(PathBuf, String), Vec<&str>>::new();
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
        let parent = Path::new(&warning.path)
            .parent()
            .filter(|parent| !parent.as_os_str().is_empty())
            .unwrap_or_else(|| Path::new("."));
        let paths = groups
            .entry((parent.to_path_buf(), warning.reason.to_string()))
            .or_default();
        if !paths.contains(&warning.path.as_str()) {
            paths.push(&warning.path);
        }
    }
    let mut lines = Vec::new();
    for ((parent, reason), paths) in groups {
        if verbose || paths.len() == 1 {
            for path in paths {
                lines.push(format!("Projects scan incomplete: {path}; reason={reason}"));
            }
        } else {
            let examples = paths.iter().take(3).copied().collect::<Vec<_>>().join(", ");
            lines.push(format!(
                "Projects scan incomplete: {}; reason={reason}; count={}; examples={examples}",
                parent.display(),
                paths.len()
            ));
        }
    }
    lines
}

#[cfg(test)]
mod tests {
    use super::super::ProjectWarning;
    use super::*;

    #[test]
    fn project_warnings_group_siblings_and_bound_examples_without_losing_details() {
        let mut report = ProjectsReport {
            root: "/fixture".to_string(),
            min_age_days: 7,
            status: ProjectStatus::Incomplete,
            candidates: Vec::new(),
            warnings: Vec::new(),
        };
        for path in [
            "repo/storage/app/1",
            "repo/storage/app/2",
            "repo/storage/app/3",
            "repo/storage/app/4",
            "repo/storage/app/5",
            "repo/storage/app/1",
            "repo/storage/application/1",
        ] {
            report.warnings.push(ProjectWarning {
                path: path.to_string(),
                reason: CandidateReason::Unreadable,
            });
        }
        report.warnings.push(ProjectWarning {
            path: "repo/storage/app/1".to_string(),
            reason: CandidateReason::ChangedDuringScan,
        });
        let lines = project_warning_lines(&report, false);
        assert_eq!(lines.len(), 3);
        let grouped = lines.iter().find(|line| line.contains("count=5")).unwrap();
        assert!(grouped.contains("repo/storage/app; reason=unreadable"));
        assert!(grouped.contains("repo/storage/app/3"));
        assert!(!grouped.contains("repo/storage/app/4"));
        assert!(lines
            .iter()
            .any(|line| line.contains("repo/storage/application/1; reason=unreadable")));
        assert!(lines
            .iter()
            .any(|line| line.contains("reason=changed_during_scan")));
        assert_eq!(project_warning_lines(&report, true).len(), 7);
        assert_eq!(
            report.warnings.len(),
            8,
            "human grouping must not alter JSON records"
        );
    }
}
