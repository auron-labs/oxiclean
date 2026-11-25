//! Command line: the flags, the operations they select, and the options every
//! operation receives.

use clap::builder::{PossibleValuesParser, TypedValueParser};
use clap::Parser;
use clap::ValueEnum;
use clap_complete::aot::Shell;
use std::path::PathBuf;

use crate::projects;

/// One cleanup operation. Declaration order is the order they run in.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, ValueEnum)]
pub(crate) enum Op {
    Cache,
    Packages,
    Orphans,
    Aur,
    Flatpak,
    Snap,
    Journal,
    Trash,
    Coredumps,
    Tmp,
    Dev,
    Docker,
    Trim,
    Projects,
}

impl Op {
    /// Name used by `--skip` and as the key in the JSON report.
    pub(crate) fn name(self) -> String {
        self.to_possible_value()
            .expect("every operation has a name")
            .get_name()
            .to_owned()
    }

    /// Whether `--all` enables it. Dev caches, Docker data and project
    /// artifacts carry re-download or data-loss costs, and TRIM is filesystem
    /// maintenance rather than cache cleanup, so those are always opt-in.
    pub(crate) fn in_all(self) -> bool {
        !matches!(self, Op::Dev | Op::Docker | Op::Trim | Op::Projects)
    }

    /// Whether it will reach for root, so `main` can cache credentials up
    /// front while it still owns the terminal.
    ///
    /// `Aur` belongs here even though it looks user-level: an AUR helper's
    /// `-Sc` clears the shared pacman cache and calls `sudo` itself, and
    /// root-owned partial downloads are swept out of the way first.
    pub(crate) fn needs_privileges(self) -> bool {
        matches!(
            self,
            Op::Packages
                | Op::Orphans
                | Op::Aur
                | Op::Flatpak
                | Op::Snap
                | Op::Journal
                | Op::Coredumps
                | Op::Trim
        )
    }
}

/// `--skip` accepts exactly the operations `--all` enables.
fn skippable_op() -> impl TypedValueParser<Value = Op> {
    PossibleValuesParser::new(
        Op::value_variants()
            .iter()
            .filter(|op| op.in_all())
            .filter_map(|op| op.to_possible_value()),
    )
    .map(|name| Op::from_str(&name, false).expect("validated against the operation names"))
}

/// Options every operation receives.
#[derive(Debug, Clone, Copy, Default)]
pub(crate) struct RunOptions {
    pub(crate) dry_run: bool,
    pub(crate) deep: bool,
    /// `--yes`. Declined prompts are the default everywhere else, including
    /// `--json`, which never reads stdin.
    pub(crate) yes: bool,
    /// The operation was named by its own flag rather than only by `--all`.
    /// A missing tool is reported then and stays silent under `--all`.
    pub(crate) explicit: bool,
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
pub(crate) struct Cli {
    /// Clean user cache (~/.cache)
    #[arg(short = 'c', long)]
    pub(crate) cache: bool,

    /// Clean package manager cache
    #[arg(short = 'p', long)]
    pub(crate) packages: bool,

    /// Remove orphaned packages
    #[arg(short = 'o', long)]
    pub(crate) orphans: bool,

    /// Clean AUR helper cache (Arch-based only)
    #[arg(short = 'a', long)]
    pub(crate) aur: bool,

    /// Clean Flatpak unused runtimes & cache
    #[arg(short = 'f', long)]
    pub(crate) flatpak: bool,

    /// Clean Snap disabled revisions & cache
    #[arg(short = 's', long)]
    pub(crate) snap: bool,

    /// Vacuum systemd journal logs
    #[arg(short = 'j', long)]
    pub(crate) journal: bool,

    /// Empty trash
    #[arg(short = 't', long)]
    pub(crate) trash: bool,

    /// Clear saved crash dumps (systemd-coredump & Apport). May contain
    /// passwords/keys from crashed processes, so clearing them is a privacy win.
    #[arg(short = 'C', long)]
    pub(crate) coredumps: bool,

    /// Clean stale files and empty directories in /tmp, plus orphaned
    /// ~/.tmpXXXXXX temporary files (24 hours)
    #[arg(long)]
    pub(crate) tmp: bool,

    /// Clean dev-tool caches (npm, pnpm, yarn, bun, deno, pip, uv, poetry,
    /// cargo, go, gradle, maven, composer, gem). Safe by default — caches
    /// that trigger re-downloads need --deep.
    #[arg(short = 'D', long)]
    pub(crate) dev: bool,

    /// Prune stopped Docker containers, unused networks, dangling images (every
    /// unused image with --deep), build cache, and all unused volumes including
    /// named volumes (opt-in; deletes data)
    #[arg(long)]
    pub(crate) docker: bool,

