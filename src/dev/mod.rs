//! `--dev`: scan and clean developer-tool caches.
//!
//! Each tool is one [`Tool`] descriptor, defined beside its resolver in the
//! ecosystem's module and listed in [`TOOLS`] in display order. A descriptor
//! carries everything the run needs to know about the tool, so a tool cannot
//! be scanned without also being cleaned or guarded.
//!
//! Safety rules:
//!
//! * **Never** delete user-installed binaries (`~/.cargo/bin`,
//!   `~/.npm/lib/node_modules`, etc.). Those are not caches.
//! * **Never** delete poetry virtualenvs — only `~/.cache/pypoetry/cache`.
//! * **pnpm** uses hard-linked stores; deleting the store directory by hand
//!   silently breaks every existing `node_modules`. We must call
//!   `pnpm store prune`.
//! * **go**'s module cache is read-only; `rm -rf` fails. Use `go clean
//!   -modcache`.
//! * **deno**'s directory is not only a cache: `location_data` holds the
//!   localStorage and KV data of the scripts that were run. Only what Deno
//!   downloads or builds is emptied, and `deno clean` is never run.
//! * Anything that makes the next build download, compile or install again is
//!   gated behind `--deep`. Re-extracting from a local `.crate` file doesn't
//!   count as re-download.

mod agents;
mod maven;
mod node;
mod nuget;
mod paths;
mod python;
mod releases;
mod rustup;
mod scope;
mod tools;

use colored::Colorize;
use std::ffi::OsStr;
use std::fs::Metadata;
use std::path::{Path, PathBuf};
use std::time::SystemTime;

use crate::cli::RunOptions;
use crate::removal::MeasuredContents;
use crate::{exec, output, process, roots, skip};
use paths::Paths;
use scope::{Ctx, Invocation, Sizing};

/// One tool's cache row: what it is called and shown as, and how it is
/// resolved, scanned, guarded and cleaned.
struct Tool {
    name: &'static str,
    /// What `--skip` calls the tool; rows of one tool share it.
    skip_name: &'static str,
    /// Short note shown in the summary (e.g. "store prune", "re-extract only").
    note: &'static str,
    /// Cleaning means downloading, compiling or installing again on the next
    /// build, so it needs `--deep`.
    redownload: bool,
    /// Processes that make the cache unsafe to touch.
    busy: Option<Busy>,
    kind: Kind,
}

/// Processes whose presence blocks cleaning. With `under_roots`, only those
/// running from or inside the row's roots count.
struct Busy {
    names: &'static [&'static str],
    argv: &'static [&'static str],
    under_roots: bool,
}

/// Decides whether an entry of a snapshotted directory is still removable.
type Stale = fn(&OsStr, &Metadata, SystemTime) -> bool;

/// How a tool's cache is found, sized and cleaned.
enum Kind {
    /// Delete the resolved directories' contents in place.
    Remove(Paths),
    /// Like `Remove`, for directories that also hold data: only the contents of
    /// the named subdirectories go.
    Subdirs(Paths, &'static [&'static str]),
    /// The owner tool cleans; without it, delete the contents in place.
    OwnerOrRemove(Paths, Owner),
    /// A Go build cache.
    GoBuild(Paths),
    /// Maven's local repository, of which only downloaded versions go.
    Maven(Paths),
    /// The owner tool cleans, so the row exists only while it is installed.
    Owner(Paths, Owner),
    /// Like `Owner`, but the roots hold more than the cache, so the row has no
    /// size. `shallow_only` rows are redundant under `--deep`.
    Unsized {
        paths: Paths,
        owner: Owner,
        shallow_only: bool,
    },
    /// The owner tool reports what it would clean.
    Planned(Planned),
    /// Every installed pnpm prunes its own hard-linked store.
    Pnpm,
    /// Delete the entries of one directory that `stale` selects.
    Selected {
        root: fn() -> Option<PathBuf>,
        stale: Stale,
    },
    /// opencode's per-project snapshot repositories.
    Snapshots(fn() -> Option<PathBuf>),
    /// Bun's cached package versions that a newer cached version supersedes.
    Superseded(Paths),
    /// Superseded releases of an agent harness install.
    Releases(&'static releases::ReleaseLayout),
    /// NuGet's transient locals and global packages, cleaned as one group.
    Nuget,
    /// Pinned Rust toolchains that nothing selects, removed through rustup.
    Toolchains,
}

