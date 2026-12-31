// `println!` panics on a stdout that cannot be written; use `output::outln!`.
#![cfg_attr(not(test), deny(clippy::print_stdout))]

mod cli;
mod detect;
mod dev;
mod docker;
mod doctor;
mod exec;
mod keep;
mod mounts;
mod output;
mod process;
mod projects;
mod removal;
mod report;
mod roots;
mod skip;
mod system;
#[cfg(test)]
mod test_support;
mod tmp;
mod update;

use colored::Colorize;
use std::ffi::{OsStr, OsString};
use std::path::Path;
use std::time::{Duration, Instant, SystemTime};

use crate::cli::{Cli, Op, RunOptions, Selected, Selection};
use crate::detect::SystemInfo;
use crate::exec::Privilege;
use crate::output::{out, outln};
use crate::report::Summary;

fn main() {
    let args: Vec<OsString> = std::env::args_os().collect();
    let words = args.get(1..).unwrap_or_default();

    // Answer the completion protocol before parsing: a request is not part of
    // the CLI's grammar. `try_parse_from` does not intercept it, unlike `parse`.
    if let Some(answer) = Cli::completion_request(words) {
        out!("{answer}");
        return;
    }

    let refs: Vec<&OsStr> = args.iter().map(OsString::as_os_str).collect();
    let cli = Cli::try_parse_from(&refs).unwrap_or_else(|error| exit_parse_error(&refs, error));

    if let Some(shell) = cli.generate_completion.as_deref() {
        #[expect(clippy::expect_used, reason = "the parser validates the shell name")]
        let shell = usage_rs::complete::Shell::from_name(shell).expect("a validated shell");
        out!("{}", Cli::completion_script(shell));
        return;
    }

    // Before anything that might print, including the banner and detection output.
    output::init(cli.quiet, cli.json, cli.verbose);

    // Before anything looks for or starts a tool.
    let restricted = exec::restrict_environment_for_root();

    // `exec::elevated` uses whichever escalator was found, so `doas` works too.
    exec::set_privilege(exec::find_privilege());

    // After the restriction and the choice of escalator, so that the report
    // describes the machine as a run would find it.
    if cli.doctor {
        let facts = doctor::gather(&SystemInfo::detect(), &restricted);
        if output::is_json() {
            outln!("{}", doctor::json(&facts));
        } else {
            out!("{}", doctor::text(&facts));
        }
        return;
    }

    // Self-update is a standalone mode: it ignores the cleanup flags.
    if cli.update {
        std::process::exit(update::run(cli.yes));
    }

    let selection = Selection::resolve(&cli, &cli::env_text)
        .unwrap_or_else(|message| exit_user_error(&message));
    let projects_root = selection.projects_root().map(|requested| {
        projects::resolve_projects_root(requested)
            .unwrap_or_else(|error| exit_invalid_projects_root(&error, requested, &cli))
    });

    output::banner();
    for warning in &restricted.warnings() {
        output::warning(warning);
    }
    if selection.is_empty() {
        report::print_no_operation_selected(selection.emptied_by_skip());
        std::process::exit(1);
    }

    let opts = cli.run_options();
    let sys = SystemInfo::detect();
    report::print_system_info(&sys, opts, &selection.skipped_by_variable());

    if selection.needs_privileges() && !opts.dry_run {
        acquire_privileges();
    }

    let timer = Instant::now();
    // All project candidates in this invocation use the same command time.
    let command_time = SystemTime::now();
    let mut results: Vec<(Op, u64)> = Vec::new();
    let mut errors: Vec<(Op, String)> = Vec::new();
    let mut projects_report = None;
    let foreign_home = roots::foreign_home();
    for &Selected { op, explicit } in selection.ops() {
        let opts = RunOptions { explicit, ..opts };
        let mark = output::failure_count();
        let freed = match op {
            _ if refused_in_foreign_home(op, &sys, foreign_home.as_deref()) => 0,
            // A command-driven AUR helper's cache is cleaned by the AUR section
            // when it runs; a hand-pruned one's is always held back because it
            // stores state (aura's snapshots) that a wholesale wipe would destroy.
            Op::Cache => system::user_cache(
                opts,
                &sys.aur_helpers,
                selection.contains(Op::Aur),
                selection.keep(),
                selection.skip(),
                selection.contains(Op::Dev),
            ),
            Op::Packages => system::pkg_cache(opts, &sys),
            Op::Orphans => system::orphans(opts, &sys.distro),
            Op::Aur => system::aur_cache(opts, &sys),
            Op::Flatpak => system::flatpak(opts, &sys),
            Op::Snap => system::snap(opts, &sys),
            Op::Journal => system::journal(opts),
            Op::Trash => system::trash(opts),
            Op::Coredumps => system::coredumps(opts),
            Op::Tmp => tmp::run(opts),
            Op::Dev => dev::run(opts, selection.skip()),
            Op::Docker => docker::run(opts),
            Op::Trim => system::trim(opts, &sys),
            Op::Projects => unreachable!("projects run from the selection's root below"),
        };
        results.push((op, freed));
        errors.extend(failures_of(op, mark));
    }
    if let Some(root) = &projects_root {
        let mark = output::failure_count();
        let report = projects::run(cli.projects_min_age.0, opts, root, command_time);
        projects::print_report(&report);
        errors.extend(failures_of(Op::Projects, mark));
        results.push((Op::Projects, report.bytes()));
        projects_report = Some(report);
    }

    let summary = Summary {
        distro: sys.distro.name(),
        opts,
        results: &results,
        elapsed: timer.elapsed(),
        projects: projects_report.as_ref(),
        errors: &errors,
    };
    report::print_summary(&summary);

    if summary.failed() {
        std::process::exit(1);
    }
}

