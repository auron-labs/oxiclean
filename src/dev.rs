// ═══════════════════════════════════════════════════
//  Dev-tool cache cleanup
// ═══════════════════════════════════════════════════
//
// Each tool exposes a `scan_*` function that reports the size of its cache
// without touching anything, and a `clean_*` function that performs the
// cleanup. Splitting the two phases lets us print a nice summary first,
// then act — and lets the user see exactly what would be touched
// in `--dry-run`.
//
// Safety rules:
//
// * **Never** delete user-installed binaries (`~/.cargo/bin`,
//   `~/.npm/lib/node_modules`, etc.). Those are not caches.
// * **Never** delete poetry virtualenvs — only `~/.cache/pypoetry/cache`.
// * **pnpm** uses hard-linked stores; deleting the store directory by hand
//   silently breaks every existing `node_modules`. We must call
//   `pnpm store prune`.
// * **go**'s module cache is read-only; `rm -rf` fails. Use `go clean
//   -modcache`.
// * Anything that triggers a re-download on next build is gated behind
//   `--deep`. Re-extracting from a local `.crate` file doesn't count as
//   re-download.

use colored::Colorize;
use std::ffi::{OsStr, OsString};
use std::fs::{File, Metadata, OpenOptions};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::{MetadataExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime};

use crate::utils;

// ─── Display ─────────────────────────────────────────

/// A single dev-tool's cache, with everything we need to render the
/// pre-cleanup summary table and to act on it.
pub struct DevCache {
    pub name: &'static str,
    pub size: u64,
    /// `true` if cleaning will force a re-download on the next build.
    /// Gated behind `--deep`.
    pub needs_redownload: bool,
    /// Short note shown in the summary (e.g. "store prune", "re-extract only").
    pub note: &'static str,
    /// Canonical cache roots measured during the scan. Command cleaners retain
    /// the complete set so their destructive scope can be checked before use.
    roots: Vec<PathBuf>,
    /// Roots directly affected by this entry's cleanup. Usually this is every
    /// scanned root; NuGet keeps its restorable package store deep-gated.
    action_roots: Vec<PathBuf>,
    /// Present only for directly removable cache contents. Each snapshot is
    /// tied to the validated canonical root captured during scanning.
    measured: Option<Vec<utils::MeasuredContents>>,
    /// Scan-time state for a superseded agent-harness release row.
    releases: Option<ReleaseState>,
}

/// An agent harness install that keeps superseded releases beside the ones
/// it can still select.
struct ReleaseLayout {
    name: &'static str,
    releases_dir: &'static str,
    /// Releases the harness may still select, or `None` when its pointers
    /// cannot be read completely.
    keep_set: fn(&Path, &Path) -> Option<Vec<OsString>>,
    is_release: fn(&OsStr, &Metadata, &Path) -> bool,
    /// Codex serialises installs through `install.lock`; the row holds it from
    /// scan to cleanup.
    install_lock: bool,
}

const CODEX_DAEMON_RELEASES: ReleaseLayout = ReleaseLayout {
    name: "codex daemon releases",
    releases_dir: "releases",
    keep_set: codex_daemon_keep_set,
    is_release: is_codex_release,
    install_lock: true,
};

const T3_RUNTIME_VERSIONS: ReleaseLayout = ReleaseLayout {
    name: "t3 runtime versions",
    releases_dir: "versions",
    keep_set: t3_runtime_keep_set,
    is_release: is_t3_runtime_version,
    install_lock: false,
};

const CLAUDE_VERSIONS: ReleaseLayout = ReleaseLayout {
    name: "claude versions",
    releases_dir: "versions",
    keep_set: claude_keep_set,
    is_release: is_claude_version,
    install_lock: false,
};

struct InstallLock {
    file: File,
    path: PathBuf,
    identity: (u64, u64),
}

struct ReleaseState {
    layout: &'static ReleaseLayout,
    lock: Option<InstallLock>,
    root_identity: (u64, u64),
    releases_identity: (u64, u64),
    keep: Vec<OsString>,
    candidates: Vec<(PathBuf, (u64, u64))>,
    release_is_idle: fn(&Path) -> bool,
}

/// A dev-cache run reports the first unsafe or unresolvable scope only. More
/// warnings would add noise without making a skipped destructive action safer.
struct ScopeWarnings {
    deep: bool,
    emitted: bool,
}

impl ScopeWarnings {
    fn new(deep: bool) -> Self {
        Self {
            deep,
            emitted: false,
        }
    }

    fn report(&mut self, name: &str) {
        if self.emitted {
            return;
        }
        self.emitted = true;
        let mode = if self.deep { "deep" } else { "shallow" };
        utils::warning(&format!(
            "Skipped {name} dev-cache scope in {mode} mode: affected roots could not be validated"
        ));
    }
}

// ─── Path helpers ────────────────────────────────────

fn home_join(suffix: &str) -> Option<PathBuf> {
    utils::home_dir().map(|h| PathBuf::from(h).join(suffix))
}

fn xdg_cache_join(suffix: &str) -> Option<PathBuf> {
    std::env::var_os("XDG_CACHE_HOME")
        .filter(|path| !path.is_empty())
        .map(PathBuf::from)
        .map(|path| path.join(suffix))
        .or_else(|| home_join(&format!(".cache/{suffix}")))
}

fn gh_cache_paths() -> Option<Vec<PathBuf>> {
    xdg_cache_join("gh").map(|path| vec![path])
}

fn mise_cache_paths() -> Option<Vec<PathBuf>> {
    if let Some(path) = configured_path("MISE_CACHE_DIR") {
        return Some(vec![path]);
    }
    if utils::which("mise") {
        return utils::capture_user("mise", &["cache", "path"], utils::PROBE_TIMEOUT)
            .and_then(|output| utils::parse_single_path(&output))
            .map(|path| vec![path]);
    }
    xdg_cache_join("mise").map(|path| vec![path])
}

fn xdg_data_join(suffix: &str) -> Option<PathBuf> {
    std::env::var_os("XDG_DATA_HOME")
        .filter(|path| !path.is_empty())
        .map(PathBuf::from)
        .map(|path| path.join(suffix))
        .or_else(|| home_join(&format!(".local/share/{suffix}")))
}

fn configured_path(var: &str) -> Option<PathBuf> {
    std::env::var_os(var)
        .filter(|path| !path.is_empty())
        .map(PathBuf::from)
}

fn cargo_home_join(suffix: &str) -> Option<PathBuf> {
    configured_path("CARGO_HOME")
        .map(|path| path.join(suffix))
        .or_else(|| home_join(&format!(".cargo/{suffix}")))
}

fn gradle_home_join(suffix: &str) -> Option<PathBuf> {
    configured_path("GRADLE_USER_HOME")
        .or_else(|| home_join(".gradle"))
        .map(|path| path.join(suffix))
}

fn corepack_home_paths() -> Option<Vec<PathBuf>> {
    configured_path("COREPACK_HOME")
        .or_else(|| xdg_cache_join("node/corepack"))
        .map(|path| vec![path])
}

/// Install directories of tool versions no tracked mise config or stub selects.
fn mise_prunable_paths() -> Option<Vec<PathBuf>> {
    if !utils::which("mise") {
        return None;
    }
    let output = utils::capture_user(
        "mise",
        &["ls", "--prunable", "--json"],
        utils::OWNER_TIMEOUT,
    )?;
    parse_mise_prunable(&output)
}

fn parse_mise_prunable(output: &str) -> Option<Vec<PathBuf>> {
    let tools: serde_json::Map<String, serde_json::Value> = serde_json::from_str(output).ok()?;
    let mut paths = Vec::new();
    for versions in tools.values() {
        for version in versions.as_array()? {
            if version.get("installed")?.as_bool()? {
                let path = PathBuf::from(version.get("install_path")?.as_str()?);
                if !path.is_absolute() {
                    return None;
                }
                paths.push(path);
            }
        }
    }
    Some(paths)
}

/// aube's own dry-run plan: every root `aube store prune` may modify and the
/// upper bound of bytes it would reclaim.
struct AubePrunePlan {
    roots: Vec<PathBuf>,
    reclaimable: u64,
}

fn aube_prune_plan() -> Option<AubePrunePlan> {
    if !utils::which("aube") {
        return None;
    }
    let output = utils::capture_user(
        "aube",
        &["store", "prune", "--dry-run", "--json"],
        utils::OWNER_TIMEOUT,
    )?;
    parse_aube_prune_plan(&output)
}

fn parse_aube_prune_plan(output: &str) -> Option<AubePrunePlan> {
    let plan: serde_json::Value = serde_json::from_str(output).ok()?;
    if plan.get("schemaVersion")?.as_u64()? != 1 {
        return None;
    }
    let mut roots = Vec::new();
    for root in plan.get("mutationRoots")?.as_array()? {
        // The other kinds (lock files, the project registry, index and
        // content directories) live inside these two trees.
        if matches!(root.get("kind")?.as_str()?, "store" | "globalVirtualStore") {
            let path = PathBuf::from(root.get("path")?.as_str()?);
            if !path.is_absolute() {
                return None;
            }
            roots.push(path);
        }
    }
    Some(AubePrunePlan {
        roots,
        reclaimable: plan.get("reclaimableBytesUpperBound")?.as_u64()?,
    })
}

fn aube_store_paths() -> Option<Vec<PathBuf>> {
    aube_prune_plan().map(|plan| plan.roots)
}

const OPENCODE_SNAPSHOT_RETENTION: Duration = Duration::from_secs(30 * 24 * 60 * 60);

/// opencode keeps one git repository per project worktree under
/// `snapshot/<project>/<worktree>` for undo. A repository is prunable once
/// its worktree is gone, or after a month without a new snapshot.
fn prunable_opencode_snapshot(repo: &Path, metadata: &Metadata, now: SystemTime) -> bool {
    if !metadata.is_dir() || metadata.file_type().is_symlink() {
        return false;
    }
    let Ok(config) = std::fs::read_to_string(repo.join("config")) else {
        return false;
    };
    let Some(worktree) = config
        .lines()
        .find_map(|line| line.trim().strip_prefix("worktree = "))
        .map(Path::new)
        .filter(|worktree| worktree.is_absolute())
    else {
        return false;
    };
    match std::fs::symlink_metadata(worktree) {
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return true,
        Err(_) => return false,
        Ok(_) => {}
    }
    ["", "index", "HEAD"]
        .iter()
        .filter_map(|name| {
            std::fs::symlink_metadata(repo.join(name))
                .ok()?
                .modified()
                .ok()
        })
        .max()
        .and_then(|last_used| now.duration_since(last_used).ok())
        .is_some_and(|age| age > OPENCODE_SNAPSHOT_RETENTION)
}

const CODEX_LOG_RETENTION: Duration = Duration::from_secs(30 * 24 * 60 * 60);
const CODEX_MARKETPLACE_STAGING_RETENTION: Duration = Duration::from_secs(24 * 60 * 60);

fn codex_log_paths(codex_home: Option<PathBuf>, home: Option<&Path>) -> Option<Vec<PathBuf>> {
    codex_home
        .or_else(|| home.map(|path| path.join(".codex")))
        .map(|path| vec![path.join("log")])
}

fn configured_codex_log_paths(home: Option<&Path>) -> Option<Vec<PathBuf>> {
    codex_log_paths(configured_path("CODEX_HOME"), home)
}

fn codex_daemon_path(codex_home: Option<PathBuf>, home: Option<&Path>) -> Option<PathBuf> {
    codex_home
        .or_else(|| home.map(|path| path.join(".codex")))
        .map(|path| path.join("packages/app-server-daemon"))
}

fn codex_marketplace_staging_path(
    codex_home: Option<PathBuf>,
    home: Option<&Path>,
) -> Option<PathBuf> {
    codex_home
        .or_else(|| home.map(|path| path.join(".codex")))
        .map(|path| path.join(".tmp/marketplaces/.staging"))
}

fn stale_codex_log(name: &OsStr, metadata: &Metadata, now: SystemTime) -> bool {
    metadata.is_file()
        && !name
            .as_bytes()
            .windows(b".sqlite".len())
            .any(|window| window == b".sqlite")
        && metadata
            .modified()
            .ok()
            .and_then(|modified| now.duration_since(modified).ok())
            .is_some_and(|age| age > CODEX_LOG_RETENTION)
}

fn stale_codex_marketplace_upgrade(name: &OsStr, metadata: &Metadata, now: SystemTime) -> bool {
    metadata.is_dir()
        && !metadata.file_type().is_symlink()
        && name.as_bytes().starts_with(b"marketplace-upgrade-")
        && metadata
            .modified()
            .ok()
            .and_then(|modified| now.duration_since(modified).ok())
            .is_some_and(|age| age > CODEX_MARKETPLACE_STAGING_RETENTION)
}

/// Parse an OS path list, rejecting empty entries which would otherwise imply
/// the current working directory.
fn parse_path_list(output: &str) -> Option<Vec<PathBuf>> {
    if output.lines().count() != 1 || output.trim().is_empty() {
        return None;
    }
    let paths: Vec<PathBuf> = std::env::split_paths(output.trim()).collect();
    (!paths.is_empty() && paths.iter().all(|path| !path.as_os_str().is_empty())).then_some(paths)
}

fn toolchain_count(output: &str) -> usize {
    output
        .lines()
        .filter(|line| !line.trim().is_empty())
        .count()
}

/// Parse all Conda package directories; `conda clean` can affect each one.
fn parse_conda_pkgs_dirs(json: &str) -> Option<Vec<PathBuf>> {
    let info = serde_json::from_str::<serde_json::Value>(json).ok()?;
    let dirs = info.get("pkgs_dirs")?.as_array()?;
    let paths: Option<Vec<PathBuf>> = dirs
        .iter()
        .map(|value| {
            value
                .as_str()
                .filter(|path| !path.is_empty())
                .map(PathBuf::from)
        })
        .collect();
    paths.filter(|paths| !paths.is_empty())
}

#[derive(Debug, PartialEq, Eq)]
struct NugetLocals {
    roots: Vec<PathBuf>,
    transient_roots: Vec<PathBuf>,
    global_packages: PathBuf,
}

/// Parse the complete output of `dotnet nuget locals all --list`.
fn parse_nuget_locals(output: &str) -> Option<NugetLocals> {
    let mut roots = Vec::new();
    let mut http_cache = None;
    let mut temp = None;
    let mut plugins_cache = None;
    let mut global_packages = None;
    for line in output.lines().filter(|line| !line.trim().is_empty()) {
        let (kind, path) = line.split_once(':')?;
        let kind = kind.trim();
        let path = PathBuf::from(path.trim());
        if path.as_os_str().is_empty() || roots.contains(&path) {
            return None;
        }
        match kind {
            "http-cache" => {
                if http_cache.replace(path.clone()).is_some() {
                    return None;
                }
            }
            "temp" => {
                if temp.replace(path.clone()).is_some() {
                    return None;
                }
            }
            "plugins-cache" => {
                if plugins_cache.replace(path.clone()).is_some() {
                    return None;
                }
            }
            "global-packages" => {
                if global_packages.replace(path.clone()).is_some() {
                    return None;
                }
            }
            _ => return None,
        }
        roots.push(path);
    }
    let global_packages = global_packages?;
    let transient_roots = vec![http_cache?, temp?, plugins_cache?];
    roots.contains(&global_packages).then_some(NugetLocals {
        roots,
        transient_roots,
        global_packages,
    })
}

fn pnpm_binaries() -> Vec<PathBuf> {
    let executable = |path: &Path| {
        std::fs::metadata(path)
            .is_ok_and(|metadata| metadata.is_file() && metadata.permissions().mode() & 0o111 != 0)
    };
    let mut binaries = Vec::new();
    if let (Some(path), Ok(current_dir)) = (std::env::var_os("PATH"), std::env::current_dir()) {
        if let Some(binary) = std::env::split_paths(&path)
            .map(|dir| {
                let binary = dir.join("pnpm");
                if binary.is_absolute() {
                    binary
                } else {
                    current_dir.join(binary)
                }
            })
            .find(|path| executable(path))
        {
            binaries.push(binary);
        }
    }

    let mise_data = configured_path("MISE_DATA_DIR").or_else(|| xdg_data_join("mise"));
    if let Some(installs) = mise_data.map(|path| path.join("installs/pnpm")) {
        if let Ok(entries) = std::fs::read_dir(installs) {
            let mut installed: Vec<_> = entries
                .flatten()
                .map(|entry| entry.path().join("bin/pnpm"))
                .filter(|path| executable(path))
                .collect();
            installed.sort();
            for binary in installed {
                if !binaries.contains(&binary) {
                    binaries.push(binary);
                }
            }
        }
    }
    binaries
}

fn pnpm_store_plans() -> Option<Vec<(PathBuf, PathBuf)>> {
    let mut plans: Vec<(PathBuf, PathBuf)> = Vec::new();
    let mut stores = Vec::new();
    for binary in pnpm_binaries() {
        let command = binary.to_str()?;
        let store = utils::capture_user(command, &["store", "path"], utils::PROBE_TIMEOUT)
            .and_then(|output| utils::parse_single_path(&output))?;
        let Ok(canonical) = std::fs::canonicalize(&store) else {
            continue;
        };
        if let Some(index) = stores.iter().position(|known| known == &canonical) {
            if plans[index].1 != canonical && store == canonical {
                plans[index] = (binary, store);
            }
        } else {
            stores.push(canonical);
            plans.push((binary, store));
        }
    }
    (!plans.is_empty()).then_some(plans)
}

fn pnpm_store_paths() -> Option<Vec<PathBuf>> {
    Some(
        pnpm_store_plans()?
            .into_iter()
            .map(|(_, store)| store)
            .collect(),
    )
}

fn npm_cache_root() -> Option<PathBuf> {
    if utils::which("npm") {
        return utils::capture_user("npm", &["config", "get", "cache"], utils::PROBE_TIMEOUT)
            .and_then(|output| utils::parse_single_path(&output));
    }
    home_join(".npm")
}

fn npm_cacache_paths() -> Option<Vec<PathBuf>> {
    npm_cache_root().map(|root| vec![root.join("_cacache")])
}

fn npx_cache_paths() -> Option<Vec<PathBuf>> {
    npm_cache_root().map(|root| vec![root.join("_npx")])
}

fn yarn_major_version(output: &str) -> Option<u64> {
    let version = output.trim();
    if version.is_empty() || version.lines().count() != 1 {
        return None;
    }
    version.split('.').next()?.parse().ok()
}

fn yarn_cache_dir(output: &str) -> Option<PathBuf> {
    utils::parse_single_path(output).filter(|path| path.is_absolute())
}

pub(crate) fn yarn_classic_paths() -> Option<PathBuf> {
    if let Some(path) = configured_path("YARN_CACHE_FOLDER") {
        return Some(path);
    }
    if !utils::which("yarn") {
        return xdg_cache_join("yarn");
    }

    match utils::capture_user("yarn", &["--version"], utils::PROBE_TIMEOUT)
        .as_deref()
        .and_then(yarn_major_version)
    {
        Some(1) => utils::capture_user("yarn", &["cache", "dir"], utils::PROBE_TIMEOUT)
            .as_deref()
            .and_then(yarn_cache_dir),
        Some(_) => xdg_cache_join("yarn"),
        None => None,
    }
}

fn yarn_berry_paths() -> Option<PathBuf> {
    configured_path("YARN_GLOBAL_FOLDER")
        .or_else(|| home_join(".yarn/berry"))
        .map(|path| path.join("cache"))
}

fn npm_logs_paths() -> Option<Vec<PathBuf>> {
    if utils::which("npm") {
        return utils::capture_user("npm", &["config", "get", "logs-dir"], utils::PROBE_TIMEOUT)
            .and_then(|output| utils::parse_single_path(&output))
            .map(|path| vec![path]);
    }
    home_join(".npm/_logs").map(|path| vec![path])
}

fn bun_cache_paths() -> Option<Vec<PathBuf>> {
    if utils::which("bun") {
        return utils::capture_user("bun", &["pm", "cache"], utils::PROBE_TIMEOUT)
            .and_then(|output| utils::parse_single_path(&output))
            .map(|path| vec![path]);
    }
    configured_path("BUN_INSTALL_CACHE_DIR")
        .or_else(|| home_join(".bun/install/cache"))
        .map(|path| vec![path])
}