/// A command a tool uses to clean its own cache.
struct Owner {
    /// The first of these found on `PATH` is run.
    programs: &'static [&'static str],
    args: &'static [&'static str],
    env: &'static [OwnerEnv],
}

enum OwnerEnv {
    Set(&'static str, &'static str),
    /// The row's first root, so the owner acts on the scanned directory.
    Root(&'static str),
    /// The parent of the row's first root.
    ParentOfRoot(&'static str),
}

struct Planned {
    plan: fn() -> Option<Plan>,
    owner: Owner,
    /// The tool's cache directory when it has one, for [`protected_user_cache_paths`].
    cache: fn() -> Option<PathBuf>,
}

/// What an owner tool says it would clean.
struct Plan {
    roots: Vec<PathBuf>,
    /// Bytes the owner expects to reclaim, when it says; otherwise the roots
    /// are walked.
    reclaimable: Option<u64>,
    /// Arguments that limit the owner command to `roots`, when it would
    /// otherwise act on more.
    targets: Vec<String>,
}

impl Owner {
    fn program(&self) -> Option<&'static str> {
        self.programs
            .iter()
            .copied()
            .find(|program| exec::which(program))
    }

    /// Run the owner for `c` with `targets` appended to its arguments, provided
    /// the roots `current` resolves to are still the scanned ones. Returns the
    /// bytes freed.
    fn run(
        &self,
        program: &str,
        targets: &[String],
        c: &DevCache,
        ctx: &Ctx,
        current: Option<Vec<PathBuf>>,
    ) -> u64 {
        #[expect(clippy::expect_used, reason = "rows without roots are not cleaned")]
        let root = c.roots.first().expect("a cleaned row has a root").as_path();
        let envs: Vec<(&str, &Path)> = self
            .env
            .iter()
            .map(|env| match *env {
                OwnerEnv::Set(key, value) => (key, Path::new(value)),
                OwnerEnv::Root(key) => (key, root),
                OwnerEnv::ParentOfRoot(key) => (key, root.parent().unwrap_or(root)),
            })
            .collect();
        let args: Vec<&str> = self
            .args
            .iter()
            .copied()
            .chain(targets.iter().map(String::as_str))
            .collect();
        let command = Invocation {
            program,
            args: &args,
        };
        scope::run_owner(&[c], ctx, current, &[command], &envs)
    }
}

impl Planned {
    fn scan(&self, tool: &'static Tool, ctx: &Ctx) -> Option<DevCache> {
        self.owner.program()?;
        let plan = (self.plan)()?;
        if plan.roots.is_empty() || plan.reclaimable == Some(0) {
            return None;
        }
        let sizing = plan.reclaimable.map_or(Sizing::Walk, Sizing::Reported);
        scope::scan_roots(ctx, tool, Some(plan.roots), sizing)
    }
}

impl Kind {
    fn scan(&self, tool: &'static Tool, ctx: &Ctx) -> Vec<DevCache> {
        let row = match self {
            Kind::Remove(paths) => scope::scan_roots(ctx, tool, paths(), Sizing::Removal),
            Kind::Subdirs(paths, names) => {
                // The parent is validated too: `$HOME/npm` alone would pass.
                let subdirs = paths().and_then(|paths| ctx.validate(paths)).map(|roots| {
                    roots
                        .iter()
                        .flat_map(|root| names.iter().map(|name| root.join(name)))
                        .collect()
                });
                scope::scan_roots(ctx, tool, subdirs, Sizing::Removal)
            }
            Kind::OwnerOrRemove(paths, owner) => {
                let sizing = if owner.program().is_some() {
                    Sizing::Walk
                } else {
                    Sizing::Removal
                };
                scope::scan_roots(ctx, tool, paths(), sizing)
            }
            Kind::GoBuild(paths) => scope::scan_roots(ctx, tool, paths(), Sizing::Walk),
            Kind::Maven(paths) => maven::scan(ctx, tool, paths()),
            Kind::Owner(paths, owner) => owner
                .program()
                .and_then(|_| scope::scan_roots(ctx, tool, paths(), Sizing::Walk)),
            Kind::Unsized {
                paths,
                owner,
                shallow_only,
            } => (owner.program().is_some() && !(*shallow_only && ctx.deep))
                .then(|| scope::scan_roots(ctx, tool, paths(), Sizing::Unsized))
                .flatten(),
            // The `--deep` whole-cache row covers these entries.
            Kind::Superseded(paths) => (!ctx.deep)
                .then(|| node::scan_superseded(ctx, tool, paths()))
                .flatten(),
            Kind::Planned(planned) => planned.scan(tool, ctx),
            Kind::Pnpm => node::scan_pnpm(ctx, tool),
            Kind::Selected { root, stale } => agents::scan_selected(ctx, tool, root(), *stale),
            Kind::Snapshots(root) => agents::scan_snapshots(ctx, tool, root()),
            Kind::Releases(layout) => releases::scan(ctx, tool, layout, (layout.root)()),
            Kind::Nuget => return nuget::scan(ctx, tool),
            Kind::Toolchains => rustup::scan(ctx, tool),
        };
        row.into_iter().collect()
    }