    /// TRIM SSD/NVMe filesystems (fstrim). Filesystem maintenance, not cache
    /// cleanup, so it is NOT included in --all. Trims only fstab-listed mounts
    /// (removable/USB drives are skipped). Needs root.
    #[arg(short = 'T', long)]
    pub(crate) trim: bool,

    /// Run all system cleanup operations (not projects, dev, Docker, or trim)
    #[arg(short = 'A', long)]
    pub(crate) all: bool,

    /// Skip specific operations when using --all (comma-separated). Only
    /// meaningful together with --all; using it otherwise is an error.
    #[arg(long, value_name = "OPS", value_delimiter = ',', value_parser = skippable_op())]
    pub(crate) skip: Vec<Op>,

    /// Enable aggressive/deep cleaning mode
    #[arg(short = 'd', long)]
    pub(crate) deep: bool,

    /// Skip all confirmation prompts
    #[arg(short = 'y', long)]
    pub(crate) yes: bool,

    /// Preview actions without making changes
    #[arg(short = 'n', long)]
    pub(crate) dry_run: bool,

    /// Reduce output: only section headers and action results,
    /// no banner sub-lines, no "info" hints, no "skipped" lines.
    /// Useful for cron and CI runs.
    #[arg(short = 'q', long)]
    pub(crate) quiet: bool,

    /// Emit a single machine-readable JSON object instead of the human report
    /// (implies non-interactive: no banner, no colors, no prompts). For
    /// automation and cron. Destructive prompts are treated as declined unless
    /// --yes/--deep is also given.
    #[arg(long, conflicts_with = "update")]
    pub(crate) json: bool,

    /// Show raw helper command output (captured by default)
    ///
    /// Helpers like pacman, paru, flatpak and journalctl each print several
    /// lines of their own; that output is captured so the report stays
    /// readable. A command that fails replays its stderr either way, so this is
    /// for debugging a package manager that is misbehaving. Ignored with --json,
    /// which must own stdout.
    #[arg(short = 'v', long)]
    pub(crate) verbose: bool,

    /// Print shell completion script to stdout and exit.
    /// Supported values come from clap_complete (bash, zsh, fish, elvish, powershell).
    #[arg(long = "generate-completion", value_name = "SHELL")]
    pub(crate) generate_completion: Option<Shell>,

    /// Update oxiclean to the latest GitHub release (prebuilt-binary installs
    /// only; package-manager installs are told to use their package manager).
    #[arg(short = 'u', long)]
    pub(crate) update: bool,

    /// Scan and clean stale project artifacts below DIR (opt-in; not included in --all)
    #[arg(long, value_name = "DIR", conflicts_with = "update")]
    pub(crate) projects_root: Option<PathBuf>,

    /// Minimum age in whole days for project artifacts (requires --projects-root)
    #[arg(
        long,
        value_name = "DAYS",
        default_value = "7",
        value_parser = projects::parse_min_age,
        requires = "projects_root",
        conflicts_with = "update"
    )]
    pub(crate) projects_min_age: u64,
}

impl Cli {
    pub(crate) fn run_options(&self) -> RunOptions {
        RunOptions {
            dry_run: self.dry_run,
            deep: self.deep,
            yes: self.yes,
            explicit: false,
        }
    }

