mod clean;
mod detect;
mod dev;
mod docker;
pub mod projects;
mod tmp;
mod update;
mod utils;

use clap::{CommandFactory, Parser};
use clap_complete::aot::{generate, Shell};
use colored::Colorize;
use std::path::PathBuf;
use std::time::{Duration, Instant, SystemTime};

use crate::detect::{AurHelper, DiskType, Distro, Privilege};

/// Everything we detect once at startup. Keeping it in one struct avoids
/// threading six separate parameters through `main()` and the cleanup calls.
struct SystemInfo {
    pretty_name: String,
    distro: Distro,
    aur_helpers: Vec<AurHelper>,
    has_flatpak: bool,
    has_snap: bool,
    has_nix: bool,
    privilege: Privilege,
    disk_type: DiskType,
}

impl SystemInfo {
    fn detect() -> Self {
        Self {
            pretty_name: detect::pretty_name(),
            distro: detect::distro(),
            aur_helpers: {
                // AUR helpers are only meaningful on Arch-family distros.
                if detect::distro() == Distro::Arch {
                    detect::aur_helpers()
                } else {
                    Vec::new()
                }
            },
            has_flatpak: detect::has_flatpak(),
            has_snap: detect::has_snap(),
            has_nix: detect::has_nix(),
            privilege: detect::find_privilege(),
            disk_type: detect::detect_root_disk_type(),
        }
    }
}

/// ⚡ OxiClean — Fast Cross-Distribution Linux System Cleaner
#[derive(Parser)]
#[command(
    name = "oxiclean",
    version,
    about = "Fast cross-distribution Linux system cleaner",
    long_about = "⚡ OxiClean — Fast Cross-Distribution Linux System Cleaner\n\n\
        A comprehensive system cleanup tool that works across all major Linux\n\
        distributions. Detects your distro automatically and runs the\n\
        appropriate cleanup commands.\n\
        \n\
        EXAMPLES:\n  \
        oxiclean --all                  Clean all system operations (with prompts)\n  \
        oxiclean --all --yes            Clean all system operations (no prompts)\n  \
        oxiclean --all --yes --deep     Aggressive clean (no prompts)\n  \
        oxiclean --cache --trash        Only clean cache & trash\n  \
        oxiclean --all --dry-run        Preview system cleanup\n  \
        oxiclean --packages --orphans   Clean pkg cache & orphans only\n  \
        oxiclean --dev                  Clean dev-tool caches (npm, cargo, ...)\n  \
        oxiclean --all --dev --dry-run  Preview everything including dev caches\n  \
        oxiclean --generate-completion bash > ~/.local/share/bash-completion/completions/oxiclean"
)]
struct Cli {
    /// Clean user cache (~/.cache)
    #[arg(short = 'c', long)]
    cache: bool,

    /// Clean package manager cache
    #[arg(short = 'p', long)]
    packages: bool,

    /// Remove orphaned packages
    #[arg(short = 'o', long)]
    orphans: bool,

    /// Clean AUR helper cache (Arch-based only)
    #[arg(short = 'a', long)]
    aur: bool,

    /// Clean Flatpak unused runtimes & cache
    #[arg(short = 'f', long)]
    flatpak: bool,

    /// Clean Snap disabled revisions & cache
    #[arg(short = 's', long)]
    snap: bool,

    /// Vacuum systemd journal logs
    #[arg(short = 'j', long)]
    journal: bool,

    /// Empty trash
    #[arg(short = 't', long)]
    trash: bool,

    /// Clear saved crash dumps (systemd-coredump & Apport). May contain
    /// passwords/keys from crashed processes, so clearing them is a privacy win.
    #[arg(short = 'C', long)]
    coredumps: bool,

    /// Clean stale files and empty directories in /tmp, plus orphaned
    /// ~/.tmpXXXXXX temporary files (24 hours)
    #[arg(long)]
    tmp: bool,

    /// Clean dev-tool caches (npm, pnpm, yarn, bun, deno, pip, uv, poetry,
    /// cargo, go, gradle, maven, composer, gem). Safe by default — caches
    /// that trigger re-downloads need --deep.
    #[arg(short = 'D', long)]
    dev: bool,

    /// Prune stopped Docker containers, unused networks, dangling images (every
    /// unused image with --deep), build cache, and all unused volumes including
    /// named volumes (opt-in; deletes data)
    #[arg(long)]
    docker: bool,