    fn clean(&self, c: &mut DevCache, ctx: &Ctx) -> u64 {
        match self {
            Kind::Remove(_) | Kind::Subdirs(..) => scope::clean_measured(c, ctx, |_, _| true),
            Kind::OwnerOrRemove(paths, owner) => match owner.program() {
                Some(program) => owner.run(program, &[], c, ctx, paths()),
                None => scope::clean_measured(c, ctx, |_, _| true),
            },
            Kind::GoBuild(paths) => tools::clean_go_build(c, ctx, *paths),
            Kind::Maven(_) => maven::clean(c, ctx),
            Kind::Owner(paths, owner) | Kind::Unsized { paths, owner, .. } => owner
                .program()
                .map_or(0, |program| owner.run(program, &[], c, ctx, paths())),
            Kind::Planned(planned) => planned.owner.program().map_or(0, |program| {
                let (current, targets) = match (planned.plan)() {
                    Some(plan) => (Some(plan.roots), plan.targets),
                    None => (None, Vec::new()),
                };
                planned.owner.run(program, &targets, c, ctx, current)
            }),
            Kind::Superseded(_) => node::clean_superseded(c, ctx),
            Kind::Pnpm => node::clean_pnpm(c, ctx),
            Kind::Selected { stale, .. } => agents::clean_selected(c, ctx, *stale),
            Kind::Snapshots(_) => agents::clean_snapshots(c, ctx),
            Kind::Releases(layout) => releases::clean(c, ctx, layout),
            // Cleaned as one group by `clean_group`.
            Kind::Nuget => 0,
            Kind::Toolchains => rustup::clean(c, ctx),
        }
    }

