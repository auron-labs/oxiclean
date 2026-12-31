//! `--doctor`: what oxiclean finds on this machine and what it would refuse, said
//! without changing anything and without asking for a password.
//!
//! It is made of what a run asks itself: the same detection, the same lookup of
//! tools, the same look at the cache directory. The only programs it starts are
//! the queries `--update` makes to see whether a package manager owns the
//! program. Paths below the home directory are written as `~`, and the variables
//! that move a tool's cache are named without their values, so the output can go
//! into a bug report.
//!
//! Nothing in here prints: [`gather`] finds the facts, [`text`] and [`json`] say
//! them, and `main` writes what they return.

use std::ffi::OsString;
use std::fmt::Write as _;
use std::path::{Path, PathBuf};

use serde::Serialize;
use serde_json::json;

use crate::detect::{self, DiskType, Distro, SystemInfo};
use crate::exec::{self, Privilege};
use crate::roots::{self, UserCacheRoot};
use crate::{cli, dev, keep, output, report, skip, system, update};

/// Everything the report says, found once. The paths in it have the home
/// directory written as `~` already.
pub(crate) struct Facts {
    version: &'static str,
    name: String,
    distro: String,
    package_manager: String,
    aur_helpers: Vec<String>,
    root_disk: &'static str,
    read_only_usr: bool,
    ostree: bool,
    nix: Option<&'static str>,
    as_root: bool,
    privilege: &'static str,
    executable: Option<String>,
    updates: Updates,
    tools: Vec<Tool>,
    home: Home,
    cache: Cache,
    moved_caches: Vec<String>,
    keep: Vec<Row>,
    skip: Vec<Row>,
    path_left_out: Vec<String>,
    env_removed: Vec<String>,
}

/// Who updates this program.
enum Updates {
    /// No package manager owns the file, so `--update` may replace it.
    Itself,
    /// A package manager owns it, or could not be asked: what `--update` says
    /// to use instead.
    PackageManager(String),
    /// The program's own path could not be found.
    Unknown,
}

/// One program the operations start, and where a run would find it.
struct Tool {
    name: &'static str,
    found: Found,
}

enum Found {
    /// Where a run takes it from.
    At(String),
    /// Only through `$PATH`, which a privileged command is not looked for in.
    PathOnly(String),
    Missing,
}

/// Whether `$HOME` is somewhere the steps that work in a home directory can go.
#[derive(Clone, Copy, Serialize)]
#[serde(rename_all = "snake_case")]
enum Home {
    Usable,
    /// Not set, or not an absolute path.
    NotSet,
    /// Root is running and the directory is somebody else's.
    NotRoots,
}

/// Where `--cache` would work and whether it may.
#[derive(Serialize)]
struct Cache {
    /// `ok`, `absent` or `refused`.
    state: &'static str,
    detail: String,
}

/// One entry of `OXICLEAN_KEEP` or `OXICLEAN_SKIP`, and what it comes to.
#[derive(Serialize)]
struct Row {
    entry: String,
    /// For the keep list `kept`, `kept_anyway`, `left_to_dev`, `not_there`,
    /// `outside_cache`, `whole_cache`, `not_checked` or `not_understood`; for
    /// the skip list `operation`, `dev_tool` or `not_understood`.
    status: &'static str,
    detail: String,
}

/// How many entries of a long list the text names before it counts the rest.
const NAMED: usize = 8;

/// The programs that are run with the caller's own rights, from `$PATH`.
const USER_TOOLS: &[&str] = &[
    "docker", "git", "npm", "yarn", "bun", "corepack", "pnpm", "aube", "deno", "pip", "pip3", "uv",
    "conda", "ccache", "dotnet", "rustup", "go", "gh", "mise", "gem", "composer",
];

// ── Finding the facts ───────────────────────────────

/// Look at the machine the way a run does. `restricted` is what was taken out of
/// root's environment before anything else.
pub(crate) fn gather(sys: &SystemInfo, restricted: &exec::Restricted) -> Facts {
    let home = roots::home_dir();
    let homes = home_spellings(home.as_deref());
    let tidy = |text: &str| tidy_home(text, &homes);
    let show = |path: &Path| tidy(&path.display().to_string());
    let ostree = detect::is_ostree();
    let nix_alongside = sys.has_nix && sys.distro != Distro::Nix;
    let executable = std::env::current_exe().ok();
    let cache = roots::user_cache_base_from_environment();
    let cache_dir = match &cache {
        UserCacheRoot::Safe(dir) => Some(dir.as_path()),
        UserCacheRoot::Missing | UserCacheRoot::Unsafe(_) => None,
    };

    let system_tools = system_tools(&sys.distro, ostree, nix_alongside)
        .into_iter()
        .map(|name| Tool {
            name,
            found: find_system_tool(name, &show),
        });
    let user_tools = USER_TOOLS.iter().map(|&name| Tool {
        name,
        found: exec::resolve_user(name).map_or(Found::Missing, |path| Found::At(show(&path))),
    });

    Facts {
        version: env!("CARGO_PKG_VERSION"),
        name: sys.pretty_name.clone(),
        distro: sys.distro.name().to_string(),
        package_manager: sys.distro.pkg_manager().to_string(),
        aur_helpers: sys.aur_helpers.iter().map(|h| h.bin.to_string()).collect(),
        root_disk: disk_label(sys.disk_type),
        read_only_usr: detect::is_readonly_rootfs(),
        ostree,
        nix: sys.has_nix.then(|| {
            if detect::nix_is_multiuser() {
                "multi-user"
            } else {
                "single-user"
            }
        }),
        as_root: roots::effective_uid() == 0,
        privilege: privilege_label(exec::privilege()),
        updates: match &executable {
            Some(exe) => match update::managed_by(exe) {
                Some(instead) => Updates::PackageManager(tidy(&instead)),
                None => Updates::Itself,
            },
            None => Updates::Unknown,
        },
        executable: executable.as_deref().map(show),
        tools: system_tools.chain(user_tools).collect(),
        home: home_state(home.as_deref()),
        cache: cache_state(
            &cache,
            home.as_deref(),
            roots::env_path("XDG_CACHE_HOME"),
            &show,
        ),
        moved_caches: moved_caches(&|name| std::env::var_os(name)),
        keep: keep_rows(
            cli::env_text(keep::ENV),
            cache_dir,
            home.as_deref(),
            &tidy,
            &|path| std::fs::symlink_metadata(path).is_ok(),
        ),
        skip: skip_rows(cli::env_text(skip::ENV), &tidy),
        path_left_out: restricted.path_entries.iter().map(|p| show(p)).collect(),
        env_removed: restricted
            .variables
            .iter()
            .map(|name| name.to_string_lossy().into_owned())
            .collect(),
    }
}