    /// TRIM SSD/NVMe filesystems (fstrim). Filesystem maintenance, not cache
    /// cleanup, so it is NOT included in --all. Trims only fstab-listed mounts
    /// (removable/USB drives are skipped). Needs root.
    #[arg(short = 'T', long)]
    trim: bool,

    /// Run all system cleanup operations (not projects, dev, Docker, or trim)
    #[arg(short = 'A', long)]
    all: bool,

    /// Skip specific operations when using --all (comma-separated). Valid names:
    /// cache, packages, orphans, aur, flatpak, snap, journal, trash, coredumps, tmp.
    /// Only meaningful together with --all; using it otherwise is an error.
    #[arg(long, value_name = "OPS", value_delimiter = ',')]
    skip: Vec<String>,

    /// Enable aggressive/deep cleaning mode
    #[arg(short = 'd', long)]
    deep: bool,

    /// Skip all confirmation prompts
    #[arg(short = 'y', long)]
    yes: bool,

    /// Preview actions without making changes
    #[arg(short = 'n', long)]
    dry_run: bool,

    /// Reduce output: only section headers and action results,
    /// no banner sub-lines, no "info" hints, no "skipped" lines.
    /// Useful for cron and CI runs.
    #[arg(short = 'q', long)]
    quiet: bool,

    /// Emit a single machine-readable JSON object instead of the human report
    /// (implies non-interactive: no banner, no colors, no prompts). For
    /// automation and cron. Destructive prompts are treated as declined unless
    /// --yes/--deep is also given.
    #[arg(long, conflicts_with = "update")]
    json: bool,

    /// Show raw helper command output (captured by default)
    ///
    /// Helpers like pacman, paru, flatpak and journalctl each print several
    /// lines of their own; that output is captured so the report stays
    /// readable. A command that fails replays its stderr either way, so this is
    /// for debugging a package manager that is misbehaving. Ignored with --json,
    /// which must own stdout.
    #[arg(short = 'v', long)]
    verbose: bool,

    /// Print shell completion script to stdout and exit.
    /// Supported values come from clap_complete (bash, zsh, fish, elvish, powershell).
    #[arg(long = "generate-completion", value_name = "SHELL")]
    generate_completion: Option<Shell>,

    /// Update oxiclean to the latest GitHub release (prebuilt-binary installs
    /// only; package-manager installs are told to use their package manager).
    #[arg(short = 'u', long)]
    update: bool,

    /// Scan and clean stale project artifacts below DIR (opt-in; not included in --all)
    #[arg(long, value_name = "DIR", conflicts_with = "update")]
    projects_root: Option<PathBuf>,

    /// Minimum age in whole days for project artifacts (requires --projects-root)
    #[arg(
        long,
        value_name = "DAYS",
        default_value = "7",
        value_parser = projects::parse_min_age,
        requires = "projects_root",
        conflicts_with = "update"
    )]
    projects_min_age: u64,
}

/// The set of cleanup operations to run, resolved from the CLI flags.
///
/// Extracted from `main()` into a pure, testable value so the two safety-
/// critical invariants are guarded by unit tests rather than living as inline
/// `let do_x = ...` lines nobody can assert on:
///   1. `--all` enables the system operations but **never** projects, `--dev`,
///      `--docker`, or `--trim` (those have different trade-offs and are opt-in).
///   2. `--skip` only *subtracts* from `--all`, and only the recognised system
///      operations can be skipped.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
struct Ops {
    cache: bool,
    packages: bool,
    orphans: bool,
    aur: bool,
    flatpak: bool,
    snap: bool,
    journal: bool,
    trash: bool,
    coredumps: bool,
    tmp: bool,
    dev: bool,
    docker: bool,
    trim: bool,
    projects: bool,
}

/// The operations `--all` turns on — and therefore the only names `--skip`
/// accepts. `dev` and `trim` are deliberately absent: they are never part of
/// `--all`, so skipping them would be meaningless.
const SKIPPABLE_OPS: &[&str] = &[
    "cache",
    "packages",
    "orphans",
    "aur",
    "flatpak",
    "snap",
    "journal",
    "trash",
    "coredumps",
    "tmp",
];