/// Whether `op` works in `home`, a home directory that is not root's while root
/// is running. It is then reported as failed and must not run. An operation that
/// would only say it has nothing to do is not refused.
fn refused_in_foreign_home(op: Op, sys: &SystemInfo, home: Option<&Path>) -> bool {
    let Some(home) = home else {
        return false;
    };
    let section = match op {
        Op::Cache => "User Cache",
        Op::Aur if !sys.aur_helpers.is_empty() => "AUR Cache",
        Op::Flatpak if sys.has_flatpak => "Flatpak",
        Op::Trash => "Trash",
        Op::Dev => "Dev Cache",
        _ => return false,
    };
    output::section(section);
    output::error(&format!(
        "Not run: oxiclean is running as root, but $HOME ({}) is not root's. Run it as the \
         user whose home that is, without sudo: it asks for sudo itself where a step needs it",
        home.display()
    ));
    true
}

/// The failures recorded since `mark`, filed under `op`.
fn failures_of(op: Op, mark: usize) -> impl Iterator<Item = (Op, String)> {
    output::failures_since(mark)
        .into_iter()
        .map(move |message| (op, message))
}

/// Cache credentials while this process still owns the terminal.
#[expect(clippy::exit, reason = "the command line decides the exit status here")]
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
        outln!();
        outln!(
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
/// stdout, like the other usage errors; everything else is usage's own output.
#[expect(
    clippy::exit,
    clippy::print_stderr,
    reason = "usage errors go to stderr and end the run"
)]
fn exit_parse_error<'v>(argv: &[&'v OsStr], error: usage_rs::Error<'static, 'v>) -> ! {
    match error {
        usage_rs::Error::Help { cmd, long } => {
            out!("{}", Cli::render_help(cmd, long).unwrap_or_default());
            std::process::exit(0);
        }
        usage_rs::Error::Version { .. } => {
            outln!("oxiclean {}", env!("CARGO_PKG_VERSION"));
            std::process::exit(0);
        }
        error => {
            let json = argv.iter().any(|arg| *arg == OsStr::new("--json"));
            if json
                && matches!(
                    error,
                    usage_rs::Error::InvalidValue(_) | usage_rs::Error::InvalidChoice { .. }
                )
            {
                let rendered = Cli::render_failure(argv, &error);
                let message = rendered
                    .trim_start_matches("error: ")
                    .split("\n\n")
                    .next()
                    .unwrap_or_default()
                    .replace("\n  ", " ");
                report::print_json_error(&message);
                std::process::exit(2);
            }
            eprint!("{}", Cli::render_failure(argv, &error));
            std::process::exit(2);
        }
    }
}

#[expect(clippy::exit, reason = "the command line decides the exit status here")]
fn exit_user_error(message: &str) -> ! {
    if output::is_json() {
        report::print_json_error(message);
    } else {
        output::error(message);
    }
    std::process::exit(2);
}

#[expect(clippy::exit, reason = "the command line decides the exit status here")]
fn exit_invalid_projects_root(
    error: &projects::InvalidRoot,
    requested_root: &Path,
    cli: &Cli,
) -> ! {
    output::error(&error.to_string());
    if output::is_json() {
        let projects =
            projects::ProjectsReport::for_invalid_root(requested_root, cli.projects_min_age.0);
        let errors: Vec<_> = failures_of(Op::Projects, 0).collect();
        report::print_summary(&Summary {
            distro: detect::distro().name(),
            opts: cli.run_options(),
            results: &[(Op::Projects, 0)],
            elapsed: Duration::ZERO,
            projects: Some(&projects),
            errors: &errors,
        });
    }
    std::process::exit(2);
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::detect::{DiskType, Distro};

    #[test]
    fn test_only_operations_with_work_in_a_foreign_home_are_refused() {
        let sys = SystemInfo {
            pretty_name: String::new(),
            distro: Distro::Arch,
            aur_helpers: Vec::new(),
            has_flatpak: true,
            has_snap: true,
            has_nix: false,
            disk_type: DiskType::SSD,
        };
        let refused: Vec<Op> = [
            Op::Cache,
            Op::Packages,
            Op::Aur,
            Op::Flatpak,
            Op::Snap,
            Op::Journal,
            Op::Trash,
            Op::Dev,
        ]
        .into_iter()
        .filter(|&op| refused_in_foreign_home(op, &sys, Some(Path::new("/home/u"))))
        .collect();
        assert_eq!(refused, [Op::Cache, Op::Flatpak, Op::Trash, Op::Dev]);
        assert!(!refused_in_foreign_home(Op::Cache, &sys, None));
    }
}
