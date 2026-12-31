//! Command line: the flags, the operations they select, and the options every
//! operation receives.

use std::path::PathBuf;
use std::str::FromStr;

use crate::{keep, projects, skip};

/// One cleanup operation. Declaration order is the order they run in.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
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
    /// Every operation, in declaration order.
    pub(crate) const ALL: [Op; 14] = [
        Op::Cache,
        Op::Packages,
        Op::Orphans,
        Op::Aur,
        Op::Flatpak,
        Op::Snap,
        Op::Journal,
        Op::Trash,
        Op::Coredumps,
        Op::Tmp,
        Op::Dev,
        Op::Docker,
        Op::Trim,
        Op::Projects,
    ];

    /// Name used by `--skip` and as the key in the JSON report.
    pub(crate) fn name(self) -> String {
        match self {
            Op::Cache => "cache",
            Op::Packages => "packages",
            Op::Orphans => "orphans",
            Op::Aur => "aur",
            Op::Flatpak => "flatpak",
            Op::Snap => "snap",
            Op::Journal => "journal",
            Op::Trash => "trash",
            Op::Coredumps => "coredumps",
            Op::Tmp => "tmp",
            Op::Dev => "dev",
            Op::Docker => "docker",
            Op::Trim => "trim",
            Op::Projects => "projects",
        }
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

/// A whole number of days, as `--projects-min-age` accepts it.
#[derive(Debug, Clone, Copy)]
pub(crate) struct MinAge(pub(crate) u64);

impl FromStr for MinAge {
    type Err = String;

    fn from_str(value: &str) -> Result<Self, Self::Err> {
        projects::parse_min_age(value).map(MinAge)
    }
}

/// Options every operation receives.
#[derive(Debug, Clone, Copy, Default)]
#[expect(
    clippy::struct_excessive_bools,
    reason = "independent command-line switches"
)]
pub(crate) struct RunOptions {
    pub(crate) dry_run: bool,
    pub(crate) deep: bool,
    /// `--yes`. Declined prompts are the default everywhere else, including
    /// `--json`, which never reads stdin.
    pub(crate) yes: bool,
    /// The operation was named by its own flag rather than only by `--all` or
    /// `--full`. A missing tool is reported then and stays silent otherwise.
    pub(crate) explicit: bool,
}

/// ⚡ OxiClean — Fast Cross-Distribution Linux System Cleaner
#[derive(usage_rs::Cli)]
#[usage(
    bin = "oxiclean",
    version,
    about = "Fast cross-distribution Linux system cleaner",
    long_about = "⚡ OxiClean — Fast Cross-Distribution Linux System Cleaner\n\n\
        A comprehensive system cleanup tool that works across all major Linux\n\
        distributions. Detects your distro automatically and runs the\n\
        appropriate cleanup commands.",
    example("oxiclean --all", help = "Clean all system operations (with prompts)"),
    example(
        "oxiclean --all --yes",
        help = "Clean all system operations (no prompts)"
    ),
    example("oxiclean --all --yes --deep", help = "Aggressive clean (no prompts)"),
    example("oxiclean --cache --trash", help = "Only clean cache & trash"),
    example("oxiclean --all --dry-run", help = "Preview system cleanup"),
    example(
        "oxiclean --packages --orphans",
        help = "Clean pkg cache & orphans only"
    ),
    example("oxiclean --dev", help = "Clean dev-tool caches (npm, cargo, ...)"),
    example(
        "oxiclean --all --dev --dry-run",
        help = "Preview everything including dev caches"
    ),
    example("oxiclean --full --dry-run", help = "Preview the deepest clean"),
    example("oxiclean --doctor", help = "Show what oxiclean finds on this machine"),
    example(
        "oxiclean --generate-completion bash > ~/.local/share/bash-completion/completions/oxiclean",
        help = "Install bash completions"
    ),
    unknown_flags = "error",
    args_override_self = false,
    completion
)]
#[expect(
    clippy::struct_excessive_bools,
    reason = "one field per command-line flag"
)]
pub(crate) struct Cli {
    /// Clean user cache (~/.cache)
    #[usage(short = 'c', long)]
    pub(crate) cache: bool,