    /// Every directory this tool's rows may touch, wherever the tool is
    /// configured to keep them, whether or not the tool is installed. Probes
    /// are the bounded ones a scan already runs.
    /// `None` only for pnpm, when an installed pnpm cannot report its store
    /// path; yarn's equivalent failure is handled in
    /// [`protected_user_cache_paths`].
    fn cache_paths(&self) -> Option<Vec<PathBuf>> {
        Some(match self {
            Kind::Remove(paths)
            | Kind::Subdirs(paths, _)
            | Kind::OwnerOrRemove(paths, _)
            | Kind::GoBuild(paths)
            | Kind::Maven(paths)
            | Kind::Owner(paths, _)
            | Kind::Superseded(paths)
            | Kind::Unsized { paths, .. } => paths().unwrap_or_default(),
            Kind::Planned(planned) => (planned.cache)().into_iter().collect(),
            Kind::Pnpm => node::pnpm_stores()?,
            Kind::Selected { root, .. } | Kind::Snapshots(root) => root().into_iter().collect(),
            Kind::Releases(layout) => (layout.root)().into_iter().collect(),
            Kind::Nuget => nuget::locals().map(|l| l.roots).unwrap_or_default(),
            // Toolchains live in the rustup home, not a cache.
            Kind::Toolchains => Vec::new(),
        })
    }
}

/// Scan-time state a cleaner needs.
enum Held {
    Nothing,
    /// Directly removable contents, tied to the validated roots they were
    /// snapshotted from.
    Measured(Vec<MeasuredContents>),
    Releases(Box<releases::ReleaseState>),
}

/// A single tool's cache, with everything we need to render the pre-cleanup
/// summary table and to act on it.
struct DevCache {
    tool: &'static Tool,
    name: &'static str,
    size: u64,
    needs_redownload: bool,
    note: &'static str,
    /// Canonical roots the owner command may affect; compared with the roots
    /// resolved again at cleanup time.
    roots: Vec<PathBuf>,
    /// Roots this row's cleanup acts on: `roots` without nested ones. NuGet
    /// keeps its restorable package store deep-gated.
    action_roots: Vec<PathBuf>,
    held: Held,
}

impl DevCache {
    fn new(
        tool: &'static Tool,
        size: u64,
        roots: Vec<PathBuf>,
        action_roots: Vec<PathBuf>,
        held: Held,
    ) -> Self {
        Self {
            tool,
            name: tool.name,
            size,
            needs_redownload: tool.redownload,
            note: tool.note,
            roots,
            action_roots,
            held,
        }
    }

    /// Whether a run in this mode cleans the row.
    fn will_clean(&self, deep: bool) -> bool {
        deep || !self.needs_redownload
    }
}

/// Every tool in the order the summary lists them.
static TOOLS: &[&Tool] = &[
    &node::NPM,
    &node::NPM_VERIFY,
    &node::NPM_LOGS,
    &node::NPX,
    &node::YARN_CLASSIC,
    &node::YARN_BERRY,
    &node::BUN,
    &node::BUN_SUPERSEDED,
    &node::COREPACK,
    &node::PNPM,
    &node::AUBE,
    &node::DENO,
    &agents::CODEX_LOGS,
    &agents::CODEX_STAGING,
    &releases::CODEX_DAEMON,
    &releases::T3_RUNTIME,
    &releases::T3_LOCAL_BUILDS,
    &releases::CLAUDE,
    &agents::OPENCODE,
    &agents::OPENCODE_SNAPSHOTS,
    &tools::GH,
    &tools::MISE,
    &tools::MISE_UNUSED,
    &python::PIP_CACHE,
    &python::UV,
    &python::PIPENV,
    &python::POETRY,
    &python::CONDA,
    &tools::CCACHE,
    &nuget::NUGET,
    &tools::CARGO_REGISTRY_SRC,
    &tools::CARGO_GIT_CHECKOUTS,
    &tools::CARGO_REGISTRY_CACHE,
    &tools::CARGO_GIT_DB,
    &rustup::TOOLCHAINS,
    &tools::GO,
    &tools::GO_BUILD,
    &tools::GO_BUILD_DEFAULT,
    &tools::GOLANGCI_LINT,
    &tools::GEM,
    &tools::COMPOSER,
    &tools::GRADLE_BUILD_CACHE,
    &tools::GRADLE_DEPENDENCIES,
    &tools::MAVEN,
];

/// The names `--skip` knows the tools by, in the order of the summary. The rows
/// of one tool are next to each other in [`TOOLS`].
pub(crate) fn tool_names() -> impl Iterator<Item = &'static str> {
    let mut names: Vec<&'static str> = TOOLS.iter().map(|tool| tool.skip_name).collect();
    names.dedup();
    names.into_iter()
}

/// A tool that is left out is not looked at, so nothing of it is started.
fn scan_all(ctx: &Ctx, skip: &skip::List) -> Vec<DevCache> {
    TOOLS
        .iter()
        .filter(|tool| !skip.leaves_out(tool.skip_name))
        .flat_map(|&tool| tool.kind.scan(tool, ctx))
        .collect()
}