fn disk_label(disk: DiskType) -> &'static str {
    match disk {
        DiskType::NVMe => "NVMe",
        DiskType::SSD => "SSD",
        DiskType::HDD => "HDD",
        DiskType::Unknown => "unknown",
    }
}

fn privilege_label(privilege: Privilege) -> &'static str {
    match privilege {
        Privilege::Root => "root",
        Privilege::Sudo => "sudo",
        Privilege::Doas => "doas",
        Privilege::None => "none",
    }
}

/// The package tools a distribution's cleanup starts. The Fedora family has two
/// because a run takes `dnf` when it is there and `yum` when it is not.
fn package_tools(distro: &Distro) -> &'static [&'static str] {
    match distro {
        Distro::Arch => &["pacman"],
        Distro::Debian => &["apt-get"],
        Distro::Fedora => &["dnf", "yum"],
        Distro::Suse => &["zypper"],
        Distro::Nix => &["nix-collect-garbage", "nix-store", "nix"],
        Distro::Void => &["xbps-remove"],
        Distro::Alpine => &["apk"],
        Distro::Gentoo => &["emerge", "eclean", "portageq"],
        Distro::Solus => &["eopkg"],
        Distro::Clear => &["swupd"],
        Distro::Unknown => &[],
    }
}

/// The escalators and the programs of the system cleanup, in the order they are
/// listed.
fn system_tools(distro: &Distro, ostree: bool, nix_alongside: bool) -> Vec<&'static str> {
    let mut tools = vec!["sudo", "doas"];
    tools.extend_from_slice(package_tools(distro));
    if ostree {
        tools.push("rpm-ostree");
    }
    if nix_alongside {
        tools.extend(["nix-collect-garbage", "nix-store", "nix"]);
    }
    tools.extend(["flatpak", "snap", "journalctl", "fstrim"]);
    tools
}

/// Where `name` is, looked for first where a privileged command may come from and
/// then through `$PATH`.
fn find_system_tool(name: &str, show: &dyn Fn(&Path) -> String) -> Found {
    if let Some(path) = exec::resolve_trusted(name) {
        return Found::At(show(Path::new(&path)));
    }
    exec::resolve_user(name).map_or(Found::Missing, |path| Found::PathOnly(show(&path)))
}

fn home_state(home: Option<&Path>) -> Home {
    if roots::foreign_home().is_some() {
        Home::NotRoots
    } else if home.is_some_and(Path::is_absolute) {
        Home::Usable
    } else {
        Home::NotSet
    }
}

/// What `--cache` would make of the cache directory `base`, which `xdg`
/// (`XDG_CACHE_HOME`) or else `home` asked for.
fn cache_state(
    base: &UserCacheRoot,
    home: Option<&Path>,
    xdg: Option<PathBuf>,
    show: &dyn Fn(&Path) -> String,
) -> Cache {
    let default = home.map(|home| home.join(".cache"));
    let moved = xdg.is_some();
    let requested = xdg.or_else(|| default.clone());
    let requested = requested.as_deref().map(show).unwrap_or_default();
    let (state, detail) = match base {
        UserCacheRoot::Safe(dir) => {
            let elsewhere = moved
                && default
                    .and_then(|default| std::fs::canonicalize(default).ok())
                    .as_ref()
                    != Some(dir);
            let note = if elsewhere {
                " (moved by XDG_CACHE_HOME)"
            } else {
                ""
            };
            ("ok", format!("{}{note}", show(dir)))
        }
        UserCacheRoot::Missing => ("absent", format!("{requested} (not there)")),
        UserCacheRoot::Unsafe(why) => {
            let variable = if moved { "XDG_CACHE_HOME=" } else { "" };
            ("refused", format!("{variable}{requested}: {why}"))
        }
    };
    Cache { state, detail }
}

/// The variables that move a cache which are set, by name. What they are set to
/// stays out: it is the one thing in the environment that could be private.
fn moved_caches(var: &dyn Fn(&str) -> Option<OsString>) -> Vec<String> {
    dev::MOVABLE_CACHES
        .iter()
        .filter(|name| var(name).is_some_and(|value| !value.is_empty()))
        .map(std::string::ToString::to_string)
        .collect()
}

/// The single row for a list variable whose value could not be read.
fn unread(variable: &str) -> Vec<Row> {
    vec![Row {
        entry: variable.to_string(),
        status: "not_understood",
        detail: "not valid UTF-8, so it was not read".to_string(),
    }]
}

/// What each entry of `OXICLEAN_KEEP` (its value as [`cli::env_text`] reads it)
/// comes to for the cache directory `base`, which is `None` when `--cache` has
/// none it can use. `exists` says whether something is there. Every entry is
/// written out, because a mistyped one is what this is for.
fn keep_rows(
    value: Result<Option<String>, String>,
    base: Option<&Path>,
    home: Option<&Path>,
    tidy: &dyn Fn(&str) -> String,
    exists: &dyn Fn(&Path) -> bool,
) -> Vec<Row> {
    let Ok(value) = value else {
        return unread(keep::ENV);
    };
    let list = keep::List::parse(&[], value.as_deref());
    let unusable = list.problems().map(|(given, why)| Row {
        entry: tidy(given),
        status: "not_understood",
        detail: why.to_string(),
    });
    let usable = list.entries().iter().map(|entry| {
        let (status, detail) = match base {
            Some(base) => keep_verdict(&entry.held(base, home), base, exists),
            None => (
                "not_checked",
                "the cache directory cannot be used, so this was not checked".to_string(),
            ),
        };
        Row {
            entry: tidy(entry.given()),
            status,
            detail,
        }
    });
    unusable.chain(usable).collect()
}