    /// Clean package manager cache
    #[usage(short = 'p', long)]
    pub(crate) packages: bool,

    /// Remove orphaned packages
    #[usage(short = 'o', long)]
    pub(crate) orphans: bool,

    /// Clean AUR helper cache (Arch-based only)
    #[usage(short = 'a', long)]
    pub(crate) aur: bool,

    /// Clean Flatpak unused runtimes & cache
    #[usage(short = 'f', long)]
    pub(crate) flatpak: bool,

    /// Clean Snap disabled revisions & cache
    #[usage(short = 's', long)]
    pub(crate) snap: bool,

    /// Vacuum systemd journal logs
    #[usage(short = 'j', long)]
    pub(crate) journal: bool,

    /// Empty trash
    #[usage(short = 't', long)]
    pub(crate) trash: bool,

    /// Clear saved crash dumps (systemd-coredump & Apport). May contain
    /// passwords/keys from crashed processes, so clearing them is a privacy win.
    #[usage(short = 'C', long)]
    pub(crate) coredumps: bool,

    /// Clean stale files and empty directories in /tmp (24 hours) and
    /// /var/tmp (3 days), plus orphaned ~/.tmpXXXXXX temporary files
    #[usage(long)]
    pub(crate) tmp: bool,

    /// Clean dev-tool caches (npm, pnpm, yarn, bun, deno, pip, uv, poetry,
    /// cargo, go, gradle, maven, composer, gem). Safe by default — caches
    /// that trigger re-downloads need --deep.
    #[usage(short = 'D', long)]
    pub(crate) dev: bool,

    /// Prune stopped Docker containers, unused networks, dangling images (every
    /// unused image with --deep), build cache, and all unused volumes including
    /// named volumes (opt-in; deletes data)
    #[usage(long)]
    pub(crate) docker: bool,

    /// TRIM SSD/NVMe filesystems (fstrim). Filesystem maintenance, not cache
    /// cleanup, so it is NOT included in --all. Trims only fstab-listed mounts
    /// (removable/USB drives are skipped). Needs root.
    #[usage(short = 'T', long)]
    pub(crate) trim: bool,

    /// Run all system cleanup operations (not projects, dev, Docker, or trim)
    #[usage(short = 'A', long)]
    pub(crate) all: bool,

    /// Run every operation in deep mode: --all, --dev, --docker, --trim and
    /// --deep. Add --projects-root DIR to include project artifacts.
    #[usage(short = 'F', long)]
    pub(crate) full: bool,

