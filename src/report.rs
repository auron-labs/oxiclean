//! What a run prints around the operations: the system header, the final
//! totals, the single `--json` object, and `--json` error objects.

use colored::Colorize;
use std::time::Duration;

use crate::cli::{Op, RunOptions};
use crate::detect::{DiskType, Distro, SystemInfo};
use crate::output::{self, outln};
use crate::projects::{ProjectStatus, ProjectsReport};
use crate::skip;

pub(crate) struct Summary<'a> {
    pub(crate) distro: &'a str,
    pub(crate) opts: RunOptions,
    /// Bytes freed per operation, in run order.
    pub(crate) results: &'a [(Op, u64)],
    pub(crate) elapsed: Duration,
    pub(crate) projects: Option<&'a ProjectsReport>,
    /// What each operation reported as failed.
    pub(crate) errors: &'a [(Op, String)],
}

impl Summary<'_> {
    fn total_freed(&self) -> u64 {
        self.results.iter().map(|(_, bytes)| bytes).sum()
    }

    /// Whether the run must end with a failure.
    pub(crate) fn failed(&self) -> bool {
        output::failure_count() > 0
            || self
                .projects
                .is_some_and(|report| report.status != ProjectStatus::Ok)
    }
}

/// Version of the `--json` documents' shape. Fields are only added within one.
pub(crate) const JSON_SCHEMA: u32 = 1;

/// The detected system and the mode banners; nothing in `--json` mode.
/// `--quiet` drops the machine's description and the dry-run banner.
/// `skipped` is what `OXICLEAN_SKIP` leaves out, which the command does not show.
pub(crate) fn print_system_info(sys: &SystemInfo, opts: RunOptions, skipped: &[&str]) {
    if output::is_json() {
        return;
    }
    if !output::is_quiet() {
        print_machine(sys);
        if !skipped.is_empty() {
            outln!(
                "  {} {} {}",
                "Skipping:".white().bold(),
                skipped.join(", ").cyan(),
                format!("({})", skip::ENV).dimmed()
            );
        }
        if opts.dry_run {
            outln!();
            outln!(
                "  {}",
                "⚠  DRY RUN MODE — no changes will be made".yellow().bold()
            );
        }
    }
    if opts.deep {
        outln!();
        outln!(
            "  {}",
            "⚠  DEEP CLEAN MODE — aggressive cleaning enabled"
                .red()
                .bold()
        );
    }
}

fn print_machine(sys: &SystemInfo) {
    outln!(
        "  {} {}",
        "System:".white().bold(),
        output::shown(&sys.pretty_name).cyan()
    );
    outln!(
        "  {} {} ({})",
        "Distro:".white().bold(),
        sys.distro.name().cyan(),
        sys.distro.pkg_manager().dimmed()
    );
    if !sys.aur_helpers.is_empty() {
        let names: Vec<&str> = sys.aur_helpers.iter().map(|h| h.bin).collect();
        outln!("  {} {}", "AUR:".white().bold(), names.join(", ").cyan());
    }
    if sys.has_flatpak {
        outln!("  {} {}", "Flatpak:".white().bold(), "detected ✔".green());
    }
    if sys.has_snap {
        outln!("  {} {}", "Snap:".white().bold(), "detected ✔".green());
    }
    // On NixOS it is obvious.
    if sys.has_nix && sys.distro != Distro::Nix {
        outln!("  {} {}", "Nix:".white().bold(), "detected ✔".green());
    }
    if sys.disk_type == DiskType::HDD {
        outln!(
            "  {} {}",
            "⚠".yellow().bold(),
            "HDD detected — cleanup may take longer".yellow()
        );
    }
}

/// `emptied` is the flag whose whole selection was left out, if that is why
/// there is nothing to run.
pub(crate) fn print_no_operation_selected(emptied: Option<&str>) {
    if let Some(flag) = emptied {
        let why = format!(
            "everything that {flag} selects is left out by --skip or {}",
            skip::ENV
        );
        if output::is_json() {
            print_json_error(&format!("nothing left to do: {why}"));
        } else {
            outln!("  {} Nothing left to do: {why}.", "✘".red().bold());
            outln!();
        }
        return;
    }
    if output::is_json() {
        print_json_error("no operation selected");
        return;
    }
    outln!(
        "  {} No operation selected. Use {} for all, or select specific operations.",
        "✘".red().bold(),
        "--all".cyan()
    );
    outln!();
    outln!("  Quick start:  {} {}", "oxiclean".green(), "--all".cyan());
    outln!("  See help:     {} {}", "oxiclean".green(), "--help".cyan());
    outln!();
}

/// The end of the run: the totals block, or in `--json` mode the one object.
pub(crate) fn print_summary(summary: &Summary) {
    if output::is_json() {
        print_json_report(summary);
    } else {
        print_totals(summary);
    }
}

fn print_totals(summary: &Summary) {
    let rule = "══════════════════════════════════════════════"
        .cyan()
        .dimmed();
    outln!();
    outln!("  {rule}");
    outln!(
        "  {} {}",
        "⚡ Total freed:".white().bold(),
        output::format_size(summary.total_freed()).green().bold()
    );
    let failures = output::failure_count();
    if failures > 0 {
        let plural = if failures == 1 { "" } else { "s" };
        outln!(
            "  {} {}",
            "✘".red().bold(),
            format!("{failures} error{plural} — see the lines marked ✘ above").red()
        );
    }
    outln!(
        "  {} {:.2}s",
        "⏱  Completed in:".white().bold(),
        summary.elapsed.as_secs_f64()
    );
    if summary.opts.dry_run && !output::is_quiet() {
        outln!(
            "  {}",
            "📋 This was a dry run — no changes were made"
                .yellow()
                .bold()
        );
    }
    outln!("  {rule}");
    outln!();
}

/// One line of valid JSON and nothing else on stdout, so it pipes into `jq`.
/// Operations are keyed by name, so they come out sorted rather than in run
/// order.
fn print_json_report(summary: &Summary) {
    let operations: std::collections::BTreeMap<String, u64> = summary
        .results
        .iter()
        .map(|(op, bytes)| (op.name(), *bytes))
        .collect();
    let errors: Vec<_> = summary
        .errors
        .iter()
        .map(|(op, message)| serde_json::json!({ "operation": op.name(), "message": message }))
        .collect();
    outln!(
        "{}",
        serde_json::json!({
            "schema": JSON_SCHEMA,
            "status": if summary.failed() { "error" } else { "ok" },
            "errors": errors,
            "version": env!("CARGO_PKG_VERSION"),
            "distro": summary.distro,
            "dry_run": summary.opts.dry_run,
            "deep": summary.opts.deep,
            "operations": operations,
            "total_freed_bytes": summary.total_freed(),
            "elapsed_secs": summary.elapsed.as_secs_f64(),
            "projects": summary.projects,
        })
    );
}

pub(crate) fn print_json_error(message: &str) {
    outln!(
        "{}",
        serde_json::json!({ "error": message, "status": "error", "schema": JSON_SCHEMA })
    );
}