impl Ops {
    /// Resolve the requested operations from parsed CLI flags.
    ///
    /// Returns `Err(message)` for user errors (`--skip` without `--all`, or an
    /// unknown skip name) so `main()` can report them uniformly.
    fn resolve(cli: &Cli) -> Result<Ops, String> {
        // `--skip` is a modifier on `--all`; on its own it's almost certainly a
        // mistake (the user listed things to skip but never asked to clean
        // everything). Reject it clearly instead of silently doing nothing.
        if !cli.skip.is_empty() && !cli.all {
            return Err("--skip only works together with --all".to_string());
        }
        for name in &cli.skip {
            let name = name.trim();
            if !SKIPPABLE_OPS.contains(&name) {
                return Err(format!(
                    "unknown --skip operation '{name}'. Valid: {}",
                    SKIPPABLE_OPS.join(", ")
                ));
            }
        }
        let skipped = |op: &str| cli.skip.iter().any(|s| s.trim() == op);

        Ok(Ops {
            cache: (cli.all || cli.cache) && !skipped("cache"),
            packages: (cli.all || cli.packages) && !skipped("packages"),
            orphans: (cli.all || cli.orphans) && !skipped("orphans"),
            aur: (cli.all || cli.aur) && !skipped("aur"),
            flatpak: (cli.all || cli.flatpak) && !skipped("flatpak"),
            snap: (cli.all || cli.snap) && !skipped("snap"),
            journal: (cli.all || cli.journal) && !skipped("journal"),
            trash: (cli.all || cli.trash) && !skipped("trash"),
            coredumps: (cli.all || cli.coredumps) && !skipped("coredumps"),
            tmp: (cli.all || cli.tmp) && !skipped("tmp"),
            // --dev, --docker, and --trim are opt-in ONLY: --all must never enable them.
            // Dev caches carry re-download/rebuild costs, and --trim is SSD
            // maintenance rather than cache cleanup.
            dev: cli.dev,
            docker: cli.docker,
            trim: cli.trim,
            projects: cli.projects_root.is_some(),
        })
    }

    /// True if at least one operation is selected.
    fn any(&self) -> bool {
        self.cache
            || self.packages
            || self.orphans
            || self.aur
            || self.flatpak
            || self.snap
            || self.journal
            || self.trash
            || self.coredumps
            || self.tmp
            || self.dev
            || self.docker
            || self.trim
            || self.projects
    }

    /// True if any selected operation needs elevated privileges.
    /// Operations that will reach for root at some point, so `main()` can cache
    /// credentials up front while it still owns the terminal.
    ///
    /// `aur` belongs here even though it looks user-level: an AUR helper's `-Sc`
    /// clears the *shared* pacman cache and calls `sudo` itself, and we sweep
    /// root-owned partial downloads out of the way first. Without the up-front
    /// prompt those calls hit a terminal that is no longer theirs to read from.
    fn needs_sudo(&self) -> bool {
        self.packages
            || self.orphans
            || self.journal
            || self.flatpak
            || self.snap
            || self.trim
            || self.coredumps
            || self.aur
    }
}