fn go_modcache_paths() -> Option<Vec<PathBuf>> {
    if let Some(path) = configured_path("GOMODCACHE") {
        return Some(vec![path]);
    }
    if let Some(paths) = std::env::var("GOPATH")
        .ok()
        .and_then(|value| parse_path_list(&value))
    {
        return Some(paths.into_iter().map(|path| path.join("pkg/mod")).collect());
    }
    if utils::which("go") {
        return utils::capture_user("go", &["env", "GOMODCACHE"], utils::PROBE_TIMEOUT)
            .and_then(|output| utils::parse_single_path(&output))
            .map(|path| vec![path]);
    }
    home_join("go/pkg/mod").map(|path| vec![path])
}

fn uv_cache_paths() -> Option<Vec<PathBuf>> {
    if let Some(path) = configured_path("UV_CACHE_DIR") {
        return Some(vec![path]);
    }
    if utils::which("uv") {
        return utils::capture_user("uv", &["cache", "dir"], utils::PROBE_TIMEOUT)
            .and_then(|output| utils::parse_single_path(&output))
            .map(|path| vec![path]);
    }
    xdg_cache_join("uv").map(|path| vec![path])
}

fn deno_dir_paths() -> Option<Vec<PathBuf>> {
    if let Some(path) = configured_path("DENO_DIR") {
        return Some(vec![path]);
    }
    if utils::which("deno") {
        return utils::capture_user("deno", &["info", "--json"], utils::PROBE_TIMEOUT)
            .and_then(|output| {
                serde_json::from_str::<serde_json::Value>(&output)
                    .ok()?
                    .get("denoDir")?
                    .as_str()
                    .filter(|path| !path.is_empty())
                    .map(PathBuf::from)
            })
            .map(|path| vec![path]);
    }
    xdg_cache_join("deno").map(|path| vec![path])
}

fn conda_cache_paths() -> Option<Vec<PathBuf>> {
    if utils::which("conda") {
        return utils::capture_user("conda", &["info", "--json"], utils::PROBE_TIMEOUT)
            .and_then(|output| parse_conda_pkgs_dirs(&output));
    }
    home_join(".conda/pkgs").map(|path| vec![path])
}

/// Parse ccache's complete `--show-config` report and retain its effective
/// cache directory. The source prefix identifies each setting as ccache output
/// rather than a bare path emitted by an error message.
fn parse_ccache_cache_dir(output: &str) -> Option<PathBuf> {
    let mut cache_dir = None;
    for line in output.lines() {
        let (source, setting) = line.split_once(") ")?;
        if source.len() == 1 || !source.starts_with('(') {
            return None;
        }
        let (key, value) = setting.split_once(" = ")?;
        if key.is_empty() {
            return None;
        }
        if key == "cache_dir" {
            let path = (!value.is_empty()).then(|| PathBuf::from(value))?;
            if cache_dir.replace(path).is_some() {
                return None;
            }
        }
    }
    cache_dir
}

fn ccache_dir_paths() -> Option<Vec<PathBuf>> {
    if utils::which("ccache") {
        return utils::capture_user("ccache", &["--show-config"], utils::PROBE_TIMEOUT)
            .and_then(|output| parse_ccache_cache_dir(&output))
            .map(|path| vec![path]);
    }
    configured_path("CCACHE_DIR")
        .map(|path| vec![path])
        .or_else(|| xdg_cache_join("ccache").map(|path| vec![path]))
}

fn pip_command() -> Option<&'static str> {
    ["pip", "pip3"]
        .into_iter()
        .find(|command| utils::which(command))
}

fn pip_cache_paths() -> Option<Vec<PathBuf>> {
    if let Some(path) = configured_path("PIP_CACHE_DIR") {
        return Some(vec![path]);
    }
    if let Some(pip) = pip_command() {
        return utils::capture_user(pip, &["cache", "dir"], utils::PROBE_TIMEOUT)
            .and_then(|output| utils::parse_single_path(&output))
            .map(|path| vec![path]);
    }
    xdg_cache_join("pip").map(|path| vec![path])
}

const COMPOSER_CACHE_SETTINGS: [&str; 4] = [
    "cache-dir",
    "cache-files-dir",
    "cache-repo-dir",
    "cache-vcs-dir",
];

/// Composer's `--absolute` output retains the configured expression followed
/// by its resolved path for values derived from `cache-dir`.
fn parse_composer_cache_value(value: &str) -> Option<PathBuf> {
    let path = if value.starts_with('{') {
        value.rsplit_once(" (")?.1.strip_suffix(')')?
    } else {
        value
    };
    (!path.is_empty()).then(|| PathBuf::from(path))
}

/// Parse all paths affected by `composer clear-cache`. A partial report could
/// hide a separately configured cache subdirectory, so require every setting.
fn parse_composer_cache_paths(output: &str) -> Option<Vec<PathBuf>> {
    let mut paths: [Option<PathBuf>; 4] = [None, None, None, None];
    for line in output.lines() {
        let (key, value) = line.strip_prefix('[')?.split_once("] ")?;
        let Some(index) = COMPOSER_CACHE_SETTINGS
            .iter()
            .position(|expected| key == *expected)
        else {
            continue;
        };
        if paths[index]
            .replace(parse_composer_cache_value(value)?)
            .is_some()
        {
            return None;
        }
    }
    paths.into_iter().collect()
}

fn complete_composer_cache_paths(output: Option<&str>) -> Option<Vec<PathBuf>> {
    output.and_then(parse_composer_cache_paths)
}

fn composer_has_project_config() -> bool {
    configured_path("COMPOSER").is_some_and(|path| path.is_file())
        || Path::new("composer.json").is_file()
}

fn composer_cache_paths() -> Option<Vec<PathBuf>> {
    if !utils::which("composer") {
        return None;
    }
    let args = if composer_has_project_config() {
        vec!["config", "--list", "--absolute", "--no-interaction"]
    } else {
        vec![
            "config",
            "--global",
            "--list",
            "--absolute",
            "--no-interaction",
        ]
    };
    let output = utils::capture_user("composer", &args, utils::PROBE_TIMEOUT);
    complete_composer_cache_paths(output.as_deref())
}

fn nuget_locals() -> Option<NugetLocals> {
    utils::which("dotnet")
        .then(|| {
            utils::capture_user(
                "dotnet",
                &["nuget", "locals", "all", "--list"],
                utils::PROBE_TIMEOUT,
            )
        })
        .flatten()
        .and_then(|output| parse_nuget_locals(&output))
}

fn nuget_cache_paths() -> Option<Vec<PathBuf>> {
    nuget_locals().map(|locals| locals.roots)
}

fn gem_cache_paths() -> Option<Vec<PathBuf>> {
    if let Some(paths) = std::env::var("GEM_PATH")
        .ok()
        .and_then(|value| parse_path_list(&value))
    {
        return Some(paths);
    }
    utils::capture_user("gem", &["env", "path"], utils::PROBE_TIMEOUT)
        .and_then(|output| parse_path_list(&output))
}

// ─── Scanners (read-only) ────────────────────────────

/// Validate every root before inspecting it. One unsafe configured root makes
/// a command's scope unknowable, so reject the complete cache rather than
/// quietly using only the roots that happened to be safe.
fn validate_cache_roots(paths: Vec<PathBuf>, home: Option<&Path>) -> Option<Vec<PathBuf>> {
    let home = home?;
    let mut roots = Vec::new();
    for path in paths {
        match utils::validate_user_cache_root(&path, home) {
            utils::UserCacheRoot::Safe(path) => {
                if roots.contains(&path) {
                    return None;
                }
                roots.push(path);
            }
            utils::UserCacheRoot::Missing => {}
            utils::UserCacheRoot::Unsafe(_) => return None,
        }
    }
    Some(roots)
}

/// Keep a complete root set for scope validation while measuring each nested
/// tree only once. For example, Composer's default child caches live under its
/// configured `cache-dir`.
fn non_overlapping_roots(roots: &[PathBuf]) -> Vec<PathBuf> {
    roots
        .iter()
        .filter(|root| {
            !roots
                .iter()
                .any(|other| other != *root && root.starts_with(other))
        })
        .cloned()
        .collect()
}

fn roots_overlap(left: &Path, right: &Path) -> bool {
    left.starts_with(right) || right.starts_with(left)
}

fn nuget_roots_are_disjoint(transient_roots: &[PathBuf], global_roots: &[PathBuf]) -> bool {
    transient_roots.iter().all(|transient| {
        global_roots
            .iter()
            .all(|global| !roots_overlap(transient, global))
    })
}

fn scan_paths(
    name: &'static str,
    paths: Option<Vec<PathBuf>>,
    note: &'static str,
    needs_redownload: bool,
    warnings: &mut ScopeWarnings,
) -> Option<DevCache> {
    let measure = name == "composer"
        || match name {
            "pip" => pip_command().is_none(),
            "deno" | "uv" => !utils::which(name),
            _ => false,
        };
    scan_paths_with_measure(name, paths, note, needs_redownload, measure, warnings)
}

fn scan_paths_with_measure(
    name: &'static str,
    paths: Option<Vec<PathBuf>>,
    note: &'static str,
    needs_redownload: bool,
    measure: bool,
    warnings: &mut ScopeWarnings,
) -> Option<DevCache> {
    let Some(roots) = paths
        .and_then(|paths| validate_cache_roots(paths, utils::home_dir().as_deref().map(Path::new)))
    else {
        warnings.report(name);
        return None;
    };
    let action_roots = non_overlapping_roots(&roots);
    let (size, measured) = if measure {
        let snapshots: Option<Vec<_>> = action_roots
            .iter()
            .map(|root| utils::MeasuredContents::scan(root).ok())
            .collect();
        let Some(snapshots) = snapshots else {
            warnings.report(name);
            return None;
        };
        let Some(size) = snapshots
            .iter()
            .try_fold(0u64, |total, snapshot| total.checked_add(snapshot.bytes()))
        else {
            warnings.report(name);
            return None;
        };
        (size, Some(snapshots))
    } else {
        (
            action_roots.iter().map(|path| utils::dir_size(path)).sum(),
            None,
        )
    };
    if size == 0 {
        return None;
    }
    Some(DevCache {
        name,
        size,
        needs_redownload,
        note,
        roots,
        action_roots,
        measured,
        releases: None,
    })
}

fn scan_nuget(warnings: &mut ScopeWarnings) -> Vec<DevCache> {
    let Some(locals) = nuget_locals() else {
        warnings.report("nuget");
        return Vec::new();
    };
    let home = utils::home_dir();
    let Some(roots) = validate_cache_roots(locals.roots, home.as_deref().map(Path::new)) else {
        warnings.report("nuget");
        return Vec::new();
    };
    let Some(transient_roots) =
        validate_cache_roots(locals.transient_roots, home.as_deref().map(Path::new))
    else {
        warnings.report("nuget");
        return Vec::new();
    };
    let Some(global_roots) =
        validate_cache_roots(vec![locals.global_packages], home.as_deref().map(Path::new))
    else {
        warnings.report("nuget");
        return Vec::new();
    };

    if global_roots.len() != 1
        || !nuget_roots_are_disjoint(&transient_roots, &global_roots)
        || !transient_roots.iter().all(|root| roots.contains(root))
        || !global_roots.iter().all(|root| roots.contains(root))
    {
        warnings.report("nuget");
        return Vec::new();
    }

    let mut caches = Vec::new();
    let transient_size = transient_roots
        .iter()
        .map(|path| utils::dir_size(path))
        .sum();
    if transient_size > 0 {
        caches.push(DevCache {
            name: "nuget",
            size: transient_size,
            needs_redownload: false,
            note: "transient locals",
            roots: roots.clone(),
            action_roots: transient_roots,
            measured: None,
            releases: None,
        });
    }
    let global_size = global_roots.iter().map(|path| utils::dir_size(path)).sum();
    if global_size > 0 {
        caches.push(DevCache {
            name: "nuget global packages",
            size: global_size,
            needs_redownload: true,
            note: "re-download on next build",
            roots,
            action_roots: global_roots,
            measured: None,
            releases: None,
        });
    }
    caches
}

fn scan_simple(
    name: &'static str,
    path: Option<PathBuf>,
    note: &'static str,
    warnings: &mut ScopeWarnings,
) -> Option<DevCache> {
    scan_paths_with_measure(
        name,
        path.map(|path| vec![path]),
        note,
        false,
        true,
        warnings,
    )
}

fn scan_redownload(
    name: &'static str,
    path: Option<PathBuf>,
    note: &'static str,
    warnings: &mut ScopeWarnings,
) -> Option<DevCache> {
    scan_paths_with_measure(
        name,
        path.map(|path| vec![path]),
        note,
        true,
        true,
        warnings,
    )
}

fn scan_codex_logs_at(
    paths: Option<Vec<PathBuf>>,
    home: Option<&Path>,
    now: SystemTime,
    warnings: &mut ScopeWarnings,
) -> Option<DevCache> {
    let Some(roots) = paths.and_then(|paths| validate_cache_roots(paths, home)) else {
        warnings.report("codex logs");
        return None;
    };
    let root = roots.first()?;
    let snapshot = match utils::MeasuredContents::scan_selected(root, |name, metadata| {
        stale_codex_log(name, metadata, now)
    }) {
        Ok(snapshot) => snapshot,
        Err(_) => {
            warnings.report("codex logs");
            return None;
        }
    };
    let size = snapshot.bytes();
    if size == 0 {
        return None;
    }
    Some(DevCache {
        name: "codex logs",
        size,
        needs_redownload: false,
        note: "logs older than 30 days",
        action_roots: roots.clone(),
        roots,
        measured: Some(vec![snapshot]),
        releases: None,
    })
}

fn scan_codex_marketplace_staging_at(
    root: Option<PathBuf>,
    home: Option<&Path>,
    now: SystemTime,
    warnings: &mut ScopeWarnings,
) -> Option<DevCache> {
    let name = "codex marketplace staging";
    let Some(roots) = root.and_then(|root| validate_cache_roots(vec![root], home)) else {
        warnings.report(name);
        return None;
    };
    let root = roots.first()?;
    let selected = std::cell::Cell::new(false);
    let snapshot = match utils::MeasuredContents::scan_selected(root, |entry, metadata| {
        let stale = stale_codex_marketplace_upgrade(entry, metadata, now);
        selected.set(selected.get() || stale);
        stale
    }) {
        Ok(snapshot) => snapshot,
        Err(_) => {
            warnings.report(name);
            return None;
        }
    };
    if !selected.get() {
        return None;
    }
    Some(DevCache {
        name,
        size: snapshot.bytes(),
        needs_redownload: false,
        note: "abandoned upgrades older than 24 hours",
        action_roots: roots.clone(),
        roots,
        measured: Some(vec![snapshot]),
        releases: None,
    })
}

fn scan_opencode_snapshots_at(
    root: Option<PathBuf>,
    home: Option<&Path>,
    now: SystemTime,
    warnings: &mut ScopeWarnings,
) -> Option<DevCache> {
    let name = "opencode snapshots";
    let Some(roots) = root.and_then(|root| validate_cache_roots(vec![root], home)) else {
        warnings.report(name);
        return None;
    };
    let snapshot_root = roots.first()?;
    let mut projects = Vec::new();
    for entry in std::fs::read_dir(snapshot_root).ok()? {
        let entry = entry.ok()?;
        let metadata = std::fs::symlink_metadata(entry.path()).ok()?;
        if metadata.is_dir() && !metadata.file_type().is_symlink() {
            projects.push(entry.path());
        }
    }
    projects.sort();

    let mut action_roots = Vec::new();
    let mut snapshots = Vec::new();
    for project in projects {
        let snapshot = match utils::MeasuredContents::scan_selected(&project, |repo, metadata| {
            prunable_opencode_snapshot(&project.join(repo), metadata, now)
        }) {
            Ok(snapshot) => snapshot,
            Err(_) => {
                warnings.report(name);
                return None;
            }
        };
        if snapshot.bytes() > 0 {
            action_roots.push(project);
            snapshots.push(snapshot);
        }
    }
    let size = snapshots.iter().map(utils::MeasuredContents::bytes).sum();
    if size == 0 {
        return None;
    }
    Some(DevCache {
        name,
        size,
        needs_redownload: false,
        note: "orphaned or idle 30+ days",
        roots: action_roots.clone(),
        action_roots,
        measured: Some(snapshots),
        releases: None,
    })
}

fn scan_mise_prunable(warnings: &mut ScopeWarnings) -> Option<DevCache> {
    let paths = mise_prunable_paths()?;
    if paths.is_empty() {
        return None;
    }
    let name = "mise unused versions";
    let Some(roots) = validate_cache_roots(paths, utils::home_dir().as_deref().map(Path::new))
    else {
        warnings.report(name);
        return None;
    };
    let size = roots.iter().map(|path| utils::dir_size(path)).sum();
    if size == 0 {
        return None;
    }
    Some(DevCache {
        name,
        size,
        needs_redownload: false,
        note: "mise prune",
        action_roots: non_overlapping_roots(&roots),
        roots,
        measured: None,
        releases: None,
    })
}

fn scan_aube(warnings: &mut ScopeWarnings) -> Option<DevCache> {
    let plan = aube_prune_plan()?;
    if plan.reclaimable == 0 {
        return None;
    }
    let name = "aube";
    let Some(roots) = validate_cache_roots(plan.roots, utils::home_dir().as_deref().map(Path::new))
    else {
        warnings.report(name);
        return None;
    };
    Some(DevCache {
        name,
        size: plan.reclaimable,
        needs_redownload: false,
        note: "store prune",
        action_roots: non_overlapping_roots(&roots),
        roots,
        measured: None,
        releases: None,
    })
}

fn file_identity(metadata: &Metadata) -> (u64, u64) {
    (metadata.dev(), metadata.ino())
}

fn release_pointer(releases: &Path, path: PathBuf) -> Option<OsString> {
    if !path.is_absolute() || path.parent() != Some(releases) {
        return None;
    }
    let metadata = std::fs::symlink_metadata(&path).ok()?;
    if metadata.file_type().is_symlink() || !(metadata.is_dir() || metadata.is_file()) {
        return None;
    }
    path.file_name().map(OsStr::to_os_string)
}

fn codex_daemon_keep_set(root: &Path, releases: &Path) -> Option<Vec<OsString>> {
    let current = root.join("current");
    if !std::fs::symlink_metadata(&current)
        .ok()?
        .file_type()
        .is_symlink()
    {
        return None;
    }
    let mut keep = vec![release_pointer(
        releases,
        std::fs::read_link(current).ok()?,
    )?];

    let version = std::fs::read_to_string(root.join("auto-update-version")).ok()?;
    if version.is_empty() || version.contains('\n') || version.contains('\r') {
        return None;
    }
    keep.push(release_pointer(releases, releases.join(version))?);

    let history = root.join("selection-history");
    match std::fs::read_to_string(&history) {
        Ok(contents) => {
            for line in contents.lines() {
                if line.is_empty() {
                    return None;
                }
                keep.push(release_pointer(releases, releases.join(line))?);
            }
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
        Err(_) => return None,
    }
    keep.sort();
    keep.dedup();
    Some(keep)
}

fn is_codex_release(name: &OsStr, metadata: &Metadata, releases: &Path) -> bool {
    metadata.is_dir()
        && !metadata.file_type().is_symlink()
        && !name.as_bytes().starts_with(b".")
        && std::fs::symlink_metadata(releases.join(name).join("codex-package.json"))
            .is_ok_and(|metadata| metadata.is_file() && !metadata.file_type().is_symlink())
}

fn t3_runtime_root(t3_home: Option<PathBuf>, home: Option<&Path>) -> Option<PathBuf> {
    t3_home
        .or_else(|| home.map(|path| path.join(".t3")))
        .map(|path| path.join("runtime"))
}

fn json_strings<'a>(value: &'a serde_json::Value, out: &mut Vec<&'a str>) {
    match value {
        serde_json::Value::String(text) => out.push(text),
        serde_json::Value::Array(items) => items.iter().for_each(|item| json_strings(item, out)),
        serde_json::Value::Object(fields) => {
            fields.values().for_each(|item| json_strings(item, out))
        }
        _ => {}
    }
}

