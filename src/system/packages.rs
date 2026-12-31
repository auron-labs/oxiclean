use std::path::{Path, PathBuf};

use colored::Colorize;

use super::{elevated_delete_under, elevated_rm, nix, should_deep, Delete};
use crate::cli::RunOptions;
use crate::detect::{self, DiskType, Distro, SystemInfo};
use crate::exec::{Listing, Privilege, WhenEmpty};
use crate::{exec, output, removal, roots};

const PACMAN_CACHE: &str = "/var/cache/pacman/pkg";
const MAKE_CONF: &str = "/etc/portage/make.conf";

/// `dnf` when it resolves from the trusted system paths, else `yum`.
fn rpm_manager() -> &'static str {
    if exec::which_trusted("dnf") {
        "dnf"
    } else {
        "yum"
    }
}

/// Remove partial-download leftovers from interrupted `pacman -Syu` runs.
///
/// Modern pacman (6.1+) downloads packages in a sandbox under the dedicated
/// `alpm` user, so an interrupted run (Ctrl-C, lost network, power loss)
/// leaves behind a *directory* like `/var/cache/pacman/pkg/download-XXXXXX`,
/// owned by `alpm` and mode `0700`. Older pacman left `.part`-style files
/// instead. Either way, `pacman -Sc` / `<helper> -Sc` later trip over the
/// leftover and print `error: could not open file ... Error reading fd 7`
/// for each one. We remove them quietly first.
///
/// The parent dir is world-readable, so we enumerate names as the invoking
/// user; the leftovers themselves are root/`alpm`-owned, so the delete goes
/// through `sudo rm -rf` (which handles both files and non-empty dirs).
/// See https://forum.endeavouros.com/t/error-cleaning-package-cache/73965
pub(super) fn cleanup_pacman_partial_downloads() {
    let leftovers = find_partial_downloads(Path::new(PACMAN_CACHE));
    if !leftovers.is_empty() && !elevated_rm(&leftovers, true) {
        output::warning("Could not remove pacman's partial downloads first");
    }
}

/// Partial-download leftovers (files *or* directories) directly under
/// `cache_dir`. Reads entry names only — never descends — so it works even when
/// the leftovers are mode `0700` and owned by another user.
///
/// Real cached packages always end in `.pkg.tar.*`; the sandboxed downloader's
/// leftovers never do — they are `download-` followed by a random suffix.
fn find_partial_downloads(cache_dir: &Path) -> Vec<PathBuf> {
    let Ok(entries) = std::fs::read_dir(cache_dir) else {
        return Vec::new();
    };
    entries
        .flatten()
        .filter(|entry| {
            entry
                .file_name()
                .to_str()
                .is_some_and(|name| name.starts_with("download-") && !name.contains(".pkg.tar"))
        })
        .map(|entry| entry.path())
        .collect()
}

/// Read one `KEY=value` assignment out of make.conf content. Later assignments
/// win, matching shell/make semantics; comments and empty values are ignored.
fn parse_make_conf_var(make_conf: &str, key: &str) -> Option<String> {
    let prefix = format!("{key}=");
    let mut found = None;
    for line in make_conf.lines() {
        let line = line.trim();
        if line.starts_with('#') {
            continue;
        }
        if let Some(rest) = line.strip_prefix(&prefix) {
            let val = rest.trim().trim_matches('"').trim_matches('\'');
            if !val.is_empty() {
                found = Some(val.to_string());
            }
        }
    }
    found
}

fn make_conf_var(key: &str) -> Option<String> {
    let make_conf = std::fs::read_to_string(MAKE_CONF).unwrap_or_default();
    parse_make_conf_var(&make_conf, key)
}

/// Resolve Gentoo's `DISTDIR` — where portage stores downloaded source
/// archives. `eclean distfiles` reads this from the live portage config, so
/// hard-coding the default would measure the wrong tree on any system that
/// overrides it (and Funtoo defaults it to `/var/cache/portage/distfiles`).
///
/// Asks `portageq` first because that is portage's own answer, then falls back
/// to make.conf, then to the modern default. The old pre-2.3.8 default was
/// `/usr/portage/distfiles`, so we accept that only if it actually exists.
fn gentoo_distdir() -> PathBuf {
    if let Some(out) = exec::capture_trusted("portageq", &["distdir"]).filter(|out| !out.is_empty())
    {
        return PathBuf::from(out);
    }
    if let Some(dir) = make_conf_var("DISTDIR") {
        return PathBuf::from(dir);
    }
    let legacy = PathBuf::from("/usr/portage/distfiles");
    if legacy.is_dir() && !Path::new("/var/cache/distfiles").is_dir() {
        return legacy;
    }
    PathBuf::from("/var/cache/distfiles")
}

fn distfiles_question(dir: &Path) -> String {
    format!(
        "Without eclean it is all or nothing: remove EVERY file in {}? (they download again, \
         but not what was fetched by hand) [y/N]:",
        dir.display()
    )
}