    /// Leave operations (with --all or --full) or dev tools (with --dev or
    /// --full) out of the run, comma-separated. dev, docker and trim can only
    /// be left out of --full. OXICLEAN_SKIP adds names for every run.
    // The choices are for help and completion; `skip::List::check` validates.
    #[usage(
        long,
        value_name = "NAMES",
        delimiter = ',',
        choices_strict = false,
        choices(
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
            "dev",
            "docker",
            "trim",
            "npm",
            "yarn",
            "bun",
            "corepack",
            "pnpm",
            "aube",
            "deno",
            "codex",
            "t3",
            "claude",
            "opencode",
            "gh",
            "mise",
            "pip",
            "uv",
            "pipenv",
            "poetry",
            "conda",
            "ccache",
            "nuget",
            "cargo",
            "rustup",
            "go",
            "golangci-lint",
            "gem",
            "composer",
            "gradle",
            "maven"
        )
    )]
    pub(crate) skip: Vec<String>,

    /// Keep entries of the cache directory when cleaning it (--cache, --all,
    /// --full): names or paths, separated by ':'. A path keeps the whole entry
    /// it lies in. Adds to what is kept anyway and to OXICLEAN_KEEP.
    #[usage(long, value_name = "NAMES")]
    pub(crate) keep: Vec<String>,

    /// Enable aggressive/deep cleaning mode
    #[usage(short = 'd', long)]
    pub(crate) deep: bool,

    /// Skip all confirmation prompts
    #[usage(short = 'y', long)]
    pub(crate) yes: bool,

    /// Preview actions without making changes
    #[usage(short = 'n', long)]
    pub(crate) dry_run: bool,

    /// Reduce output: only section headers and action results,
    /// no banner sub-lines, no "info" hints, no "skipped" lines.
    /// Useful for cron and CI runs.
    #[usage(short = 'q', long)]
    pub(crate) quiet: bool,

    /// Emit a single machine-readable JSON object instead of the human report
    /// (implies non-interactive: no banner, no colors, no prompts). For
    /// automation and cron. Destructive prompts are treated as declined unless
    /// --yes/--deep is also given.
    #[usage(long, conflicts("--update"))]
    pub(crate) json: bool,

    /// Show raw helper command output (captured by default)
    ///
    /// Helpers like pacman, paru, flatpak and journalctl each print several
    /// lines of their own; that output is captured so the report stays
    /// readable. A command that fails replays its stderr either way, so this is
    /// for debugging a package manager that is misbehaving. Ignored with --json,
    /// which must own stdout.
    #[usage(short = 'v', long)]
    pub(crate) verbose: bool,

    /// Print shell completion script to stdout and exit.
    /// Supported values are the shells usage knows (bash, elvish, fish, nu, powershell, zsh).
    #[usage(
        long = "generate-completion",
        value_name = "SHELL",
        choices("bash", "elvish", "fish", "nu", "powershell", "zsh")
    )]
    pub(crate) generate_completion: Option<String>,

    /// Update oxiclean to the latest GitHub release (prebuilt-binary installs
    /// only; package-manager installs are told to use their package manager).
    #[usage(short = 'u', long)]
    pub(crate) update: bool,

    /// Show what oxiclean finds on this machine and what it would refuse, then
    /// exit. Changes nothing and asks for no password. Paths below your home
    /// directory are shown as ~. Works with --json.
    #[usage(
        long,
        conflicts(
            "--cache",
            "--packages",
            "--orphans",
            "--aur",
            "--flatpak",
            "--snap",
            "--journal",
            "--trash",
            "--coredumps",
            "--tmp",
            "--dev",
            "--docker",
            "--trim",
            "--all",
            "--full",
            "--skip",
            "--keep",
            "--deep",
            "--yes",
            "--dry-run",
            "--quiet",
            "--verbose",
            "--generate-completion",
            "--update",
            "--projects-root",
            "--projects-min-age"
        )
    )]
    pub(crate) doctor: bool,

    /// Scan and clean stale project artifacts below DIR (opt-in; not included in --all)
    #[usage(long, value_name = "DIR", conflicts("--update"))]
    pub(crate) projects_root: Option<PathBuf>,

    /// Minimum age in whole days for project artifacts (requires --projects-root)
    #[usage(
        long,
        value_name = "DAYS",
        default = "7",
        requires("--projects-root"),
        conflicts("--update")
    )]
    pub(crate) projects_min_age: MinAge,
}