/// The user-cache children dev tools default to, each with the tool's
/// `skip_name`. They stay protected when a tool is relocated, because data left
/// at the default still belongs to it.
const DEFAULT_USER_CACHES: &[(&str, &str)] = &[
    ("uv", "uv"),
    ("pip", "pip"),
    ("pipenv", "pipenv"),
    ("poetry", "pypoetry"),
    ("deno", "deno"),
    ("ccache", "ccache"),
    ("yarn", "yarn"),
    ("gh", "gh"),
    ("mise", "mise"),
    ("corepack", "node"),
    ("opencode", "opencode"),
    ("aube", "aube"),
    ("composer", "composer"),
    ("go", "go-build"),
    ("golangci-lint", "golangci-lint"),
];

/// The tool, by its `skip_name`, whose default location in the user cache is
/// the entry `dir`.
pub(crate) fn default_cache_owner(dir: &str) -> Option<&'static str> {
    DEFAULT_USER_CACHES
        .iter()
        .find(|(_, owned)| *owned == dir)
        .map(|&(tool, _)| tool)
}

/// The variables that move a cache which `--dev` cleans, as `--doctor` names
/// them. A resolver, or a tool that is asked for its cache location, that starts
/// to honour another one belongs here as well.
pub(crate) const MOVABLE_CACHES: &[&str] = &[
    "BUN_INSTALL_CACHE_DIR",
    "CARGO_HOME",
    "CCACHE_DIR",
    "CODEX_HOME",
    "COMPOSER_CACHE_DIR",
    "COREPACK_HOME",
    "DENO_DIR",
    "GEM_PATH",
    "GOCACHE",
    "GOLANGCI_LINT_CACHE",
    "GOMODCACHE",
    "GOPATH",
    "GRADLE_USER_HOME",
    "MISE_CACHE_DIR",
    "MISE_DATA_DIR",
    "NUGET_PACKAGES",
    "PIP_CACHE_DIR",
    "RUSTUP_HOME",
    "T3CODE_HOME",
    "T3CODE_LOCAL_PREFIX",
    "UV_CACHE_DIR",
    "YARN_CACHE_FOLDER",
    "YARN_GLOBAL_FOLDER",
];