/// Empty Gentoo's distfiles without `eclean`. Nothing else tells the obsolete
/// files from the ones still wanted, or fetched by hand, so they all go or none
/// do: `may` is asked about the real directory, and `sweep` empties it.
fn clear_distfiles(
    distdir: &Path,
    home: Option<&Path>,
    may: impl FnOnce(&Path) -> bool,
    sweep: impl FnOnce(&Path) -> bool,
) {
    let dir = match roots::validate_system_cache_root(distdir, home) {
        roots::UserCacheRoot::Safe(dir) => dir,
        roots::UserCacheRoot::Missing => {
            output::skip(&format!(
                "No distfiles directory ({}) — nothing to clean",
                distdir.display()
            ));
            return;
        }
        roots::UserCacheRoot::Unsafe(reason) => {
            output::error(&format!(
                "Refusing to clean DISTDIR {}: it is not a plain cache directory ({reason:?})",
                distdir.display()
            ));
            return;
        }
    };
    if !may(&dir) {
        output::skip(&format!(
            "Distfiles in {} left alone — without eclean they could only all go, which --deep does",
            dir.display()
        ));
    } else if sweep(&dir) {
        output::success(&format!("Distfiles cleared ({})", dir.display()));
    } else {
        output::error(&format!("Could not clear {}", dir.display()));
    }
}

/// Portage builds under `$PORTAGE_TMPDIR/portage`, defaulting to `/var/tmp`.
fn portage_build_dir() -> PathBuf {
    let base = make_conf_var("PORTAGE_TMPDIR").unwrap_or_else(|| "/var/tmp".to_string());
    PathBuf::from(base).join("portage")
}

/// Final safety gate before deleting anything under the portage build tree:
/// the resolved path must end in a `portage` component AND be nested at least
/// one directory below root. A malformed `PORTAGE_TMPDIR` (empty, or `/`) would
/// otherwise expand to `/portage`; we reject that so an aim at a bare
/// top-level dir can never slip through.
fn portage_dir_is_safe(dir: &Path) -> bool {
    dir.file_name().is_some_and(|name| name == "portage") && dir.components().count() >= 3
}

/// What is known about `emerge` builds in progress.
#[derive(Debug, PartialEq, Eq)]
enum Builds {
    Running,
    Idle,
    /// The question went unanswered; says how.
    Unknown(String),
}

/// Spelled so that it does not match the command line of the `sudo` or `doas`
/// that carries it. Otherwise deliberately wide: a false match only keeps a tree.
const EMERGE_PATTERN: &str = "[e]merge";

/// Whether a process matching `pattern` exists, as `privilege` sees it.
///
/// Deleting `/var/tmp/portage` under a running build corrupts it. Root has to be
/// asked: with `/proc` mounted `hidepid`, an ordinary user's `pgrep` cannot see
/// emerge and reports none.
fn look_for(privilege: Privilege, pattern: &str) -> Builds {
    match exec::elevated_output(privilege, "pgrep", &["-c", "-f", pattern]) {
        Some(out) => builds_from(
            out.status.code(),
            &String::from_utf8_lossy(&out.stdout),
            &String::from_utf8_lossy(&out.stderr),
        ),
        None => Builds::Unknown("pgrep could not be run".to_string()),
    }
}

/// Read the answer of `pgrep -c`. The status alone is none: `sudo` also exits 1
/// when it refuses, so "none" needs the printed `0` as well.
fn builds_from(code: Option<i32>, stdout: &str, stderr: &str) -> Builds {
    match (code, stdout.trim().parse::<u64>()) {
        (Some(0), Ok(found)) if found > 0 => Builds::Running,
        (Some(1), Ok(0)) => Builds::Idle,
        _ => Builds::Unknown(unanswered(code, stdout, stderr)),
    }
}

/// One line on how `pgrep` failed to answer. The last complaint is shown, as
/// `sudo` opens with its lecture and closes with why it refused.
fn unanswered(code: Option<i32>, stdout: &str, stderr: &str) -> String {
    let status = match code {
        Some(code) => format!("status {code}"),
        None => "ended by a signal".to_string(),
    };
    let printed = match stdout.trim() {
        "" => "nothing printed".to_string(),
        text => format!("printed {text:?}"),
    };
    let complaint = match stderr.lines().map(str::trim).rfind(|l| !l.is_empty()) {
        Some(line) => format!("; {line}"),
        None => String::new(),
    };
    format!("pgrep: {status}, {printed}{complaint}")
}

/// Remove failed-build leftovers under the portage build tree. These are the
/// half-unpacked/half-compiled remnants of interrupted or failed `emerge` runs
/// — pure garbage that portage does not reuse. We only ever delete the
/// *contents*, never the `portage` dir itself, and only after the guards pass:
/// the dir exists, the path ends in `/portage`, and root says no emerge is
/// running.
fn clean_portage_tmp() -> u64 {
    clear_build_leftovers(
        &portage_build_dir(),
        || look_for(exec::privilege(), EMERGE_PATTERN),
        |dir| elevated_delete_under(dir, Delete::Contents),
    )
}