/// T3's service launcher records the running version in `service-state.json`;
/// an update in flight names its source and target versions there as well.
fn t3_runtime_keep_set(root: &Path, releases: &Path) -> Option<Vec<OsString>> {
    let state: serde_json::Value =
        serde_json::from_str(&std::fs::read_to_string(root.join("service-state.json")).ok()?)
            .ok()?;
    let active = state.get("activeVersion")?.as_str()?;
    let mut keep = vec![release_pointer(releases, releases.join(active))?];
    let mut named = Vec::new();
    json_strings(&state, &mut named);
    keep.extend(
        named
            .into_iter()
            .filter(|name| !name.is_empty())
            .filter_map(|name| release_pointer(releases, releases.join(name))),
    );
    keep.sort();
    keep.dedup();
    Some(keep)
}

fn is_t3_runtime_version(name: &OsStr, metadata: &Metadata, releases: &Path) -> bool {
    metadata.is_dir()
        && !metadata.file_type().is_symlink()
        && !name.as_bytes().starts_with(b".")
        && std::fs::symlink_metadata(releases.join(name).join(".install-complete"))
            .is_ok_and(|metadata| metadata.is_file() && !metadata.file_type().is_symlink())
}

/// Claude Code's native installer keeps each version as a single executable in
/// `~/.local/share/claude/versions` and selects one through the
/// `~/.local/bin/claude` symlink; running sessions hold locks under
/// `~/.local/state/claude/locks`.
fn claude_keep_set(root: &Path, releases: &Path) -> Option<Vec<OsString>> {
    // The release root is always `<home>/.local/share/claude`.
    let local = root.parent()?.parent()?;
    let launcher = local.join("bin/claude");
    if !std::fs::symlink_metadata(&launcher)
        .ok()?
        .file_type()
        .is_symlink()
    {
        return None;
    }
    let current = release_pointer(releases, std::fs::read_link(launcher).ok()?)?;
    let current_modified = std::fs::symlink_metadata(releases.join(&current))
        .ok()?
        .modified()
        .ok()?;
    let mut keep = vec![current];

    match std::fs::read_dir(local.join("state/claude/locks")) {
        Ok(entries) => {
            for entry in entries {
                let name = entry.ok()?.file_name();
                let version = name.to_str()?.strip_suffix(".lock")?.split('#').next()?;
                if version.is_empty() {
                    return None;
                }
                keep.push(OsString::from(version));
            }
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
        Err(_) => return None,
    }
    // A version newer than the selected one is an update not yet switched to.
    for entry in std::fs::read_dir(releases).ok()? {
        let entry = entry.ok()?;
        if std::fs::symlink_metadata(entry.path())
            .ok()?
            .modified()
            .ok()?
            > current_modified
        {
            keep.push(entry.file_name());
        }
    }
    keep.sort();
    keep.dedup();
    Some(keep)
}

fn is_claude_version(name: &OsStr, metadata: &Metadata, _releases: &Path) -> bool {
    metadata.is_file()
        && !metadata.file_type().is_symlink()
        && !name.as_bytes().starts_with(b".")
        && metadata.permissions().mode() & 0o111 != 0
}

fn release_is_idle(release: &Path) -> bool {
    utils::process_running(&utils::ProcessMatcher {
        names: &[],
        argv: &[],
        under: &[release.to_path_buf()],
    }) == Some(false)
}

fn path_entry_exists(path: &Path) -> bool {
    match std::fs::symlink_metadata(path) {
        Ok(_) => true,
        Err(error) => error.kind() != std::io::ErrorKind::NotFound,
    }
}

/// Take Codex's installer lock, or `None` while an install is in progress.
fn acquire_install_lock(root: &Path) -> Option<InstallLock> {
    if path_entry_exists(&root.join("install.lock.d")) {
        return None;
    }
    let path = root.join("install.lock");
    let metadata = std::fs::symlink_metadata(&path).ok()?;
    if !metadata.is_file() || metadata.file_type().is_symlink() {
        return None;
    }
    let file = OpenOptions::new().read(true).write(true).open(&path).ok()?;
    if file.try_lock().is_err() || file_identity(&file.metadata().ok()?) != file_identity(&metadata)
    {
        return None;
    }
    Some(InstallLock {
        file,
        path,
        identity: file_identity(&metadata),
    })
}

fn scan_releases_at(
    layout: &'static ReleaseLayout,
    root: Option<PathBuf>,
    home: Option<&Path>,
    release_is_idle: fn(&Path) -> bool,
    warnings: &mut ScopeWarnings,
) -> Option<DevCache> {
    let root = root?;
    let releases = root.join(layout.releases_dir);
    let Some(roots) = validate_cache_roots(vec![root, releases], home) else {
        warnings.report(layout.name);
        return None;
    };
    if roots.len() != 2 {
        return None;
    }
    let root = roots[0].clone();
    let releases = roots[1].clone();
    let lock = if layout.install_lock {
        Some(acquire_install_lock(&root)?)
    } else {
        None
    };

    let keep = (layout.keep_set)(&root, &releases)?;
    let mut candidates = Vec::new();
    for entry in std::fs::read_dir(&releases).ok()? {
        let entry = entry.ok()?;
        let metadata = std::fs::symlink_metadata(entry.path()).ok()?;
        if (layout.is_release)(&entry.file_name(), &metadata, &releases)
            && !keep.contains(&entry.file_name())
            && release_is_idle(&entry.path())
        {
            candidates.push((entry.path(), file_identity(&metadata)));
        }
    }
    if candidates.is_empty() {
        return None;
    }
    let candidate_names: Vec<_> = candidates
        .iter()
        .filter_map(|(path, _)| path.file_name().map(OsStr::to_os_string))
        .collect();
    let snapshot = utils::MeasuredContents::scan_selected(&releases, |name, _| {
        candidate_names.contains(&name.to_os_string())
    })
    .ok()?;
    let size = snapshot.bytes();
    if size == 0 {
        return None;
    }
    Some(DevCache {
        name: layout.name,
        size,
        needs_redownload: false,
        note: "superseded releases",
        roots: roots.clone(),
        action_roots: vec![releases.clone()],
        measured: Some(vec![snapshot]),
        releases: Some(ReleaseState {
            layout,
            lock,
            root_identity: file_identity(&std::fs::symlink_metadata(&root).ok()?),
            releases_identity: file_identity(&std::fs::symlink_metadata(&releases).ok()?),
            keep,
            candidates,
            release_is_idle,
        }),
    })
}

/// Build the full list of dev-tool caches present on this system.
/// Tools that aren't installed (or whose cache doesn't exist yet)
/// are silently omitted.
fn scan_all_with_warnings(deep: bool, warnings: &mut ScopeWarnings) -> Vec<DevCache> {
    let mut out: Vec<DevCache> = Vec::new();

    // ── Node ecosystem ──
    if let Some(c) = scan_paths_with_measure(
        "npm",
        npm_cacache_paths(),
        "re-download on next install",
        true,
        true,
        warnings,
    ) {
        out.push(c);
    }
    if !deep && utils::which("npm") {
        if let Some(roots) = npm_cacache_paths().and_then(|paths| {
            validate_cache_roots(paths, utils::home_dir().as_deref().map(Path::new))
        }) {
            if !roots.is_empty() {
                out.push(DevCache {
                    name: "npm cache verify",
                    size: 0,
                    needs_redownload: false,
                    note: "gc unreferenced",
                    action_roots: roots.clone(),
                    roots,
                    measured: None,
                    releases: None,
                });
            }
        } else {
            warnings.report("npm cache verify");
        }
    }
    if let Some(c) = scan_paths_with_measure(
        "npm logs",
        npm_logs_paths(),
        "diagnostics",
        false,
        true,
        warnings,
    ) {
        out.push(c);
    }
    if let Some(c) = scan_paths_with_measure(
        "npx",
        npx_cache_paths(),
        "re-download on next run",
        true,
        true,
        warnings,
    ) {
        out.push(c);
    }
    if let Some(c) = scan_redownload(
        "yarn (classic)",
        yarn_classic_paths(),
        "re-download on next install",
        warnings,
    ) {
        out.push(c);
    }
    if let Some(c) = scan_redownload(
        "yarn (berry)",
        yarn_berry_paths(),
        "re-download on next install",
        warnings,
    ) {
        out.push(c);
    }
    if let Some(c) = scan_paths_with_measure(
        "bun",
        bun_cache_paths(),
        "re-download on next install",
        true,
        !utils::which("bun"),
        warnings,
    ) {
        out.push(c);
    }
    if let Some(c) = scan_paths_with_measure(
        "corepack",
        corepack_home_paths(),
        "re-download package managers",
        true,
        false,
        warnings,
    ) {
        out.push(c);
    }
    if let Some(c) = scan_paths("pnpm", pnpm_store_paths(), "store prune", false, warnings) {
        out.push(c);
    }
    if let Some(c) = scan_aube(warnings) {
        out.push(c);
    }
    if let Some(c) = scan_paths("deno", deno_dir_paths(), "safe", false, warnings) {
        out.push(c);
    }
    // ── Codex ──
    let home = utils::home_dir().map(PathBuf::from);
    if let Some(c) = scan_codex_logs_at(
        configured_codex_log_paths(home.as_deref()),
        home.as_deref(),
        SystemTime::now(),
        warnings,
    ) {
        out.push(c);
    }
    if let Some(c) = scan_codex_marketplace_staging_at(
        codex_marketplace_staging_path(configured_path("CODEX_HOME"), home.as_deref()),
        home.as_deref(),
        SystemTime::now(),
        warnings,
    ) {
        out.push(c);
    }
    if let Some(c) = scan_releases_at(
        &CODEX_DAEMON_RELEASES,
        codex_daemon_path(configured_path("CODEX_HOME"), home.as_deref()),
        home.as_deref(),
        release_is_idle,
        warnings,
    ) {
        out.push(c);
    }
    if let Some(c) = scan_releases_at(
        &T3_RUNTIME_VERSIONS,
        t3_runtime_root(configured_path("T3CODE_HOME"), home.as_deref()),
        home.as_deref(),
        release_is_idle,
        warnings,
    ) {
        out.push(c);
    }
    if let Some(c) = scan_releases_at(
        &CLAUDE_VERSIONS,
        home.as_ref().map(|path| path.join(".local/share/claude")),
        home.as_deref(),
        release_is_idle,
        warnings,
    ) {
        out.push(c);
    }
    if let Some(c) = scan_redownload(
        "opencode",
        xdg_cache_join("opencode"),
        "re-download provider packages",
        warnings,
    ) {
        out.push(c);
    }
    if let Some(c) = scan_opencode_snapshots_at(
        xdg_data_join("opencode/snapshot"),
        home.as_deref(),
        SystemTime::now(),
        warnings,
    ) {
        out.push(c);
    }

    if let Some(c) = scan_paths_with_measure("gh", gh_cache_paths(), "safe", false, false, warnings)
    {
        out.push(c);
    }
    if let Some(c) =
        scan_paths_with_measure("mise", mise_cache_paths(), "safe", false, true, warnings)
    {
        out.push(c);
    }
    if let Some(c) = scan_mise_prunable(warnings) {
        out.push(c);
    }

    // ── Python ecosystem ──
    if let Some(c) = scan_paths(
        "pip",
        pip_cache_paths(),
        "re-download on next install",
        true,
        warnings,
    ) {
        out.push(c);
    }
    if let Some(c) = scan_paths("uv", uv_cache_paths(), "safe", false, warnings) {
        out.push(c);
    }
    if let Some(c) = scan_simple("pipenv", home_join(".cache/pipenv"), "safe", warnings) {
        out.push(c);
    }
    // poetry: ONLY `cache/`, never `virtualenvs/`
    if let Some(c) = scan_simple(
        "poetry",
        home_join(".cache/pypoetry/cache"),
        "safe (virtualenvs preserved)",
        warnings,
    ) {
        out.push(c);
    }
    if let Some(c) = scan_paths("conda", conda_cache_paths(), "safe", false, warnings) {
        out.push(c);
    }

    // ── C/C++ ──
    if let Some(c) = scan_paths("ccache", ccache_dir_paths(), "safe", false, warnings) {
        out.push(c);
    }

    // ── .NET ──
    if utils::which("dotnet") {
        out.extend(scan_nuget(warnings));
    }

    // ── Rust ──
    if let Some(c) = scan_redownload(
        "cargo registry/src",
        cargo_home_join("registry/src"),
        "re-extract; offline/IDE impact",
        warnings,
    ) {
        out.push(c);
    }
    if let Some(c) = scan_redownload(
        "cargo git/checkouts",
        cargo_home_join("git/checkouts"),
        "re-extract; offline/IDE impact",
        warnings,
    ) {
        out.push(c);
    }
    if let Some(c) = scan_redownload(
        "cargo registry/cache",
        cargo_home_join("registry/cache"),
        "re-download on next build",
        warnings,
    ) {
        out.push(c);
    }
    if let Some(c) = scan_redownload(
        "cargo git/db",
        cargo_home_join("git/db"),
        "re-download on next build",
        warnings,
    ) {
        out.push(c);
    }

    // ── Go ──
    if let Some(c) = scan_paths(
        "go modules",
        go_modcache_paths(),
        "re-download on next build",
        true,
        warnings,
    ) {
        out.push(c);
    }

    // ── Ruby ──
    if utils::which("gem") {
        // gem cleanup doesn't operate on a fixed directory \u2014 it walks
        // GEM_PATH and removes old versions. We can't pre-measure it
        // accurately, but we still want to advertise it once every root is
        // known and safe.
        if let Some(roots) = gem_cache_paths().and_then(|paths| {
            validate_cache_roots(paths, utils::home_dir().as_deref().map(Path::new))
        }) {
            if !roots.is_empty() {
                out.push(DevCache {
                    name: "ruby gems (old versions)",
                    size: 0,
                    needs_redownload: false,
                    note: "gem cleanup",
                    action_roots: roots.clone(),
                    roots,
                    measured: None,
                    releases: None,
                });
            }
        } else {
            warnings.report("ruby gems");
        }
    }

    // ── PHP ──
    if let Some(c) = scan_paths("composer", composer_cache_paths(), "safe", false, warnings) {
        out.push(c);
    }

    // ── JVM ──
    if let Some(c) = scan_simple(
        "gradle build cache",
        gradle_home_join("caches/build-cache-1"),
        "safe",
        warnings,
    ) {
        out.push(c);
    }
    if let Some(c) = scan_redownload(
        "gradle dependencies",
        gradle_home_join("caches/modules-2"),
        "re-download on next build",
        warnings,
    ) {
        out.push(c);
    }
    // Maven local repo \u2014 will re-download. Often huge.
    if let Some(c) = scan_redownload(
        "maven (.m2)",
        home_join(".m2/repository"),
        "re-download on next build",
        warnings,
    ) {
        out.push(c);
    }

    out
}

/// Total size of all detected caches.
pub fn total_size(caches: &[DevCache]) -> u64 {
    caches.iter().map(|c| c.size).sum()
}

/// Total size restricted to caches that would be cleaned at a given mode.
/// Without `--deep`, we skip anything that needs re-download.
pub fn cleanable_size(caches: &[DevCache], deep: bool) -> u64 {
    caches
        .iter()
        .filter(|c| deep || !c.needs_redownload)
        .map(|c| c.size)
        .sum()
}

/// Print the scan summary table.
pub fn print_summary(caches: &[DevCache], deep: bool) {
    if caches.is_empty() {
        utils::info("No dev-tool caches detected");
        return;
    }

    // Longest name for padding.
    let name_width = caches
        .iter()
        .map(|c| c.name.len())
        .max()
        .unwrap_or(8)
        .max(8);

    for c in caches {
        let will_clean = deep || !c.needs_redownload;
        let marker = if will_clean {
            "\u{2713}".green()
        } else {
            "\u{26A0}".yellow()
        };
        let size_str = if c.size == 0 {
            "  --  ".to_string()
        } else {
            utils::format_size(c.size)
        };
        utils::detail(&format!(
            "\u{2022} {:width$}  {:>10}   {} {}",
            c.name,
            size_str,
            marker,
            c.note.dimmed(),
            width = name_width
        ));
    }

    let total = total_size(caches);
    let to_clean = cleanable_size(caches, deep);
    utils::detail(&format!(
        "{} Total: {}   |   Will clean now: {}",
        "\u{2500}".dimmed(),
        utils::format_size(total).cyan().bold(),
        utils::format_size(to_clean).green().bold()
    ));
    if !deep && total > to_clean {
        utils::detail(&format!(
            "{} {}",
            "\u{2139}".blue(),
            "Pass --deep to also clean caches that trigger re-downloads".dimmed()
        ));
    }
}

// ─── Cleaners ────────────────────────────────────────

fn same_root_set(left: &[PathBuf], right: &[PathBuf]) -> bool {
    left.len() == right.len() && left.iter().all(|root| right.contains(root))
}

fn scope_matches_recorded(scanned: &[PathBuf], action: &[PathBuf], current: &[PathBuf]) -> bool {
    same_root_set(scanned, current) && action.iter().all(|root| current.contains(root))
}

fn scope_matches_scan(c: &DevCache, paths: Option<Vec<PathBuf>>) -> bool {
    let current = paths
        .and_then(|paths| validate_cache_roots(paths, utils::home_dir().as_deref().map(Path::new)));
    current.is_some_and(|roots| scope_matches_recorded(&c.roots, &c.action_roots, &roots))
}

fn run_scoped_command_user(
    c: &DevCache,
    resolve_paths: fn() -> Option<Vec<PathBuf>>,
    command: &str,
    args: &[&str],
    envs: &[(&str, &Path)],
    warnings: &mut ScopeWarnings,
) -> bool {
    if !scope_matches_scan(c, resolve_paths()) {
        warnings.report(c.name);
        return false;
    }
    // Keep helper chatter out of JSON output; verbose mode still exposes it.
    utils::run_quiet_user(command, args, utils::OWNER_TIMEOUT, envs)
}

/// Validate the complete scope once before a group of commands that together
/// make up one logical cleanup. Individual commands may remove their own root,
/// so re-validating between them would turn a successful first clear into an
/// artificial scope mismatch for the rest of the planned sequence.
fn run_preflighted_commands(
    c: &DevCache,
    resolve_paths: fn() -> Option<Vec<PathBuf>>,
    command: &str,
    commands: &[&[&str]],
    warnings: &mut ScopeWarnings,
) -> bool {
    if !scope_matches_scan(c, resolve_paths()) {
        warnings.report(c.name);
        return false;
    }
    // A failed or timed-out owner command makes the cleanup result unknown.
    for args in commands {
        if !utils::run_quiet_user(command, args, utils::OWNER_TIMEOUT, &[]) {
            return false;
        }
    }
    true
}

fn clean_pnpm(c: &DevCache, warnings: &mut ScopeWarnings) -> bool {
    let Some(plans) = pnpm_store_plans() else {
        warnings.report(c.name);
        return false;
    };
    let paths = plans
        .iter()
        .map(|(_, store)| store.clone())
        .collect::<Vec<_>>();
    if !scope_matches_scan(c, Some(paths)) {
        warnings.report(c.name);
        return false;
    }
    for (binary, _) in plans {
        let Some(command) = binary.to_str() else {
            return false;
        };
        if !utils::run_quiet_user(command, &["store", "prune"], utils::OWNER_TIMEOUT, &[]) {
            return false;
        }
    }
    true
}

fn clean_scanned_selected(
    c: &mut DevCache,
    warnings: &mut ScopeWarnings,
    mut remove: impl FnMut(&Path, &Metadata) -> bool,
) -> u64 {
    let Some(snapshots) = c.measured.as_ref() else {
        warnings.report(c.name);
        return 0;
    };
    if c.roots.is_empty()
        || c.action_roots.is_empty()
        || snapshots.len() != c.action_roots.len()
        || non_overlapping_roots(&c.roots) != c.action_roots
        || !c
            .action_roots
            .iter()
            .zip(snapshots)
            .all(|(root, snapshot)| root == snapshot.root())
        || snapshots
            .iter()
            .try_fold(0u64, |total, snapshot| total.checked_add(snapshot.bytes()))
            != Some(c.size)
    {
        warnings.report(c.name);
        return 0;
    }
    c.measured
        .take()
        .expect("checked measured contents")
        .into_iter()
        .map(|snapshot| snapshot.remove_selected(&mut remove))
        .sum()
}

fn clean_scanned(c: &mut DevCache, warnings: &mut ScopeWarnings) -> u64 {
    clean_scanned_selected(c, warnings, |_, _| true)
}

fn clean_codex_marketplace_staging_at(
    c: &mut DevCache,
    now: SystemTime,
    process_running: impl Fn(&utils::ProcessMatcher<'_>) -> Option<bool>,
    warnings: &mut ScopeWarnings,
) -> u64 {
    let Some(root) = c.action_roots.first().cloned() else {
        warnings.report(c.name);
        return 0;
    };
    let under = [root];
    clean_scanned_selected(c, warnings, |path, metadata| {
        stale_codex_marketplace_upgrade(path.file_name().unwrap_or_default(), metadata, now)
            && process_running(&utils::ProcessMatcher {
                names: &["codex"],
                argv: &[],
                under: &under,
            }) == Some(false)
    })
}

fn clean_opencode_snapshots(
    c: &mut DevCache,
    now: SystemTime,
    warnings: &mut ScopeWarnings,
) -> u64 {
    clean_scanned_selected(c, warnings, |repo, metadata| {
        prunable_opencode_snapshot(repo, metadata, now)
            // opencode drives each snapshot repository with `git --git-dir <repo>`.
            && utils::process_running(&utils::ProcessMatcher {
                names: &[],
                argv: &[],
                under: &[repo.to_path_buf()],
            }) == Some(false)
    })
}

fn clean_releases(c: &mut DevCache, warnings: &mut ScopeWarnings) -> u64 {
    let Some(state) = c.releases.take() else {
        warnings.report(c.name);
        return 0;
    };
    let Some(snapshot) = c
        .measured
        .take()
        .and_then(|mut snapshots| (snapshots.len() == 1).then(|| snapshots.remove(0)))
    else {
        warnings.report(c.name);
        return 0;
    };
    if c.roots.len() != 2 {
        warnings.report(c.name);
        return 0;
    }
    let root = &c.roots[0];
    let releases = &c.roots[1];
    let layout = state.layout;
    let lock_unchanged = state.lock.as_ref().is_none_or(|lock| {
        !path_entry_exists(&root.join("install.lock.d"))
            && std::fs::symlink_metadata(&lock.path)
                .is_ok_and(|metadata| file_identity(&metadata) == lock.identity)
            && lock
                .file
                .metadata()
                .is_ok_and(|metadata| file_identity(&metadata) == lock.identity)
    });
    let unchanged = c.action_roots == [releases.clone()]
        && snapshot.root() == releases
        && snapshot.bytes() == c.size
        && lock_unchanged
        && std::fs::symlink_metadata(root)
            .is_ok_and(|metadata| file_identity(&metadata) == state.root_identity)
        && std::fs::symlink_metadata(releases)
            .is_ok_and(|metadata| file_identity(&metadata) == state.releases_identity)
        && (layout.keep_set)(root, releases).is_some_and(|keep| keep == state.keep)
        && state.candidates.iter().all(|(path, identity)| {
            std::fs::symlink_metadata(path).is_ok_and(|metadata| {
                file_identity(&metadata) == *identity
                    && (layout.is_release)(
                        path.file_name().unwrap_or_default(),
                        &metadata,
                        releases,
                    )
            }) && (state.release_is_idle)(path)
        });
    if !unchanged {
        utils::skip(&format!("{} changed or are in use — skipped", c.name));
        return 0;
    }
    snapshot.remove()
}

fn bytes_remaining(c: &DevCache) -> u64 {
    c.action_roots
        .iter()
        .map(|path| utils::dir_size(path))
        .sum()
}

fn bytes_freed_if_command_ran(c: &DevCache, command_ran: bool) -> u64 {
    if command_ran {
        c.size.saturating_sub(bytes_remaining(c))
    } else {
        0
    }
}

fn nuget_clear_plan(
    clear_transient: bool,
    clear_global_packages: bool,
) -> Vec<&'static [&'static str]> {
    let mut commands = Vec::new();
    if clear_transient {
        commands.extend([
            &["nuget", "locals", "http-cache", "--clear"][..],
            &["nuget", "locals", "temp", "--clear"][..],
            &["nuget", "locals", "plugins-cache", "--clear"][..],
        ]);
    }
    if clear_global_packages {
        commands.push(&["nuget", "locals", "global-packages", "--clear"]);
    }
    commands
}

/// Wipe everything inside the directory **except** entries whose name is
/// listed in `keep`. Reserved for future cleaners that need to operate on
/// a parent directory while preserving a protected child (e.g. cleaning
/// `~/.cargo` while keeping `bin/`). Currently every cleaner targets a
/// leaf directory directly, but the helper has an associated test as a
/// regression guard so we keep it compiled in.
#[cfg(test)]
fn clean_dir_contents_except(path: &Path, keep: &[&str]) -> u64 {
    use std::fs;
    if !path.exists() || !path.is_dir() {
        return 0;
    }
    let mut freed = 0u64;
    if let Ok(entries) = fs::read_dir(path) {
        for entry in entries.flatten() {
            let p = entry.path();
            let name = match p.file_name().and_then(|n| n.to_str()) {
                Some(n) => n,
                None => continue,
            };
            if keep.contains(&name) {
                continue;
            }
            let size = if p.is_symlink() {
                p.symlink_metadata().map(|m| m.len()).unwrap_or(0)
            } else if p.is_dir() {
                utils::dir_size(&p)
            } else {
                p.metadata().map(|m| m.len()).unwrap_or(0)
            };
            let ok = if p.is_dir() && !p.is_symlink() {
                fs::remove_dir_all(&p).is_ok()
            } else {
                fs::remove_file(&p).is_ok()
            };
            if ok {
                freed += size;
            }
        }
    }
    freed
}

fn busy_processes(c: &DevCache) -> Option<utils::ProcessMatcher<'_>> {
    let (names, argv): (&[&str], &[&str]) = match c.name {
        "npm" | "npm cache verify" | "npm logs" | "npx" => (&["npm", "npx"], &[]),
        "pnpm" => (&["pnpm", "pn", "pnpm.cjs", "pnpm.mjs"], &[]),
        "cargo registry/src" | "cargo git/checkouts" | "cargo registry/cache" | "cargo git/db" => (
            &[
                "cargo",
                "rustc",
                "rustdoc",
                "rust-analyzer",
                "clippy-driver",
                "cargo-nextest",
            ],
            &[],
        ),
        "gradle build cache" | "gradle dependencies" => (
            &["gradle"],
            &["org.gradle.launcher.daemon.bootstrap.GradleDaemon"],
        ),
        "codex logs" => (&["codex"], &[]),
        "codex marketplace staging" => (&["codex"], &[]),
        "opencode" => (&["opencode"], &[]),
        "gh" => (&["gh"], &[]),
        "mise" => (&["mise"], &[]),
        _ => return None,
    };
    Some(utils::ProcessMatcher {
        names,
        argv,
        under: if matches!(c.name, "codex marketplace staging" | "npx") {
            &c.action_roots
        } else {
            &[]
        },
    })
}

