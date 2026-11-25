//! What a run prints around the operations: the system header, the final
//! totals, the single `--json` object, and `--json` error objects.

use colored::Colorize;
use std::time::Duration;

use crate::cli::{Op, RunOptions};
use crate::detect::{DiskType, Distro, SystemInfo};
use crate::output;
use crate::projects::ProjectsReport;

pub(crate) struct Summary<'a> {
    pub(crate) distro: &'a str,
    pub(crate) opts: RunOptions,
    /// Bytes freed per operation, in run order.
    pub(crate) results: &'a [(Op, u64)],
    pub(crate) elapsed: Duration,
    pub(crate) projects: Option<&'a ProjectsReport>,
}

impl Summary<'_> {
    fn total_freed(&self) -> u64 {
        self.results.iter().map(|(_, bytes)| bytes).sum()
    }
}

/// The detected system and the mode banners; nothing in `--json` mode.
pub(crate) fn print_system_info(sys: &SystemInfo, opts: RunOptions) {
    if output::is_json() {
        return;
    }
    println!("  {} {}", "System:".white().bold(), sys.pretty_name.cyan());
    println!(
        "  {} {} ({})",
        "Distro:".white().bold(),
        sys.distro.name().cyan(),
        sys.distro.pkg_manager().dimmed()
    );
    if !sys.aur_helpers.is_empty() {
        let names: Vec<&str> = sys.aur_helpers.iter().map(|h| h.bin).collect();
        println!("  {} {}", "AUR:".white().bold(), names.join(", ").cyan());
    }
    if sys.has_flatpak {
        println!("  {} {}", "Flatpak:".white().bold(), "detected ✔".green());
    }
    if sys.has_snap {
        println!("  {} {}", "Snap:".white().bold(), "detected ✔".green());
    }
    // On NixOS it is obvious.
    if sys.has_nix && sys.distro != Distro::Nix {
        println!("  {} {}", "Nix:".white().bold(), "detected ✔".green());
    }
    if sys.disk_type == DiskType::HDD {
        println!(
            "  {} {}",
            "⚠".yellow().bold(),
            "HDD detected — cleanup may take longer".yellow()
        );
    }
    if opts.dry_run && !output::is_quiet() {
        println!();
        println!(
            "  {}",
            "⚠  DRY RUN MODE — no changes will be made".yellow().bold()
        );
    }
    if opts.deep {
        println!();
        println!(
            "  {}",
            "⚠  DEEP CLEAN MODE — aggressive cleaning enabled"
                .red()
                .bold()
        );
    }
}

pub(crate) fn print_no_operation_selected() {
    if output::is_json() {
        print_json_error("no operation selected");
        return;
    }
    println!(
        "  {} No operation selected. Use {} for all, or select specific operations.",
        "✘".red().bold(),
        "--all".cyan()
    );
    println!();
    println!("  Quick start:  {} {}", "oxiclean".green(), "--all".cyan());
    println!("  See help:     {} {}", "oxiclean".green(), "--help".cyan());
    println!();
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
    println!();
    println!("  {rule}");
    println!(
        "  {} {}",
        "⚡ Total freed:".white().bold(),
        output::format_size(summary.total_freed()).green().bold()
    );
    println!(
        "  {} {:.2}s",
        "⏱  Completed in:".white().bold(),
        summary.elapsed.as_secs_f64()
    );
    if summary.opts.dry_run && !output::is_quiet() {
        println!(
            "  {}",
            "📋 This was a dry run — no changes were made"
                .yellow()
                .bold()
        );
    }
    println!("  {rule}");
    println!();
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
    println!(
        "{}",
        serde_json::json!({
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
    println!("{}", serde_json::json!({ "error": message }));
}