fn clear_build_leftovers(
    build_dir: &Path,
    builds: impl FnOnce() -> Builds,
    remove: impl FnOnce(&Path) -> bool,
) -> u64 {
    if !build_dir.exists() || !portage_dir_is_safe(build_dir) {
        return 0;
    }
    // An empty tree needs no answer, nor a warning when there is none to be had.
    let size = removal::dir_size(build_dir);
    if size == 0 {
        return 0;
    }
    match builds() {
        Builds::Idle => {}
        Builds::Running => {
            output::skip(
                "emerge seems to be running (`pgrep -af emerge` shows what matched) — leaving build tmp untouched",
            );
            return 0;
        }
        Builds::Unknown(why) => {
            output::warning(&format!(
                "Cannot tell whether emerge is running ({why}) — leaving {} untouched",
                build_dir.display()
            ));
            return 0;
        }
    }

    // The contents are root-owned (built via sudo emerge).
    if !remove(build_dir) {
        output::error("Could not clear portage build leftovers");
        return 0;
    }
    output::success(&format!(
        "Cleared portage build leftovers ({})",
        output::format_size(size).green()
    ));
    size
}

/// The directory the distro's clean command empties, measured before and after
/// to report what was freed. `None` where there is nothing to measure.
fn pkg_cache_dir(distro: &Distro) -> Option<PathBuf> {
    match distro {
        Distro::Arch => Some(PathBuf::from(PACMAN_CACHE)),
        Distro::Debian => Some(PathBuf::from("/var/cache/apt/archives")),
        // dnf5 keeps its cache under /var/cache/libdnf5; dnf4 and yum use
        // /var/cache/dnf and /var/cache/yum. One directory, not their sum, so a
        // stale sibling left from a dnf4→dnf5 migration is not double-counted.
        Distro::Fedora => Some(if Path::new("/var/cache/libdnf5").is_dir() {
            PathBuf::from("/var/cache/libdnf5")
        } else {
            PathBuf::from(format!("/var/cache/{}", rpm_manager()))
        }),
        // `zypper clean --all` clears downloaded packages (`packages/`) *and*
        // repository metadata (`raw/`, `solv/`), so measure the whole tree.
        Distro::Suse => Some(PathBuf::from("/var/cache/zypp")),
        Distro::Void => Some(PathBuf::from("/var/cache/xbps")),
        Distro::Alpine => Some(PathBuf::from("/var/cache/apk")),
        Distro::Gentoo => Some(gentoo_distdir()),
        // `eopkg delete-cache` clears the downloaded packages (`packages/`),
        // the source archives (`archives/`) and the db `.cache` files beside
        // them.
        // https://github.com/solus-project/package-management/blob/master/man/eopkg.1.md
        Distro::Solus => Some(PathBuf::from("/var/cache/eopkg")),
        Distro::Nix | Distro::Clear | Distro::Unknown => None,
    }
}

/// Clean the distro's package cache, plus Nix garbage on non-NixOS systems that
/// have `/nix` (NixOS is handled by the package-cache step itself).
pub(crate) fn pkg_cache(opts: RunOptions, sys: &SystemInfo) -> u64 {
    let mut freed = clean_native_cache(opts, &sys.distro, sys.disk_type);
    if sys.has_nix && sys.distro != Distro::Nix {
        freed += nix::nix_gc(opts, sys.disk_type);
    }
    freed
}

fn clean_native_cache(opts: RunOptions, distro: &Distro, disk_type: DiskType) -> u64 {
    output::section("Package Cache");

    // Atomic / OSTree systems (Fedora Silverblue, Kinoite, Bazzite, …) report as
    // Fedora by ID, but `dnf clean` is not how their storage is reclaimed — the
    // OS is an ostree image and cached data is cleared with `rpm-ostree cleanup`.
    // We only pass the non-destructive `-b` (temporary files) and `-m` (cached
    // repo metadata) flags. `-p` (pending) and `-r` (rollback) alter *bootable
    // deployments* — that's system state, not cache, so they are never touched.
    if detect::is_ostree() {
        if opts.dry_run {
            output::info("[DRY RUN] Would run: rpm-ostree cleanup -bm");
            return 0;
        }
        if exec::elevated_quiet("rpm-ostree", &["cleanup", "-bm"]) {
            output::success("rpm-ostree cleaned (base deployments + cached metadata)");
        } else {
            output::error("rpm-ostree cleanup failed");
        }
        // rpm-ostree reclaims space across /sysroot and /var with no single
        // measurable cache dir, so we report the action rather than a byte count.
        return 0;
    }

    // An image-based system with a read-only rootfs (SteamOS, openSUSE MicroOS,
    // …) manages its OS through atomic image swaps, not the package manager.
    // These report as their base distro (Arch, SUSE…), so the code below would
    // try `pacman -Sc` / `zypper clean` and fail — or fight the atomic update
    // model. Checked before the Unknown case so an unrecognised *and*
    // read-only system is still treated as immutable.
    if detect::is_readonly_rootfs() {
        output::skip("Immutable/read-only system — package cache managed by atomic updates");
        return 0;
    }

    if opts.dry_run && *distro != Distro::Unknown {
        output::info(&format!(
            "[DRY RUN] Would clean {} cache{}",
            distro.pkg_manager(),
            if opts.deep { " (deep)" } else { "" }
        ));
        return 0;
    }

    let cache_dir = pkg_cache_dir(distro);
    let measure = || cache_dir.as_deref().map_or(0, removal::dir_size);
    let size_before = measure();
    let extra_freed = run_cache_cleaners(distro, cache_dir.as_deref(), opts, disk_type);
    let freed = size_before.saturating_sub(measure()) + extra_freed;

    if freed > 0 {
        output::success(&format!(
            "Package cache freed: {}",
            output::format_size(freed).green()
        ));
    }
    freed
}