fn clean_one_with_process_check(
    c: &mut DevCache,
    deep: bool,
    dry_run: bool,
    process_running: impl Fn(&utils::ProcessMatcher<'_>) -> Option<bool>,
    warnings: &mut ScopeWarnings,
) -> u64 {
    if c.roots.is_empty() || (c.needs_redownload && !deep) || dry_run {
        return 0;
    }
    if let Some(matcher) = busy_processes(c) {
        if process_running(&matcher) != Some(false) {
            utils::skip(&format!("{} is in use — skipped", c.name));
            return 0;
        }
    }

    match c.name {
        _ if c.releases.is_some() => clean_releases(c, warnings),
        "codex marketplace staging" => clean_codex_marketplace_staging_at(
            c,
            SystemTime::now(),
            utils::process_running,
            warnings,
        ),
        "npm"
        | "npm logs"
        | "npx"
        | "yarn (classic)"
        | "yarn (berry)"
        | "pipenv"
        | "poetry"
        | "cargo registry/src"
        | "cargo git/checkouts"
        | "cargo registry/cache"
        | "cargo git/db"
        | "gradle build cache"
        | "gradle dependencies"
        | "codex logs"
        | "opencode"
        | "mise"
        | "maven (.m2)" => clean_scanned(c, warnings),

        "opencode snapshots" => clean_opencode_snapshots(c, SystemTime::now(), warnings),
        "mise unused versions" => bytes_freed_if_command_ran(
            c,
            run_scoped_command_user(
                c,
                mise_prunable_paths,
                "mise",
                &["prune", "--tools"],
                &[("MISE_YES", Path::new("1"))],
                warnings,
            ),
        ),
        "aube" => {
            let before = bytes_remaining(c);
            if run_scoped_command_user(
                c,
                aube_store_paths,
                "aube",
                &["store", "prune"],
                &[],
                warnings,
            ) {
                before.saturating_sub(bytes_remaining(c))
            } else {
                0
            }
        }
        "npm cache verify" => {
            let before = bytes_remaining(c);
            if run_scoped_command_user(
                c,
                npm_cacache_paths,
                "npm",
                &["cache", "verify"],
                &[],
                warnings,
            ) {
                before.saturating_sub(bytes_remaining(c))
            } else {
                0
            }
        }

        "bun" if utils::which("bun") => {
            let root = c.roots.first().expect("checked non-empty roots");
            bytes_freed_if_command_ran(
                c,
                run_scoped_command_user(
                    c,
                    bun_cache_paths,
                    "bun",
                    &["pm", "cache", "rm"],
                    &[("BUN_INSTALL_CACHE_DIR", root)],
                    warnings,
                ),
            )
        }
        "bun" => clean_scanned(c, warnings),

        "corepack" if utils::which("corepack") => {
            let root = c.roots.first().expect("checked non-empty roots");
            bytes_freed_if_command_ran(
                c,
                run_scoped_command_user(
                    c,
                    corepack_home_paths,
                    "corepack",
                    &["cache", "clean"],
                    &[("COREPACK_HOME", root)],
                    warnings,
                ),
            )
        }
        "corepack" => 0,

        "gh" if utils::which("gh") => {
            let cache_home = c.roots[0].parent().expect("gh cache has a parent");
            bytes_freed_if_command_ran(
                c,
                run_scoped_command_user(
                    c,
                    gh_cache_paths,
                    "gh",
                    &["config", "clear-cache"],
                    &[("XDG_CACHE_HOME", cache_home)],
                    warnings,
                ),
            )
        }
        "gh" => 0,

        // pnpm's store is hard-linked; never delete it directly.
        "pnpm" => bytes_freed_if_command_ran(c, clean_pnpm(c, warnings)),
        "deno" if utils::which("deno") => bytes_freed_if_command_ran(
            c,
            run_scoped_command_user(c, deno_dir_paths, "deno", &["clean"], &[], warnings),
        ),
        "deno" => clean_scanned(c, warnings),

        "pip" => match pip_command() {
            Some(pip) => bytes_freed_if_command_ran(
                c,
                run_scoped_command_user(
                    c,
                    pip_cache_paths,
                    pip,
                    &["cache", "purge"],
                    &[],
                    warnings,
                ),
            ),
            None => clean_scanned(c, warnings),
        },
        "uv" if utils::which("uv") => bytes_freed_if_command_ran(
            c,
            run_scoped_command_user(c, uv_cache_paths, "uv", &["cache", "clean"], &[], warnings),
        ),
        "uv" => clean_scanned(c, warnings),

        "go modules" if utils::which("go") => bytes_freed_if_command_ran(
            c,
            run_scoped_command_user(
                c,
                go_modcache_paths,
                "go",
                &["clean", "-modcache"],
                &[],
                warnings,
            ),
        ),
        "go modules" => 0,
        "ruby gems (old versions)" => {
            run_scoped_command_user(c, gem_cache_paths, "gem", &["cleanup"], &[], warnings);
            0
        }
        "composer" if utils::which("composer") => bytes_freed_if_command_ran(
            c,
            run_scoped_command_user(
                c,
                composer_cache_paths,
                "composer",
                &["clear-cache", "--no-interaction"],
                &[],
                warnings,
            ),
        ),
        "composer" => clean_scanned(c, warnings),
        "conda" if utils::which("conda") => bytes_freed_if_command_ran(
            c,
            run_scoped_command_user(
                c,
                conda_cache_paths,
                "conda",
                &["clean", "--all", "--yes"],
                &[],
                warnings,
            ),
        ),
        "conda" => 0,
        "ccache" if utils::which("ccache") => bytes_freed_if_command_ran(
            c,
            run_scoped_command_user(c, ccache_dir_paths, "ccache", &["-C"], &[], warnings),
        ),
        "ccache" => 0,

        "nuget" | "nuget global packages" => 0,
        _ => 0,
    }
}

fn clean_one(c: &mut DevCache, deep: bool, dry_run: bool, warnings: &mut ScopeWarnings) -> u64 {
    clean_one_with_process_check(c, deep, dry_run, utils::process_running, warnings)
}

/// Clear all selected NuGet locals after one scope preflight. The individual
/// NuGet commands can remove their own directories, so the transient and deep
/// global entries must share this single action rather than revalidate between
/// either command or summary row.
fn clean_nuget_entries(
    transient: Option<&DevCache>,
    global_packages: Option<&DevCache>,
    deep: bool,
    dry_run: bool,
    warnings: &mut ScopeWarnings,
) -> u64 {
    let clear_transient = transient.is_some();
    let clear_global_packages = deep && global_packages.is_some();
    if dry_run || (!clear_transient && !clear_global_packages) {
        return 0;
    }
    let scope = transient
        .or(global_packages)
        .expect("NuGet scope is present");
    let commands = nuget_clear_plan(clear_transient, clear_global_packages);
    if !run_preflighted_commands(scope, nuget_cache_paths, "dotnet", &commands, warnings) {
        return 0;
    }
    let transient_freed = transient
        .map(|cache| cache.size.saturating_sub(bytes_remaining(cache)))
        .unwrap_or(0);
    let global_freed = global_packages
        .filter(|_| clear_global_packages)
        .map(|cache| cache.size.saturating_sub(bytes_remaining(cache)))
        .unwrap_or(0);
    transient_freed + global_freed
}

/// Run the whole dev-cache workflow. Returns total bytes freed.
pub fn run(deep: bool, dry_run: bool, yes: bool) -> u64 {
    utils::section("Dev Cache");

    utils::info("Scanning...");
    let mut scope_warnings = ScopeWarnings::new(deep);
    let mut caches = scan_all_with_warnings(deep, &mut scope_warnings);
    print_summary(&caches, deep);
    if utils::which("rustup") {
        if let Some(output) =
            utils::capture_user("rustup", &["toolchain", "list"], utils::PROBE_TIMEOUT)
        {
            let count = toolchain_count(&output);
            if count > 1 {
                utils::info(&format!(
                    "{count} Rust toolchains installed — review with `rustup toolchain list`"
                ));
            }
        }
    }
    if caches.is_empty() {
        return 0;
    }

    let to_clean = cleanable_size(&caches, deep);
    if to_clean == 0
        && !caches
            .iter()
            .any(|c| matches!(c.name, "ruby gems (old versions)" | "npm cache verify"))
    {
        utils::success("Nothing to clean");
        return 0;
    }

    if dry_run {
        utils::info(&format!(
            "[DRY RUN] Would free up to {}",
            utils::format_size(to_clean)
        ));
        return 0;
    }

    // Deep mode may clear caches that will need to be downloaded again.
    // Ask once before doing that unless the user already passed --yes.
    let has_redownload = caches.iter().any(|c| c.needs_redownload);
    if deep
        && has_redownload
        && !yes
        && !utils::confirm(
            "Proceed with --deep? This will trigger re-downloads on next build. [y/N]:",
        )
    {
        utils::skip("Deep clean cancelled by user");
        return 0;
    }

    let mut freed = 0u64;
    for c in &mut caches {
        if c.name != "nuget" && c.name != "nuget global packages" {
            freed += clean_one(c, deep, dry_run, &mut scope_warnings);
        }
    }
    let nuget_transient = caches.iter().find(|cache| cache.name == "nuget");
    let nuget_global = caches
        .iter()
        .find(|cache| cache.name == "nuget global packages");
    freed += clean_nuget_entries(
        nuget_transient,
        nuget_global,
        deep,
        dry_run,
        &mut scope_warnings,
    );
    utils::success(&format!("Freed {}", utils::format_size(freed).green()));
    freed
}

// ═══════════════════════════════════════════════════
//  Tests
// ═══════════════════════════════════════════════════

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use std::sync::atomic::{AtomicU64, Ordering};
    use std::sync::Mutex;

    static PREFLIGHT_ROOT: Mutex<Option<PathBuf>> = Mutex::new(None);
    static NEXT_FIXTURE_ID: AtomicU64 = AtomicU64::new(0);
    static GRADLE_TEST: Mutex<()> = Mutex::new(());

    struct CodexDaemonFixture {
        base: PathBuf,
        home: PathBuf,
        root: PathBuf,
        releases: PathBuf,
    }

    fn fixture_release_is_idle(path: &Path) -> bool {
        !path.join("busy").exists()
    }

    impl CodexDaemonFixture {
        fn new() -> Self {
            use std::os::unix::fs::symlink;

            let id = NEXT_FIXTURE_ID.fetch_add(1, Ordering::Relaxed);
            let base = PathBuf::from("/tmp/opencode").join(format!(
                "oxiclean_codex_daemon_{}_{}",
                std::process::id(),
                id
            ));
            let home = base.join("home");
            let root = base.join("codex/packages/app-server-daemon");
            let releases = root.join("releases");
            let _ = fs::remove_dir_all(&base);
            fs::create_dir_all(&home).unwrap();
            for release in ["r1", "r2", "r3", "r4", ".staging.x"] {
                fs::create_dir_all(releases.join(release)).unwrap();
                fs::write(releases.join(release).join("codex-package.json"), b"x").unwrap();
            }
            fs::write(root.join("install.lock"), b"").unwrap();
            fs::write(root.join("auto-update-version"), b"r3").unwrap();
            fs::write(root.join("selection-history"), b"r4\nr2\n").unwrap();
            symlink(releases.join("r4"), root.join("current")).unwrap();
            Self {
                base,
                home,
                root,
                releases,
            }
        }

        fn scan(&self) -> Option<DevCache> {
            scan_releases_at(
                &CODEX_DAEMON_RELEASES,
                Some(self.root.clone()),
                Some(&self.home),
                fixture_release_is_idle,
                &mut ScopeWarnings::new(false),
            )
        }
    }

    impl Drop for CodexDaemonFixture {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.base);
        }
    }

    fn preflight_fixture_paths() -> Option<Vec<PathBuf>> {
        PREFLIGHT_ROOT
            .lock()
            .unwrap()
            .clone()
            .map(|path| vec![path])
    }

    #[test]
    fn counts_rustup_toolchains() {
        assert_eq!(toolchain_count(""), 0);
        assert_eq!(toolchain_count(" \n\t\n"), 0);
        assert_eq!(
            toolchain_count("stable-x86_64-unknown-linux-gnu (active, default)"),
            1
        );
        assert_eq!(
            toolchain_count(
                "stable-x86_64-unknown-linux-gnu (active, default)\n\nnightly-x86_64-unknown-linux-gnu"
            ),
            2
        );
    }

    #[test]
    fn pnpm_deterministic_child() {
        use std::os::unix::fs::symlink;

        let Some(root) = std::env::var_os("PNPM_UNIT_ROOT").map(PathBuf::from) else {
            return;
        };
        let mode = std::env::var("PNPM_UNIT_MODE").unwrap();
        let store = root.join("home/store");
        let orphan = store.join("files/orphan");
        let project_link = root.join("project/node_modules/package");
        let other_store = root.join("home/other-store");
        let other_orphan = other_store.join("files/orphan");
        let other_project_link = root.join("other-project/node_modules/package");
        for (cached, linked) in [
            (&orphan, &project_link),
            (&other_orphan, &other_project_link),
        ] {
            fs::create_dir_all(cached.parent().unwrap()).unwrap();
            fs::create_dir_all(linked.parent().unwrap()).unwrap();
            fs::write(cached, b"package").unwrap();
            fs::hard_link(cached, linked).unwrap();
        }
        symlink(&store, root.join("home/store-alias")).unwrap();

        if matches!(mode.as_str(), "malformed" | "multiline" | "failed") {
            assert!(pnpm_store_paths().is_none());
            assert!(scan_paths(
                "pnpm",
                pnpm_store_paths(),
                "store prune",
                false,
                &mut ScopeWarnings::new(false),
            )
            .is_none());
            assert!(orphan.exists() && other_orphan.exists());
            assert!(project_link.exists() && other_project_link.exists());
            return;
        }

        let mut cache = scan_paths(
            "pnpm",
            pnpm_store_paths(),
            "store prune",
            false,
            &mut ScopeWarnings::new(false),
        )
        .expect("pnpm store was scanned");
        let expected_roots = if matches!(mode.as_str(), "changed" | "alias") {
            vec![fs::canonicalize(&store).unwrap()]
        } else {
            vec![
                fs::canonicalize(&store).unwrap(),
                fs::canonicalize(&other_store).unwrap(),
            ]
        };
        assert_eq!(cache.roots, expected_roots);

        assert_eq!(
            clean_one_with_process_check(
                &mut cache,
                false,
                true,
                |_| panic!("dry run checked processes"),
                &mut ScopeWarnings::new(false),
            ),
            0
        );
        assert_eq!(
            clean_one_with_process_check(
                &mut cache,
                false,
                false,
                |_| Some(true),
                &mut ScopeWarnings::new(false),
            ),
            0
        );
        assert!(orphan.exists(), "refused clean mutated the store");

        let freed = clean_one_with_process_check(
            &mut cache,
            false,
            false,
            |_| Some(false),
            &mut ScopeWarnings::new(false),
        );
        if mode == "changed" {
            assert_eq!(freed, 0);
            assert!(
                orphan.exists() && other_orphan.exists(),
                "changed scope was pruned"
            );
        } else if mode == "alias" {
            assert_eq!(freed, 7);
            assert!(!orphan.exists());
            assert!(other_orphan.exists());
            assert_eq!(fs::read(&project_link).unwrap(), b"package");
            assert_eq!(
                fs::read_to_string(root.join("prune.log"))
                    .unwrap()
                    .lines()
                    .count(),
                1,
                "canonical store aliases were pruned more than once"
            );
        } else {
            assert_eq!(freed, 14);
            assert!(!orphan.exists() && !other_orphan.exists());
            assert_eq!(fs::read(&project_link).unwrap(), b"package");
            assert_eq!(fs::read(&other_project_link).unwrap(), b"package");
            assert_eq!(
                fs::read_to_string(root.join("prune.log"))
                    .unwrap()
                    .lines()
                    .count(),
                2,
                "duplicate store was pruned more than once"
            );
        }
    }

    #[test]
    fn test_pnpm_owner_cleanup_is_deduplicated_and_fails_closed() {
        use std::os::unix::fs::PermissionsExt;

        for mode in [
            "success",
            "alias",
            "changed",
            "malformed",
            "multiline",
            "failed",
        ] {
            let id = NEXT_FIXTURE_ID.fetch_add(1, Ordering::Relaxed);
            let root = PathBuf::from("/tmp/opencode").join(format!(
                "oxiclean_dev_pnpm_{}_{}_{}",
                std::process::id(),
                id,
                mode
            ));
            let bin = root.join("bin");
            let pnpm = bin.join("pnpm");
            let installed = root.join("mise/installs/pnpm/9.0.0/bin/pnpm");
            let other_installed = root.join("mise/installs/pnpm/10.0.0/bin/pnpm");
            let _ = fs::remove_dir_all(&root);
            fs::create_dir_all(&bin).unwrap();
            fs::create_dir_all(installed.parent().unwrap()).unwrap();
            fs::create_dir_all(other_installed.parent().unwrap()).unwrap();
            let script = r###"#!/bin/sh
if [ "$*" = "store path" ]; then
  case "$PNPM_UNIT_MODE" in
    failed) exit 9 ;;
    malformed) printf '\n' ;;
    multiline) printf '%s\n%s\n' "$PNPM_UNIT_ROOT/home/store" warning ;;
    changed)
      if [ -e "$PNPM_UNIT_ROOT/probed" ]; then
        printf '%s\n' "$PNPM_UNIT_ROOT/home/changed-store"
      else
        : > "$PNPM_UNIT_ROOT/probed"
        printf '%s\n' "$PNPM_UNIT_ROOT/home/store"
      fi ;;
    *)
      case "$PNPM_UNIT_MODE:$0" in
        alias:*/10.0.0/*) printf '%s\n' "$PNPM_UNIT_ROOT/home/store-alias" ;;
        */10.0.0/*) printf '%s\n' "$PNPM_UNIT_ROOT/home/other-store" ;;
        *) printf '%s\n' "$PNPM_UNIT_ROOT/home/store" ;;
      esac ;;
  esac
elif [ "$*" = "store prune" ]; then
  printf '%s\n' prune >> "$PNPM_UNIT_ROOT/prune.log"
  case "$0" in
    */10.0.0/*) /bin/rm -f -- "$PNPM_UNIT_ROOT/home/other-store/files/orphan" ;;
    *) /bin/rm -f -- "$PNPM_UNIT_ROOT/home/store/files/orphan" ;;
  esac
else
  exit 8
fi
"###;
            fs::write(&pnpm, script).unwrap();
            fs::write(&installed, script).unwrap();
            fs::write(&other_installed, script).unwrap();
            fs::set_permissions(&pnpm, fs::Permissions::from_mode(0o755)).unwrap();
            fs::set_permissions(&installed, fs::Permissions::from_mode(0o755)).unwrap();
            fs::set_permissions(&other_installed, fs::Permissions::from_mode(0o755)).unwrap();

            let output = std::process::Command::new(std::env::current_exe().unwrap())
                .args([
                    "--exact",
                    "dev::tests::pnpm_deterministic_child",
                    "--nocapture",
                ])
                .env_clear()
                .env("HOME", root.join("home"))
                .env("PATH", &bin)
                .env("MISE_DATA_DIR", root.join("mise"))
                .env("PNPM_UNIT_ROOT", &root)
                .env("PNPM_UNIT_MODE", mode)
                .output()
                .unwrap();
            let _ = fs::remove_dir_all(&root);
            assert!(
                output.status.success(),
                "{mode} stdout:\n{}\nstderr:\n{}",
                String::from_utf8_lossy(&output.stdout),
                String::from_utf8_lossy(&output.stderr)
            );
        }
    }

    #[test]
    fn npm_deterministic_child() {
        let Some(root) = std::env::var_os("NPM_UNIT_ROOT").map(PathBuf::from) else {
            return;
        };
        let home = root.join("home");
        let cache = home.join("custom-cache");
        let logs = home.join("custom-logs");
        let referenced = cache.join("_cacache/content/referenced");
        let orphan = cache.join("_cacache/content/orphan");
        let npx = cache.join("_npx/run/package");
        let log = logs.join("debug.log");
        let sibling = cache.join("keep/sibling");
        let config = home.join(".npmrc");
        let default_cache = home.join(".npm/_cacache/default");
        for (path, contents) in [
            (&referenced, b"reference".as_slice()),
            (&orphan, b"orphan".as_slice()),
            (&npx, b"npx-data".as_slice()),
            (&log, b"log!".as_slice()),
            (&sibling, b"sibling".as_slice()),
            (&config, b"config".as_slice()),
            (&default_cache, b"default".as_slice()),
        ] {
            fs::create_dir_all(path.parent().unwrap()).unwrap();
            fs::write(path, contents).unwrap();
        }

        let mut shallow = scan_all_with_warnings(false, &mut ScopeWarnings::new(false));
        let shallow_freed: Vec<_> = shallow
            .iter_mut()
            .map(|cache| {
                (
                    cache.name,
                    clean_one_with_process_check(
                        cache,
                        false,
                        false,
                        |_| Some(false),
                        &mut ScopeWarnings::new(false),
                    ),
                )
            })
            .collect();
        assert_eq!(
            shallow_freed,
            [
                ("npm", 0),
                ("npm cache verify", 6),
                ("npm logs", 4),
                ("npx", 0),
            ]
        );
        assert!(referenced.exists() && npx.exists());
        assert!(!orphan.exists() && !log.exists());
        assert_eq!(
            fs::read_to_string(root.join("npm.log"))
                .unwrap()
                .lines()
                .filter(|line| *line == "cache verify")
                .count(),
            1
        );

        fs::write(&orphan, b"orphan").unwrap();
        fs::write(&log, b"log!").unwrap();
        let mut deep = scan_all_with_warnings(true, &mut ScopeWarnings::new(true));
        let deep_freed: Vec<_> = deep
            .iter_mut()
            .map(|cache| {
                (
                    cache.name,
                    clean_one_with_process_check(
                        cache,
                        true,
                        false,
                        |_| Some(false),
                        &mut ScopeWarnings::new(true),
                    ),
                )
            })
            .collect();
        assert_eq!(deep_freed, [("npm", 15), ("npm logs", 4), ("npx", 8)]);
        assert_eq!(fs::read_dir(cache.join("_cacache")).unwrap().count(), 0);
        assert_eq!(fs::read_dir(cache.join("_npx")).unwrap().count(), 0);
        assert_eq!(fs::read_dir(&logs).unwrap().count(), 0);
        assert!(sibling.exists() && config.exists() && default_cache.exists());

        for path in [&referenced, &npx, &log] {
            fs::create_dir_all(path.parent().unwrap()).unwrap();
            fs::write(path, b"x").unwrap();
        }
        fs::write(&orphan, b"x").unwrap();
        fs::write(root.join("npm.log"), b"").unwrap();
        let mut blocked = scan_all_with_warnings(false, &mut ScopeWarnings::new(false));
        assert_eq!(
            blocked.iter().map(|cache| cache.name).collect::<Vec<_>>(),
            ["npm", "npm cache verify", "npm logs", "npx"]
        );
        assert_eq!(
            blocked
                .iter_mut()
                .map(|cache| clean_one_with_process_check(
                    cache,
                    cache.needs_redownload,
                    false,
                    |_| Some(true),
                    &mut ScopeWarnings::new(false),
                ))
                .sum::<u64>(),
            0
        );
        assert_eq!(
            blocked
                .iter_mut()
                .map(|cache| clean_one_with_process_check(
                    cache,
                    cache.needs_redownload,
                    false,
                    |_| None,
                    &mut ScopeWarnings::new(false),
                ))
                .sum::<u64>(),
            0
        );
        assert!(referenced.exists() && orphan.exists() && npx.exists() && log.exists());
        assert!(!fs::read_to_string(root.join("npm.log"))
            .unwrap()
            .lines()
            .any(|line| line == "cache verify"));
    }

    #[test]
    fn test_npm_cleanup_success_and_process_guards_are_deterministic() {
        use std::os::unix::fs::PermissionsExt;

        let id = NEXT_FIXTURE_ID.fetch_add(1, Ordering::Relaxed);
        let root = PathBuf::from("/tmp/opencode").join(format!(
            "oxiclean_dev_npm_{}_{}",
            std::process::id(),
            id
        ));
        let bin = root.join("bin");
        let npm = bin.join("npm");
        let _ = fs::remove_dir_all(&root);
        fs::create_dir_all(&bin).unwrap();
        fs::write(
            &npm,
            "#!/bin/sh\nprintf '%s\\n' \"$*\" >> \"$NPM_UNIT_ROOT/npm.log\"\ncase \"$*\" in\n  'config get cache') printf '%s\\n' \"$NPM_UNIT_ROOT/home/custom-cache\" ;;\n  'config get logs-dir') printf '%s\\n' \"$NPM_UNIT_ROOT/home/custom-logs\" ;;\n  'cache verify') /bin/rm -f -- \"$NPM_UNIT_ROOT/home/custom-cache/_cacache/content/orphan\" ;;\n  *) exit 8 ;;\nesac\n",
        )
        .unwrap();
        fs::set_permissions(&npm, fs::Permissions::from_mode(0o755)).unwrap();

        let output = std::process::Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "dev::tests::npm_deterministic_child",
                "--nocapture",
            ])
            .env_clear()
            .env("HOME", root.join("home"))
            .env("PATH", &bin)
            .env("NPM_UNIT_ROOT", &root)
            .output()
            .unwrap();
        let _ = fs::remove_dir_all(&root);
        assert!(
            output.status.success(),
            "stdout:\n{}\nstderr:\n{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
    }

    #[test]
    fn opencode_deterministic_child() {
        let Some(root) = std::env::var_os("OPENCODE_UNIT_ROOT").map(PathBuf::from) else {
            return;
        };
        let home = root.join("home");
        let default_cache = home.join(".cache/opencode");
        let custom_cache = root.join("custom-cache/opencode");
        let cache = if std::env::var_os("XDG_CACHE_HOME").is_some() {
            &custom_cache
        } else {
            &default_cache
        };
        let other_cache = if cache == &custom_cache {
            &default_cache
        } else {
            &custom_cache
        };
        let cached_file = cache.join("npm/provider/package");
        let sibling = cache.parent().unwrap().join("sibling/keep");
        let other_cached_file = other_cache.join("keep");
        let data = root.join("data/opencode/opencode.db");
        let credentials = root.join("data/opencode/auth.json");
        let config = home.join(".config/opencode/config.json");
        for (path, contents) in [
            (&cached_file, b"provider".as_slice()),
            (&sibling, b"sibling".as_slice()),
            (&other_cached_file, b"other cache".as_slice()),
            (&data, b"database".as_slice()),
            (&credentials, b"credentials".as_slice()),
            (&config, b"config".as_slice()),
        ] {
            fs::create_dir_all(path.parent().unwrap()).unwrap();
            fs::write(path, contents).unwrap();
        }

        let mut caches = scan_all_with_warnings(false, &mut ScopeWarnings::new(false));
        let cache_entry = caches
            .iter_mut()
            .find(|entry| entry.name == "opencode")
            .expect("OpenCode cache row");
        assert_eq!(cache_entry.roots.as_slice(), std::slice::from_ref(cache));
        assert!(cache_entry.needs_redownload);

        assert_eq!(
            clean_one_with_process_check(
                cache_entry,
                false,
                false,
                |_| panic!("shallow cleanup must not check processes"),
                &mut ScopeWarnings::new(false),
            ),
            0
        );
        assert_eq!(
            clean_one_with_process_check(
                cache_entry,
                true,
                true,
                |_| panic!("dry run must not check processes"),
                &mut ScopeWarnings::new(true),
            ),
            0
        );
        for process_state in [Some(true), None] {
            assert_eq!(
                clean_one_with_process_check(
                    cache_entry,
                    true,
                    false,
                    |matcher| {
                        assert_eq!(matcher.names, ["opencode"]);
                        process_state
                    },
                    &mut ScopeWarnings::new(true),
                ),
                0
            );
            assert!(cached_file.exists());
        }

        assert_eq!(
            clean_one_with_process_check(
                cache_entry,
                true,
                false,
                |_| Some(false),
                &mut ScopeWarnings::new(true),
            ),
            8
        );
        assert!(cache.is_dir());
        assert_eq!(fs::read_dir(cache).unwrap().count(), 0);
        for preserved in [&sibling, &other_cached_file, &data, &credentials, &config] {
            assert!(preserved.exists(), "removed {}", preserved.display());
        }
    }

    #[test]
    fn test_opencode_default_and_custom_xdg_cache_are_isolated() {
        for custom_xdg in [false, true] {
            let id = NEXT_FIXTURE_ID.fetch_add(1, Ordering::Relaxed);
            let root = PathBuf::from("/tmp/opencode").join(format!(
                "oxiclean_opencode_cache_{}_{}",
                std::process::id(),
                id
            ));
            let _ = fs::remove_dir_all(&root);
            fs::create_dir_all(root.join("home")).unwrap();

            let mut command = std::process::Command::new(std::env::current_exe().unwrap());
            command
                .args([
                    "--exact",
                    "dev::tests::opencode_deterministic_child",
                    "--nocapture",
                ])
                .env_clear()
                .env("HOME", root.join("home"))
                .env("XDG_DATA_HOME", root.join("data"))
                .env("OPENCODE_UNIT_ROOT", &root);
            if custom_xdg {
                command.env("XDG_CACHE_HOME", root.join("custom-cache"));
            }
            let output = command.output().unwrap();
            let _ = fs::remove_dir_all(&root);
            assert!(
                output.status.success(),
                "custom_xdg={custom_xdg}\nstdout:\n{}\nstderr:\n{}",
                String::from_utf8_lossy(&output.stdout),
                String::from_utf8_lossy(&output.stderr)
            );
        }
    }

    // ── scan helpers behaviour ──────────────────────────

    #[test]
    fn test_scan_simple_skips_missing_dir() {
        let p = Some(PathBuf::from("/tmp/oxiclean_definitely_not_exists_xyz"));
        let c = scan_simple("ghost", p, "safe", &mut ScopeWarnings::new(false));
        assert!(c.is_none(), "missing directory must be reported as None");
    }

    #[test]
    fn test_scan_simple_skips_empty_dir() {
        let dir = PathBuf::from("/tmp/oxiclean_dev_empty");
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let c = scan_simple(
            "empty",
            Some(dir.clone()),
            "safe",
            &mut ScopeWarnings::new(false),
        );
        assert!(c.is_none(), "0-byte directory must be reported as None");
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn test_scan_simple_reports_size() {
        let dir = PathBuf::from("/tmp/oxiclean_dev_nonempty");
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        fs::write(dir.join("a"), b"hello world").unwrap();
        let c = scan_simple(
            "real",
            Some(dir.clone()),
            "safe",
            &mut ScopeWarnings::new(false),
        )
        .expect("expected Some");
        assert_eq!(c.name, "real");
        assert_eq!(c.size, 11);
        assert!(!c.needs_redownload);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn test_scan_redownload_sets_flag() {
        let dir = PathBuf::from("/tmp/oxiclean_dev_redl");
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        fs::write(dir.join("a"), b"x").unwrap();
        let c = scan_redownload(
            "redl",
            Some(dir.clone()),
            "re-download",
            &mut ScopeWarnings::new(false),
        )
        .expect("Some");
        assert!(c.needs_redownload);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn test_codex_logs_are_shallow_age_gated_and_state_safe() {
        use std::os::unix::fs::symlink;

        let root = PathBuf::from("/tmp/opencode")
            .join(format!("oxiclean_dev_codex_logs_{}", std::process::id()));
        let home = root.join("home");
        let codex_home = root.join("relocated-codex");
        let logs = codex_home.join("log");
        let now = SystemTime::UNIX_EPOCH + Duration::from_secs(4_000_000_000);
        let _ = fs::remove_dir_all(&root);
        fs::create_dir_all(&home).unwrap();
        fs::create_dir_all(logs.join("nested")).unwrap();
        fs::create_dir_all(codex_home.join("sessions")).unwrap();

        let old = logs.join("codex-login.log");
        let boundary = logs.join("exactly-30-days.log");
        let recent = logs.join("recent.log");
        let sqlite = logs.join("legacy.sqlite-backup");
        let nested = logs.join("nested/old.log");
        let linked = logs.join("linked.log");
        let outside = root.join("outside.log");
        for (path, contents) in [
            (&old, b"old".as_slice()),
            (&boundary, b"boundary".as_slice()),
            (&recent, b"recent".as_slice()),
            (&sqlite, b"sqlite".as_slice()),
            (&nested, b"nested".as_slice()),
            (&outside, b"outside".as_slice()),
        ] {
            fs::write(path, contents).unwrap();
        }
        fs::write(codex_home.join("logs_2.sqlite"), b"database").unwrap();
        fs::write(codex_home.join("sessions/session.jsonl"), b"session").unwrap();
        fs::write(codex_home.join("auth.json"), b"auth").unwrap();
        fs::write(codex_home.join("config.toml"), b"config").unwrap();
        symlink(&outside, &linked).unwrap();

        for path in [&old, &sqlite, &nested, &outside] {
            fs::File::open(path)
                .unwrap()
                .set_modified(now - Duration::from_secs(31 * 24 * 60 * 60))
                .unwrap();
        }
        fs::File::open(&boundary)
            .unwrap()
            .set_modified(now - CODEX_LOG_RETENTION)
            .unwrap();
        fs::File::open(&recent)
            .unwrap()
            .set_modified(now - Duration::from_secs(29 * 24 * 60 * 60))
            .unwrap();

        let paths = codex_log_paths(Some(codex_home.clone()), Some(&home)).unwrap();
        assert_eq!(
            paths,
            vec![logs.clone()],
            "CODEX_HOME must relocate the row"
        );
        let mut scanned = scan_codex_logs_at(
            Some(paths),
            Some(&home),
            now,
            &mut ScopeWarnings::new(false),
        )
        .expect("31-day-old log should be selected");
        assert_eq!(scanned.size, 3);

        assert_eq!(
            clean_one(&mut scanned, false, true, &mut ScopeWarnings::new(false)),
            0
        );
        assert!(old.exists(), "dry run changed the selected log");
        assert_eq!(
            clean_scanned(&mut scanned, &mut ScopeWarnings::new(false)),
            3
        );
        assert!(!old.exists());
        for preserved in [
            &boundary,
            &recent,
            &sqlite,
            &nested,
            &linked,
            &outside,
            &codex_home.join("logs_2.sqlite"),
            &codex_home.join("sessions/session.jsonl"),
            &codex_home.join("auth.json"),
            &codex_home.join("config.toml"),
        ] {
            assert!(preserved.exists(), "removed {}", preserved.display());
        }
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn test_running_codex_keeps_stale_log() {
        use std::os::unix::process::CommandExt;

        let root = PathBuf::from("/tmp/opencode")
            .join(format!("oxiclean_dev_codex_busy_{}", std::process::id()));
        let home = root.join("home");
        let logs = root.join("codex/log");
        let stale = logs.join("codex-login.log");
        let now = SystemTime::now();
        let _ = fs::remove_dir_all(&root);
        fs::create_dir_all(&home).unwrap();
        fs::create_dir_all(&logs).unwrap();
        fs::write(&stale, b"stale log").unwrap();
        fs::File::open(&stale)
            .unwrap()
            .set_modified(now - Duration::from_secs(31 * 24 * 60 * 60))
            .unwrap();
        let mut scanned = scan_codex_logs_at(
            Some(vec![logs]),
            Some(&home),
            now,
            &mut ScopeWarnings::new(false),
        )
        .unwrap();

        let shell = utils::resolve_trusted("sh").expect("sh is installed");
        let mut busy = std::process::Command::new(shell)
            .arg0("codex")
            .args(["-c", "read value"])
            .stdin(std::process::Stdio::piped())
            .spawn()
            .unwrap();
        let freed = clean_one(&mut scanned, false, false, &mut ScopeWarnings::new(false));
        let _ = busy.kill();
        busy.wait().unwrap();

        assert_eq!(freed, 0);
        assert!(stale.exists());
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn test_codex_marketplace_staging_selects_only_old_upgrade_dirs() {
        use std::os::unix::fs::symlink;
        use std::os::unix::process::CommandExt;

        let id = NEXT_FIXTURE_ID.fetch_add(1, Ordering::Relaxed);
        let base = PathBuf::from("/tmp/opencode").join(format!(
            "oxiclean_codex_marketplace_{}_{}",
            std::process::id(),
            id
        ));
        let home = base.join("home");
        let codex_home = base.join("relocated-codex");
        let staging = codex_home.join(".tmp/marketplaces/.staging");
        let now = SystemTime::UNIX_EPOCH + Duration::from_secs(4_000_000_000);
        let _ = fs::remove_dir_all(&base);
        fs::create_dir_all(&home).unwrap();
        for name in [
            "marketplace-upgrade-old",
            "marketplace-upgrade-boundary",
            "marketplace-upgrade-recent",
            "marketplace-add-old",
            "unrelated",
        ] {
            fs::create_dir_all(staging.join(name)).unwrap();
            fs::write(staging.join(name).join("data"), name.as_bytes()).unwrap();
        }
        let outside = base.join("outside");
        fs::create_dir(&outside).unwrap();
        symlink(&outside, staging.join("marketplace-upgrade-linked")).unwrap();
        let backup = codex_home.join(".tmp/marketplaces/marketplace-backup-keep");
        let live = codex_home.join("marketplaces/live");
        fs::create_dir_all(&backup).unwrap();
        fs::create_dir_all(&live).unwrap();

        for (name, age) in [
            ("marketplace-upgrade-old", 25),
            ("marketplace-upgrade-boundary", 24),
            ("marketplace-upgrade-recent", 23),
            ("marketplace-add-old", 25),
            ("unrelated", 25),
        ] {
            fs::File::open(staging.join(name))
                .unwrap()
                .set_modified(now - Duration::from_secs(age * 60 * 60))
                .unwrap();
        }

        assert_eq!(
            codex_marketplace_staging_path(Some(codex_home.clone()), Some(&home)),
            Some(staging.clone())
        );
        let mut cache = scan_codex_marketplace_staging_at(
            Some(staging.clone()),
            Some(&home),
            now,
            &mut ScopeWarnings::new(false),
        )
        .expect("old upgrade staging should be selected");
        assert_eq!(cache.name, "codex marketplace staging");
        assert!(!cache.needs_redownload);
        assert_eq!(
            clean_one(&mut cache, false, true, &mut ScopeWarnings::new(false)),
            0
        );
        assert!(
            staging.join("marketplace-upgrade-old").exists(),
            "dry run removed staging"
        );

        let shell = utils::resolve_trusted("sh").expect("sh is installed");
        let mut busy = std::process::Command::new(shell)
            .arg0("codex")
            .args(["-c", "read value"])
            .stdin(std::process::Stdio::piped())
            .spawn()
            .unwrap();
        assert_eq!(
            clean_one(&mut cache, false, false, &mut ScopeWarnings::new(false)),
            0
        );
        let _ = busy.kill();
        busy.wait().unwrap();
        assert!(
            staging.join("marketplace-upgrade-old").exists(),
            "running Codex did not block staging cleanup"
        );

        assert_eq!(
            clean_codex_marketplace_staging_at(
                &mut cache,
                now,
                |matcher| {
                    assert_eq!(matcher.names, ["codex"]);
                    assert_eq!(matcher.under, std::slice::from_ref(&staging));
                    Some(false)
                },
                &mut ScopeWarnings::new(false),
            ),
            "marketplace-upgrade-old".len() as u64
        );
        assert!(!staging.join("marketplace-upgrade-old").exists());
        for kept in [
            staging.join("marketplace-upgrade-boundary"),
            staging.join("marketplace-upgrade-recent"),
            staging.join("marketplace-add-old"),
            staging.join("unrelated"),
            staging.join("marketplace-upgrade-linked"),
            backup,
            live,
            outside,
        ] {
            assert!(kept.exists(), "removed {}", kept.display());
        }
        let _ = fs::remove_dir_all(&base);
    }

    #[test]
    fn test_codex_marketplace_staging_rechecks_age_and_unknown_guard() {
        let id = NEXT_FIXTURE_ID.fetch_add(1, Ordering::Relaxed);
        let base = PathBuf::from("/tmp/opencode").join(format!(
            "oxiclean_codex_marketplace_recheck_{}_{}",
            std::process::id(),
            id
        ));
        let home = base.join("home");
        let staging = base.join("codex/.tmp/marketplaces/.staging");
        let candidate = staging.join("marketplace-upgrade-old");
        let now = SystemTime::UNIX_EPOCH + Duration::from_secs(4_000_000_000);
        let _ = fs::remove_dir_all(&base);
        fs::create_dir_all(&home).unwrap();
        fs::create_dir_all(&candidate).unwrap();
        fs::write(candidate.join("data"), b"staged").unwrap();
        fs::File::open(&candidate)
            .unwrap()
            .set_modified(now - Duration::from_secs(25 * 60 * 60))
            .unwrap();

        let scan = || {
            scan_codex_marketplace_staging_at(
                Some(staging.clone()),
                Some(&home),
                now,
                &mut ScopeWarnings::new(false),
            )
            .unwrap()
        };
        let mut cache = scan();
        fs::File::open(&candidate)
            .unwrap()
            .set_modified(now - Duration::from_secs(23 * 60 * 60))
            .unwrap();
        assert_eq!(
            clean_codex_marketplace_staging_at(
                &mut cache,
                now,
                |_| Some(false),
                &mut ScopeWarnings::new(false),
            ),
            0
        );
        assert!(candidate.exists(), "newly active staging was removed");

        fs::File::open(&candidate)
            .unwrap()
            .set_modified(now - Duration::from_secs(25 * 60 * 60))
            .unwrap();
        let mut cache = scan();
        assert_eq!(
            clean_codex_marketplace_staging_at(
                &mut cache,
                now,
                |_| None,
                &mut ScopeWarnings::new(false),
            ),
            0
        );
        assert!(candidate.exists(), "unknown process state must fail closed");
        let _ = fs::remove_dir_all(&base);
    }

    #[test]
    fn test_codex_daemon_prunes_only_unretained_real_release() {
        use std::os::unix::fs::symlink;

        let fixture = CodexDaemonFixture::new();
        let outside = fixture.base.join("outside-release");
        fs::create_dir(&outside).unwrap();
        symlink(&outside, fixture.releases.join("linked-release")).unwrap();
        fs::create_dir(fixture.releases.join("unmarked-release")).unwrap();

        let mut cache = fixture.scan().expect("r1 is eligible");
        assert_eq!(cache.size, 1);
        assert_eq!(
            clean_one(&mut cache, false, false, &mut ScopeWarnings::new(false)),
            1
        );
        assert!(!fixture.releases.join("r1").exists());
        for kept in [
            "r2",
            "r3",
            "r4",
            ".staging.x",
            "linked-release",
            "unmarked-release",
        ] {
            assert!(fixture.releases.join(kept).exists(), "removed {kept}");
        }
        assert!(outside.exists());
    }

    #[test]
    fn test_codex_daemon_skips_invalid_pointers_and_lock_states() {
        use std::os::unix::fs::symlink;

        for invalid_current in ["dangling", "outside"] {
            let fixture = CodexDaemonFixture::new();
            fs::remove_file(fixture.root.join("current")).unwrap();
            let target = if invalid_current == "dangling" {
                fixture.releases.join("missing")
            } else {
                fixture.base.join("outside")
            };
            if invalid_current == "outside" {
                fs::create_dir(&target).unwrap();
            }
            symlink(target, fixture.root.join("current")).unwrap();
            assert!(
                fixture.scan().is_none(),
                "accepted {invalid_current} current"
            );
        }

        let fixture = CodexDaemonFixture::new();
        fs::write(fixture.root.join("auto-update-version"), b"../outside").unwrap();
        assert!(fixture.scan().is_none(), "accepted outside marker pointer");

        let fixture = CodexDaemonFixture::new();
        fs::write(fixture.root.join("selection-history"), b"r4\nmissing\n").unwrap();
        assert!(
            fixture.scan().is_none(),
            "accepted dangling history pointer"
        );

        let fixture = CodexDaemonFixture::new();
        fs::remove_file(fixture.root.join("install.lock")).unwrap();
        assert!(fixture.scan().is_none());

        let fixture = CodexDaemonFixture::new();
        fs::create_dir(fixture.root.join("install.lock.d")).unwrap();
        assert!(fixture.scan().is_none());

        let fixture = CodexDaemonFixture::new();
        let held = OpenOptions::new()
            .read(true)
            .write(true)
            .open(fixture.root.join("install.lock"))
            .unwrap();
        held.try_lock().unwrap();
        assert!(fixture.scan().is_none());
    }

    #[test]
    fn test_codex_daemon_running_candidate_is_not_selected() {
        let fixture = CodexDaemonFixture::new();
        fs::write(fixture.releases.join("r1/busy"), b"").unwrap();
        assert!(fixture.scan().is_none());
        assert!(fixture.releases.join("r1").exists());
    }

    #[test]
    fn test_codex_daemon_process_argv0_keeps_release() {
        use std::os::unix::process::CommandExt;

        struct ChildGuard(Option<std::process::Child>);
        impl ChildGuard {
            fn stop(&mut self) {
                if let Some(mut child) = self.0.take() {
                    let _ = child.kill();
                    let _ = child.wait();
                }
            }
        }
        impl Drop for ChildGuard {
            fn drop(&mut self) {
                self.stop();
            }
        }

        let fixture = CodexDaemonFixture::new();
        let argv0 = fixture.releases.join("r1/bin/codex");
        let shell = utils::resolve_trusted("sh").expect("sh is installed");
        let mut child = ChildGuard(Some(
            std::process::Command::new(shell)
                .arg0(&argv0)
                .args(["-c", "read value"])
                .stdin(std::process::Stdio::piped())
                .spawn()
                .unwrap(),
        ));

        let pid = child.0.as_ref().unwrap().id();
        let cmdline = (0..100)
            .find_map(|_| {
                let cmdline = fs::read(format!("/proc/{pid}/cmdline")).ok()?;
                if cmdline.split(|byte| *byte == 0).next() != Some(argv0.as_os_str().as_bytes()) {
                    std::thread::sleep(Duration::from_millis(1));
                    None
                } else {
                    Some(cmdline)
                }
            })
            .expect("child did not expose argv");
        assert_eq!(
            cmdline.split(|byte| *byte == 0).next(),
            Some(argv0.as_os_str().as_bytes())
        );
        assert!(scan_releases_at(
            &CODEX_DAEMON_RELEASES,
            Some(fixture.root.clone()),
            Some(&fixture.home),
            release_is_idle,
            &mut ScopeWarnings::new(false),
        )
        .is_none());
        assert!(fixture.releases.join("r1").exists());

        child.stop();
        let deadline = std::time::Instant::now() + Duration::from_secs(1);
        loop {
            // The deterministic seam avoids unrelated host /proc failures here.
            if fixture.scan().is_some() {
                break;
            }
            assert!(
                std::time::Instant::now() < deadline,
                "r1 should be eligible after exit"
            );
            std::thread::sleep(Duration::from_millis(10));
        }
    }

    #[test]
    fn test_codex_daemon_rechecks_pointers_roots_and_lock() {
        for changed in ["pointer", "release-root", "lock"] {
            let fixture = CodexDaemonFixture::new();
            let mut cache = fixture.scan().unwrap();
            match changed {
                "pointer" => fs::write(fixture.root.join("auto-update-version"), b"r2").unwrap(),
                "release-root" => {
                    fs::rename(&fixture.releases, fixture.root.join("old-releases")).unwrap();
                    fs::create_dir(&fixture.releases).unwrap();
                }
                "lock" => {
                    fs::remove_file(fixture.root.join("install.lock")).unwrap();
                    fs::write(fixture.root.join("install.lock"), b"").unwrap();
                }
                _ => unreachable!(),
            }
            assert_eq!(
                clean_one(&mut cache, false, false, &mut ScopeWarnings::new(false)),
                0,
                "cleaned after {changed} changed"
            );
            let r1 = if changed == "release-root" {
                fixture.root.join("old-releases/r1")
            } else {
                fixture.releases.join("r1")
            };
            assert!(r1.exists());
        }
    }

    #[test]
    fn test_codex_daemon_rechecks_candidate_activity_before_cleanup() {
        let fixture = CodexDaemonFixture::new();
        let mut cache = fixture.scan().unwrap();
        fs::write(fixture.releases.join("r1/busy"), b"").unwrap();
        assert_eq!(
            clean_one(&mut cache, false, false, &mut ScopeWarnings::new(false)),
            0
        );
        assert!(fixture.releases.join("r1").exists());
    }

    #[test]
    fn test_codex_daemon_dry_run_keeps_files_and_releases_lock_on_drop() {
        let fixture = CodexDaemonFixture::new();
        let mut cache = fixture.scan().unwrap();
        assert_eq!(
            clean_one(&mut cache, false, true, &mut ScopeWarnings::new(false)),
            0
        );
        assert!(fixture.releases.join("r1").exists());

        let contender = OpenOptions::new()
            .read(true)
            .write(true)
            .open(fixture.root.join("install.lock"))
            .unwrap();
        assert!(contender.try_lock().is_err());
        drop(cache);
        // A parallel test's child may briefly inherit the locked fd between fork and exec.
        let deadline = std::time::Instant::now() + Duration::from_secs(1);
        loop {
            match contender.try_lock() {
                Ok(()) => break,
                Err(std::fs::TryLockError::WouldBlock) if std::time::Instant::now() < deadline => {
                    std::thread::sleep(Duration::from_millis(10));
                }
                Err(error) => panic!("installer lock was not released: {error}"),
            }
        }
    }

    fn release_fixture_base(label: &str) -> PathBuf {
        let id = NEXT_FIXTURE_ID.fetch_add(1, Ordering::Relaxed);
        let base = PathBuf::from("/tmp/opencode").join(format!(
            "oxiclean_{label}_{}_{}",
            std::process::id(),
            id
        ));
        let _ = fs::remove_dir_all(&base);
        fs::create_dir_all(base.join("home")).unwrap();
        base
    }

    fn set_modified(path: &Path, modified: SystemTime) {
        File::open(path)
            .unwrap()
            .set_times(fs::FileTimes::new().set_modified(modified))
            .unwrap();
    }

    #[test]
    fn test_t3_runtime_keeps_versions_named_by_service_state() {
        let base = release_fixture_base("t3_runtime");
        let home = base.join("home");
        let root = home.join(".t3/runtime");
        let versions = root.join("versions");
        for version in ["0.1.0", "0.1.5", "0.1.6", "0.2.0", "incomplete"] {
            fs::create_dir_all(versions.join(version)).unwrap();
            fs::write(versions.join(version).join("t3"), b"x").unwrap();
            if version != "incomplete" {
                fs::write(versions.join(version).join(".install-complete"), b"").unwrap();
            }
        }
        fs::write(
            root.join("service-state.json"),
            r#"{"protocol":3,"activeVersion":"0.1.6","pending":{"targetVersion":"0.2.0"}}"#,
        )
        .unwrap();
        let scan = || {
            scan_releases_at(
                &T3_RUNTIME_VERSIONS,
                Some(root.clone()),
                Some(&home),
                fixture_release_is_idle,
                &mut ScopeWarnings::new(false),
            )
        };

        let mut cache = scan().expect("superseded t3 versions are eligible");
        assert_eq!(cache.size, 2);
        assert_eq!(
            clean_one(&mut cache, false, false, &mut ScopeWarnings::new(false)),
            2
        );
        for removed in ["0.1.0", "0.1.5"] {
            assert!(!versions.join(removed).exists(), "kept {removed}");
        }
        for kept in ["0.1.6", "0.2.0", "incomplete"] {
            assert!(versions.join(kept).exists(), "removed {kept}");
        }

        fs::create_dir_all(versions.join("0.0.9")).unwrap();
        fs::write(versions.join("0.0.9/.install-complete"), b"").unwrap();
        fs::write(root.join("service-state.json"), r#"{"protocol":3}"#).unwrap();
        assert!(scan().is_none(), "accepted state without an active version");
        let _ = fs::remove_dir_all(base);
    }

    #[test]
    fn test_claude_keeps_selected_locked_and_newer_versions() {
        use std::os::unix::fs::symlink;

        let base = release_fixture_base("claude_versions");
        let home = base.join("home");
        let root = home.join(".local/share/claude");
        let versions = root.join("versions");
        let locks = home.join(".local/state/claude/locks");
        fs::create_dir_all(&versions).unwrap();
        fs::create_dir_all(&locks).unwrap();
        fs::create_dir_all(home.join(".local/bin")).unwrap();
        let day = Duration::from_secs(24 * 60 * 60);
        let now = SystemTime::now();
        for (version, age_days) in [("1.0.0", 4), ("1.0.1", 3), ("1.0.2", 2), ("1.0.3", 1)] {
            let path = versions.join(version);
            fs::write(&path, b"x").unwrap();
            fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
            set_modified(&path, now - day * age_days);
        }
        fs::write(versions.join("notes"), b"not a release").unwrap();
        fs::write(locks.join("1.0.0#4242.lock"), b"").unwrap();
        let launcher = home.join(".local/bin/claude");
        symlink(versions.join("1.0.2"), &launcher).unwrap();
        let scan = || {
            scan_releases_at(
                &CLAUDE_VERSIONS,
                Some(root.clone()),
                Some(&home),
                fixture_release_is_idle,
                &mut ScopeWarnings::new(false),
            )
        };

        let mut cache = scan().expect("1.0.1 is superseded and unlocked");
        assert_eq!(cache.size, 1);
        assert_eq!(
            clean_one(&mut cache, false, false, &mut ScopeWarnings::new(false)),
            1
        );
        assert!(!versions.join("1.0.1").exists());
        for kept in ["1.0.0", "1.0.2", "1.0.3", "notes"] {
            assert!(versions.join(kept).exists(), "removed {kept}");
        }

        fs::remove_file(&launcher).unwrap();
        fs::write(versions.join("0.9.0"), b"x").unwrap();
        fs::set_permissions(
            versions.join("0.9.0"),
            std::fs::Permissions::from_mode(0o755),
        )
        .unwrap();
        assert!(scan().is_none(), "pruned without a selected version");
        let _ = fs::remove_dir_all(base);
    }

    #[test]
    fn test_parse_mise_prunable_install_paths() {
        assert_eq!(
            parse_mise_prunable(
                r#"{"zig":[{"version":"0.16.0","install_path":"/h/.local/share/mise/installs/zig/0.16.0","installed":true,"active":false}],
                    "node":[{"version":"20","install_path":"/h/node/20","installed":false,"active":false}]}"#
            ),
            Some(vec![PathBuf::from(
                "/h/.local/share/mise/installs/zig/0.16.0"
            )])
        );
        assert_eq!(parse_mise_prunable("{}"), Some(Vec::new()));
        assert!(
            parse_mise_prunable(r#"{"zig":[{"install_path":"zig","installed":true}]}"#).is_none()
        );
        assert!(parse_mise_prunable("mise ERROR").is_none());
    }

    #[test]
    fn test_parse_aube_prune_plan_keeps_store_trees_and_reclaimable_bytes() {
        let plan = parse_aube_prune_plan(
            r#"{"schemaVersion":1,"dryRun":true,
                "mutationRoots":[
                    {"kind":"store","path":"/h/.local/share/aube/store/v1"},
                    {"kind":"contentStore","path":"/h/.local/share/aube/store/v1/files"},
                    {"kind":"globalVirtualStore","path":"/h/.cache/aube/virtual-store/v1"},
                    {"kind":"maintenanceLock","path":"/h/.local/share/aube/store/v1/.maintenance.lock"}],
                "reclaimableBytesUpperBound":75966592,"warnings":[]}"#,
        )
        .unwrap();
        assert_eq!(
            plan.roots,
            [
                PathBuf::from("/h/.local/share/aube/store/v1"),
                PathBuf::from("/h/.cache/aube/virtual-store/v1"),
            ]
        );
        assert_eq!(plan.reclaimable, 75_966_592);
        assert!(parse_aube_prune_plan(
            r#"{"schemaVersion":2,"mutationRoots":[],"reclaimableBytesUpperBound":0}"#
        )
        .is_none());
    }

    #[test]
    fn test_opencode_snapshots_prune_orphaned_and_idle_repositories_only() {
        let base = release_fixture_base("opencode_snapshots");
        let home = base.join("home");
        let snapshot = base.join("data/opencode/snapshot");
        let live = base.join("live");
        fs::create_dir_all(&live).unwrap();
        let now = SystemTime::now();
        let repo = |project: &str, name: &str, worktree: Option<&Path>, age: Duration| {
            let path = snapshot.join(project).join(name);
            fs::create_dir_all(path.join("objects")).unwrap();
            fs::write(path.join("index"), b"index").unwrap();
            fs::write(path.join("HEAD"), b"ref: refs/heads/main\n").unwrap();
            if let Some(worktree) = worktree {
                fs::write(
                    path.join("config"),
                    format!(
                        "[core]\n\tbare = false\n\tworktree = {}\n",
                        worktree.display()
                    ),
                )
                .unwrap();
            }
            for entry in ["index", "HEAD", ""] {
                set_modified(&path.join(entry), now - age);
            }
            path
        };
        let fresh = Duration::from_secs(60);
        let idle = Duration::from_secs(40 * 24 * 60 * 60);
        let orphan = repo("p1", "orphan", Some(&base.join("missing")), fresh);
        let active = repo("p1", "active", Some(&live), fresh);
        let stale = repo("p2", "stale", Some(&live), idle);
        let unknown = repo("p3", "unknown", None, idle);

        let mut cache = scan_opencode_snapshots_at(
            Some(snapshot.clone()),
            Some(&home),
            now,
            &mut ScopeWarnings::new(false),
        )
        .expect("orphaned and idle snapshots are eligible");
        assert_eq!(
            cache.action_roots,
            [snapshot.join("p1"), snapshot.join("p2")]
        );
        let size = cache.size;
        assert_eq!(
            clean_one(&mut cache, false, false, &mut ScopeWarnings::new(false)),
            size
        );
        assert!(!orphan.exists() && !stale.exists());
        assert!(active.exists() && unknown.exists());
        let _ = fs::remove_dir_all(base);
    }

    // ── cleanable_size: --deep gating ───────────────────

    #[test]
    fn test_cleanable_size_skips_redownload_without_deep() {
        let caches = vec![
            DevCache {
                name: "safe",
                size: 100,
                needs_redownload: false,
                note: "",
                roots: vec![],
                action_roots: vec![],
                measured: None,
                releases: None,
            },
            DevCache {
                name: "redl",
                size: 1000,
                needs_redownload: true,
                note: "",
                roots: vec![],
                action_roots: vec![],
                measured: None,
                releases: None,
            },
        ];
        assert_eq!(cleanable_size(&caches, false), 100);
        assert_eq!(cleanable_size(&caches, true), 1100);
        assert_eq!(total_size(&caches), 1100);
    }

    #[test]
    fn test_protected_neighbor_and_deep_dispatch() {
        let root = std::env::temp_dir().join(format!(
            "oxiclean_dev_protected_neighbor_{}",
            std::process::id()
        ));
        let cache = root.join(".m2/repository");
        let cached_file = cache.join("artifact");
        let installed_binary = root.join(".m2/settings.xml");
        let _ = fs::remove_dir_all(&root);
        fs::create_dir_all(cached_file.parent().unwrap()).unwrap();
        fs::create_dir_all(installed_binary.parent().unwrap()).unwrap();
        fs::write(&cached_file, b"cache").unwrap();
        fs::write(&installed_binary, b"installed binary").unwrap();

        let mut cache_entry = scan_redownload(
            "maven (.m2)",
            Some(cache),
            "test",
            &mut ScopeWarnings::new(true),
        )
        .expect("measured cache");
        let mut warnings = ScopeWarnings::new(false);
        assert_eq!(clean_one(&mut cache_entry, false, false, &mut warnings), 0);
        assert!(
            cached_file.exists(),
            "deep-gated cache must survive shallow clean"
        );
        assert!(
            installed_binary.exists(),
            "protected neighbor must survive shallow clean"
        );

        let mut warnings = ScopeWarnings::new(true);
        assert!(clean_one(&mut cache_entry, true, false, &mut warnings) > 0);
        assert!(!cached_file.exists(), "deep clean must remove the cache");
        assert!(
            installed_binary.exists(),
            "deep clean must preserve protected neighbor"
        );
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn test_busy_process_keeps_cache_fixture_intact() {
        use std::os::unix::process::CommandExt;

        let root =
            std::env::temp_dir().join(format!("oxiclean_dev_busy_process_{}", std::process::id()));
        let cache = root.join(".npm/_cacache");
        let cached_file = cache.join("entry");
        let _ = fs::remove_dir_all(&root);
        fs::create_dir_all(&cache).unwrap();
        fs::write(&cached_file, b"cache bytes").unwrap();
        let mut scanned =
            scan_simple("npm", Some(cache), "safe", &mut ScopeWarnings::new(false)).unwrap();

        let shell = utils::resolve_trusted("sh").expect("sh is installed");
        let mut busy = std::process::Command::new(shell)
            .arg0("npm")
            .args(["-c", "read value"])
            .stdin(std::process::Stdio::piped())
            .spawn()
            .unwrap();
        let freed = clean_one(&mut scanned, false, false, &mut ScopeWarnings::new(false));
        let contents = fs::read(&cached_file);
        let _ = busy.kill();
        busy.wait().unwrap();
        assert_eq!(freed, 0);
        assert_eq!(contents.unwrap(), b"cache bytes");
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn test_real_dispatch_preserves_poetry_virtualenvs() {
        let root =
            std::env::temp_dir().join(format!("oxiclean_dev_dispatch_{}", std::process::id()));
        let cases = [(
            "poetry",
            ".cache/pypoetry/cache",
            ".cache/pypoetry/virtualenvs/env",
        )];
        let _ = fs::remove_dir_all(&root);
        for (name, cache_suffix, neighbor_suffix) in cases {
            let cache = root.join(cache_suffix);
            let target = cache.join("entry");
            let neighbor = root.join(neighbor_suffix);
            fs::create_dir_all(&cache).unwrap();
            fs::create_dir_all(neighbor.parent().unwrap()).unwrap();
            fs::write(&target, b"cache contents").unwrap();
            fs::write(&neighbor, b"keep").unwrap();
            let mut scanned =
                scan_simple(name, Some(cache), "safe", &mut ScopeWarnings::new(false))
                    .expect("validated measured cache");
            assert_eq!(
                clean_one(&mut scanned, false, true, &mut ScopeWarnings::new(false)),
                0
            );
            assert!(target.exists(), "{name} dry run removed cache");
            assert_eq!(
                clean_one(&mut scanned, false, false, &mut ScopeWarnings::new(false)),
                14
            );
            assert!(!target.exists(), "{name} cache survived dispatch");
            assert!(neighbor.exists(), "{name} removed protected neighbor");
        }
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn test_clean_scanned_fails_closed_on_missing_or_mismatched_manifest() {
        let root =
            std::env::temp_dir().join(format!("oxiclean_dev_mismatch_{}", std::process::id()));
        let cache = root.join("cache");
        let other = root.join("other");
        let _ = fs::remove_dir_all(&root);
        fs::create_dir_all(&cache).unwrap();
        fs::create_dir_all(&other).unwrap();
        fs::write(cache.join("entry"), b"cache").unwrap();
        fs::write(other.join("keep"), b"keep").unwrap();
        let mut scanned = scan_simple(
            "npm",
            Some(cache.clone()),
            "safe",
            &mut ScopeWarnings::new(false),
        )
        .unwrap();
        scanned.action_roots = vec![other.clone()];
        assert_eq!(
            clean_scanned(&mut scanned, &mut ScopeWarnings::new(false)),
            0
        );
        assert!(cache.join("entry").exists());
        assert!(other.join("keep").exists());
        scanned.action_roots = vec![cache.clone()];
        scanned.measured = None;
        assert_eq!(
            clean_scanned(&mut scanned, &mut ScopeWarnings::new(false)),
            0
        );
        assert!(cache.join("entry").exists());
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn test_clean_scanned_rejects_same_size_manifest_from_different_root() {
        let root = std::env::temp_dir().join(format!(
            "oxiclean_dev_wrong_manifest_{}",
            std::process::id()
        ));
        let cache = root.join("cache");
        let other = root.join("other");
        let _ = fs::remove_dir_all(&root);
        fs::create_dir_all(&cache).unwrap();
        fs::create_dir_all(&other).unwrap();
        let cache_file = cache.join("entry");
        let other_file = other.join("keep");
        fs::write(&cache_file, b"cache").unwrap();
        fs::write(&other_file, b"other").unwrap();

        let mut scanned =
            scan_simple("npm", Some(cache), "safe", &mut ScopeWarnings::new(false)).unwrap();
        // The reported bytes and recorded action root still match, but the
        // manifest itself belongs to the other directory.
        scanned.measured = Some(vec![utils::MeasuredContents::scan(&other).unwrap()]);
        assert_eq!(
            clean_scanned(&mut scanned, &mut ScopeWarnings::new(false)),
            0
        );
        assert!(cache_file.exists());
        assert!(other_file.exists());
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn test_clean_scanned_uses_snapshot_and_rejects_replaced_entry() {
        let root =
            std::env::temp_dir().join(format!("oxiclean_dev_snapshot_{}", std::process::id()));
        let cache = root.join("cache");
        let _ = fs::remove_dir_all(&root);
        fs::create_dir_all(&cache).unwrap();
        let original = cache.join("entry");
        fs::write(&original, b"five!").unwrap();
        let mut scanned = scan_simple(
            "npm",
            Some(cache.clone()),
            "safe",
            &mut ScopeWarnings::new(false),
        )
        .unwrap();
        assert_eq!(scanned.size, 5);
        fs::rename(&original, cache.join("old")).unwrap();
        fs::write(&original, b"replacement").unwrap();
        assert_eq!(
            clean_scanned(&mut scanned, &mut ScopeWarnings::new(false)),
            0
        );
        assert!(original.exists());
        assert!(cache.join("old").exists());
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn test_clean_scanned_composer_nested_roots_measured_once() {
        let root = std::env::temp_dir().join(format!(
            "oxiclean_dev_composer_measure_{}",
            std::process::id()
        ));
        let cache = root.join("composer");
        let child = cache.join("files");
        let neighbor = root.join("project/composer.json");
        let _ = fs::remove_dir_all(&root);
        fs::create_dir_all(&child).unwrap();
        fs::create_dir_all(neighbor.parent().unwrap()).unwrap();
        fs::write(child.join("archive"), b"package").unwrap();
        fs::write(&neighbor, b"keep").unwrap();

        let mut scanned = scan_paths(
            "composer",
            Some(vec![cache.clone(), child.clone()]),
            "safe",
            false,
            &mut ScopeWarnings::new(false),
        )
        .unwrap();
        assert_eq!(scanned.size, 7);
        assert_eq!(
            clean_scanned(&mut scanned, &mut ScopeWarnings::new(false)),
            7
        );
        assert!(!child.exists());
        assert!(neighbor.exists());
        let _ = fs::remove_dir_all(&root);
    }

    // ── Safety guarantees: must never delete what we promised not to ──

    /// `clean_dir_contents_except` is the helper we'd reach for if we
    /// ever wanted to clean a parent directory of a protected child.
    /// We don't actually need it for the current tool set \u2014 every cleaner
    /// targets a leaf cache directory \u2014 but the property test makes the
    /// guarantee explicit.
    #[test]
    fn test_clean_dir_contents_except_preserves_listed() {
        let root = PathBuf::from("/tmp/oxiclean_dev_except");
        let _ = fs::remove_dir_all(&root);
        fs::create_dir_all(&root).unwrap();
        fs::create_dir_all(root.join("bin")).unwrap();
        fs::write(root.join("bin/installed_tool"), b"binary").unwrap();
        fs::create_dir_all(root.join("registry")).unwrap();
        fs::write(root.join("registry/some.crate"), b"cache").unwrap();

        let freed = clean_dir_contents_except(&root, &["bin"]);

        // We removed registry/some.crate (5 bytes) but kept bin/installed_tool.
        assert!(freed >= 5);
        assert!(root.join("bin/installed_tool").exists(), "bin must survive");
        assert!(!root.join("registry").exists(), "registry must be gone");
        let _ = fs::remove_dir_all(&root);
    }

    /// Exercise the actual configured Cargo targets in an isolated process so
    /// environment changes cannot race other tests.
    #[test]
    fn cargo_deterministic_child() {
        let Some(base) = std::env::var_os("CARGO_UNIT_ROOT").map(PathBuf::from) else {
            return;
        };
        let mode = std::env::var("CARGO_UNIT_MODE").unwrap();
        let home = base.join("home");
        let fallback = home.join(".cargo");
        let configured = base.join("configured-cargo");
        let cargo_home = if mode == "custom" {
            &configured
        } else {
            &fallback
        };
        let other_home = if cargo_home == &configured {
            &fallback
        } else {
            &configured
        };
        let targets = [
            ("cargo registry/src", "registry/src", "source"),
            ("cargo git/checkouts", "git/checkouts", "checkout"),
            ("cargo registry/cache", "registry/cache", "archive"),
            ("cargo git/db", "git/db", "database"),
        ];
        let preserved = [
            "bin/installed-tool",
            "config.toml",
            "credentials.toml",
            "registry/index/github/index",
            "toolchains/stable/bin/rustc",
        ];
        for root in [cargo_home, other_home] {
            for (_, suffix, file) in targets {
                let path = root.join(suffix).join(file);
                fs::create_dir_all(path.parent().unwrap()).unwrap();
                fs::write(path, b"cache").unwrap();
            }
            for suffix in preserved {
                let path = root.join(suffix);
                fs::create_dir_all(path.parent().unwrap()).unwrap();
                fs::write(path, b"keep").unwrap();
            }
        }

        let scan_cargo = || {
            scan_all_with_warnings(true, &mut ScopeWarnings::new(true))
                .into_iter()
                .filter(|cache| cache.name.starts_with("cargo "))
                .collect::<Vec<_>>()
        };
        if mode == "invalid" {
            assert!(scan_cargo().is_empty());
            for (_, suffix, file) in targets {
                assert!(cargo_home.join(suffix).join(file).exists());
            }
            return;
        }

        let mut shallow = scan_cargo();
        assert_eq!(
            shallow.iter().map(|cache| cache.name).collect::<Vec<_>>(),
            targets.map(|(name, _, _)| name)
        );
        for (cache, (_, suffix, _)) in shallow.iter().zip(targets) {
            assert_eq!(
                cache.action_roots,
                [fs::canonicalize(cargo_home.join(suffix)).unwrap()]
            );
            assert!(cache.needs_redownload);
            assert!(!cache.action_roots[0].starts_with(cargo_home.join("bin")));
        }
        assert_eq!(cleanable_size(&shallow, false), 0);
        assert_eq!(
            shallow
                .iter_mut()
                .map(|cache| clean_one_with_process_check(
                    cache,
                    false,
                    false,
                    |_| panic!("shallow Cargo cleanup checked processes"),
                    &mut ScopeWarnings::new(false),
                ))
                .sum::<u64>(),
            0
        );

        for process_state in [Some(true), None] {
            let mut blocked = scan_cargo();
            assert_eq!(
                blocked
                    .iter_mut()
                    .map(|cache| clean_one_with_process_check(
                        cache,
                        true,
                        false,
                        |matcher| {
                            assert_eq!(
                                matcher.names,
                                [
                                    "cargo",
                                    "rustc",
                                    "rustdoc",
                                    "rust-analyzer",
                                    "clippy-driver",
                                    "cargo-nextest"
                                ]
                            );
                            process_state
                        },
                        &mut ScopeWarnings::new(true),
                    ))
                    .sum::<u64>(),
                0
            );
            for (_, suffix, file) in targets {
                assert!(cargo_home.join(suffix).join(file).exists());
            }
        }

        let mut deep = scan_cargo();
        let cleaned = deep
            .iter_mut()
            .filter_map(|cache| {
                (clean_one_with_process_check(
                    cache,
                    true,
                    false,
                    |_| Some(false),
                    &mut ScopeWarnings::new(true),
                ) > 0)
                    .then_some(cache.name)
            })
            .collect::<Vec<_>>();
        assert_eq!(cleaned, targets.map(|(name, _, _)| name));
        for (_, suffix, file) in targets {
            assert!(!cargo_home.join(suffix).join(file).exists());
            assert!(other_home.join(suffix).join(file).exists());
        }
        for suffix in preserved {
            assert!(cargo_home.join(suffix).exists(), "removed {suffix}");
        }
    }

    #[test]
    fn test_cargo_entries_never_target_bin_directory() {
        for mode in ["fallback", "custom", "invalid"] {
            let id = NEXT_FIXTURE_ID.fetch_add(1, Ordering::Relaxed);
            let base = PathBuf::from("/tmp/opencode").join(format!(
                "oxiclean_cargo_{}_{}_{}",
                std::process::id(),
                id,
                mode
            ));
            let mut command = std::process::Command::new(std::env::current_exe().unwrap());
            command
                .args([
                    "--exact",
                    "dev::tests::cargo_deterministic_child",
                    "--nocapture",
                ])
                .env_clear()
                .env("HOME", base.join("home"))
                .env("CARGO_UNIT_ROOT", &base)
                .env("CARGO_UNIT_MODE", mode);
            match mode {
                "custom" => {
                    command.env("CARGO_HOME", base.join("configured-cargo"));
                }
                "invalid" => {
                    command.env("CARGO_HOME", "relative-cargo");
                }
                _ => {}
            }
            let output = command.output().unwrap();
            let _ = fs::remove_dir_all(&base);
            assert!(
                output.status.success(),
                "{mode} stdout:\n{}\nstderr:\n{}",
                String::from_utf8_lossy(&output.stdout),
                String::from_utf8_lossy(&output.stderr)
            );
        }
    }

    /// Poetry virtualenvs live in `~/.cache/pypoetry/virtualenvs/` \u2014 they
    /// are NOT a cache and must never be touched. Our poetry entry
    /// explicitly targets the `cache/` sibling.
    #[test]
    fn test_poetry_target_is_cache_not_virtualenvs() {
        let path = home_join(".cache/pypoetry/cache");
        if let Some(p) = path {
            let s = p.to_string_lossy().to_string();
            assert!(s.ends_with(".cache/pypoetry/cache"));
            assert!(!s.contains("virtualenvs"));
        }
    }

    #[test]
    fn test_gradle_scan_wiring_and_cleanup_boundaries() {
        const CHILD: &str = "OXICLEAN_GRADLE_FIXTURE_CHILD";
        if std::env::var_os(CHILD).is_none() {
            let _lock = GRADLE_TEST.lock().unwrap();
            let id = NEXT_FIXTURE_ID.fetch_add(1, Ordering::Relaxed);
            let base = PathBuf::from("/tmp/opencode").join(format!(
                "oxiclean_gradle_{}_{}",
                std::process::id(),
                id
            ));
            let _ = fs::remove_dir_all(&base);
            fs::create_dir_all(base.join("empty-bin")).unwrap();
            let output = std::process::Command::new(std::env::current_exe().unwrap())
                .args([
                    "--exact",
                    "dev::tests::test_gradle_scan_wiring_and_cleanup_boundaries",
                    "--nocapture",
                ])
                .env(CHILD, &base)
                .env("HOME", base.join("home"))
                .env("PATH", base.join("empty-bin"))
                .env_remove("GRADLE_USER_HOME")
                .output()
                .unwrap();
            let _ = fs::remove_dir_all(&base);
            assert!(output.status.success(), "{output:?}");
            return;
        }

        let base = PathBuf::from(std::env::var_os(CHILD).unwrap());
        let home_gradle = base.join("home/.gradle");
        let relocated_gradle = base.join("relocated-gradle");
        for root in [&home_gradle, &relocated_gradle] {
            for (suffix, contents) in [
                ("caches/build-cache-1/output", b"build".as_slice()),
                ("caches/modules-2/dependency", b"dependency".as_slice()),
                ("caches/transforms-4/keep", b"transform".as_slice()),
                ("caches/jars-9/keep", b"jar".as_slice()),
                ("caches/8.10/keep", b"version".as_slice()),
                ("wrapper/dists/keep", b"wrapper".as_slice()),
                ("jdks/keep", b"jdk".as_slice()),
                ("init.d/keep.gradle", b"init".as_slice()),
                ("gradle.properties", b"property".as_slice()),
            ] {
                let path = root.join(suffix);
                fs::create_dir_all(path.parent().unwrap()).unwrap();
                fs::write(path, contents).unwrap();
            }
        }

        let scan_gradle = || {
            scan_all_with_warnings(false, &mut ScopeWarnings::new(false))
                .into_iter()
                .filter(|cache| cache.name.starts_with("gradle "))
                .collect::<Vec<_>>()
        };
        let fallback = scan_gradle();
        assert_eq!(fallback.len(), 2);
        for cache in &fallback {
            let suffix = if cache.name == "gradle build cache" {
                "caches/build-cache-1"
            } else {
                "caches/modules-2"
            };
            assert_eq!(
                cache.action_roots,
                [fs::canonicalize(home_gradle.join(suffix)).unwrap()]
            );
        }

        std::env::set_var("GRADLE_USER_HOME", &relocated_gradle);
        let mut relocated = scan_gradle();
        assert_eq!(relocated.len(), 2);
        for cache in &relocated {
            let suffix = if cache.name == "gradle build cache" {
                "caches/build-cache-1"
            } else {
                "caches/modules-2"
            };
            assert_eq!(
                cache.action_roots,
                [fs::canonicalize(relocated_gradle.join(suffix)).unwrap()]
            );
        }

        let shallow_size = relocated
            .iter()
            .find(|cache| cache.name == "gradle build cache")
            .unwrap()
            .size;
        assert_eq!(cleanable_size(&relocated, false), shallow_size);
        assert!(cleanable_size(&relocated, true) > shallow_size);
        let build = relocated
            .iter_mut()
            .find(|cache| cache.name == "gradle build cache")
            .unwrap();
        assert!(clean_scanned(build, &mut ScopeWarnings::new(false)) > 0);
        assert!(!relocated_gradle
            .join("caches/build-cache-1/output")
            .exists());
        assert!(relocated_gradle
            .join("caches/modules-2/dependency")
            .exists());
        let dependencies = relocated
            .iter_mut()
            .find(|cache| cache.name == "gradle dependencies")
            .unwrap();
        assert!(clean_scanned(dependencies, &mut ScopeWarnings::new(true)) > 0);
        assert!(!relocated_gradle
            .join("caches/modules-2/dependency")
            .exists());
        for kept in [
            "caches/transforms-4/keep",
            "caches/jars-9/keep",
            "caches/8.10/keep",
            "wrapper/dists/keep",
            "jdks/keep",
            "init.d/keep.gradle",
            "gradle.properties",
        ] {
            assert!(relocated_gradle.join(kept).exists(), "removed {kept}");
        }
    }

    #[test]
    fn test_gradle_busy_guards_keep_both_cache_fixtures() {
        use std::os::unix::process::CommandExt;

        let _lock = GRADLE_TEST.lock().unwrap();
        let id = NEXT_FIXTURE_ID.fetch_add(1, Ordering::Relaxed);
        let base = PathBuf::from("/tmp/opencode").join(format!(
            "oxiclean_gradle_busy_{}_{}",
            std::process::id(),
            id
        ));
        let build_file = base.join("build-cache-1/output");
        let dependency_file = base.join("modules-2/dependency");
        fs::create_dir_all(build_file.parent().unwrap()).unwrap();
        fs::create_dir_all(dependency_file.parent().unwrap()).unwrap();
        fs::write(&build_file, b"build").unwrap();
        fs::write(&dependency_file, b"dependency").unwrap();
        let mut build = scan_simple(
            "gradle build cache",
            Some(base.join("build-cache-1")),
            "safe",
            &mut ScopeWarnings::new(false),
        )
        .unwrap();
        let mut dependencies = scan_redownload(
            "gradle dependencies",
            Some(base.join("modules-2")),
            "re-download on next build",
            &mut ScopeWarnings::new(true),
        )
        .unwrap();
        let shell = utils::resolve_trusted("sh").expect("sh is installed");
        let wait_for_arg = |child: &std::process::Child, expected: &[u8]| {
            let deadline = std::time::Instant::now() + Duration::from_secs(1);
            loop {
                if fs::read(format!("/proc/{}/cmdline", child.id())).is_ok_and(|cmdline| {
                    cmdline.split(|byte| *byte == 0).any(|arg| arg == expected)
                }) {
                    break;
                }
                assert!(std::time::Instant::now() < deadline, "child argv not ready");
                std::thread::sleep(Duration::from_millis(1));
            }
        };

        let mut daemon = std::process::Command::new(&shell)
            .arg0("java")
            .args([
                "-c",
                "read value",
                "org.gradle.launcher.daemon.bootstrap.GradleDaemon",
            ])
            .stdin(std::process::Stdio::piped())
            .spawn()
            .unwrap();
        wait_for_arg(
            &daemon,
            b"org.gradle.launcher.daemon.bootstrap.GradleDaemon",
        );
        let daemon_freed = clean_one(&mut build, false, false, &mut ScopeWarnings::new(false));
        let daemon_contents = fs::read(&build_file);
        let _ = daemon.kill();
        daemon.wait().unwrap();

        let mut gradle = std::process::Command::new(shell)
            .arg0("gradle")
            .args(["-c", "read value"])
            .stdin(std::process::Stdio::piped())
            .spawn()
            .unwrap();
        wait_for_arg(&gradle, b"gradle");
        let gradle_freed = clean_one(
            &mut dependencies,
            true,
            false,
            &mut ScopeWarnings::new(true),
        );
        let dependency_contents = fs::read(&dependency_file);
        let _ = gradle.kill();
        gradle.wait().unwrap();

        assert_eq!(daemon_freed, 0);
        assert_eq!(daemon_contents.unwrap(), b"build");
        assert_eq!(gradle_freed, 0);
        assert_eq!(dependency_contents.unwrap(), b"dependency");
        let _ = fs::remove_dir_all(base);
    }

    /// npm's `lib/node_modules` is where `npm i -g` installs binaries.
    /// We only target `_cacache/`.
    #[test]
    fn test_npm_target_is_cacache_not_globals() {
        let path = home_join(".npm/_cacache");
        if let Some(p) = path {
            let s = p.to_string_lossy().to_string();
            assert!(s.ends_with("_cacache"));
            assert!(!s.contains("node_modules"));
        }
    }

    /// Conda's complete package-directory list is retained; an empty, missing,
    /// or incorrectly typed JSON field must not be mistaken for a cache root.
    #[test]
    fn test_dynamic_root_multi_root_conda_parser() {
        let json = r#"{"pkgs_dirs": ["/home/u/.conda/pkgs", "/opt/conda/pkgs"], "envs_dirs": ["/home/u/.conda/envs"]}"#;
        assert_eq!(
            parse_conda_pkgs_dirs(json),
            Some(vec![
                PathBuf::from("/home/u/.conda/pkgs"),
                PathBuf::from("/opt/conda/pkgs"),
            ])
        );

        let empty = r#"{"pkgs_dirs": [], "envs_dirs": ["/home/u/.conda/envs"]}"#;
        assert_eq!(parse_conda_pkgs_dirs(empty), None);
        assert_eq!(parse_conda_pkgs_dirs(r#"{"pkgs_dirs": [42]}"#), None);
        assert_eq!(parse_conda_pkgs_dirs(r#"{"envs_dirs": []}"#), None);
    }

    #[test]
    fn test_dynamic_root_ccache_config_parser_is_complete_and_strict() {
        let output = "(default) base_dir = \n(/home/u/.config/ccache/ccache.conf) cache_dir = /cache/ccache\n(default) max_size = 5.0 GB";
        assert_eq!(
            parse_ccache_cache_dir(output),
            Some(PathBuf::from("/cache/ccache"))
        );
        assert_eq!(parse_ccache_cache_dir("(default) max_size = 5.0 GB"), None);
        assert_eq!(parse_ccache_cache_dir("cache_dir = /cache/ccache"), None);
        assert_eq!(
            parse_ccache_cache_dir(
                "(default) cache_dir = /cache/one\n(default) cache_dir = /cache/two"
            ),
            None
        );
    }

    #[test]
    fn test_dynamic_root_composer_cache_parser_requires_all_configured_paths() {
        let output = "[cache-dir] /cache/base\n[cache-files-dir] {$cache-dir}/files (/cache/files)\n[cache-repo-dir] /cache/repo\n[cache-vcs-dir] {$cache-dir}/vcs (/cache/vcs)\n[home] /home/u/.config/composer";
        assert_eq!(
            parse_composer_cache_paths(output),
            Some(vec![
                PathBuf::from("/cache/base"),
                PathBuf::from("/cache/files"),
                PathBuf::from("/cache/repo"),
                PathBuf::from("/cache/vcs"),
            ])
        );
        assert_eq!(
            non_overlapping_roots(&[
                PathBuf::from("/cache/base"),
                PathBuf::from("/cache/base/files"),
                PathBuf::from("/cache/base/repo"),
                PathBuf::from("/cache/base/vcs"),
            ]),
            vec![PathBuf::from("/cache/base")],
            "nested Composer paths must not inflate measured bytes"
        );
        assert_eq!(
            parse_composer_cache_paths(
                "[cache-dir] /cache/base\n[cache-files-dir] /cache/files\n[cache-repo-dir] /cache/repo"
            ),
            None
        );
        assert_eq!(
            parse_composer_cache_paths(
                "[cache-dir] /cache/base\n[cache-dir] /cache/other\n[cache-files-dir] /cache/files\n[cache-repo-dir] /cache/repo\n[cache-vcs-dir] /cache/vcs"
            ),
            None
        );
        assert_eq!(
            parse_composer_cache_paths(
                "[cache-dir] /cache/base\n[cache-files-dir] {$cache-dir}/files\n[cache-repo-dir] /cache/repo\n[cache-vcs-dir] /cache/vcs"
            ),
            None
        );
        assert_eq!(
            complete_composer_cache_paths(None),
            None,
            "without a Composer config query, there is no safe cleanup scope"
        );
    }

    #[test]
    fn test_dynamic_root_nuget_locals_rejects_malformed_output() {
        let output = "http-cache: /home/u/.local/share/NuGet/v3-cache\nglobal-packages: /home/u/.nuget/packages\ntemp: /tmp/NuGetScratchroot\nplugins-cache: /home/u/.local/share/NuGet/plugins-cache";
        assert_eq!(
            parse_nuget_locals(output),
            Some(NugetLocals {
                roots: vec![
                    PathBuf::from("/home/u/.local/share/NuGet/v3-cache"),
                    PathBuf::from("/home/u/.nuget/packages"),
                    PathBuf::from("/tmp/NuGetScratchroot"),
                    PathBuf::from("/home/u/.local/share/NuGet/plugins-cache"),
                ],
                transient_roots: vec![
                    PathBuf::from("/home/u/.local/share/NuGet/v3-cache"),
                    PathBuf::from("/tmp/NuGetScratchroot"),
                    PathBuf::from("/home/u/.local/share/NuGet/plugins-cache"),
                ],
                global_packages: PathBuf::from("/home/u/.nuget/packages"),
            })
        );
        assert_eq!(
            parse_nuget_locals("global-packages /home/u/.nuget/packages"),
            None
        );
        assert_eq!(
            parse_nuget_locals("global-packages: /a\nglobal-packages: /b"),
            None
        );
        assert_eq!(
            parse_nuget_locals(
                "http-cache: /a\nhttp-cache: /b\ntemp: /tmp/t\nplugins-cache: /tmp/p\nglobal-packages: /g"
            ),
            None
        );
        assert_eq!(parse_nuget_locals("warning: /a\nglobal-packages: /b"), None);
        assert_eq!(
            parse_nuget_locals("global-packages: /b\ntemp: /tmp/t"),
            None
        );
    }

    #[test]
    fn test_nuget_transient_and_global_roots_must_not_overlap() {
        let global = vec![PathBuf::from("/cache/nuget/packages")];
        assert!(nuget_roots_are_disjoint(
            &[PathBuf::from("/cache/nuget/http-cache")],
            &global
        ));
        assert!(!nuget_roots_are_disjoint(
            &[PathBuf::from("/cache/nuget/packages")],
            &global
        ));
        assert!(!nuget_roots_are_disjoint(
            &[PathBuf::from("/cache/nuget")],
            &global
        ));
        assert!(!nuget_roots_are_disjoint(
            &[PathBuf::from("/cache/nuget/packages/http-cache")],
            &global
        ));
    }

    #[test]
    fn test_dynamic_root_parse_path_lists() {
        assert_eq!(
            parse_path_list("/home/u/.gem/ruby:/opt/gems"),
            Some(vec![
                PathBuf::from("/home/u/.gem/ruby"),
                PathBuf::from("/opt/gems"),
            ])
        );
        assert_eq!(parse_path_list("/home/u/.gem/ruby:"), None);
        assert_eq!(parse_path_list("/home/u/.gem/ruby\n/opt/gems"), None);
        assert_eq!(utils::parse_single_path("/cache\nwarning"), None);
    }

    #[test]
    fn test_yarn_probe_output_parsing_is_strict() {
        assert_eq!(yarn_major_version("1.22.22\n"), Some(1));
        assert_eq!(yarn_major_version("4.5.0"), Some(4));
        assert_eq!(yarn_major_version("1.22.22\nwarning"), None);
        assert_eq!(yarn_major_version("unknown"), None);

        assert_eq!(
            yarn_cache_dir("/home/u/.cache/yarn\n"),
            Some(PathBuf::from("/home/u/.cache/yarn"))
        );
        assert_eq!(yarn_cache_dir("relative/cache"), None);
        assert_eq!(yarn_cache_dir("/cache\nwarning"), None);
    }

    #[test]
    fn test_dynamic_root_changed_scope_requires_unchanged_canonical_set() {
        let scanned = vec![PathBuf::from("/cache/a"), PathBuf::from("/cache/b")];
        assert!(scope_matches_recorded(
            &scanned,
            &[PathBuf::from("/cache/a")],
            &[PathBuf::from("/cache/b"), PathBuf::from("/cache/a")]
        ));
        assert!(!scope_matches_recorded(
            &scanned,
            &[PathBuf::from("/cache/a")],
            &[PathBuf::from("/cache/a")]
        ));
        assert!(!scope_matches_recorded(
            &scanned,
            &[PathBuf::from("/cache/a")],
            &[PathBuf::from("/cache/a"), PathBuf::from("/cache/changed")]
        ));
    }

    #[test]
    fn test_nuget_clear_plan_is_complete_after_one_preflight() {
        assert_eq!(
            nuget_clear_plan(true, false),
            vec![
                &["nuget", "locals", "http-cache", "--clear"][..],
                &["nuget", "locals", "temp", "--clear"][..],
                &["nuget", "locals", "plugins-cache", "--clear"][..],
            ]
        );
        assert_eq!(
            nuget_clear_plan(true, true),
            vec![
                &["nuget", "locals", "http-cache", "--clear"][..],
                &["nuget", "locals", "temp", "--clear"][..],
                &["nuget", "locals", "plugins-cache", "--clear"][..],
                &["nuget", "locals", "global-packages", "--clear"][..],
            ],
            "deep mode must append global packages to the same preflighted plan"
        );
        assert_eq!(
            nuget_clear_plan(false, false),
            Vec::<&[&str]>::new(),
            "an absent transient entry must not create a shallow plan"
        );
        assert_eq!(
            nuget_clear_plan(false, true),
            vec![&["nuget", "locals", "global-packages", "--clear"][..]]
        );
    }

    #[test]
    fn test_preflighted_commands_stop_after_owner_failure() {
        use std::os::unix::fs::PermissionsExt;

        let root =
            std::env::temp_dir().join(format!("oxiclean_preflight_failure_{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        let cache = root.join("cache");
        fs::create_dir_all(&cache).unwrap();
        fs::write(cache.join("entry"), b"cache").unwrap();
        let cache = fs::canonicalize(cache).unwrap();
        *PREFLIGHT_ROOT.lock().unwrap() = Some(cache.clone());

        let tool = root.join("fake-owner");
        fs::write(
            &tool,
            "#!/bin/sh\ncase \"$1\" in fail) exit 7 ;; mutate) : > \"$2\" ;; esac\n",
        )
        .unwrap();
        let mut permissions = fs::metadata(&tool).unwrap().permissions();
        permissions.set_mode(0o755);
        fs::set_permissions(&tool, permissions).unwrap();
        let marker = root.join("later-command-ran");
        let fail = ["fail"];
        let mutate = ["mutate", marker.to_str().unwrap()];
        let commands: [&[&str]; 2] = [&fail, &mutate];
        let cache_entry = DevCache {
            name: "fixture",
            size: 5,
            needs_redownload: false,
            note: "",
            roots: vec![cache.clone()],
            action_roots: vec![cache],
            measured: None,
            releases: None,
        };

        assert!(!run_preflighted_commands(
            &cache_entry,
            preflight_fixture_paths,
            tool.to_str().unwrap(),
            &commands,
            &mut ScopeWarnings::new(false),
        ));
        assert!(!marker.exists(), "later command ran after owner failure");

        *PREFLIGHT_ROOT.lock().unwrap() = None;
        let _ = fs::remove_dir_all(root);
    }

    #[test]
    fn test_dynamic_root_validator_accepts_relocated_cache_and_rejects_broad_scope() {
        let root = PathBuf::from("/tmp/oxiclean_dev_dynamic_root");
        let home = root.join("home");
        let relocated = root.join("relocated-cache");
        let _ = fs::remove_dir_all(&root);
        fs::create_dir_all(&home).unwrap();
        fs::create_dir_all(&relocated).unwrap();

        assert_eq!(
            validate_cache_roots(vec![relocated.clone()], Some(&home)),
            Some(vec![relocated])
        );
        assert_eq!(
            validate_cache_roots(vec![PathBuf::from("/tmp")], Some(&home)),
            None
        );
        let _ = fs::remove_dir_all(&root);
    }
}