fn keep_verdict(
    held: &keep::Held,
    base: &Path,
    exists: &dyn Fn(&Path) -> bool,
) -> (&'static str, String) {
    let Some(name) = held.entry() else {
        return match held {
            keep::Held::Everything => (
                "whole_cache",
                "the cache directory itself: nothing would be cleaned".to_string(),
            ),
            _ => (
                "outside_cache",
                "not in the cache directory, which is all --cache cleans".to_string(),
            ),
        };
    };
    if let Some(tool) = dev::default_cache_owner(name) {
        (
            "left_to_dev",
            format!(
                "--cache leaves {name} alone anyway, and --dev still cleans it; \
                 --skip {tool} stops that"
            ),
        )
    } else if system::is_spared_anyway(name) {
        ("kept_anyway", format!("--cache never removes {name}"))
    } else if !exists(&base.join(name)) {
        ("not_there", format!("no {name} in the cache directory"))
    } else if matches!(held, keep::Held::Within(_)) {
        // What `--cache` removes is the entry, so it is all of it that stays.
        (
            "kept",
            format!("keeps all of {name}: --cache keeps or removes a whole entry"),
        )
    } else {
        ("kept", "kept".to_string())
    }
}

/// What each name of `OXICLEAN_SKIP` (its value as [`cli::env_text`] reads it)
/// comes to. A name that nothing is called does not make the doctor fail: saying
/// so is what it is there for.
fn skip_rows(value: Result<Option<String>, String>, tidy: &dyn Fn(&str) -> String) -> Vec<Row> {
    let Ok(value) = value else {
        return unread(skip::ENV);
    };
    skip::List::parse(&[], value.as_deref())
        .names()
        .map(|name| {
            let (status, detail) = match skip::kind_of(name) {
                Some(skip::Kind::Operation(op)) if op.in_all() => {
                    ("operation", "left out of --all")
                }
                Some(skip::Kind::Operation(_)) => ("operation", "left out of --full"),
                Some(skip::Kind::Tool) => ("dev_tool", "left out of --dev"),
                None => (
                    "not_understood",
                    "not the name of an operation or of a --dev tool",
                ),
            };
            Row {
                entry: tidy(name),
                status,
                detail: detail.to_string(),
            }
        })
        .collect()
}

/// `text` with the home directory written as `~`. A path that only starts like
/// the home directory (`/home/ann` and `/home/anna`) is left as it is, and so is
/// one that continues a longer path (`/srv/home/ann`).
fn tilde(text: &str, home: &str) -> String {
    let home = home.trim_end_matches('/');
    if home.is_empty() {
        return text.to_string();
    }
    let part_of_a_name = |c: char| c.is_alphanumeric() || matches!(c, '_' | '-' | '.');
    let mut out = String::with_capacity(text.len());
    let mut rest = text;
    while let Some(at) = rest.find(home) {
        let (before, from_home) = rest.split_at(at);
        let after = &from_home[home.len()..];
        let starts_a_path = !(before.ends_with(part_of_a_name) || before.ends_with('/'));
        let ends_the_name = !after.starts_with(part_of_a_name);
        out.push_str(before);
        out.push_str(if starts_a_path && ends_the_name {
            "~"
        } else {
            home
        });
        rest = after;
    }
    out.push_str(rest);
    out
}

/// The home directory as `$HOME` spells it and, when that is other text, as it
/// really is. A program is found at its real path (`/proc/self/exe`), and `$HOME`
/// may lead to the same place through a link.
fn home_spellings(home: Option<&Path>) -> Vec<String> {
    let Some(home) = home.filter(|home| home.is_absolute()) else {
        return Vec::new();
    };
    let mut spellings = vec![home.display().to_string()];
    if let Ok(real) = std::fs::canonicalize(home) {
        let real = real.display().to_string();
        if !spellings.contains(&real) {
            spellings.push(real);
        }
    }
    spellings
}

/// `text` with the home directory, under every spelling of it, written as `~`.
fn tidy_home(text: &str, homes: &[String]) -> String {
    homes
        .iter()
        .fold(text.to_string(), |text, home| tilde(&text, home))
}

// ── Saying them ─────────────────────────────────────

fn heading(out: &mut String, title: &str) {
    let _ = write!(out, "\n{title}\n");
}

fn row(out: &mut String, label: &str, value: &str) {
    let _ = writeln!(out, "  {label:<15} {}", spelled_out(value));
}

/// `text` with whatever a terminal would act on written as the escape that names
/// it. This is stricter than [`output::shown`], which lets a colour sequence
/// through because the messages of a run carry their own: the report writes no
/// colour, so one in a file name or a variable is somebody else's.
fn spelled_out(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    for c in text.chars() {
        if output::is_terminal_hazard(c) {
            out.extend(c.escape_default());
        } else {
            out.push(c);
        }
    }
    out
}

/// The first few of `items` and a count of the rest.
fn some_of(items: &[String]) -> String {
    let named: Vec<&str> = items.iter().take(NAMED).map(String::as_str).collect();
    let more = items.len().saturating_sub(NAMED);
    if more > 0 {
        format!("{} and {more} more", named.join(", "))
    } else {
        named.join(", ")
    }
}

/// The report as text for a person to read or paste.
pub(crate) fn text(f: &Facts) -> String {
    let mut out = String::new();
    let _ = writeln!(out, "OxiClean {} — doctor", f.version);
    out.push_str(
        "Nothing is changed and no password is asked for. Paths below your home\n\
         directory are shown as ~; read the rest before you paste it.\n",
    );
    system_section(&mut out, f);
    run_section(&mut out, f);
    tools_section(&mut out, f);
    places_section(&mut out, f);
    environment_section(&mut out, f);
    out
}

fn system_section(out: &mut String, f: &Facts) {
    heading(out, "System");
    row(out, "Name", &f.name);
    row(
        out,
        "Family",
        &format!("{} ({})", f.distro, f.package_manager),
    );
    if !f.aur_helpers.is_empty() {
        row(out, "AUR helpers", &f.aur_helpers.join(", "));
    }
    row(out, "Root disk", f.root_disk);
    row(
        out,
        "Read-only /usr",
        if f.read_only_usr { "yes" } else { "no" },
    );
    if f.ostree {
        row(out, "OSTree", "yes");
    }
    if let Some(kind) = f.nix {
        row(out, "Nix", kind);
    }
}