/// Run the distro's cache-clean commands. Returns bytes reclaimed outside the
/// measured `cache_dir` (Nix's own report, Gentoo's build-tmp tree).
fn run_cache_cleaners(
    distro: &Distro,
    cache_dir: Option<&Path>,
    opts: RunOptions,
    disk_type: DiskType,
) -> u64 {
    match distro {
        Distro::Arch => {
            cleanup_pacman_partial_downloads();

            if exec::elevated_quiet("pacman", &["-Sc", "--noconfirm"]) {
                output::success("pacman cache cleaned");
            } else {
                output::error("pacman -Sc failed");
            }
            if should_deep(
                opts,
                "Run pacman -Scc? (removes ALL cached packages) [y/N]:",
            ) {
                // `--noconfirm` takes each prompt's default, and "remove all
                // files from cache?" defaults to no.
                if exec::elevated_quiet_with_input("pacman", &["-Scc"], b"y\ny\n") {
                    output::success("pacman deep clean done");
                } else {
                    output::error("pacman -Scc failed");
                }
            }
        }

        Distro::Debian => {
            if exec::elevated_quiet("apt-get", &["clean"]) {
                output::success("apt cache cleaned");
            } else {
                output::error("apt-get clean failed");
            }
            if should_deep(opts, "Run apt autoclean? (removes outdated debs) [y/N]:") {
                if exec::elevated_quiet("apt-get", &["autoclean", "-y"]) {
                    output::success("autoclean done");
                } else {
                    output::error("autoclean failed");
                }
            }
        }

        Distro::Fedora => {
            let pm = rpm_manager();
            if exec::elevated_quiet(pm, &["clean", "all"]) {
                output::success(&format!("{pm} cache cleaned"));
            } else {
                output::error(&format!("{pm} clean failed"));
            }
        }

        Distro::Suse => {
            if exec::elevated_quiet("zypper", &["clean", "--all"]) {
                output::success("zypper cache cleaned");
            } else {
                output::error("zypper clean failed");
            }
        }

        Distro::Nix => return nix::collect_garbage(opts, disk_type),

        Distro::Void => {
            // `-O` only drops *outdated* cached packages; the current version of
            // every installed package stays. On a freshly-installed system that
            // is the whole cache, so `-O` frees nothing and still exits 0.
            // `-OO` also removes cached packages that are no longer installed.
            //
            // Doubling the flag stays behind `--deep` because the xbps cache is
            // what makes a downgrade possible: a version pulled from the repo
            // index can still be reinstalled from /var/cache/xbps. Emptying it
            // removes those rollback targets, so the user opts in.
            // https://docs.voidlinux.org/xbps/index.html
            let clean_all = should_deep(
                opts,
                "Also remove cached packages that are no longer installed? \
                 (removes downgrade targets) [y/N]:",
            );
            let flag = if clean_all { "-OO" } else { "-O" };
            if exec::elevated_quiet("xbps-remove", &[flag, "-y"]) {
                output::success("xbps cache cleaned");
                if !clean_all {
                    output::skip("Cached current versions kept — remove them with --deep");
                }
            } else if !cache_dir.is_some_and(Path::is_dir) {
                // It exits 1 when there is no cache directory at all.
                output::skip("No xbps cache directory — nothing to clean");
            } else {
                output::error(&format!("xbps-remove {flag} failed"));
            }
        }

        Distro::Alpine => {
            // `apk cache clean` only drops *superseded* versions; the cached
            // package for every currently-installed version stays, as do the
            // APKINDEX files. On a system that has never upgraded anything that
            // is the entire cache, so the command frees nothing and still exits
            // 0. (`--purge` is not the answer either: verified in a container,
            // it also keeps the installed versions.)
            //
            // Clearing the rest means deleting the files ourselves, which costs
            // a re-download, so it stays behind `--deep`. The APKINDEX files go
            // with them and are refetched on the next `apk update`.
            // https://wiki.alpinelinux.org/wiki/Alpine_Package_Keeper
            let cleaned = exec::elevated_quiet("apk", &["cache", "clean"]);
            if !cleaned {
                output::error("apk cache clean failed");
            }
            let purge = should_deep(
                opts,
                "Also remove cached packages for installed versions? \
                 (they re-download on next install) [y/N]:",
            );
            match cache_dir.filter(|dir| purge && dir.is_dir()) {
                Some(dir) if elevated_delete_under(dir, Delete::Files) => {
                    output::success("apk cache cleared");
                }
                Some(_) => output::error("apk cache purge failed"),
                None => {
                    if cleaned {
                        output::success("apk cache cleaned");
                    }
                    if !purge {
                        output::skip("Cached current versions kept — remove them with --deep");
                    }
                }
            }
        }

        Distro::Gentoo => {
            if exec::which_trusted("eclean") {
                if exec::elevated_quiet("eclean", &["distfiles"]) {
                    output::success("Distfiles cleaned");
                } else {
                    output::error("eclean distfiles failed");
                }
                if should_deep(opts, "Also clean binary packages? [y/N]:") {
                    if exec::elevated_quiet("eclean", &["packages"]) {
                        output::success("Binary packages cleaned");
                    } else {
                        // Not a failure of the run: it is unknown how it exits
                        // when there are no binary packages.
                        output::warning("eclean packages did not finish cleanly");
                    }
                }
            } else {
                output::warning("eclean not found — install app-portage/gentoolkit");
                if let Some(distdir) = cache_dir {
                    clear_distfiles(
                        distdir,
                        roots::home_dir().as_deref(),
                        |dir| should_deep(opts, &distfiles_question(dir)),
                        |dir| elevated_delete_under(dir, Delete::Files),
                    );
                }
            }
            // Interrupted/failed emerges also leave gigabytes of half-built
            // trees under $PORTAGE_TMPDIR/portage that portage never reuses;
            // those sit outside the measured distfiles cache.
            return clean_portage_tmp();
        }

        Distro::Solus => {
            if exec::elevated_quiet("eopkg", &["delete-cache"]) {
                output::success("eopkg cache cleaned");
            } else {
                output::error("eopkg delete-cache failed");
            }
        }

        Distro::Clear => {
            // swupd knows the version/age heuristics for what's safe to drop:
            // `swupd clean` removes staged files and stale metadata; `--all`
            // (deep) also drops recent manifests. Prefer it over a raw `rm` of
            // the staged dir so we don't fight swupd's own bookkeeping.
            if exec::which_trusted("swupd") {
                let args: &[&str] = if opts.deep {
                    &["clean", "--all"]
                } else {
                    &["clean"]
                };
                if exec::elevated_quiet("swupd", args) {
                    output::success("swupd cache cleaned");
                } else {
                    output::error("swupd clean failed");
                }
            } else {
                output::skip("swupd not found — skipped");
            }
        }

        Distro::Unknown => output::skip("Unknown distribution — skipped"),
    }
    0
}