fn main() {
    let cli = Cli::parse();

    if let Some(shell) = cli.generate_completion {
        let mut cmd = Cli::command();
        let mut out = std::io::stdout();
        generate(shell, &mut cmd, "oxiclean", &mut out);
        return;
    }

    // Register --quiet BEFORE anything that might print (including the
    // banner and detection output). --json suppresses human output entirely
    // (only the final JSON object reaches stdout) and forces non-interactive.
    utils::set_quiet(cli.quiet);
    utils::set_json(cli.json);
    // --json must own stdout completely, so it beats --verbose: a machine
    // consumer parsing one JSON line cannot also receive pacman's chatter.
    utils::set_verbose(cli.verbose && !cli.json);

    // Self-update is a standalone mode — it ignores the cleanup flags.
    if cli.update {
        std::process::exit(update::run(cli.yes));
    }

    let ops = match Ops::resolve(&cli) {
        Ok(o) => o,
        Err(msg) => {
            exit_user_error(&msg, cli.json);
        }
    };

    let projects_root = if ops.projects {
        let requested_root = cli
            .projects_root
            .as_deref()
            .expect("projects operation requires a projects root");
        match projects::resolve_projects_root(requested_root) {
            Ok(root) => Some(root),
            Err(error) => exit_invalid_projects_root(&error, requested_root, &cli),
        }
    } else {
        None
    };

    // --json implies non-interactive: destructive prompts must never block on
    // stdin, so treat them like --yes (they're still gated by --deep for the
    // truly aggressive ones via should_deep).
    let yes = cli.yes || cli.json;

    if !ops.any() {
        utils::banner(env!("CARGO_PKG_VERSION"));
        if cli.json {
            println!("{{\"error\":\"no operation selected\"}}");
        } else {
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
        std::process::exit(1);
    }

    // ── Banner ──
    utils::banner(env!("CARGO_PKG_VERSION"));

    // All project candidates in this invocation use the same command time.
    let command_time = SystemTime::now();

    // ── Detect everything once ──
    let sys = SystemInfo::detect();

    // Register the chosen privilege helper globally so that `utils::sudo`
    // (called from every cleanup operation) uses `doas` on systems where
    // that's the available escalator.
    utils::set_privilege(sys.privilege);

    // ── System info ── (suppressed in JSON mode: only the final object prints)
    if !cli.json {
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
        if sys.has_nix && sys.distro != Distro::Nix {
            // Only mention Nix here on non-NixOS systems — on NixOS it's obvious.
            println!("  {} {}", "Nix:".white().bold(), "detected ✔".green());
        }

        // HDD warning: cleanup on a spinning disk can take noticeably longer,
        // and `nix store --optimise` in particular can take hours.
        if sys.disk_type == DiskType::HDD {
            println!(
                "  {} {}",
                "⚠".yellow().bold(),
                "HDD detected — cleanup may take longer".yellow()
            );
        }

        if cli.dry_run && !cli.quiet {
            println!();
            println!(
                "  {}",
                "⚠  DRY RUN MODE — no changes will be made".yellow().bold()
            );
        }
        if cli.deep {
            println!();
            println!(
                "  {}",
                "⚠  DEEP CLEAN MODE — aggressive cleaning enabled"
                    .red()
                    .bold()
            );
        }
    }

    // ── Privilege acquisition ──
    if ops.needs_sudo() && !cli.dry_run {
        if sys.privilege == Privilege::None {
            if cli.json {
                println!("{{\"error\":\"no privilege-escalation tool found (need root, sudo, or doas)\"}}");
            } else {
                utils::error("No privilege-escalation tool found (need root, sudo, or doas).");
                utils::info("Install sudo or doas, or re-run as root, for system-level cleanup.");
                utils::info(
                    "User-level operations (--cache, --trash, --dev, --docker) work without privileges.",
                );
            }
            std::process::exit(1);
        }
        if !utils::acquire_sudo() {
            if cli.json {
                println!("{{\"error\":\"failed to acquire privileges\"}}");
            } else {
                utils::error("Failed to acquire privileges. Exiting.");
            }
            std::process::exit(1);
        }
    }

    // ── Execute ──
    let timer = Instant::now();
    let mut total_freed = 0u64;
    // Per-operation freed bytes, in run order, for the JSON report.
    let mut results: Vec<(&str, u64)> = Vec::new();
    let record = |name: &'static str, bytes: u64, acc: &mut u64, out: &mut Vec<(&str, u64)>| {
        *acc += bytes;
        out.push((name, bytes));
    };

    if ops.cache {
        // The helper list always goes in; `ops.aur` says whether the AUR section
        // will run. A command-driven helper's dir is deferred to that section
        // only when it runs, so the freed bytes land under the right heading
        // without ever leaving the dir uncleaned. A hand-pruned helper's dir is
        // held back either way — it stores state (aura's snapshots) that a
        // wholesale wipe would destroy.
        let f = clean::user_cache(cli.dry_run, &sys.aur_helpers, ops.aur);
        record("cache", f, &mut total_freed, &mut results);
    }

    if ops.packages {
        let mut f = clean::pkg_cache(&sys.distro, cli.deep, cli.dry_run, yes);

        // Nix can be installed on *any* distro (not just NixOS). Run its GC
        // alongside the native package-cache step when /nix/store is present.
        // On NixOS the existing pkg_cache path already handles Nix, so we
        // avoid running it twice.
        if sys.has_nix && sys.distro != Distro::Nix {
            f += clean::nix_gc(cli.deep, cli.dry_run, yes, sys.disk_type);
        }
        record("packages", f, &mut total_freed, &mut results);
    }

    if ops.orphans {
        let f = clean::orphans(&sys.distro, cli.dry_run, yes);
        record("orphans", f, &mut total_freed, &mut results);
    }

    if ops.aur {
        let mut f = 0u64;
        if sys.distro == Distro::Arch {
            // Empty-list handling lives in aur_cache so the skip line is
            // worded in one place.
            f = clean::aur_cache(&sys.aur_helpers, cli.deep, cli.dry_run, yes);
        } else if cli.aur {
            utils::section("AUR Cache");
            utils::skip("Not an Arch-based system — skipped");
        }
        record("aur", f, &mut total_freed, &mut results);
    }

    if ops.flatpak {
        let mut f = 0u64;
        if sys.has_flatpak {
            f = clean::flatpak(cli.deep, cli.dry_run);
        } else if cli.flatpak {
            utils::section("Flatpak");
            utils::skip("Flatpak is not installed — skipped");
        }
        record("flatpak", f, &mut total_freed, &mut results);
    }

    if ops.snap {
        let mut f = 0u64;
        if sys.has_snap {
            f = clean::snap(cli.dry_run);
        } else if cli.snap {
            utils::section("Snap");
            utils::skip("Snap is not installed — skipped");
        }
        record("snap", f, &mut total_freed, &mut results);
    }

    if ops.journal {
        let f = clean::journal(cli.dry_run);
        record("journal", f, &mut total_freed, &mut results);
    }

    if ops.trash {
        let f = clean::trash(cli.dry_run);
        record("trash", f, &mut total_freed, &mut results);
    }

    if ops.coredumps {
        let f = clean::coredumps(cli.dry_run);
        record("coredumps", f, &mut total_freed, &mut results);
    }

    if ops.tmp {
        let f = tmp::run(cli.dry_run);
        record("tmp", f, &mut total_freed, &mut results);
    }

    if ops.dev {
        let f = dev::run(cli.deep, cli.dry_run, yes);
        record("dev", f, &mut total_freed, &mut results);
    }

    if ops.docker {
        let f = docker::run(cli.dry_run, cli.yes, cli.deep);
        record("docker", f, &mut total_freed, &mut results);
    }

    if ops.trim {
        let f = clean::trim(cli.dry_run, sys.disk_type);
        record("trim", f, &mut total_freed, &mut results);
    }

    let mut projects_report = None;
    let mut projects_failed = false;
    if ops.projects {
        let root = projects_root
            .as_deref()
            .expect("projects operation requires a resolved root");
        let config = projects::ProjectsConfig::new(root, cli.projects_min_age, cli.dry_run);
        let report = match projects::run_at_resolved(&config, root, command_time) {
            Ok(report) => report,
            Err(error) => exit_user_error(&error.to_string(), cli.json),
        };
        let bytes = report.bytes();
        projects_failed = report.status != projects::ProjectStatus::Ok;
        if !cli.json {
            print_projects_report(&report);
        }
        record("projects", bytes, &mut total_freed, &mut results);
        projects_report = Some(report);

        match projects::sweep_cargo_targets(root, cli.projects_min_age, cli.dry_run) {
            projects::CargoSweep::Swept(bytes) => {
                let verb = if cli.dry_run { "would trim" } else { "trimmed" };
                utils::success(&format!(
                    "cargo-sweep {verb} {} of stale build output in active Rust targets",
                    utils::format_size(bytes)
                ));
                record("cargo_sweep", bytes, &mut total_freed, &mut results);
            }
            projects::CargoSweep::Failed => utils::warning("cargo-sweep failed or timed out"),
            projects::CargoSweep::NotInstalled => utils::info(
                "Install cargo-sweep to also trim stale build output inside active Rust targets",
            ),
        }
    }

    // ── Summary ──
    let elapsed = timer.elapsed();
    if cli.json {
        print_json_report(
            sys.distro.name(),
            cli.dry_run,
            cli.deep,
            total_freed,
            elapsed,
            &results,
            projects_report.as_ref(),
        );
    } else {
        println!();
        println!(
            "  {}",
            "══════════════════════════════════════════════"
                .cyan()
                .dimmed()
        );
        println!(
            "  {} {}",
            "⚡ Total freed:".white().bold(),
            utils::format_size(total_freed).green().bold()
        );
        println!(
            "  {} {:.2}s",
            "⏱  Completed in:".white().bold(),
            elapsed.as_secs_f64()
        );
        if cli.dry_run && !cli.quiet {
            println!(
                "  {}",
                "📋 This was a dry run — no changes were made"
                    .yellow()
                    .bold()
            );
        }
        println!(
            "  {}",
            "══════════════════════════════════════════════"
                .cyan()
                .dimmed()
        );
        println!();
    }

    if projects_failed {
        std::process::exit(1);
    }
}