impl Cli {
    pub(crate) fn run_options(&self) -> RunOptions {
        RunOptions {
            dry_run: self.dry_run,
            deep: self.deep || self.full,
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
/// Three invariants are unit-tested: `--all` never selects an operation that is
/// not [`Op::in_all`], `--full` selects every operation that needs no further
/// argument, and `--skip` and `OXICLEAN_SKIP` only subtract.
#[derive(Debug)]
pub(crate) struct Selection {
    ops: Vec<Selected>,
    projects_root: Option<PathBuf>,
    keep: keep::List,
    skip: skip::List,
    scope: skip::Scope,
}

impl Selection {
    /// Unusable `--skip` and `--keep` values are the usage errors left to
    /// this layer, so they reach `--json` callers as a JSON error object like
    /// the rest. `env` reads a variable, as [`env_text`] does.
    pub(crate) fn resolve(cli: &Cli, env: &EnvText) -> Result<Selection, String> {
        let scope = skip::Scope {
            all: cli.all,
            full: cli.full,
            dev: cli.dev,
        };
        let from_env = if scope.takes_names() {
            env(skip::ENV)?
        } else {
            None
        };
        let skip = skip::List::parse(&cli.skip, from_env.as_deref());
        skip.check(scope)?;
        let ops: Vec<Selected> = Op::ALL
            .iter()
            .filter(|&&op| op != Op::Projects)
            .filter_map(|&op| {
                let explicit = cli.requested(op);
                // Leaving out takes only from what `--all` or `--full` select.
                let left_out =
                    scope.suits(skip::Kind::Operation(op)) && skip.leaves_out(&op.name());
                let selected = (explicit || cli.full || (cli.all && op.in_all())) && !left_out;
                selected.then_some(Selected { op, explicit })
            })
            .collect();
        let cleans_cache = ops.iter().any(|s| s.op == Op::Cache);
        Ok(Selection {
            keep: keep_list(cli, cleans_cache, env)?,
            ops,
            projects_root: cli.projects_root.clone(),
            skip,
            scope,
        })
    }

    /// The names that are left out.
    pub(crate) fn skip(&self) -> &skip::List {
        &self.skip
    }

    /// What `OXICLEAN_SKIP` alone leaves out of this run.
    pub(crate) fn skipped_by_variable(&self) -> Vec<&str> {
        self.skip.left_out_by_the_variable(self.scope)
    }

    /// The flag whose whole selection was left out, when that left nothing to
    /// run.
    pub(crate) fn emptied_by_skip(&self) -> Option<&'static str> {
        if !self.is_empty() {
            None
        } else if self.scope.full {
            Some("--full")
        } else {
            self.scope.all.then_some("--all")
        }
    }

    /// What `--cache` keeps because it was asked to.
    pub(crate) fn keep(&self) -> &keep::List {
        &self.keep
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

/// Reads an environment variable that holds text.
pub(crate) type EnvText = dyn Fn(&str) -> Result<Option<String>, String>;

/// `None` when `name` is not set. A value that is not valid UTF-8 is an error: a
/// setting that cannot be read must not pass for one that is not there.
pub(crate) fn env_text(name: &str) -> Result<Option<String>, String> {
    match std::env::var(name) {
        Ok(value) => Ok(Some(value)),
        Err(std::env::VarError::NotPresent) => Ok(None),
        Err(std::env::VarError::NotUnicode(_)) => Err(format!("{name} is not valid UTF-8")),
    }
}

/// Only a run that cleans the cache reads the variable, so a value it cannot use
/// stops no other run.
fn keep_list(cli: &Cli, cleans_cache: bool, env: &EnvText) -> Result<keep::List, String> {
    if !cleans_cache {
        if cli.keep.is_empty() {
            return Ok(keep::List::default());
        }
        return Err(if cli.all || cli.full {
            "--keep has nothing to keep: --skip cache leaves the cache alone"
        } else {
            "--keep only works when the cache is cleaned (--cache, --all or --full)"
        }
        .to_string());
    }
    let list = keep::List::parse(&cli.keep, env(keep::ENV)?.as_deref());
    match list.problem() {
        Some(why) => Err(why),
        None => Ok(list),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::ffi::OsStr;

    fn argv<'a>(args: &'a [&'a str]) -> Vec<&'a OsStr> {
        args.iter().map(|arg| OsStr::new(*arg)).collect()
    }

    fn parse(args: &[&str]) -> Cli {
        Cli::parse_from_argv(&argv(args)).expect("valid command line")
    }

    fn rejects(args: &[&str]) -> bool {
        let argv = argv(args);
        Cli::parse_from_argv(&argv).is_err()
    }

    fn failure(args: &[&str]) -> String {
        let argv = argv(args);
        let Err(error) = Cli::parse_from_argv(&argv) else {
            panic!("must be rejected")
        };
        Cli::render_failure(&argv, &error)
    }

    /// Resolution with no variable set.
    fn try_resolve(cli: &Cli) -> Result<Selection, String> {
        Selection::resolve(cli, &|_| Ok(None))
    }

    fn resolve(args: &[&str]) -> Selection {
        try_resolve(&parse(args)).unwrap()
    }

    fn ops(selection: &Selection) -> Vec<Op> {
        selection.ops().iter().map(|s| s.op).collect()
    }

    #[test]
    fn test_all_selects_exactly_the_all_operations() {
        use Op::*;
        let selection = resolve(&["oxiclean", "--all"]);
        assert_eq!(
            ops(&selection),
            [Cache, Packages, Orphans, Aur, Flatpak, Snap, Journal, Trash, Coredumps, Tmp]
        );
    }

    #[test]
    fn test_full_selects_every_operation_in_deep_mode() {
        let cli = parse(&["oxiclean", "--full"]);
        assert!(cli.run_options().deep);
        assert!(!cli.run_options().yes, "prompts still apply");

        let selection = try_resolve(&cli).unwrap();
        let every: Vec<Op> = Op::ALL
            .into_iter()
            .filter(|&op| op != Op::Projects)
            .collect();
        assert_eq!(ops(&selection), every);
        assert!(selection.ops().iter().all(|s| !s.explicit));

        let selection = resolve(&["oxiclean", "--full", "--projects-root", "/tmp"]);
        assert!(selection.contains(Op::Projects));

        let selection = resolve(&["oxiclean", "--full", "--skip", "docker,trim,cache"]);
        let kept: Vec<Op> = every
            .into_iter()
            .filter(|op| !matches!(op, Op::Docker | Op::Trim | Op::Cache))
            .collect();
        assert_eq!(ops(&selection), kept);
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
        for op in Op::ALL {
            if op == Op::Projects {
                continue;
            }
            let name = op.name();
            let cli = parse(&["oxiclean", "--all", "--skip", name.as_str()]);
            assert_eq!(try_resolve(&cli).is_ok(), op.in_all(), "{op:?}");
        }
        for name in ["projects", "bogus"] {
            assert!(try_resolve(&parse(&["oxiclean", "--full", "--skip", name])).is_err());
        }
    }

    /// Next to something that cleans, or asks, one of the two would be quietly
    /// ignored. A flag that is added later fails this until the conflicts of
    /// `--doctor` list it.
    #[test]
    fn test_the_doctor_goes_with_nothing_but_json() {
        let kdl = Cli::to_kdl();
        let mut tried = 0;
        for line in kdl.lines().filter_map(|line| line.strip_prefix("flag ")) {
            let long = line
                .split([' ', '"'])
                .find(|word| word.starts_with("--"))
                .expect("every flag has a long name");
            if ["--doctor", "--json", "--help", "--version"].contains(&long) {
                continue;
            }
            let mut args = vec!["oxiclean", "--doctor", long];
            match long {
                "--skip" => args.push("cache"),
                "--keep" => args.push("mozilla"),
                "--generate-completion" => args.push("bash"),
                "--projects-root" => args.push("/x"),
                "--projects-min-age" => args.extend(["7", "--projects-root", "/x"]),
                _ => {}
            }
            let error = Cli::parse_from_argv(&argv(&args)).err();
            assert!(
                matches!(error, Some(usage_rs::Error::ConflictingFlags { .. })),
                "{args:?} was not refused as a conflict"
            );
            tried += 1;
        }
        assert!(tried >= 25, "{tried}");

        let alone = parse(&["oxiclean", "--doctor", "--json"]);
        assert!(alone.doctor && alone.json);
    }

    /// The choices are spelled out in the attribute, so they can fall behind.
    #[test]
    fn test_skip_offers_exactly_the_names_it_takes() {
        let kdl = Cli::to_kdl();
        let at = kdl.find("flag --skip ").expect("--skip is in the spec");
        let choices = kdl[at..]
            .lines()
            .find_map(|line| line.trim_start().strip_prefix("choices strict=#false "))
            .expect("--skip has choices");
        let offered: Vec<&str> = choices.split_whitespace().collect();
        let taken: Vec<String> = Op::ALL
            .into_iter()
            .filter(|&op| op != Op::Projects)
            .map(Op::name)
            .chain(crate::dev::tool_names().map(str::to_string))
            .collect();
        assert_eq!(offered, taken);
    }

    fn skipping(args: &[&str], env: Result<Option<&str>, &str>) -> Result<Selection, String> {
        let env = env
            .map(|value| value.map(str::to_string))
            .map_err(str::to_string);
        Selection::resolve(&parse(args), &move |name| match name {
            skip::ENV => env.clone(),
            _ => Ok(None),
        })
    }

    #[test]
    fn test_the_skip_variable_only_subtracts_from_what_all_and_full_select() {
        let env = Ok(Some("cache,dev,uv"));
        let all = skipping(&["oxiclean", "--all", "--skip", "journal"], env).unwrap();
        assert!(!all.contains(Op::Cache) && !all.contains(Op::Journal));
        assert!(all.contains(Op::Trash) && !all.contains(Op::Dev));
        assert_eq!(all.skipped_by_variable(), ["cache"]);

        // What is named without --all or --full runs.
        let named = skipping(&["oxiclean", "--cache", "--dev"], env).unwrap();
        assert!(named.contains(Op::Cache) && named.contains(Op::Dev));
        assert_eq!(named.skipped_by_variable(), ["uv"]);

        let full = skipping(&["oxiclean", "--full"], env).unwrap();
        assert!(!full.contains(Op::Cache) && !full.contains(Op::Dev));
        assert!(full.contains(Op::Docker));
        assert_eq!(full.skipped_by_variable(), ["cache", "dev", "uv"]);
    }

    #[test]
    fn test_only_a_run_with_something_to_leave_out_of_reads_the_skip_variable() {
        for env in [Ok(Some("pacakges")), Err("unreadable")] {
            assert!(skipping(&["oxiclean", "--trash"], env).is_ok());
            for flag in ["--all", "--full", "--dev"] {
                assert!(skipping(&["oxiclean", flag], env).is_err(), "{flag}");
            }
        }
    }

    #[test]
    fn test_leaving_out_the_whole_selection_is_told_from_selecting_nothing() {
        let every = Op::ALL
            .into_iter()
            .filter(|op| op.in_all())
            .map(Op::name)
            .collect::<Vec<_>>()
            .join(",");
        let emptied = resolve(&["oxiclean", "--all", "--skip", &every]);
        assert_eq!(emptied.emptied_by_skip(), Some("--all"));
        assert_eq!(resolve(&["oxiclean"]).emptied_by_skip(), None);
        assert_eq!(resolve(&["oxiclean", "--all"]).emptied_by_skip(), None);
    }

    #[test]
    fn test_projects_min_age_requires_projects_root() {
        let error = failure(&["oxiclean", "--projects-min-age", "3"]);
        assert!(error.contains("--projects-root"), "{error}");
    }

    #[test]
    fn test_projects_min_age_is_validated() {
        for bad in ["0", "01", "abc"] {
            assert!(
                rejects(&[
                    "oxiclean",
                    "--projects-root",
                    "/tmp",
                    "--projects-min-age",
                    bad
                ]),
                "{bad}"
            );
        }
        let cli = parse(&[
            "oxiclean",
            "--projects-root",
            "/tmp",
            "--projects-min-age",
            "3",
        ]);
        assert_eq!(cli.projects_min_age.0, 3);
        assert_eq!(parse(&["oxiclean"]).projects_min_age.0, 7);
    }

    #[test]
    fn test_projects_flags_conflict_with_update() {
        assert!(rejects(&[
            "oxiclean",
            "--update",
            "--projects-root",
            "/tmp"
        ]));
        assert!(rejects(&[
            "oxiclean",
            "--update",
            "--projects-min-age",
            "3"
        ]));
        // The min-age default must not count as given and conflict on its own.
        assert!(parse(&["oxiclean", "--update"]).update);
    }

    #[test]
    fn test_update_conflicts_with_json() {
        assert!(rejects(&["oxiclean", "--update", "--json"]));
    }

    #[test]
    fn test_every_flag_in_the_spec_has_a_description() {
        let kdl = Cli::to_kdl();
        let flags: Vec<&str> = kdl
            .lines()
            .map(str::trim_start)
            .filter(|line| line.starts_with("flag "))
            .collect();
        assert!(!flags.is_empty(), "{kdl}");
        for flag in flags {
            assert!(flag.contains("help="), "flag without a description: {flag}");
        }
    }

    #[test]
    fn test_skip_without_all_is_rejected() {
        let cli = parse(&["oxiclean", "--cache", "--skip", "packages"]);
        assert!(try_resolve(&cli).is_err());
    }

    fn keeping(args: &[&str], env: Result<Option<&str>, &str>) -> Result<keep::List, String> {
        let env = env
            .map(|value| value.map(str::to_string))
            .map_err(str::to_string);
        Selection::resolve(&parse(args), &move |name| match name {
            keep::ENV => env.clone(),
            _ => Ok(None),
        })
        .map(|selection| selection.keep().clone())
    }

    fn list(flag: &[&str], env: Option<&str>) -> keep::List {
        let flag: Vec<String> = flag.iter().map(std::string::ToString::to_string).collect();
        keep::List::parse(&flag, env)
    }

    #[test]
    fn test_every_selection_that_cleans_the_cache_takes_the_keep_list() {
        for args in [
            &["oxiclean", "--cache", "--keep", "a", "--keep=b:c"][..],
            &["oxiclean", "--all", "--keep", "a", "--keep=b:c"],
            &["oxiclean", "--full", "--keep", "a", "--keep=b:c"],
        ] {
            assert_eq!(
                keeping(args, Ok(Some("d"))),
                Ok(list(&["a", "b:c"], Some("d"))),
                "{args:?}"
            );
        }
    }

    #[test]
    fn test_keep_is_refused_where_the_cache_is_not_cleaned() {
        for args in [
            &["oxiclean", "--keep", "a"][..],
            &["oxiclean", "--packages", "--keep", "a"],
            &["oxiclean", "--dev", "--keep", "a"],
        ] {
            let why = keeping(args, Ok(None)).unwrap_err();
            assert!(why.starts_with("--keep only works"), "{why}");
        }
        let why = keeping(
            &["oxiclean", "--all", "--skip", "cache", "--keep", "a"],
            Ok(None),
        )
        .unwrap_err();
        assert!(why.starts_with("--keep has nothing to keep"), "{why}");
    }

    #[test]
    fn test_only_a_run_that_cleans_the_cache_reads_the_keep_variable() {
        for env in [Ok(Some("../x")), Err("unreadable")] {
            assert_eq!(
                keeping(&["oxiclean", "--dev"], env),
                Ok(keep::List::default())
            );
            let why = keeping(&["oxiclean", "--cache"], env).unwrap_err();
            assert!(
                why == "unreadable" || why.starts_with("OXICLEAN_KEEP: '../x' "),
                "{why}"
            );
        }
    }
}