/// Every cache directory the `--dev` scan would resolve, wherever the tool is
/// configured to keep it (`CARGO_HOME`, `UV_CACHE_DIR`, `CODEX_HOME`, ...) and
/// whether or not the tool is installed, plus the stores of every installed
/// pnpm, each with the `skip_name` of its tool. Cleaners of shared locations
/// such as `~/.cache` use it to leave what `--dev` owns alone.
///
/// A returned path is the directory a row cleans, which can be a child of the
/// directory a user thinks of as the tool's cache (`~/.cache/pypoetry/cache`,
/// `$CODEX_HOME/log`): a cache entry is dev-owned when it equals, contains or
/// lies inside one of them. Resolution runs the same bounded probes
/// (`PROBE_TIMEOUT`) as a scan, so call it once per run.
///
/// `None` when an installed yarn or pnpm cannot report its cache location: it
/// could be anywhere, so the caller must not delete anything.
pub(crate) fn protected_user_cache_paths() -> Option<Vec<(&'static str, PathBuf)>> {
    if exec::which("yarn") && node::yarn_classic_paths().is_none() {
        return None;
    }
    let mut paths: Vec<(&'static str, PathBuf)> = DEFAULT_USER_CACHES
        .iter()
        .filter_map(|&(tool, dir)| Some((tool, roots::xdg_cache_join(dir)?)))
        .collect();
    for tool in TOOLS {
        for path in tool.kind.cache_paths()? {
            let owned = (tool.skip_name, path);
            if !paths.contains(&owned) {
                paths.push(owned);
            }
        }
    }
    Some(paths)
}

fn cleanable_size(caches: &[DevCache], deep: bool) -> u64 {
    caches
        .iter()
        .filter(|c| c.will_clean(deep))
        .map(|c| c.size)
        .sum()
}

fn print_summary(caches: &[DevCache], deep: bool) {
    if caches.is_empty() {
        output::info("No dev-tool caches detected");
        return;
    }

    let name_width = caches
        .iter()
        .map(|c| c.name.len())
        .max()
        .unwrap_or(8)
        .max(8);

    for c in caches {
        let marker = if c.will_clean(deep) {
            "\u{2713}".green()
        } else {
            "\u{26A0}".yellow()
        };
        let size_str = if c.size == 0 {
            "  --  ".to_string()
        } else {
            output::format_size(c.size)
        };
        output::detail(&format!(
            "\u{2022} {:width$}  {:>10}   {} {}",
            c.name,
            size_str,
            marker,
            c.note.dimmed(),
            width = name_width
        ));
    }

    let total: u64 = caches.iter().map(|c| c.size).sum();
    let to_clean = cleanable_size(caches, deep);
    output::detail(&format!(
        "{} Total: {}   |   Will clean now: {}",
        "\u{2500}".dimmed(),
        output::format_size(total).cyan().bold(),
        output::format_size(to_clean).green().bold()
    ));
    if !deep && total > to_clean {
        output::detail(&format!(
            "{} {}",
            "\u{2139}".blue(),
            "Pass --deep to also clean caches that trigger re-downloads".dimmed()
        ));
    }
}

/// Clean one row unless it is deep-gated or one of its tool's processes may be
/// running. Returns the bytes freed.
fn clean_row(c: &mut DevCache, ctx: &Ctx) -> u64 {
    if c.roots.is_empty() || !c.will_clean(ctx.deep) {
        return 0;
    }
    if let Some(busy) = &c.tool.busy {
        let matcher = process::ProcessMatcher {
            names: busy.names,
            argv: busy.argv,
            under: if busy.under_roots {
                &c.action_roots
            } else {
                &[]
            },
        };
        if ctx.running(&matcher) != Some(false) {
            output::skip(&format!("{} is in use — skipped", c.name));
            return 0;
        }
    }
    c.tool.kind.clean(c, ctx)
}

/// Clean the rows one tool scanned. NuGet's rows share one owner command
/// sequence and scope check; every other tool has a single row.
fn clean_group(rows: &mut [DevCache], ctx: &Ctx) -> u64 {
    match rows[0].tool.kind {
        Kind::Nuget => nuget::clean(rows, ctx),
        _ => rows.iter_mut().map(|row| clean_row(row, ctx)).sum(),
    }
}

pub(crate) fn run(opts: RunOptions, skip: &skip::List) -> u64 {
    let RunOptions {
        dry_run, deep, yes, ..
    } = opts;
    output::section("Dev Cache");

    output::info("Scanning...");
    let ctx = Ctx::new(deep, process::process_running);
    let mut caches = scan_all(&ctx, skip);
    print_summary(&caches, deep);
    if caches.is_empty() {
        return 0;
    }

    if !caches.iter().any(|c| c.will_clean(deep)) {
        output::success("Nothing to clean");
        return 0;
    }

    if dry_run {
        output::info(&format!(
            "[DRY RUN] Would free up to {}",
            output::format_size(cleanable_size(&caches, deep))
        ));
        return 0;
    }

    // Deep mode may clear caches that will need to be downloaded again.
    // Ask once before doing that unless the user already passed --yes.
    if deep
        && caches.iter().any(|c| c.needs_redownload)
        && !yes
        && !output::confirm(
            "Proceed with --deep? This will trigger re-downloads on next build. [y/N]:",
        )
    {
        output::skip("Deep clean cancelled by user");
        return 0;
    }

    let mark = output::failure_count();
    let freed: u64 = caches
        .chunk_by_mut(|a, b| std::ptr::eq(a.tool, b.tool))
        .map(|rows| clean_group(rows, &ctx))
        .sum();
    output::freed(freed, mark);
    freed
}

#[cfg(test)]
mod tests {
    use super::scope::tests::{cache_in, ctx, idle};
    use super::*;
    use crate::test_support::block;
    use std::fs;

    type Running = fn(&process::ProcessMatcher<'_>) -> Option<bool>;

    #[expect(
        clippy::unnecessary_wraps,
        reason = "the signature is fixed by the function pointer it is used as"
    )]
    fn busy(_: &process::ProcessMatcher<'_>) -> Option<bool> {
        Some(true)
    }

    fn unknown(_: &process::ProcessMatcher<'_>) -> Option<bool> {
        None
    }

    #[test]
    fn summary_counts_redownload_rows_only_under_deep() {
        let base = tempfile::tempdir().unwrap();
        let ctx = ctx(&base, idle);
        let cache = cache_in(&base, "repo", &[("a", b"12345")]);
        let row = scope::scan_roots(
            &ctx,
            &tools::GRADLE_DEPENDENCIES,
            Some(vec![cache]),
            Sizing::Removal,
        )
        .unwrap();
        let rows = [row];

        assert_eq!(cleanable_size(&rows, false), 0);
        assert_eq!(cleanable_size(&rows, true), block());
    }

    #[test]
    fn redownload_rows_survive_a_shallow_clean_and_neighbors_survive_a_deep_one() {
        let base = tempfile::tempdir().unwrap();
        let mut ctx = ctx(&base, idle);
        let home = ctx.home.clone().unwrap();
        let cache = home.join(".gradle/caches/modules-2");
        fs::create_dir_all(&cache).unwrap();
        fs::write(cache.join("artifact"), b"cache").unwrap();
        fs::write(home.join(".gradle/gradle.properties"), b"settings").unwrap();
        let scan = |ctx: &Ctx| {
            scope::scan_roots(
                ctx,
                &tools::GRADLE_DEPENDENCIES,
                Some(vec![cache.clone()]),
                Sizing::Removal,
            )
            .unwrap()
        };

        let mut row = scan(&ctx);
        assert_eq!(clean_row(&mut row, &ctx), 0);
        assert!(cache.join("artifact").exists());

        ctx.deep = true;
        let mut row = scan(&ctx);
        assert_eq!(clean_row(&mut row, &ctx), block());
        assert!(!cache.join("artifact").exists());
        assert!(home.join(".gradle/gradle.properties").exists());
    }

    #[test]
    fn busy_or_unknown_process_state_blocks_cleaning() {
        let base = tempfile::tempdir().unwrap();
        let cache = cache_in(&base, "npm/_cacache", &[("entry", b"cache bytes")]);
        for running in [busy as Running, unknown as Running] {
            let mut ctx = ctx(&base, running);
            ctx.deep = true;
            let mut row =
                scope::scan_roots(&ctx, &node::NPM, Some(vec![cache.clone()]), Sizing::Removal)
                    .unwrap();
            assert_eq!(clean_row(&mut row, &ctx), 0);
            assert!(cache.join("entry").exists());
        }
        let mut ctx = ctx(&base, |matcher| {
            assert!(matcher.names.contains(&"npm"));
            Some(false)
        });
        ctx.deep = true;
        let mut row =
            scope::scan_roots(&ctx, &node::NPM, Some(vec![cache.clone()]), Sizing::Removal)
                .unwrap();
        assert_eq!(clean_row(&mut row, &ctx), block());
        assert!(!cache.join("entry").exists());
    }

    #[test]
    fn a_running_tool_is_found_through_the_process_table() {
        let base = tempfile::tempdir().unwrap();
        let mut ctx = Ctx::new(true, process::process_running);
        ctx.home = Some(base.path().join("home"));
        fs::create_dir_all(ctx.home.as_ref().unwrap()).unwrap();
        let cache = cache_in(&base, "npm/_cacache", &[("entry", b"cache bytes")]);
        let mut row =
            scope::scan_roots(&ctx, &node::NPM, Some(vec![cache.clone()]), Sizing::Removal)
                .unwrap();

        let busy = crate::test_support::busy_process("npm", &[]);
        assert_eq!(clean_row(&mut row, &ctx), 0);
        assert!(cache.join("entry").exists());
        drop(busy);
    }

    #[test]
    fn protected_paths_follow_relocated_homes_without_the_tools_installed() {
        let Some(root) = crate::test_support::isolated(
            concat!(
                module_path!(),
                "::protected_paths_follow_relocated_homes_without_the_tools_installed"
            ),
            "",
            |root| {
                fs::create_dir_all(root.join("home")).unwrap();
                fs::create_dir_all(root.join("bin")).unwrap();
                let at = |name: &str| root.join(name).into_os_string();
                vec![
                    ("HOME", at("home")),
                    ("PATH", at("bin")),
                    ("UV_CACHE_DIR", at("uv")),
                    ("PIP_CACHE_DIR", at("pip")),
                    ("DENO_DIR", at("deno")),
                    ("CCACHE_DIR", at("ccache")),
                    ("GOMODCACHE", at("gomod")),
                    ("GOCACHE", at("gocache")),
                    ("CODEX_HOME", at("codex")),
                    ("T3CODE_HOME", at("t3")),
                    ("COREPACK_HOME", at("corepack")),
                    ("BUN_INSTALL_CACHE_DIR", at("bun")),
                    ("MISE_CACHE_DIR", at("mise")),
                    ("YARN_CACHE_FOLDER", at("yarn")),
                    ("CARGO_HOME", at("cargo")),
                    ("GRADLE_USER_HOME", at("gradle")),
                ]
            },
        ) else {
            return;
        };

        let protected: Vec<PathBuf> = protected_user_cache_paths()
            .expect("no yarn or pnpm on the test PATH")
            .into_iter()
            .map(|(_, path)| path)
            .collect();
        for expected in [
            root.join("uv"),
            root.join("pip"),
            root.join("deno"),
            root.join("ccache"),
            root.join("gomod"),
            root.join("gocache"),
            root.join("codex/log"),
            root.join("t3/runtime"),
            root.join("corepack"),
            root.join("bun"),
            root.join("mise"),
            root.join("yarn"),
            root.join("cargo/registry/cache"),
            root.join("gradle/caches/modules-2"),
            root.join("home/.cache/gh"),
            root.join("home/.cache/opencode"),
            root.join("home/.cache/pipenv"),
            root.join("home/.cache/pypoetry/cache"),
            root.join("home/.cache/aube"),
            root.join("home/.cache/composer"),
            root.join("home/.cache/go-build"),
            root.join("home/.npm/_cacache"),
        ] {
            assert!(
                protected.contains(&expected),
                "missing {}",
                expected.display()
            );
        }
        assert!(
            protected.contains(&root.join("home/.cache/uv")),
            "a relocated tool's default cache stays protected"
        );
    }

    /// Rows whose only cleaner is the owner command must not be promised (or
    /// counted in "Will clean now") when that command is not installed.
    #[test]
    fn owner_only_tools_without_their_command_yield_no_row() {
        let Some(root) = crate::test_support::isolated(
            concat!(
                module_path!(),
                "::owner_only_tools_without_their_command_yield_no_row"
            ),
            "",
            |root| {
                let home = root.join("home");
                for owned in [
                    ".cache/gh",
                    ".cache/ccache",
                    ".cache/node/corepack",
                    ".conda/pkgs",
                    "go/pkg/mod",
                ] {
                    fs::create_dir_all(home.join(owned)).unwrap();
                    fs::write(home.join(owned).join("entry"), b"cache").unwrap();
                }
                fs::create_dir_all(root.join("bin")).unwrap();
                vec![
                    ("HOME", home.into_os_string()),
                    ("PATH", root.join("bin").into_os_string()),
                ]
            },
        ) else {
            return;
        };
        let ctx = Ctx::new(true, idle);
        for tool in [
            &tools::GH,
            &tools::CCACHE,
            &tools::GO,
            &python::CONDA,
            &node::COREPACK,
        ] {
            assert!(
                tool.kind.scan(tool, &ctx).is_empty(),
                "{} scanned",
                tool.name
            );
        }
        assert!(root.join("home/.cache/gh/entry").exists());
    }
}