fn exit_user_error(message: &str, json: bool) -> ! {
    if json {
        println!("{{\"error\":{}}}", json_string(message));
    } else {
        utils::error(message);
    }
    std::process::exit(2);
}

fn exit_invalid_projects_root(
    error: &projects::ProjectsError,
    requested_root: &std::path::Path,
    cli: &Cli,
) -> ! {
    if cli.json {
        // A rejected root has no canonical value. Preserve the user-supplied
        // context explicitly rather than presenting it as successfully
        // validated, and use the existing incomplete-scan report vocabulary.
        let report = projects::ProjectsReport {
            root: requested_root.to_string_lossy().into_owned(),
            min_age_days: cli.projects_min_age,
            status: projects::ProjectStatus::Incomplete,
            candidates: Vec::new(),
            warnings: vec![projects::ProjectWarning {
                path: ".".to_string(),
                reason: projects::CandidateReason::IncompleteScan,
            }],
        };
        print_json_report(
            detect::distro().name(),
            cli.dry_run,
            cli.deep,
            0,
            Duration::ZERO,
            &[("projects", 0)],
            Some(&report),
        );
    } else {
        utils::error(&error.to_string());
    }
    std::process::exit(2);
}

fn print_projects_report(report: &projects::ProjectsReport) {
    utils::section("Projects");
    let verbose = utils::is_verbose() && !utils::is_quiet();
    for candidate in &report.candidates {
        let age = candidate
            .age_days
            .map(|days| days.to_string())
            .unwrap_or_else(|| "n/a".to_string());
        let reason = candidate
            .reason
            .map(|reason| reason.to_string())
            .unwrap_or_else(|| "incomplete_scan".to_string());
        match candidate.status {
            projects::CandidateStatus::Removed if candidate.merged_worktree => {
                utils::success(&format!(
                    "{} — removed; merged worktree; bytes={}",
                    candidate.path, candidate.bytes
                ))
            }
            projects::CandidateStatus::WouldRemove if candidate.merged_worktree => {
                utils::success(&format!(
                    "{} — would remove; merged worktree; bytes={}",
                    candidate.path, candidate.bytes
                ))
            }
            projects::CandidateStatus::Removed => utils::success(&format!(
                "{} — removed; age={}d; threshold={}d; bytes={}",
                candidate.path, age, candidate.threshold_days, candidate.bytes
            )),
            projects::CandidateStatus::WouldRemove => utils::success(&format!(
                "{} — would remove; age={}d; threshold={}d; bytes={}",
                candidate.path, age, candidate.threshold_days, candidate.bytes
            )),
            projects::CandidateStatus::Recent if verbose => utils::skip(&format!(
                "{} — retained; age={}d; threshold={}d",
                candidate.path, age, candidate.threshold_days
            )),
            projects::CandidateStatus::Skipped
                if candidate
                    .reason
                    .is_some_and(projects::CandidateReason::is_deterministic_exclusion) =>
            {
                if verbose {
                    utils::skip(&format!(
                        "{} — skipped; reason={}; age={}; threshold={}d",
                        candidate.path, reason, age, candidate.threshold_days
                    ));
                }
            }
            projects::CandidateStatus::Skipped if verbose => utils::warning(&format!(
                "{} — preserved; reason={}; age={}; threshold={}d",
                candidate.path, reason, age, candidate.threshold_days
            )),
            projects::CandidateStatus::Failed => utils::error(&format!(
                "{} — deletion failed; reason=deletion_failed; age={}; threshold={}d; bytes={}",
                candidate.path, age, candidate.threshold_days, candidate.bytes
            )),
            // A race that removes the candidate is benign and has no action line.
            projects::CandidateStatus::Disappeared
            | projects::CandidateStatus::Recent
            | projects::CandidateStatus::Skipped => {}
        }
    }

    let recent = report
        .candidates
        .iter()
        .filter(|candidate| candidate.status == projects::CandidateStatus::Recent)
        .count();
    let excluded = report
        .candidates
        .iter()
        .filter(|candidate| {
            candidate.status == projects::CandidateStatus::Skipped
                && candidate
                    .reason
                    .is_some_and(projects::CandidateReason::is_deterministic_exclusion)
        })
        .count();
    if recent + excluded > 0 {
        utils::info(&format!(
            "{recent} recent artifacts retained; {excluded} safely excluded"
        ));
    }
    for line in project_warning_lines(report, verbose) {
        utils::warning(&line);
    }
    if !verbose && (recent + excluded > 0 || !report.warnings.is_empty()) {
        utils::info("Use --verbose for details");
    }

    if report.status == projects::ProjectStatus::Ok
        && !report.candidates.iter().any(|candidate| {
            matches!(
                candidate.status,
                projects::CandidateStatus::Removed | projects::CandidateStatus::WouldRemove
            )
        })
    {
        utils::success("No stale project artifacts found");
    }
}