fn run_section(out: &mut String, f: &Facts) {
    heading(out, "Run");
    row(out, "Version", f.version);
    row(out, "Running as", if f.as_root { "root" } else { "a user" });
    let privilege = match f.privilege {
        "root" => "root (nothing to escalate)",
        "none" => "none found; install sudo or doas, or run as root, for system-level steps",
        other => other,
    };
    row(out, "Privilege", privilege);
    row(
        out,
        "Program",
        f.executable.as_deref().unwrap_or("not found"),
    );
    let updates = match &f.updates {
        Updates::Itself => "oxiclean --update (no package manager owns this file)".to_string(),
        Updates::PackageManager(instead) => format!("--update refuses; use: {instead}"),
        Updates::Unknown => "unknown (the program's own path was not found)".to_string(),
    };
    row(out, "Updates", &updates);
}

fn tools_section(out: &mut String, f: &Facts) {
    heading(out, "Tools");
    for tool in &f.tools {
        let found = match &tool.found {
            Found::At(path) => path.clone(),
            Found::PathOnly(path) => {
                format!("{path} (only on your PATH, which privileged commands do not search)")
            }
            Found::Missing => "not found".to_string(),
        };
        row(out, tool.name, &found);
    }
}

fn places_section(out: &mut String, f: &Facts) {
    heading(out, "Places");
    row(
        out,
        "Home",
        match f.home {
            Home::Usable => "usable",
            Home::NotSet => "$HOME is not set, or is not an absolute path",
            Home::NotRoots => "running as root, but $HOME is not root's: its steps are refused",
        },
    );
    row(
        out,
        "Cache",
        &format!("{}: {}", f.cache.state, f.cache.detail),
    );
    let moved = if f.moved_caches.is_empty() {
        "none set".to_string()
    } else {
        format!("set: {}", some_of(&f.moved_caches))
    };
    row(out, "Moved caches", &moved);
    list_rows(out, "Keep list", keep::ENV, &f.keep);
    list_rows(out, "Skip list", skip::ENV, &f.skip);
}

fn list_rows(out: &mut String, label: &str, variable: &str, rows: &[Row]) {
    let state = if rows.is_empty() { "none set" } else { "set" };
    row(out, label, &format!("{state} ({variable})"));
    for entry in rows {
        row(out, "", &format!("{}: {}", entry.entry, entry.detail));
    }
}

fn environment_section(out: &mut String, f: &Facts) {
    heading(out, "Environment");
    // Only root's is cut down: a user's own is what the tools they run are meant
    // to get.
    let (path, variables) = if f.as_root {
        let path = if f.path_left_out.is_empty() {
            "nothing left out".to_string()
        } else {
            format!("left out: {}", some_of(&f.path_left_out))
        };
        let variables = if f.env_removed.is_empty() {
            "nothing removed".to_string()
        } else {
            format!("removed: {}", some_of(&f.env_removed))
        };
        (path, variables)
    } else {
        ("as you have it".to_string(), "as you have them".to_string())
    };
    row(out, "PATH", &path);
    row(out, "Variables", &variables);
}