/// What a person reads before being asked whether to remove `pkgs`.
fn show_orphans<S: AsRef<str>>(pkgs: &[S]) {
    output::info(&format!("Found {} orphan(s):", pkgs.len()));
    for pkg in pkgs {
        output::detail(&format!("{} {}", "\u{2022}".dimmed(), pkg.as_ref()));
    }
}

/// The names in the table `zypper packages` prints: a header, a rule of dashes
/// and pluses, then `status | repository | name | version | arch` rows. The
/// table is found by the rule's shape, so the header's wording does not matter.
fn zypper_table_names(listing: &str) -> Vec<String> {
    let is_rule = |line: &&str| {
        let line = line.trim();
        line.contains('+') && line.chars().all(|c| c == '-' || c == '+')
    };
    let mut lines = listing.lines();
    let Some(rule) = lines.find(is_rule) else {
        return Vec::new();
    };
    let columns = rule.matches('+').count() + 1;
    let mut names: Vec<String> = Vec::new();
    for line in lines {
        let cells: Vec<&str> = line.split('|').map(str::trim).collect();
        // Only installed rows (status `i`, `i+`, ...) are packages to remove.
        if cells.len() != columns || !cells[0].starts_with('i') {
            continue;
        }
        let name = cells.get(2).copied().unwrap_or_default();
        if !name.is_empty() && !names.iter().any(|seen| seen == name) {
            names.push(name.to_string());
        }
    }
    names
}

/// Packages installed as dependencies that nothing installed needs any more.
/// Not `--orphaned`: that is everything no enabled repository offers, including
/// software installed on purpose. `None` when zypper could not be asked.
fn zypper_unneeded() -> Option<Vec<String>> {
    let args = ["packages", "--unneeded"];
    match exec::list_trusted("zypper", &args, WhenEmpty::Exit0) {
        Listing::Found(out) => Some(zypper_table_names(&out)),
        Listing::Nothing => Some(Vec::new()),
        Listing::Failed => None,
    }
}