/// Collapse human warning chatter without changing the detailed JSON report.
fn project_warning_lines(report: &projects::ProjectsReport, verbose: bool) -> Vec<String> {
    let mut groups = std::collections::BTreeMap::<(PathBuf, String), Vec<&str>>::new();
    for warning in &report.warnings {
        if warning.reason == projects::CandidateReason::DeletionFailed
            || (verbose
                && report.candidates.iter().any(|candidate| {
                    candidate.status == projects::CandidateStatus::Skipped
                        && candidate.path == warning.path
                        && candidate.reason == Some(warning.reason)
                }))
        {
            continue;
        }
        let parent = std::path::Path::new(&warning.path)
            .parent()
            .filter(|parent| !parent.as_os_str().is_empty())
            .unwrap_or_else(|| std::path::Path::new("."));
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

/// Escape a string as a JSON string literal (including surrounding quotes).
/// Used only for pre-report error objects; completed reports use serde_json.
fn json_string(s: &str) -> String {
    let mut out = String::with_capacity(s.len() + 2);
    out.push('"');
    for c in s.chars() {
        match c {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c if (c as u32) < 0x20 => out.push_str(&format!("\\u{:04x}", c as u32)),
            c => out.push(c),
        }
    }
    out.push('"');
    out
}

/// Emit the single machine-readable JSON object for `--json`. One line, valid
/// JSON, nothing else on stdout — safe to pipe into `jq`.
fn print_json_report(
    distro: &str,
    dry_run: bool,
    deep: bool,
    total_freed: u64,
    elapsed: std::time::Duration,
    results: &[(&str, u64)],
    projects: Option<&projects::ProjectsReport>,
) {
    let operations = results
        .iter()
        .map(|(name, bytes)| ((*name).to_string(), *bytes))
        .collect::<std::collections::BTreeMap<_, _>>();
    let report = serde_json::json!({
        "version": env!("CARGO_PKG_VERSION"),
        "distro": distro,
        "dry_run": dry_run,
        "deep": deep,
        "operations": operations,
        "total_freed_bytes": total_freed,
        "elapsed_secs": elapsed.as_secs_f64(),
        "projects": projects,
    });
    println!(
        "{}",
        serde_json::to_string(&report).expect("JSON report is serializable")
    );
}

#[cfg(test)]
mod tests {
    use super::*;
    use clap::Parser;

    fn parse(args: &[&str]) -> Cli {
        Cli::parse_from(args)
    }

    // ── The core safety invariant: --all must NEVER pull in --dev or --trim ──

    #[test]
    fn test_all_enables_system_ops_but_not_dev_or_trim() {
        let ops = Ops::resolve(&parse(&["oxiclean", "--all"])).unwrap();
        // Everything --all is supposed to include:
        assert!(ops.cache && ops.packages && ops.orphans && ops.aur);
        assert!(ops.flatpak && ops.snap && ops.journal && ops.trash);
        assert!(ops.coredumps, "--all must include crash-dump cleanup");
        assert!(ops.tmp, "--all must include temporary-file cleanup");
        // The two opt-in-only operations must stay OFF. This is the guard that
        // stops a well-meaning `cli.all || cli.dev` regression from silently
        // wiping dev caches (and re-download-heavy model caches) on --all.
        assert!(!ops.dev, "--all must NEVER enable --dev");
        assert!(!ops.docker, "--all must NEVER enable --docker");
        assert!(!ops.trim, "--all must NEVER enable --trim");
        assert!(!ops.projects, "--all must NEVER enable projects");
    }

    #[test]
    fn test_dev_and_trim_are_opt_in() {
        let ops = Ops::resolve(&parse(&["oxiclean", "--dev", "--trim"])).unwrap();
        assert!(ops.dev && ops.trim);
        // Nothing else got turned on.
        assert!(!ops.cache && !ops.packages && !ops.coredumps);
        assert!(ops.any());
    }

    #[test]
    fn test_docker_is_opt_in_and_needs_no_privileges() {
        let ops = Ops::resolve(&parse(&["oxiclean", "--docker"])).unwrap();
        assert!(ops.docker);
        assert!(ops.any());
        assert!(!ops.needs_sudo());
        assert!(!ops.cache && !ops.dev && !ops.trim);
        assert!(Ops::resolve(&parse(&["oxiclean", "--all", "--skip", "docker"])).is_err());
    }

    #[test]
    fn test_tmp_is_explicit_and_needs_no_privileges() {
        let ops = Ops::resolve(&parse(&["oxiclean", "--tmp"])).unwrap();
        assert!(ops.tmp);
        assert!(ops.any());
        assert!(
            !ops.needs_sudo(),
            "temporary-file cleanup must not acquire privileges"
        );
        assert!(!ops.cache && !ops.packages && !ops.dev && !ops.trim);
    }

    #[test]
    fn test_no_flags_is_empty() {
        let ops = Ops::resolve(&parse(&["oxiclean"])).unwrap();
        assert!(!ops.any());
    }

    // ── --skip: subtraction, validation, and the --all requirement ──

    #[test]
    fn test_skip_subtracts_from_all() {
        let ops = Ops::resolve(&parse(&[
            "oxiclean",
            "--all",
            "--skip",
            "packages,journal,tmp",
        ]))
        .unwrap();
        // Skipped ones are off...
        assert!(!ops.packages, "packages must be skipped");
        assert!(!ops.journal, "journal must be skipped");
        assert!(!ops.tmp, "tmp must be skipped");
        // ...everything else --all provides stays on.
        assert!(ops.cache && ops.orphans && ops.trash && ops.coredumps);
    }

    #[test]
    fn test_skip_without_all_is_error() {
        // --skip on its own is a user mistake, not a silent no-op.
        let err = Ops::resolve(&parse(&["oxiclean", "--cache", "--skip", "packages"]));
        assert!(err.is_err(), "--skip without --all must be rejected");
    }

    #[test]
    fn test_skip_unknown_name_is_error() {
        let err = Ops::resolve(&parse(&["oxiclean", "--all", "--skip", "pacakges"]));
        assert!(err.is_err(), "a misspelled skip name must be rejected");
        // The message should list the valid names so the user can self-correct.
        assert!(err.unwrap_err().contains("packages"));
    }

    #[test]
    fn test_skip_cannot_disable_dev_or_trim() {
        // dev/trim aren't part of --all, so they aren't valid skip names — a
        // user trying to skip them gets a clear error rather than a no-op.
        assert!(Ops::resolve(&parse(&["oxiclean", "--all", "--skip", "dev"])).is_err());
        assert!(Ops::resolve(&parse(&["oxiclean", "--all", "--skip", "trim"])).is_err());
    }

    #[test]
    fn test_needs_sudo_reflects_selection() {
        // A user-level-only selection needs no privileges...
        let ops = Ops::resolve(&parse(&["oxiclean", "--cache", "--trash"])).unwrap();
        assert!(!ops.needs_sudo());
        // ...but coredumps (root-owned dirs) does.
        let ops = Ops::resolve(&parse(&["oxiclean", "--coredumps"])).unwrap();
        assert!(ops.needs_sudo());

        let ops = Ops::resolve(&parse(&["oxiclean", "--projects-root", "/tmp"])).unwrap();
        assert!(ops.projects);
        assert!(
            !ops.needs_sudo(),
            "projects cleanup must never acquire privileges"
        );
    }

    #[test]
    fn test_projects_min_age_is_native_clap_dependency() {
        let error = Cli::try_parse_from(["oxiclean", "--projects-min-age", "3"])
            .err()
            .expect("minimum age without a root must be rejected");
        assert!(error.to_string().contains("--projects-root"));
    }

    #[test]
    fn test_projects_flags_conflict_with_update() {
        assert!(Cli::try_parse_from(["oxiclean", "--update", "--projects-root", "/tmp"]).is_err());
        assert!(Cli::try_parse_from(["oxiclean", "--update", "--projects-min-age", "3"]).is_err());
    }

    #[test]
    fn test_json_conflicts_with_update() {
        let error = Cli::try_parse_from(["oxiclean", "--update", "--json"])
            .err()
            .expect("update has no JSON report schema");
        assert_eq!(error.kind(), clap::error::ErrorKind::ArgumentConflict);
    }

    // ── JSON string encoder ──

    #[test]
    fn project_warnings_group_siblings_and_bound_examples_without_losing_details() {
        let mut report = projects::ProjectsReport {
            root: "/fixture".to_string(),
            min_age_days: 7,
            status: projects::ProjectStatus::Incomplete,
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
            report.warnings.push(projects::ProjectWarning {
                path: path.to_string(),
                reason: projects::CandidateReason::Unreadable,
            });
        }
        report.warnings.push(projects::ProjectWarning {
            path: "repo/storage/app/1".to_string(),
            reason: projects::CandidateReason::ChangedDuringScan,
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

    #[test]
    fn test_json_string_escapes() {
        assert_eq!(json_string("abc"), "\"abc\"");
        assert_eq!(json_string("a\"b"), "\"a\\\"b\"");
        assert_eq!(json_string("a\\b"), "\"a\\\\b\"");
        assert_eq!(json_string("a\nb"), "\"a\\nb\"");
    }
}