/// The report as one JSON object on one line. `schema`, `status` and `errors`
/// mean what they mean in the other documents.
pub(crate) fn json(f: &Facts) -> String {
    let tools: Vec<_> = f
        .tools
        .iter()
        .map(|tool| {
            let (status, path) = match &tool.found {
                Found::At(path) => ("found", Some(path)),
                Found::PathOnly(path) => ("path_only", Some(path)),
                Found::Missing => ("missing", None),
            };
            json!({ "name": tool.name, "status": status, "path": path })
        })
        .collect();
    let (updates_by, instead) = match &f.updates {
        Updates::Itself => ("oxiclean", None),
        Updates::PackageManager(instead) => ("package_manager", Some(instead)),
        Updates::Unknown => ("unknown", None),
    };
    json!({
        "version": f.version,
        "system": {
            "name": f.name,
            "distro": f.distro,
            "package_manager": f.package_manager,
            "aur_helpers": f.aur_helpers,
            "root_disk": f.root_disk,
            "read_only_usr": f.read_only_usr,
            "ostree": f.ostree,
            "nix": f.nix,
        },
        "run": {
            "as_root": f.as_root,
            "privilege": f.privilege,
            "executable": f.executable,
            "updates": { "by": updates_by, "instead": instead },
        },
        "tools": tools,
        "places": {
            "home": f.home,
            "cache": f.cache,
            "moved_caches": f.moved_caches,
            "keep": f.keep,
            "skip": f.skip,
        },
        "root_environment": {
            "path_entries_left_out": f.path_left_out,
            "variables_removed": f.env_removed,
        },
        "schema": report::JSON_SCHEMA,
        "status": "ok",
        "errors": [],
    })
    .to_string()
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeSet;
    use std::fs;
    use std::os::unix::fs::symlink;

    use super::*;
    use crate::test_support::isolated;

    /// An Arch machine, with a user running oxiclean on it.
    fn arch() -> Facts {
        let tool = |name, found| Tool { name, found };
        Facts {
            version: "1.9.0",
            name: "Arch Linux".into(),
            distro: "Arch Linux".into(),
            package_manager: "pacman".into(),
            aur_helpers: vec!["paru".into(), "yay".into()],
            root_disk: "NVMe",
            read_only_usr: false,
            ostree: false,
            nix: None,
            as_root: false,
            privilege: "sudo",
            executable: Some("~/.cargo/bin/oxiclean".into()),
            updates: Updates::Itself,
            tools: vec![
                tool("sudo", Found::At("/usr/bin/sudo".into())),
                tool("doas", Found::Missing),
                tool("pacman", Found::At("/usr/bin/pacman".into())),
                tool("flatpak", Found::PathOnly("~/bin/flatpak".into())),
            ],
            home: Home::Usable,
            cache: Cache {
                state: "ok",
                detail: "~/.cache".into(),
            },
            moved_caches: vec!["UV_CACHE_DIR".into()],
            keep: Vec::new(),
            skip: Vec::new(),
            path_left_out: Vec::new(),
            env_removed: Vec::new(),
        }
    }

    fn parsed(f: &Facts) -> serde_json::Value {
        serde_json::from_str(&json(f)).expect("the report is valid JSON")
    }

    /// Whether the text has a row with this label and value.
    fn has(said: &str, label: &str, value: &str) -> bool {
        said.contains(&format!("  {label:<15} {value}\n"))
    }

    fn assert_rows(said: &str, rows: &[(&str, &str)]) {
        for (label, value) in rows {
            assert!(has(said, label, value), "no {label}: {value} in\n{said}");
        }
    }

    // ── Finding the facts ──

    #[test]
    fn test_the_facts_say_what_was_detected_and_look_for_nix_only_where_it_is_alongside() {
        let Some(_) = isolated(
            concat!(
                module_path!(),
                "::test_the_facts_say_what_was_detected_and_look_for_nix_only_where_it_is_alongside"
            ),
            "made-up machine",
            |dir| {
                let home = fs::canonicalize(dir).unwrap().join("home");
                fs::create_dir_all(home.join(".cache")).unwrap();
                vec![
                    ("HOME", home.into()),
                    ("PATH", "/nonexistent".into()),
                    ("OXICLEAN_KEEP", "mozilla".into()),
                    ("OXICLEAN_SKIP", "uv".into()),
                ]
            },
        ) else {
            return;
        };
        let machine = |distro, has_nix| SystemInfo {
            pretty_name: "Test OS".to_string(),
            distro,
            aur_helpers: Vec::new(),
            has_flatpak: false,
            has_snap: false,
            has_nix,
            disk_type: DiskType::SSD,
        };
        let of = |distro, has_nix| gather(&machine(distro, has_nix), &exec::Restricted::default());
        let collectors = |f: &Facts| {
            f.tools
                .iter()
                .filter(|tool| tool.name == "nix-collect-garbage")
                .count()
        };

        let alongside = of(Distro::Arch, true);
        assert_eq!(alongside.name, "Test OS");
        assert_eq!(alongside.package_manager, "pacman");
        assert_eq!(alongside.root_disk, "SSD");
        assert!(alongside.nix.is_some());
        assert_eq!(collectors(&alongside), 1);
        assert_eq!(alongside.cache.detail, "~/.cache");
        assert_eq!(alongside.keep[0].status, "not_there");
        assert_eq!(alongside.skip[0].status, "dev_tool");
        // Not where Nix is not there, and not twice where it is the distribution.
        assert_eq!(collectors(&of(Distro::Arch, false)), 0);
        assert_eq!(collectors(&of(Distro::Nix, true)), 1);

        // What was taken out of root's environment is passed on.
        let cut = gather(
            &machine(Distro::Arch, false),
            &exec::Restricted {
                path_entries: vec!["/opt/bin".into()],
                variables: vec!["LD_PRELOAD".into()],
            },
        );
        assert_eq!(cut.path_left_out, ["/opt/bin"]);
        assert_eq!(cut.env_removed, ["LD_PRELOAD"]);
    }

    #[test]
    fn test_a_disk_and_a_privilege_are_named_as_the_report_names_them() {
        for (disk, label) in [
            (DiskType::NVMe, "NVMe"),
            (DiskType::SSD, "SSD"),
            (DiskType::HDD, "HDD"),
            (DiskType::Unknown, "unknown"),
        ] {
            assert_eq!(disk_label(disk), label);
        }
        for (privilege, label) in [
            (Privilege::Root, "root"),
            (Privilege::Sudo, "sudo"),
            (Privilege::Doas, "doas"),
            (Privilege::None, "none"),
        ] {
            assert_eq!(privilege_label(privilege), label);
        }
    }

    #[test]
    fn test_the_cache_directory_is_described_as_cache_would_take_it() {
        let dir = tempfile::tempdir().unwrap();
        let home = fs::canonicalize(dir.path()).unwrap();
        fs::create_dir_all(home.join(".cache")).unwrap();
        fs::create_dir_all(home.join("elsewhere")).unwrap();
        let homes = home_spellings(Some(&home));
        let described = |xdg: Option<PathBuf>| {
            let base = roots::user_cache_base(Some(&home), xdg.as_deref());
            let cache = cache_state(&base, Some(&home), xdg, &|path| {
                tidy_home(&path.display().to_string(), &homes)
            });
            (cache.state, cache.detail)
        };

        assert_eq!(described(None), ("ok", "~/.cache".to_string()));
        assert_eq!(
            described(Some(home.join(".cache"))),
            ("ok", "~/.cache".to_string())
        );
        assert_eq!(
            described(Some(home.join("elsewhere"))),
            ("ok", "~/elsewhere (moved by XDG_CACHE_HOME)".to_string())
        );
        assert_eq!(
            described(Some(home.join("gone"))),
            ("absent", "~/gone (not there)".to_string())
        );
        assert_eq!(
            described(Some(home.clone())),
            (
                "refused",
                "XDG_CACHE_HOME=~: your home directory, or one above it".to_string()
            )
        );
        assert_eq!(
            described(Some("relative".into())),
            (
                "refused",
                "XDG_CACHE_HOME=relative: not an absolute path without . or ..".to_string()
            )
        );
    }

    // ── What is safe to paste ──

    #[test]
    fn test_the_home_directory_is_written_as_a_tilde() {
        let home = "/home/ann";
        assert_eq!(tilde("/home/ann", home), "~");
        assert_eq!(tilde("/home/ann/.cache", home), "~/.cache");
        assert_eq!(tilde("/a:/home/ann/bin:/b", home), "/a:~/bin:/b");
        assert_eq!(
            tilde(
                "XDG_CACHE_HOME=/home/ann/x is no place, nor is /home/ann/y",
                home
            ),
            "XDG_CACHE_HOME=~/x is no place, nor is ~/y"
        );
        // A home written with a slash at the end is the same home.
        assert_eq!(tilde("/home/ann/x", "/home/ann/"), "~/x");
    }

    #[test]
    fn test_a_path_that_only_looks_like_the_home_directory_is_left_alone() {
        for text in [
            "/home/anna/.cache",
            "/home/ann-old/x",
            "/home/ann.bak",
            "/srv/home/ann/x",
            "/xhome/ann",
        ] {
            assert_eq!(tilde(text, "/home/ann"), text);
        }
        // Nothing to hide where there is no home to speak of.
        for home in ["", "/"] {
            assert_eq!(tilde("/usr/bin/pacman", home), "/usr/bin/pacman");
        }
    }

    #[test]
    fn test_a_home_reached_through_a_link_is_hidden_under_both_names() {
        let dir = tempfile::tempdir().unwrap();
        let real = dir.path().join("data/ann");
        fs::create_dir_all(&real).unwrap();
        let real = fs::canonicalize(&real).unwrap();
        let link = dir.path().join("home-ann");
        symlink(&real, &link).unwrap();

        // `$HOME` says one thing, and the path of the program, which has no link
        // in it, says the other.
        let homes = home_spellings(Some(&link));
        assert_eq!(homes.len(), 2, "{homes:?}");
        let text = format!("{} and {}/bin/oxiclean", link.display(), real.display());
        assert_eq!(tidy_home(&text, &homes), "~ and ~/bin/oxiclean");

        // Nothing to look up, nothing to add.
        assert_eq!(
            home_spellings(Some(Path::new("/no/such/home"))),
            ["/no/such/home"]
        );
        assert!(
            home_spellings(Some(Path::new("relative"))).is_empty(),
            "{:?}",
            home_spellings(Some(Path::new("relative")))
        );
        assert!(
            home_spellings(None).is_empty(),
            "{:?}",
            home_spellings(None)
        );
    }

    #[test]
    fn test_only_the_names_of_the_variables_that_are_set_are_reported() {
        let set = |name: &str| match name {
            "UV_CACHE_DIR" => Some(OsString::from("/private/place")),
            "GOPATH" => Some(OsString::new()),
            "XDG_CACHE_HOME" => Some(OsString::from("/elsewhere")),
            _ => None,
        };
        // Empty counts as unset, as it does for the resolvers, and the cache
        // directory has a line of its own.
        assert_eq!(moved_caches(&set), ["UV_CACHE_DIR"]);
        let said = text(&Facts {
            moved_caches: moved_caches(&set),
            ..arch()
        });
        assert!(has(&said, "Moved caches", "set: UV_CACHE_DIR"), "{said}");
        assert!(!said.contains("private"), "a value was printed:\n{said}");
    }

    #[test]
    fn test_text_that_comes_from_outside_cannot_move_the_cursor() {
        let mut f = arch();
        f.name = "Evil\u{1b}[2J\u{7}".into();
        f.tools[3].found = Found::PathOnly("~/bin/\u{1b}[31mflatpak".into());
        f.as_root = true;
        f.env_removed = vec!["LD_\u{1b}[H".into()];
        f.keep = keep_rows(
            Ok(Some("a\u{1b}[2Jb".into())),
            Some(Path::new("/home/u/.cache")),
            None,
            &str::to_string,
            &|_| false,
        );
        f.skip = skip_rows(Ok(Some("c\u{1b}[2Jd".into())), &str::to_string);

        let said = text(&f);
        assert!(
            !said.chars().any(|c| c == '\u{1b}' || c == '\u{7}'),
            "{said:?}"
        );
        // Spelled out instead, so that the person can see what was there. A
        // colour sequence is no exception: the report writes none of its own.
        for part in [
            r"Evil\u{1b}[2J\u{7}",
            r"~/bin/\u{1b}[31mflatpak",
            r"LD_\u{1b}[H",
            r"a\u{1b}[2Jb",
            r"c\u{1b}[2Jd",
        ] {
            assert!(said.contains(part), "{said:?}");
        }

        let line = json(&f);
        assert!(
            !line.contains('\u{1b}') && !line.contains('\u{7}'),
            "{line:?}"
        );
        assert_eq!(parsed(&f)["system"]["name"], "Evil\u{1b}[2J\u{7}");
    }

    // ── What is said ──

    #[test]
    fn test_the_report_says_what_it_found() {
        let said = text(&arch());
        assert!(said.starts_with("OxiClean 1.9.0 — doctor\n"), "{said}");
        assert_rows(
            &said,
            &[
                ("Name", "Arch Linux"),
                ("Family", "Arch Linux (pacman)"),
                ("AUR helpers", "paru, yay"),
                ("Root disk", "NVMe"),
                ("Read-only /usr", "no"),
                ("Running as", "a user"),
                ("Privilege", "sudo"),
                ("Program", "~/.cargo/bin/oxiclean"),
                (
                    "Updates",
                    "oxiclean --update (no package manager owns this file)",
                ),
                ("sudo", "/usr/bin/sudo"),
                ("doas", "not found"),
                (
                    "flatpak",
                    "~/bin/flatpak (only on your PATH, which privileged commands do not search)",
                ),
                ("Home", "usable"),
                ("Cache", "ok: ~/.cache"),
                ("Moved caches", "set: UV_CACHE_DIR"),
                ("Keep list", "none set (OXICLEAN_KEEP)"),
                ("Skip list", "none set (OXICLEAN_SKIP)"),
                ("PATH", "as you have it"),
                ("Variables", "as you have them"),
            ],
        );
        // What only some machines have is not listed on the others.
        assert!(!said.contains("OSTree") && !said.contains("Nix"), "{said}");

        let said = text(&Facts {
            ostree: true,
            nix: Some("multi-user"),
            ..arch()
        });
        assert_rows(&said, &[("OSTree", "yes"), ("Nix", "multi-user")]);
    }

    #[test]
    fn test_a_program_that_a_package_manager_owns_says_what_to_use() {
        let mut f = arch();
        f.updates = Updates::PackageManager("sudo dnf upgrade oxiclean".into());
        assert_rows(
            &text(&f),
            &[(
                "Updates",
                "--update refuses; use: sudo dnf upgrade oxiclean",
            )],
        );
        let j = parsed(&f);
        assert_eq!(j["run"]["updates"]["by"], "package_manager");
        assert_eq!(j["run"]["updates"]["instead"], "sudo dnf upgrade oxiclean");

        f.updates = Updates::Unknown;
        f.executable = None;
        assert_rows(
            &text(&f),
            &[
                ("Program", "not found"),
                ("Updates", "unknown (the program's own path was not found)"),
            ],
        );
        let j = parsed(&f);
        assert_eq!(j["run"]["updates"]["by"], "unknown");
        assert!(j["run"]["executable"].is_null());
    }

    #[test]
    fn test_a_home_that_cannot_be_used_says_why() {
        let mut f = arch();
        for (home, value, in_json) in [
            (
                Home::NotSet,
                "$HOME is not set, or is not an absolute path",
                "not_set",
            ),
            (
                Home::NotRoots,
                "running as root, but $HOME is not root's: its steps are refused",
                "not_roots",
            ),
        ] {
            f.home = home;
            assert_rows(&text(&f), &[("Home", value)]);
            assert_eq!(parsed(&f)["places"]["home"], in_json);
        }
    }

    #[test]
    fn test_a_root_run_says_what_was_taken_out_of_its_environment() {
        let mut f = arch();
        f.as_root = true;
        assert_rows(
            &text(&f),
            &[
                ("Running as", "root"),
                ("PATH", "nothing left out"),
                ("Variables", "nothing removed"),
            ],
        );

        f.path_left_out = vec!["/tmp/bin".into()];
        f.env_removed = (1..=10).map(|n| format!("LD_{n}")).collect();
        // Eight are named and the rest counted, as in the warning of a run.
        assert_rows(
            &text(&f),
            &[
                ("PATH", "left out: /tmp/bin"),
                (
                    "Variables",
                    "removed: LD_1, LD_2, LD_3, LD_4, LD_5, LD_6, LD_7, LD_8 and 2 more",
                ),
            ],
        );
        // The document has every one of them.
        let j = parsed(&f);
        let removed = j["root_environment"]["variables_removed"].as_array();
        assert_eq!(removed.map(Vec::len), Some(10));
        assert_eq!(
            j["root_environment"]["path_entries_left_out"][0],
            "/tmp/bin"
        );
    }

    #[test]
    fn test_the_json_is_one_line_with_the_same_facts() {
        let f = arch();
        assert!(!json(&f).contains('\n'));
        let j = parsed(&f);
        assert_eq!(j["system"]["package_manager"], "pacman");
        assert!(j["system"]["nix"].is_null());
        assert_eq!(j["run"]["privilege"], "sudo");
        assert_eq!(j["run"]["updates"]["by"], "oxiclean");
        assert_eq!(
            j["tools"][1],
            json!({"name": "doas", "status": "missing", "path": null})
        );
        assert_eq!(
            j["tools"][3],
            json!({"name": "flatpak", "status": "path_only", "path": "~/bin/flatpak"})
        );
        assert_eq!(j["places"]["home"], "usable");
        assert_eq!(
            j["places"]["cache"],
            json!({"state": "ok", "detail": "~/.cache"})
        );
        assert_eq!(j["places"]["keep"], json!([]));
        assert_eq!(
            (j["schema"].as_u64(), j["status"].as_str()),
            (Some(1), Some("ok"))
        );
        assert_eq!(j["errors"], json!([]));
    }

    // ── The keep list ──

    /// What `OXICLEAN_KEEP=value` comes to for a cache directory that holds
    /// exactly these entries, below a home directory that `~` stands for.
    fn keep_rows_of(value: &str, entries: &[&str]) -> Vec<Row> {
        let home = tempfile::tempdir().unwrap();
        let cache = home.path().join(".cache");
        for name in entries {
            fs::create_dir_all(cache.join(name)).unwrap();
        }
        let at = home.path().display().to_string();
        keep_rows(
            Ok(Some(value.to_string())),
            Some(&cache),
            Some(home.path()),
            &|text| tilde(text, &at),
            &|path| fs::symlink_metadata(path).is_ok(),
        )
    }

    fn statuses(rows: &[Row]) -> Vec<(&str, &str)> {
        rows.iter()
            .map(|row| (row.entry.as_str(), row.status))
            .collect()
    }

    #[test]
    fn test_each_entry_of_the_keep_list_says_what_it_comes_to() {
        let rows = keep_rows_of(
            "mozilla:thumbnails:JetBrains:uv:~/.cache/mozilla/firefox:/etc:~/.cache",
            &["mozilla", "JetBrains", "uv"],
        );
        assert_eq!(
            statuses(&rows),
            [
                ("mozilla", "kept"),
                ("thumbnails", "not_there"),
                ("JetBrains", "kept_anyway"),
                ("uv", "left_to_dev"),
                ("~/.cache/mozilla/firefox", "kept"),
                ("/etc", "outside_cache"),
                ("~/.cache", "whole_cache"),
            ]
        );
        assert_eq!(rows[0].detail, "kept");
        assert_eq!(
            rows[4].detail,
            "keeps all of mozilla: --cache keeps or removes a whole entry"
        );
    }

    #[test]
    fn test_a_cache_left_to_dev_names_the_tool_that_skip_knows_it_by() {
        let rows = keep_rows_of("pypoetry:go-build", &[]);
        for (row, tool) in rows.iter().zip(["poetry", "go"]) {
            assert!(
                row.detail.ends_with(&format!("--skip {tool} stops that")),
                "{}",
                row.detail
            );
        }
    }

    #[test]
    fn test_an_entry_that_cannot_be_understood_is_listed_first_with_the_reason() {
        let rows = keep_rows_of("mozilla:../x:.", &["mozilla"]);
        assert_eq!(
            statuses(&rows),
            [
                ("../x", "not_understood"),
                (".", "not_understood"),
                ("mozilla", "kept"),
            ]
        );
        assert!(rows[0].detail.contains(".."), "{}", rows[0].detail);
    }

    #[test]
    fn test_without_a_usable_cache_directory_nothing_is_checked() {
        let rows = keep_rows(
            Ok(Some("mozilla:../x".into())),
            None,
            None,
            &str::to_string,
            &|_| true,
        );
        assert_eq!(
            statuses(&rows),
            [("../x", "not_understood"), ("mozilla", "not_checked")]
        );
    }

    #[test]
    fn test_a_list_that_is_not_text_is_reported_and_an_empty_one_is_nothing() {
        let unreadable = || Err("not UTF-8".to_string());
        let keep = |value| keep_rows(value, None, None, &str::to_string, &|_| true);
        assert_eq!(
            statuses(&keep(unreadable())),
            [("OXICLEAN_KEEP", "not_understood")]
        );
        assert_eq!(
            statuses(&skip_rows(unreadable(), &str::to_string)),
            [("OXICLEAN_SKIP", "not_understood")]
        );
        for value in [None, Some(""), Some("::")] {
            assert!(keep(Ok(value.map(str::to_string))).is_empty(), "{value:?}");
        }
        for value in [None, Some(""), Some(", ,")] {
            let rows = skip_rows(Ok(value.map(str::to_string)), &str::to_string);
            assert!(rows.is_empty(), "{value:?}");
        }
    }

    // ── The skip list ──

    #[test]
    fn test_each_name_of_the_skip_list_says_what_it_comes_to() {
        let mut f = arch();
        f.skip = skip_rows(Ok(Some("aur,uv /home/ann/x,dev".into())), &|text| {
            tilde(text, "/home/ann")
        });
        let unknown = "not the name of an operation or of a --dev tool";
        assert_eq!(
            parsed(&f)["places"]["skip"],
            json!([
                {"entry": "aur", "status": "operation", "detail": "left out of --all"},
                {"entry": "uv", "status": "dev_tool", "detail": "left out of --dev"},
                {"entry": "~/x", "status": "not_understood", "detail": unknown},
                {"entry": "dev", "status": "operation", "detail": "left out of --full"}
            ])
        );
        let said = text(&f);
        assert_rows(
            &said,
            &[
                ("Skip list", "set (OXICLEAN_SKIP)"),
                ("", "aur: left out of --all"),
                ("", "dev: left out of --full"),
            ],
        );
    }

    // ── Which tools ──

    /// Every tool any machine can have listed.
    fn every_listed_tool() -> BTreeSet<&'static str> {
        let mut all: BTreeSet<&str> = USER_TOOLS.iter().copied().collect();
        for distro in [
            Distro::Arch,
            Distro::Debian,
            Distro::Fedora,
            Distro::Suse,
            Distro::Nix,
            Distro::Void,
            Distro::Alpine,
            Distro::Gentoo,
            Distro::Solus,
            Distro::Clear,
            Distro::Unknown,
        ] {
            for ostree in [false, true] {
                for nix in [false, true] {
                    all.extend(system_tools(&distro, ostree, nix));
                }
            }
        }
        all
    }

    /// The code outside the tests of every module that starts a cleanup tool,
    /// without its white space, so that a call broken over lines reads as one.
    fn code_that_starts_tools() -> String {
        [
            include_str!("docker.rs"),
            include_str!("projects/git.rs"),
            include_str!("system/apps.rs"),
            include_str!("system/aur.rs"),
            include_str!("system/coredumps.rs"),
            include_str!("system/journal.rs"),
            include_str!("system/nix.rs"),
            include_str!("system/packages.rs"),
            include_str!("system/trim.rs"),
            include_str!("dev/mod.rs"),
            include_str!("dev/node.rs"),
            include_str!("dev/nuget.rs"),
            include_str!("dev/python.rs"),
            include_str!("dev/rustup.rs"),
            include_str!("dev/tools.rs"),
        ]
        .iter()
        .filter_map(|source| source.split("\n#[cfg(test)]").next())
        .flat_map(str::split_whitespace)
        .collect()
    }

    /// The names written into the calls and tables that start a tool.
    fn started_in(code: &str) -> BTreeSet<&str> {
        const LAUNCHERS: &[&str] = &[
            "elevated(",
            "elevated_quiet(",
            "elevated_quiet_with_input(",
            "capture_trusted(",
            "list_trusted(",
            "capture_user(",
            "capture_user_env(",
            "capture_user_unbounded(",
            "run_user(",
            "run_user_command(",
            "run_quiet(",
            "which(",
            "which_trusted(",
            "resolve_user(",
            "Probe::single(",
            "program:",
        ];
        let name_at = |from: &'static str| {
            code.match_indices(from)
                .filter_map(|(at, _)| code[at + from.len()..].strip_prefix('"'))
                .filter_map(|rest| rest.split('"').next())
        };
        let mut started: BTreeSet<&str> = LAUNCHERS.iter().copied().flat_map(name_at).collect();
        for (at, table) in code.match_indices("programs:&[") {
            let inside = code[at + table.len()..]
                .split(']')
                .next()
                .unwrap_or_default();
            started.extend(inside.split('"').skip(1).step_by(2));
        }
        started
    }

    #[test]
    fn test_every_tool_the_cleaning_starts_is_in_the_report() {
        // Part of every system, and not what a person would look for.
        const NOT_LISTED: &[&str] = &["rm", "find"];
        // Started by the privilege code and not by the cleaning.
        const STARTED_ELSEWHERE: &[&str] = &["sudo", "doas"];

        let code = code_that_starts_tools();
        let started = started_in(&code);
        // A scan that finds next to nothing would pass for the wrong reason.
        assert!(started.len() >= 30, "found only {started:?}");

        let listed = every_listed_tool();
        for name in &started {
            assert!(
                listed.contains(name) || NOT_LISTED.contains(name),
                "{name} is started and the report does not list it"
            );
        }
        for name in listed {
            assert!(
                STARTED_ELSEWHERE.contains(&name) || code.contains(&format!("\"{name}\"")),
                "the report lists {name}, which nothing starts"
            );
        }
    }

    #[test]
    fn test_every_variable_the_dev_resolvers_read_is_reported() {
        // Read by `--dev`, and not the location of a cache.
        const NOT_A_CACHE: &[&str] = &["COMPOSER"];
        const READERS: &[&str] = &["env_path(", "env_path_list(", "tool_home(", "locate(Some("];

        let code = code_that_starts_tools() + include_str!("dev/agents.rs");
        let code = code + include_str!("dev/releases.rs");
        let code: String = code.split_whitespace().collect();
        let mut read = 0;
        for reader in READERS {
            for (at, _) in code.match_indices(reader) {
                let Some(rest) = code[at + reader.len()..].strip_prefix('"') else {
                    continue;
                };
                let name = rest.split('"').next().unwrap_or_default();
                if !name.starts_with(|c: char| c.is_ascii_uppercase()) || name.starts_with("XDG_") {
                    continue;
                }
                read += 1;
                assert!(
                    dev::MOVABLE_CACHES.contains(&name) || NOT_A_CACHE.contains(&name),
                    "{name} is read and --doctor does not report it"
                );
            }
        }
        assert!(read >= 15, "found only {read}");
    }
}