    /// Whether the operation's own flag was given.
    fn requested(&self, op: Op) -> bool {
        match op {
            Op::Cache => self.cache,
            Op::Packages => self.packages,
            Op::Orphans => self.orphans,
            Op::Aur => self.aur,
            Op::Flatpak => self.flatpak,
            Op::Snap => self.snap,
            Op::Journal => self.journal,
            Op::Trash => self.trash,
            Op::Coredumps => self.coredumps,
            Op::Tmp => self.tmp,
            Op::Dev => self.dev,
            Op::Docker => self.docker,
            Op::Trim => self.trim,
            Op::Projects => self.projects_root.is_some(),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Selected {
    pub(crate) op: Op,
    pub(crate) explicit: bool,
}

/// The operations to run, in run order, resolved from the flags.
///
/// [`Op::Projects`] is not in `ops`: it needs the `--projects-root` directory,
/// so it is held as that directory and runs after every other operation, which
/// is also where it sorts.
///
/// Two invariants are unit-tested: `--all` never selects an operation that is
/// not [`Op::in_all`], and `--skip` only subtracts.
#[derive(Debug)]
pub(crate) struct Selection {
    ops: Vec<Selected>,
    projects_root: Option<PathBuf>,
}

impl Selection {
    /// `--skip` without `--all` is the one usage error left to this layer, so
    /// it reaches `--json` callers as a JSON error object like the rest.
    pub(crate) fn resolve(cli: &Cli) -> Result<Selection, String> {
        if !cli.skip.is_empty() && !cli.all {
            return Err("--skip only works together with --all".to_string());
        }
        let ops = Op::value_variants()
            .iter()
            .filter(|&&op| op != Op::Projects)
            .filter_map(|&op| {
                let explicit = cli.requested(op);
                let selected = (explicit || (cli.all && op.in_all())) && !cli.skip.contains(&op);
                selected.then_some(Selected { op, explicit })
            })
            .collect();
        Ok(Selection {
            ops,
            projects_root: cli.projects_root.clone(),
        })
    }

    pub(crate) fn ops(&self) -> &[Selected] {
        &self.ops
    }

    pub(crate) fn is_empty(&self) -> bool {
        self.ops.is_empty() && self.projects_root.is_none()
    }

    pub(crate) fn needs_privileges(&self) -> bool {
        self.ops.iter().any(|s| s.op.needs_privileges())
    }

    pub(crate) fn contains(&self, op: Op) -> bool {
        match op {
            Op::Projects => self.projects_root.is_some(),
            _ => self.ops.iter().any(|s| s.op == op),
        }
    }

    /// The requested `--projects-root`; [`Op::Projects`] is selected exactly
    /// when it is present.
    pub(crate) fn projects_root(&self) -> Option<&std::path::Path> {
        self.projects_root.as_deref()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parse(args: &[&str]) -> Cli {
        Cli::parse_from(args)
    }

    fn resolve(args: &[&str]) -> Selection {
        Selection::resolve(&parse(args)).unwrap()
    }

    fn ops(selection: &Selection) -> Vec<Op> {
        selection.ops().iter().map(|s| s.op).collect()
    }

    #[test]
    fn test_all_selects_exactly_the_all_operations() {
        let selection = resolve(&["oxiclean", "--all"]);
        use Op::*;
        assert_eq!(
            ops(&selection),
            [Cache, Packages, Orphans, Aur, Flatpak, Snap, Journal, Trash, Coredumps, Tmp]
        );
    }

    #[test]
    fn test_opt_in_operations_run_only_when_named() {
        let selection = resolve(&["oxiclean", "--dev", "--trim"]);
        assert_eq!(ops(&selection), [Op::Dev, Op::Trim]);
        assert!(selection.needs_privileges());
        assert!(selection.ops().iter().all(|s| s.explicit));
    }

    #[test]
    fn test_unprivileged_selections_do_not_need_privileges() {
        for args in [
            &["oxiclean", "--docker"][..],
            &["oxiclean", "--tmp"],
            &["oxiclean", "--cache", "--trash"],
            &["oxiclean", "--projects-root", "/tmp"],
        ] {
            assert!(!resolve(args).needs_privileges(), "{args:?}");
        }
        assert!(resolve(&["oxiclean", "--coredumps"]).needs_privileges());
    }

    #[test]
    fn test_projects_root_travels_with_the_selection() {
        let selection = resolve(&["oxiclean", "--projects-root", "/tmp"]);
        assert!(selection.contains(Op::Projects));
        assert!(!selection.is_empty());
        assert_eq!(
            selection.projects_root(),
            Some(std::path::Path::new("/tmp"))
        );
    }

    #[test]
    fn test_no_flags_selects_nothing() {
        assert!(resolve(&["oxiclean"]).is_empty());
    }

    #[test]
    fn test_skip_only_subtracts_from_all() {
        let selection = resolve(&["oxiclean", "--all", "--skip", "packages,journal,tmp"]);
        assert!(!selection.contains(Op::Packages));
        assert!(!selection.contains(Op::Journal));
        assert!(!selection.contains(Op::Tmp));
        assert!(selection.contains(Op::Cache) && selection.contains(Op::Coredumps));
        assert!(!selection.contains(Op::Dev));
    }

    #[test]
    fn test_all_operations_named_by_all_only_are_not_explicit() {
        let selection = resolve(&["oxiclean", "--all", "--aur"]);
        for selected in selection.ops() {
            assert_eq!(selected.explicit, selected.op == Op::Aur, "{selected:?}");
        }
    }

    #[test]
    fn test_skip_accepts_only_operations_that_all_enables() {
        for op in ["dev", "docker", "trim", "projects", "bogus"] {
            assert!(
                Cli::try_parse_from(["oxiclean", "--all", "--skip", op]).is_err(),
                "{op}"
            );
        }
    }

    #[test]
    fn test_projects_min_age_requires_projects_root() {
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
    fn test_update_conflicts_with_json() {
        assert!(Cli::try_parse_from(["oxiclean", "--update", "--json"]).is_err());
    }

    #[test]
    fn test_skip_without_all_is_rejected() {
        let cli = parse(&["oxiclean", "--cache", "--skip", "packages"]);
        assert!(Selection::resolve(&cli).is_err());
    }
}