pub(crate) fn orphans(opts: RunOptions, distro: &Distro) -> u64 {
    output::section("Orphaned Packages");

    // Atomic (OSTree) and image-based read-only systems don't have "orphans" in
    // the traditional sense — packages are part of the OS image, not
    // individually installed, so there's nothing to autoremove.
    if detect::is_ostree() {
        output::skip("Atomic system — packages are part of the OS image, no orphans to remove");
        return 0;
    }
    if detect::is_readonly_rootfs() {
        output::skip("Immutable/read-only system — package removal handled by atomic updates");
        return 0;
    }

    match distro {
        Distro::Arch => {
            let out = match exec::list_trusted("pacman", &["-Qdtq"], WhenEmpty::Exit1) {
                Listing::Found(out) => out,
                Listing::Nothing => {
                    output::success("No orphans found");
                    return 0;
                }
                Listing::Failed => {
                    output::error("Could not list orphaned packages (pacman -Qdtq failed)");
                    return 0;
                }
            };
            let pkgs: Vec<&str> = out.lines().collect();
            show_orphans(&pkgs);
            if opts.dry_run {
                output::info("[DRY RUN] Would remove above packages");
                return 0;
            }
            if opts.yes || output::confirm("Remove orphaned packages? [y/N]:") {
                let mut args: Vec<&str> = vec!["-Rns", "--noconfirm"];
                args.extend(&pkgs);
                if exec::elevated("pacman", &args) {
                    output::success("Orphans removed");
                } else {
                    output::error("Failed to remove some orphans");
                }
            }
        }

        Distro::Debian => {
            if opts.dry_run {
                output::info("[DRY RUN] Would run: apt-get autoremove");
                return 0;
            }
            output::info("Running autoremove...");
            if exec::elevated("apt-get", &["autoremove", "-y"]) {
                output::success("Autoremove done");
            } else {
                output::error("Autoremove failed");
            }
        }

        Distro::Fedora => {
            let pm = rpm_manager();
            if opts.dry_run {
                output::info(&format!("[DRY RUN] Would run: {pm} autoremove"));
                return 0;
            }
            output::info("Running autoremove...");
            if exec::elevated(pm, &["autoremove", "-y"]) {
                output::success("Autoremove done");
            } else {
                output::error("Autoremove failed");
            }
        }

        Distro::Suse => {
            let Some(pkgs) = zypper_unneeded() else {
                output::error(
                    "Could not list orphaned packages (zypper packages --unneeded failed)",
                );
                return 0;
            };
            if pkgs.is_empty() {
                output::success("No orphans found");
                return 0;
            }
            show_orphans(&pkgs);
            if opts.dry_run {
                output::info("[DRY RUN] Would remove above packages");
                return 0;
            }
            if opts.yes || output::confirm("Remove orphaned packages? [y/N]:") {
                // Exactly what was shown, hence no `--clean-deps`.
                let mut args: Vec<&str> = vec!["remove", "-y"];
                args.extend(pkgs.iter().map(String::as_str));
                if exec::elevated("zypper", &args) {
                    output::success("Orphans removed");
                    // Dependencies of the removed packages are unneeded only now.
                    let more = zypper_unneeded().map_or(0, |left| left.len());
                    if more > 0 {
                        output::info(&format!(
                            "{more} more package(s) are unneeded now. Run --orphans again to see them"
                        ));
                    }
                } else {
                    output::error("Failed to remove orphans");
                }
            }
        }

        Distro::Nix => {
            output::info("NixOS handles orphans via garbage collection (already covered)");
        }

        Distro::Void => {
            if opts.dry_run {
                output::info("[DRY RUN] Would run: xbps-remove -o");
                return 0;
            }
            output::info("Removing orphans...");
            // Exits 0 with nothing to remove, which does not say anything was.
            if exec::elevated("xbps-remove", &["-o", "-y"]) {
                output::success("Orphan removal finished");
            } else {
                output::error("xbps-remove -o failed");
            }
        }

        Distro::Alpine => {
            // apk has no separate "autoremove": it prunes now-unneeded
            // dependencies automatically whenever a package is removed with
            // `apk del`, so there is nothing to collect after the fact.
            output::success(
                "apk removes unused dependencies automatically on 'apk del' — nothing to clean",
            );
        }

        Distro::Gentoo => {
            if opts.dry_run {
                output::info("[DRY RUN] Would run: emerge --depclean");
                return 0;
            }
            output::info("Running depclean...");
            if exec::elevated("emerge", &["--depclean"]) {
                output::success("Depclean done");
            } else {
                output::error("Depclean failed");
            }
        }

        Distro::Solus => {
            if opts.dry_run {
                output::info("[DRY RUN] Would remove orphans");
                return 0;
            }
            output::info("Removing orphans...");
            if exec::elevated("eopkg", &["remove-orphans", "-y"]) {
                output::success("Orphan removal finished");
            } else {
                output::warning("No orphans or removal failed");
            }
        }

        Distro::Clear => {
            output::info("Clear Linux auto-manages dependencies via swupd bundles");
        }

        Distro::Unknown => output::skip("Unknown distribution — skipped"),
    }

    0
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    #[test]
    fn test_emerge_is_running_or_idle_only_when_pgrep_says_so() {
        assert_eq!(builds_from(Some(0), "12\n", ""), Builds::Running);
        assert_eq!(builds_from(Some(1), "0\n", ""), Builds::Idle);
        // sudo complains and still runs the command.
        assert_eq!(
            builds_from(Some(1), "0\n", "sudo: unable to resolve host box\n"),
            Builds::Idle
        );
        for (code, stdout, stderr) in [
            (Some(2), "", "pgrep: regex error\n"),
            (Some(3), "", "Error: /proc must be mounted\n"),
            (Some(1), "", "sudo: a password is required\n"),
            (Some(1), "", "pgrep: unrecognized option: c\n"),
            (None, "", ""),
            (Some(0), "", ""),
            (Some(0), "0\n", ""),
            (Some(1), "2\n", ""),
            (Some(1), "none\n", ""),
        ] {
            let answer = builds_from(code, stdout, stderr);
            assert!(
                matches!(answer, Builds::Unknown(_)),
                "{code:?} {stdout:?} {stderr:?}: {answer:?}"
            );
        }
    }

    #[test]
    fn test_no_answer_from_pgrep_shows_the_last_complaint() {
        let lecture = "We trust you have received the usual lecture\n\n\
                       Sorry, user box is not allowed to execute pgrep\n\n";
        assert_eq!(
            unanswered(Some(1), "", lecture),
            "pgrep: status 1, nothing printed; Sorry, user box is not allowed to execute pgrep"
        );
        assert_eq!(
            unanswered(None, "none\n", ""),
            "pgrep: ended by a signal, printed \"none\""
        );
    }

    #[test]
    #[expect(clippy::print_stderr, reason = "says why a test was skipped")]
    fn test_the_real_pgrep_finds_a_process_and_not_itself() {
        let tag = format!("oxiclean_probe_{}", std::process::id());
        let pattern = format!("[o]xiclean_probe_{}", std::process::id());
        // Busybox's pgrep cannot count, which `look_for` rightly calls no answer.
        let counts = exec::elevated_output(Privilege::Root, "pgrep", &["-c", "-f", &pattern])
            .is_some_and(|out| out.stdout.trim_ascii() == b"0");
        if !counts {
            eprintln!("skipped: this pgrep cannot count");
            return;
        }
        assert_eq!(look_for(Privilege::Root, &pattern), Builds::Idle);
        let _process = crate::test_support::busy_process(&tag, &[]);
        assert_eq!(look_for(Privilege::Root, &pattern), Builds::Running);
    }

    /// A portage build tree with something in it.
    fn leftovers() -> (tempfile::TempDir, PathBuf) {
        let tmp = tempfile::tempdir().unwrap();
        let build = tmp.path().join("portage");
        fs::create_dir_all(build.join("sys-devel/gcc/work")).unwrap();
        fs::write(build.join("sys-devel/gcc/work/a.o"), [0u8; 4096]).unwrap();
        (tmp, build)
    }

    #[test]
    fn test_build_leftovers_are_removed_only_when_no_emerge_is_running() {
        let (_tmp, build) = leftovers();
        for answer in [Builds::Running, Builds::Unknown("status 2".to_string())] {
            let freed = clear_build_leftovers(
                &build,
                || answer,
                |_| panic!("removed without knowing that no build is running"),
            );
            assert_eq!(freed, 0);
        }

        let mut removed = None;
        let freed = clear_build_leftovers(
            &build,
            || Builds::Idle,
            |dir| {
                removed = Some(dir.to_path_buf());
                true
            },
        );
        assert!(freed > 0);
        assert_eq!(removed, Some(build));
    }

    #[test]
    fn test_nothing_is_asked_about_an_empty_or_foreign_tree() {
        let (tmp, build) = leftovers();
        let empty = tmp.path().join("empty/portage");
        fs::create_dir_all(&empty).unwrap();
        // Same contents, wrong name.
        let elsewhere = tmp.path().join("tmp");
        fs::rename(&build, &elsewhere).unwrap();
        for dir in [empty, elsewhere] {
            let freed = clear_build_leftovers(
                &dir,
                || panic!("asked about {}", dir.display()),
                |_| panic!("removed from {}", dir.display()),
            );
            assert_eq!(freed, 0);
        }
    }

    #[test]
    fn test_find_partial_downloads_selects_files_and_dirs_and_spares_packages() {
        let tmp = tempfile::tempdir().unwrap();
        let cache = tmp.path();
        // The directory shape (pacman 6.1+), the older file shape, and real
        // packages that must be left alone — including one that merely starts
        // with "download".
        fs::create_dir(cache.join("download-3kcUOv")).unwrap();
        fs::write(cache.join("download-OldPart"), b"x").unwrap();
        for keep in [
            "vim-9.1-1-x86_64.pkg.tar.zst",
            "download-manager-1.2-1-x86_64.pkg.tar.zst",
            "downloads",
        ] {
            fs::write(cache.join(keep), b"x").unwrap();
        }

        let mut found: Vec<String> = find_partial_downloads(cache)
            .iter()
            .map(|p| p.file_name().unwrap().to_string_lossy().into_owned())
            .collect();
        found.sort();

        assert_eq!(found, ["download-3kcUOv", "download-OldPart"]);
    }

    #[test]
    fn test_parse_make_conf_var_forms() {
        let get = |conf: &str| parse_make_conf_var(conf, "DISTDIR");
        assert_eq!(get("DISTDIR=/d\n"), Some("/d".into()));
        assert_eq!(get("DISTDIR=\"/d\"\n"), Some("/d".into()));
        assert_eq!(get("DISTDIR='/d'\n"), Some("/d".into()));
        assert_eq!(get("#DISTDIR=/commented\n"), None);
        assert_eq!(get(""), None);
        assert_eq!(get("DISTDIR=\n"), None);
        assert_eq!(get("PORTAGE_TMPDIR=/var/tmp\n"), None);
        assert_eq!(
            get("DISTDIR=/first\n#DISTDIR=/ignored\nDISTDIR=\"/second\"\n"),
            Some("/second".into())
        );
    }

    #[test]
    fn test_zypper_names_come_from_the_installed_rows_of_the_table() {
        // A translated header, notices around the table and names containing
        // "Name" or "---" must not change what is read.
        let listing = "\
Loading repository data...
Reading installed packages...

Z  | Quelle | Paket          | Version | Arch
---+--------+----------------+---------+-------
i  | repo   | perl-Sub-Name  | 0.27    | noarch
i+ | repo   | Name           | 1       | x86_64
il | repo   | build---tools  | 1       | x86_64
v  | repo   | other-version  | 1       | x86_64
   | repo   | not-installed  | 1       | x86_64
i  | repo   | too-few        | 1
i  | repo   |                | 1       | x86_64
a notice that has no bars
i  | other  | Name           | 2       | x86_64
";
        assert_eq!(
            zypper_table_names(listing),
            ["perl-Sub-Name", "Name", "build---tools"]
        );
    }

    #[test]
    fn test_zypper_output_without_a_table_names_nothing() {
        for listing in [
            "",
            "Loading repository data...\nNo packages found.\n",
            "i | repo | libfoo1 | 1 | x86_64\n",
            "-----\ni | repo | libfoo1 | 1 | x86_64\n",
            "--+--\ni | libfoo1\n",
        ] {
            assert!(zypper_table_names(listing).is_empty(), "{listing:?}");
        }
    }

    #[test]
    fn test_distfiles_are_swept_only_after_a_yes_and_at_their_real_path() {
        let tmp = tempfile::tempdir().unwrap();
        let real = tmp.path().join("real");
        fs::create_dir(&real).unwrap();
        let link = tmp.path().join("distfiles");
        std::os::unix::fs::symlink(&real, &link).unwrap();
        let real = fs::canonicalize(&real).unwrap();

        let mut asked = None;
        clear_distfiles(
            &link,
            None,
            |dir| {
                asked = Some(dir.to_path_buf());
                false
            },
            |_| panic!("swept on a no"),
        );
        assert_eq!(asked.as_deref(), Some(real.as_path()));

        let mut swept = None;
        clear_distfiles(
            &link,
            None,
            |_| true,
            |dir| {
                swept = Some(dir.to_path_buf());
                true
            },
        );
        assert_eq!(swept, Some(real));
    }

    #[test]
    fn test_an_unsafe_or_missing_distdir_is_neither_asked_about_nor_swept() {
        let home = tempfile::tempdir().unwrap();
        for distdir in [
            Path::new("/"),
            Path::new("/usr"),
            Path::new("relative"),
            home.path(),
            &home.path().join("missing"),
        ] {
            clear_distfiles(
                distdir,
                Some(home.path()),
                |_| panic!("asked about {}", distdir.display()),
                |_| panic!("swept {}", distdir.display()),
            );
        }
    }

    #[test]
    fn test_portage_dir_is_safe_requires_portage_leaf() {
        assert!(portage_dir_is_safe(Path::new("/var/tmp/portage")));
        assert!(portage_dir_is_safe(Path::new("/mnt/build/portage")));
        // The paths a malformed PORTAGE_TMPDIR (empty, `/`) could expand to.
        assert!(!portage_dir_is_safe(Path::new("/var/tmp")));
        assert!(!portage_dir_is_safe(Path::new("/")));
        assert!(!portage_dir_is_safe(Path::new("/portage")));
        assert!(!portage_dir_is_safe(Path::new("//portage")));
        assert!(!portage_dir_is_safe(Path::new("/var/tmp/portage-old")));
    }
}
