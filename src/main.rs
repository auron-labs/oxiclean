mod cli;
mod detect;
mod dev;
mod docker;
mod exec;
mod mounts;
mod output;
mod process;
mod projects;
mod removal;
mod report;
mod roots;
mod system;
#[cfg(test)]
mod test_support;
mod tmp;
mod update;

use clap::error::ErrorKind;
use clap::{CommandFactory, Parser};
use clap_complete::aot::generate;
use colored::Colorize;
use std::path::Path;
use std::time::{Duration, Instant, SystemTime};

use crate::cli::{Cli, Op, RunOptions, Selected, Selection};
use crate::detect::SystemInfo;
use crate::exec::Privilege;
use crate::report::Summary;

fn main() {
    let cli = Cli::try_parse().unwrap_or_else(exit_parse_error);

    if let Some(shell) = cli.generate_completion {
        generate(
            shell,
            &mut Cli::command(),
            "oxiclean",
            &mut std::io::stdout(),
        );
        return;
    }

    // Before anything that might print, including the banner and detection output.
    output::init(cli.quiet, cli.json, cli.verbose);

    // `exec::elevated` uses whichever escalator was found, so `doas` works too.
    exec::set_privilege(exec::find_privilege());

    // Self-update is a standalone mode: it ignores the cleanup flags.
    if cli.update {
        std::process::exit(update::run(cli.yes));
    }

    let selection = Selection::resolve(&cli).unwrap_or_else(|message| exit_user_error(&message));
    let projects_root = selection.projects_root().map(|requested| {
        projects::resolve_projects_root(requested)
            .unwrap_or_else(|error| exit_invalid_projects_root(&error, requested, &cli))
    });

    output::banner();
    if selection.is_empty() {
        report::print_no_operation_selected();
        std::process::exit(1);
    }

    let opts = cli.run_options();
    let sys = SystemInfo::detect();
    report::print_system_info(&sys, opts);

    if selection.needs_privileges() && !opts.dry_run {
        acquire_privileges();
    }

    let timer = Instant::now();
    // All project candidates in this invocation use the same command time.
    let command_time = SystemTime::now();
    let mut results: Vec<(Op, u64)> = Vec::new();
    let mut projects_report = None;
    for &Selected { op, explicit } in selection.ops() {
        let opts = RunOptions { explicit, ..opts };
        let freed = match op {
            // A command-driven AUR helper's cache is cleaned by the AUR section
            // when it runs; a hand-pruned one's is always held back because it
            // stores state (aura's snapshots) that a wholesale wipe would destroy.
            Op::Cache => system::user_cache(opts, &sys.aur_helpers, selection.contains(Op::Aur)),
            Op::Packages => system::pkg_cache(opts, &sys),
            Op::Orphans => system::orphans(opts, &sys.distro),
            Op::Aur => system::aur_cache(opts, &sys),
            Op::Flatpak => system::flatpak(opts, &sys),
            Op::Snap => system::snap(opts, &sys),
            Op::Journal => system::journal(opts),
            Op::Trash => system::trash(opts),
            Op::Coredumps => system::coredumps(opts),
            Op::Tmp => tmp::run(opts),
            Op::Dev => dev::run(opts),
            Op::Docker => docker::run(opts),
            Op::Trim => system::trim(opts, &sys),
            Op::Projects => unreachable!("projects run from the selection's root below"),
        };
        results.push((op, freed));
    }
    if let Some(root) = &projects_root {
        let report = projects::run(cli.projects_min_age, opts, root, command_time);
        if !output::is_json() {
            projects::print_report(&report);
        }
        results.push((Op::Projects, report.bytes()));
        projects_report = Some(report);
    }

    report::print_summary(&Summary {
        distro: sys.distro.name(),
        opts,
        results: &results,
        elapsed: timer.elapsed(),
        projects: projects_report.as_ref(),
    });

    if projects_report.is_some_and(|report| report.status != projects::ProjectStatus::Ok) {
        std::process::exit(1);
    }
}

/// Cache credentials while this process still owns the terminal.
fn acquire_privileges() {
    let privilege = exec::privilege();
    if privilege == Privilege::None {
        if output::is_json() {
            report::print_json_error(
                "no privilege-escalation tool found (need root, sudo, or doas)",
            );
        } else {
            output::error("No privilege-escalation tool found (need root, sudo, or doas).");
            output::info("Install sudo or doas, or re-run as root, for system-level cleanup.");
            output::info(
                "User-level operations (--cache, --trash, --dev, --docker) work without privileges.",
            );
        }
        std::process::exit(1);
    }
    if privilege != Privilege::Root && !output::is_json() {
        println!();
        println!(
            "  {}",
            format!("🔐 Requesting privileges ({})...", privilege.name()).yellow()
        );
    }
    if !exec::acquire_privilege(privilege) {
        if output::is_json() {
            report::print_json_error("failed to acquire privileges");
        } else {
            output::error("Failed to acquire privileges. Exiting.");
        }
        std::process::exit(1);
    }
}

/// An invalid option value under `--json` is reported as a JSON error object on
/// stdout, like the other usage errors; everything else is clap's own output.
fn exit_parse_error(error: clap::Error) -> Cli {
    if error.kind() == ErrorKind::InvalidValue && std::env::args_os().any(|arg| arg == "--json") {
        let rendered = error.to_string();
        let message = rendered
            .trim_start_matches("error: ")
            .split("\n\n")
            .next()
            .unwrap_or_default()
            .replace("\n  ", " ");
        report::print_json_error(&message);
        std::process::exit(2);
    }
    error.exit()
}

fn exit_user_error(message: &str) -> ! {
    if output::is_json() {
        report::print_json_error(message);
    } else {
        output::error(message);
    }
    std::process::exit(2);
}

fn exit_invalid_projects_root(
    error: &projects::InvalidRoot,
    requested_root: &Path,
    cli: &Cli,
) -> ! {
    if output::is_json() {
        let projects =
            projects::ProjectsReport::for_invalid_root(requested_root, cli.projects_min_age);
        report::print_summary(&Summary {
            distro: detect::distro().name(),
            opts: cli.run_options(),
            results: &[(Op::Projects, 0)],
            elapsed: Duration::ZERO,
            projects: Some(&projects),
        });
    } else {
        output::error(&error.to_string());
    }
    std::process::exit(2);
}
