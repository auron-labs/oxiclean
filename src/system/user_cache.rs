use std::cell::RefCell;
use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime};

use crate::cli::RunOptions;
use crate::detect::AurHelper;
use crate::{keep, output, process, removal, roots, skip};

// Caches under the user cache dir that a blanket `--cache`/`--all` wipe must
// never touch. Split by kind because they are reported differently:
//
//   * `PROTECTED_MODEL_DIRS` — model weights. Protected **silently**: they are
//     never cleaned by `--cache` *or* `--dev`, so mentioning them (let alone
//     hinting "clean with --dev") would be a false promise. Just kept, quietly.
//   * Dev-tool caches — whatever `dev::protected_user_cache_paths` reports
//     `--dev` owns and cleans with the correct per-tool command. When one of
//     these is present we skip it here and print a single hint pointing the
//     user at `--dev`, unless `--dev` runs in the same command or leaves that
//     tool out: the hint would lead nowhere.
//   * `PROTECTED_STATE_DIRS` — application data that is not a cache and that no
//     cleaner owns; kept silently.

/// Model-weight caches: multi-GB downloads a user grabbed on purpose (nobody
/// clears a 40 GB model as routine cleanup). Not "leftovers", and not something
/// `--dev` touches either — so `--cache` keeps them silently.
const PROTECTED_MODEL_DIRS: &[&str] = &["huggingface", "torch", "whisper"];

/// State in the cache dir that no cleaner owns. Keep it silently rather than
/// suggesting `--dev`, which cannot clean these trees safely. Names are spelled
/// as the applications create them.
///
/// * `JetBrains`, and `Google` for Android Studio: the IDEs' Local History lives
///   there.
/// * `vim`: swap, undo and backup files (Arch's `vim-runtime` points them here),
///   which are how unsaved edits come back after a crash.
const PROTECTED_STATE_DIRS: &[&str] = &["codex-runtimes", "JetBrains", "Google", "vim"];

/// Whether `--cache` never removes the top-level entry `name`, and no other
/// flag does either.
pub(crate) fn is_spared_anyway(name: &str) -> bool {
    PROTECTED_MODEL_DIRS.contains(&name) || PROTECTED_STATE_DIRS.contains(&name)
}

/// Cache directories that hold a running browser's live profile data, with the
/// process names that mean the browser is running.
const GUARDED_BROWSER_DIRS: &[(&str, &[&str])] = &[
    ("google-chrome", &["chrome", "google-chrome"]),
    ("google-chrome-beta", &["chrome"]),
    ("chromium", &["chromium", "chromium-browser"]),
    ("mozilla", &["firefox", "firefox-bin", "firefox-esr"]),
];

/// Locations no cleaner owns that these variables can move inside the cache
/// base; dev-tool relocations come from `dev::protected_user_cache_paths`.
const RELOCATED_PROTECTED_ENV: &[&str] = &[
    "HF_HOME",
    "HF_HUB_CACHE",
    "AWS_LOGIN_CACHE_DIRECTORY",
    "CODEX_SQLITE_HOME",
];

/// Build trees and unfinished downloads also live in the cache directory, so an
/// entry is only disposable once nothing in it has changed for this long.
const MIN_IDLE: Duration = Duration::from_secs(3 * 24 * 60 * 60);
/// The same under `--deep`.
const DEEP_MIN_IDLE: Duration = Duration::from_secs(24 * 60 * 60);

/// Top-level cache entries the wipe must leave alone.
struct Protected {
    names: Vec<String>,
    /// The entries a run of `--dev` would clean, which earn the user a hint.
    dev_owned: Vec<String>,
}

pub(crate) fn user_cache(
    opts: RunOptions,
    helpers: &[AurHelper],
    aur_running: bool,
    keep: &keep::List,
    skip: &skip::List,
    dev_runs: bool,
) -> u64 {
    output::section("User Cache");

    let cache = match roots::user_cache_base_from_environment() {
        roots::UserCacheRoot::Safe(cache) => cache,
        roots::UserCacheRoot::Missing => {
            output::info("No cache directory found");
            return 0;
        }
        roots::UserCacheRoot::Unsafe(_) => {
            output::error("Cannot determine cache directory");
            return 0;
        }
    };

    // Instead of wiping ~/.cache wholesale, spare the expensive/irreplaceable
    // caches: model weights that cost gigabytes to re-download (HuggingFace,
    // torch) and dev-tool caches that `--dev` manages deliberately with the
    // right per-tool commands.
    let Some(mut protected) = protected_cache_names(&cache, helpers, aur_running, skip) else {
        output::skip("Protected cache location unknown — user cache skipped");
        return 0;
    };
    let home = roots::home_dir();
    let asked = keep.held(&cache, home.as_deref());
    if let Some(origin) = keep::names_the_cache(&asked) {
        output::skip(&format!(
            "Nothing cleaned: {origin} names the cache directory itself"
        ));
        return 0;
    }
    let added = keep::names_to_add(&asked, &protected.names);
    protected
        .names
        .extend(added.iter().map(|(name, _)| name.clone()));
    let mut browser_running = |names: &[&str]| {
        process::process_running(&process::ProcessMatcher {
            names,
            argv: &[],
            under: &[],
        })
    };
    let (mut manifest, skipped) = match scan_cache(&cache, &protected.names, &mut browser_running) {
        Ok(scan) => scan,
        Err(error) => {
            output::error(&format!("Cannot read {}: {error}", cache.display()));
            return 0;
        }
    };
    keep::say_kept(&added, &skipped);
    let min_idle = if opts.deep { DEEP_MIN_IDLE } else { MIN_IDLE };
    let recent = manifest.keep_recent(SystemTime::now(), min_idle);
    if recent > 0 {
        output::skip(&format!(
            "Kept {} changed in the last {} hours",
            output::format_size(recent),
            min_idle.as_secs() / 3600
        ));
    }

    // Only announce the skip when a dev-tool cache was actually spared, and
    // point the user at the flag that *can* clean it. Model caches are kept
    // silently: neither `--cache` nor `--dev` removes them, so naming them
    // would be noise (and "clean with --dev" a false lead).
    if !dev_runs
        && skipped
            .iter()
            .any(|name| protected.dev_owned.contains(name))
    {
        output::skip("Some dev-tool caches skipped — remove them with --dev");
    }

    // A hand-pruned helper's cache dir is held back even when the AUR section
    // is not running, because it stores state (aura's snapshots) that only that
    // section knows how to step around. Say so, or `--cache` looks like it
    // silently ignored a directory.
    if !aur_running
        && skipped.iter().any(|name| {
            helpers
                .iter()
                .any(|h| h.bin == name.as_str() && h.clean.is_none())
        })
    {
        output::skip("AUR helper cache skipped — clean it with --aur");
    }

    if recent > 0 && manifest.bytes() == 0 {
        return 0;
    }
    let standard = roots::home_join(".cache").and_then(|dir| fs::canonicalize(dir).ok());
    if standard.as_deref() != Some(cache.as_path()) && manifest.bytes() > 0 {
        if opts.dry_run {
            output::info(&format!(
                "XDG_CACHE_HOME moves the cache to {}; a real run asks first (or needs --yes)",
                cache.display()
            ));
        } else if !relocated_cache_allowed(&cache, opts.yes) {
            return 0;
        }
    }
    remove_cache(manifest, opts.dry_run, &mut browser_running)
}

/// Nothing but the environment says a moved cache is one, so emptying it needs
/// an answer. `--json` has nobody to ask.
fn relocated_cache_allowed(cache: &Path, yes: bool) -> bool {
    if yes {
        return true;
    }
    if output::is_json() {
        output::error(&format!(
            "XDG_CACHE_HOME points to {}; not cleaned without --yes",
            cache.display()
        ));
        return false;
    }
    let allowed = output::confirm(&format!(
        "XDG_CACHE_HOME points to {}. Clean what is inside it? [y/N]:",
        cache.display()
    ));
    if !allowed {
        output::skip("Left alone");
    }
    allowed
}

/// The names to protect inside the cache base: the static lists, the cache dirs
/// of AUR helpers the cache wipe must leave alone, protected locations
/// redirected *inside* the cache base through their environment variables, and
/// every cache `--dev` owns.
///
/// Returns `None` when a protected location cannot be placed (or encloses the
/// whole cache base); callers must then preserve the complete cache rather
/// than raw-delete it.
fn protected_cache_names(
    cache_base: &Path,
    helpers: &[AurHelper],
    aur_running: bool,
    skip: &skip::List,
) -> Option<Protected> {
    let mut names = base_protected_names(helpers, aur_running);
    let relocated = relocated_paths(|var| std::env::var(var).ok());
    let dev_paths = crate::dev::protected_user_cache_paths()?;
    let all: Vec<PathBuf> = dev_paths.iter().map(|(_, path)| path.clone()).collect();
    let cleanable: Vec<PathBuf> = dev_paths
        .into_iter()
        .filter(|(tool, _)| !skip.leaves_out(tool))
        .map(|(_, path)| path)
        .collect();
    for name in protected_top_level_names(cache_base, &relocated)?
        .into_iter()
        .chain(protected_top_level_names(cache_base, &all)?)
    {
        if !names.contains(&name) {
            names.push(name);
        }
    }
    let dev_owned = protected_top_level_names(cache_base, &cleanable)?;
    Some(Protected { names, dev_owned })
}

/// The top-level entries of `cache_base` holding any of `protected`, matched as
/// given and canonicalized. `None` when a protected path contains the cache
/// base itself, since every entry would then be protected.
fn protected_top_level_names(cache_base: &Path, protected: &[PathBuf]) -> Option<Vec<String>> {
    let mut names = Vec::new();
    for path in protected {
        let canonical = std::fs::canonicalize(path).ok();
        for path in std::iter::once(path).chain(canonical.as_ref()) {
            if cache_base.starts_with(path) {
                return None;
            }
            let first = path
                .strip_prefix(cache_base)
                .ok()
                .and_then(|relative| relative.components().next())
                .and_then(|part| part.as_os_str().to_str());
            if let Some(first) = first.filter(|first| !names.iter().any(|name| name == first)) {
                names.push(first.to_string());
            }
        }
    }
    Some(names)
}

/// The static protected names plus the cache dirs of AUR helpers, held back for
/// two different reasons kept apart on purpose:
///
/// * A **hand-pruned** helper (`clean: None`) keeps *state* inside its cache
///   dir: aura's `snapshots/` are user-saved restore points. A wholesale wipe
///   of `~/.cache/aura` destroys them, so that dir is held back
///   **unconditionally**, even when the AUR section is not running — "clean
///   less" beats "delete the user's restore points".
/// * Every **command-driven** helper is merely *deferred*: its own `-Sc` cleans
///   the same dir, so it is skipped here only when the AUR section will run.
///   Under `--cache` alone (or `--all --skip aur`) nothing else would touch it,
///   so it is cleaned here — deferring never means "nobody cleans it".
fn base_protected_names(helpers: &[AurHelper], aur_running: bool) -> Vec<String> {
    PROTECTED_MODEL_DIRS
        .iter()
        .chain(PROTECTED_STATE_DIRS)
        .map(|name| name.to_string())
        .chain(
            helpers
                .iter()
                .filter(|h| aur_running || h.clean.is_none())
                .map(|h| h.bin.to_string()),
        )
        .collect()
}

/// The [`RELOCATED_PROTECTED_ENV`] locations `env` sets to an absolute path. A
/// relocation outside the cache base protects nothing there: the wipe only
/// ever touches things under the cache base.
fn relocated_paths(env: impl Fn(&str) -> Option<String>) -> Vec<PathBuf> {
    RELOCATED_PROTECTED_ENV
        .iter()
        .filter_map(|var| env(var))
        .map(PathBuf::from)
        .filter(|path| path.is_absolute())
        .collect()
}

/// Snapshot the removable top-level entries of `cache_dir`, returning them with
/// the names that were spared as protected. Unreadable entries (a foreign-owned
/// directory under `~/.cache`) are left out rather than blocking the rest.
fn scan_cache<F>(
    cache_dir: &Path,
    protected: &[String],
    browser_running: &mut F,
) -> io::Result<(removal::MeasuredContents, Vec<String>)>
where
    F: FnMut(&[&str]) -> Option<bool>,
{
    let skipped = RefCell::new(Vec::new());
    let probe = RefCell::new(browser_running);
    let manifest = removal::MeasuredContents::scan_selected_lenient(cache_dir, |name, _| {
        let name = name.to_string_lossy();
        if protected.iter().any(|protected| *protected == name) {
            skipped.borrow_mut().push(name.into_owned());
            return false;
        }
        browser_cache_is_idle(&name, &mut **probe.borrow_mut())
    })?;
    Ok((manifest, skipped.into_inner()))
}

fn browser_cache_is_idle<F>(name: &str, browser_running: &mut F) -> bool
where
    F: FnMut(&[&str]) -> Option<bool>,
{
    let Some((_, process_names)) = GUARDED_BROWSER_DIRS
        .iter()
        .find(|(directory, _)| *directory == name)
    else {
        return true;
    };
    if browser_running(process_names) == Some(false) {
        return true;
    }
    output::skip(&format!("{name}: browser running — skipped"));
    false
}

/// Report and remove a scanned cache. Browsers are probed again per entry: one
/// may have started since the scan.
fn remove_cache<F>(
    manifest: removal::MeasuredContents,
    dry_run: bool,
    browser_running: &mut F,
) -> u64
where
    F: FnMut(&[&str]) -> Option<bool>,
{
    let size = manifest.bytes();
    if size == 0 {
        output::success("Already clean");
        return 0;
    }

    if dry_run {
        output::info(&format!(
            "[DRY RUN] Would free {}",
            output::format_size(size)
        ));
        for row in preview_rows(manifest.entry_sizes()) {
            output::detail(&row);
        }
        return 0;
    }

    let mark = output::failure_count();
    let freed = manifest.remove_selected(|path, _| {
        let name = path.file_name().unwrap_or_default().to_string_lossy();
        browser_cache_is_idle(&name, browser_running)
    });
    output::freed(freed, mark);
    freed
}

/// How many entries a dry run names.
const PREVIEW_ENTRIES: usize = 10;

/// The biggest entries, largest first and then by name, and a row for what the
/// others come to. Entries that take no space are left out. The size leads so
/// that a long name does not push it out of line.
fn preview_rows<'a>(entries: impl Iterator<Item = (&'a Path, u64)>) -> Vec<String> {
    let mut entries: Vec<_> = entries.filter(|(_, bytes)| *bytes > 0).collect();
    entries.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.cmp(b.0)));
    let rest = entries.split_off(PREVIEW_ENTRIES.min(entries.len()));
    let row =
        |bytes: u64, what: &str| format!("\u{2022} {:>10}  {what}", output::format_size(bytes));
    let mut rows: Vec<String> = entries
        .iter()
        .map(|(path, bytes)| {
            let name = path.file_name().unwrap_or_default().to_string_lossy();
            row(*bytes, &name)
        })
        .collect();
    if !rest.is_empty() {
        let bytes = rest.iter().map(|(_, bytes)| bytes).sum();
        rows.push(row(bytes, &format!("and {} more", rest.len())));
    }
    rows
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_support::block;
    use std::fs;
    use std::path::PathBuf;

    fn paru() -> AurHelper {
        AurHelper {
            bin: "paru",
            clean: Some(&["-Sc", "--noconfirm"]),
            deep_clean: Some(&["-Scc", "--noconfirm"]),
            prune_dirs: &[],
            prune_dirs_deep: &[],
        }
    }

    fn aura() -> AurHelper {
        AurHelper {
            bin: "aura",
            clean: None,
            deep_clean: None,
            prune_dirs: &["builds"],
            prune_dirs_deep: &["cache", "packages"],
        }
    }

    fn write(path: PathBuf, len: usize) {
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, vec![0u8; len]).unwrap();
    }

    /// Scan and remove `cache` the way `user_cache` does, with a fixed browser state.
    fn clean(cache: &Path, protected: &[String], browser: Option<bool>) -> (u64, Vec<String>) {
        let mut probe = |_: &[&str]| browser;
        let (manifest, skipped) = scan_cache(cache, protected, &mut probe).unwrap();
        (remove_cache(manifest, false, &mut probe), skipped)
    }

    #[test]
    fn test_preview_names_the_biggest_entries_and_counts_the_rest() {
        let names: Vec<PathBuf> = (1..=12).map(|n| format!("/c/app{n:02}").into()).collect();
        let empty = PathBuf::from("/c/empty");
        // app02 and app03 tie; app01 and app02 are pushed past the cut.
        let entries = names
            .iter()
            .enumerate()
            .map(|(n, path)| (path.as_path(), if n == 1 { 3 } else { n as u64 + 1 }))
            .chain([(empty.as_path(), 0)]);

        let rows = preview_rows(entries);

        assert_eq!(rows.len(), 11, "{rows:?}");
        assert!(rows[0].ends_with("12 B  app12"), "{rows:?}");
        assert!(rows[9].ends_with("3 B  app02"), "{rows:?}");
        assert!(rows[10].ends_with("4 B  and 2 more"), "{rows:?}");
    }

    #[test]
    fn test_command_helper_cache_is_deferred_only_while_the_aur_section_runs() {
        let tmp = tempfile::tempdir().unwrap();
        let cache = tmp.path();
        let helpers = [paru()];

        write(cache.join("paru/clone.tar"), 4096);
        let (freed, skipped) = clean(cache, &base_protected_names(&helpers, true), Some(false));
        assert_eq!(freed, 0);
        assert!(skipped.contains(&"paru".to_string()));
        assert!(cache.join("paru/clone.tar").is_file());

        // Nothing else would clean it, so the cache wipe must take it.
        let (freed, skipped) = clean(cache, &base_protected_names(&helpers, false), Some(false));
        assert_eq!(freed, 4096);
        assert!(!skipped.contains(&"paru".to_string()));
        assert!(!cache.join("paru").exists());
    }

    #[test]
    fn test_hand_pruned_helper_cache_is_never_wiped_wholesale() {
        let tmp = tempfile::tempdir().unwrap();
        let cache = tmp.path();
        write(cache.join("aura/snapshots/restore.json"), 512);
        let helpers = [aura()];

        for aur_running in [true, false] {
            let names = base_protected_names(&helpers, aur_running);
            let (freed, skipped) = clean(cache, &names, Some(false));
            assert_eq!(freed, 0, "aur_running={aur_running}");
            assert!(skipped.contains(&"aura".to_string()));
            assert!(cache.join("aura/snapshots/restore.json").is_file());
        }
    }

    #[test]
    fn test_protected_caches_survive_and_disposable_ones_are_removed() {
        let tmp = tempfile::tempdir().unwrap();
        let cache = tmp.path();
        write(cache.join("huggingface/hub/model.bin"), 4096);
        write(cache.join("codex-runtimes/runtime"), 8);
        write(cache.join("mozilla/thumb.png"), 4);

        let (freed, skipped) = clean(cache, &base_protected_names(&[], false), Some(false));

        assert_eq!(freed, block());
        assert!(!cache.join("mozilla").exists());
        for kept in ["huggingface", "codex-runtimes"] {
            assert!(skipped.contains(&kept.to_string()), "{kept}");
            assert!(cache.join(kept).is_dir(), "{kept}");
        }
    }

    #[test]
    fn test_application_state_and_model_weights_are_kept_by_exact_name() {
        let tmp = tempfile::tempdir().unwrap();
        let cache = tmp.path();
        let kept = [
            "whisper/small.pt",
            "JetBrains/IntelliJIdea2026.1/LocalHistory/changes.storageData",
            "Google/AndroidStudio2025.2/LocalHistory/changes.storageData",
            "vim/swap/%home%u%notes.txt.swp",
        ];
        // Other applications' caches, with names close to the protected ones.
        let disposable = ["google-chrome/Default/Cache/data_0", "vimb/webkit/cache"];
        for file in kept.iter().chain(&disposable) {
            write(cache.join(file), 8);
        }

        let (_, skipped) = clean(cache, &base_protected_names(&[], false), Some(false));

        assert_eq!(skipped.len(), 4, "{skipped:?}");
        for file in kept {
            assert!(cache.join(file).is_file(), "{file}");
        }
        for file in disposable {
            assert!(!cache.join(file).exists(), "{file}");
        }
    }

    #[test]
    fn test_relocated_protected_env_inside_cache_base_is_protected() {
        let cache = Path::new("/home/u/.cache");
        let env = |var: &str| match var {
            "HF_HUB_CACHE" => Some("/home/u/.cache/relocated/nested".to_string()),
            "AWS_LOGIN_CACHE_DIRECTORY" => Some("/home/u/.cache/relocated".to_string()),
            "HF_HOME" => Some("/elsewhere/hf".to_string()),
            "CODEX_SQLITE_HOME" => Some(String::new()),
            _ => None,
        };

        let names = protected_top_level_names(cache, &relocated_paths(env));

        assert_eq!(names.unwrap(), ["relocated"]);
        // A relocation that is the cache base itself leaves nothing safe to wipe.
        let whole_cache = |var: &str| (var == "HF_HOME").then(|| "/home/u/.cache".to_string());
        assert!(protected_top_level_names(cache, &relocated_paths(whole_cache)).is_none());
    }

    #[test]
    fn test_dev_owned_paths_protect_their_top_level_cache_entry() {
        let cache = Path::new("/home/u/.cache");
        let dev = [
            PathBuf::from("/home/u/.cache/pypoetry/cache"),
            PathBuf::from("/home/u/.cache/uv"),
            PathBuf::from("/home/u/.cargo"),
        ];
        assert_eq!(
            protected_top_level_names(cache, &dev).unwrap(),
            ["pypoetry", "uv"]
        );
        // A dev cache enclosing the whole cache base leaves nothing safe to wipe.
        assert!(protected_top_level_names(cache, &[PathBuf::from("/home/u")]).is_none());
    }

    #[test]
    fn test_unreadable_entry_does_not_block_cleaning_the_rest() {
        if !crate::test_support::permissions_enforced() {
            return;
        }
        let tmp = tempfile::tempdir().unwrap();
        let cache = tmp.path();
        write(cache.join("disposable/data"), 10);
        write(cache.join("foreign/data"), 99);
        let foreign = cache.join("foreign");
        let _locked = crate::test_support::ModeGuard::set(&foreign, 0o000, 0o755);

        let (freed, _) = clean(cache, &[], Some(false));

        assert_eq!(freed, block());
        assert!(!cache.join("disposable").exists());
    }

    #[test]
    fn test_entry_with_a_recent_change_anywhere_inside_is_kept_whole() {
        let tmp = tempfile::tempdir().unwrap();
        let cache = tmp.path();
        write(cache.join("build/deps/lib"), 10);
        write(cache.join("build/deps/out"), 20);
        write(cache.join("idle/data"), 5);
        let now = SystemTime::now() + MIN_IDLE * 2;
        fs::File::open(cache.join("build/deps/out"))
            .unwrap()
            .set_modified(now - MIN_IDLE / 2)
            .unwrap();

        let mut idle = |_: &[&str]| Some(false);
        let (mut manifest, _) = scan_cache(cache, &[], &mut idle).unwrap();
        assert_eq!(manifest.keep_recent(now, MIN_IDLE), 2 * block());
        assert_eq!(remove_cache(manifest, false, &mut idle), block());

        assert!(cache.join("build/deps/lib").exists());
        assert!(!cache.join("idle").exists());
    }

    fn browser_cache() -> tempfile::TempDir {
        let tmp = tempfile::tempdir().unwrap();
        write(
            tmp.path().join("google-chrome/Default/Cache/chrome.data"),
            11,
        );
        write(
            tmp.path()
                .join("mozilla/firefox/x.default/cache2/firefox.data"),
            13,
        );
        write(tmp.path().join("unrelated/cache.data"), 17);
        tmp
    }

    #[test]
    fn test_idle_browser_caches_and_unrelated_entries_are_removed() {
        let tmp = browser_cache();
        let (freed, _) = clean(tmp.path(), &[], Some(false));
        assert_eq!(freed, 3 * block());
        assert_eq!(fs::read_dir(tmp.path()).unwrap().count(), 0);
    }

    #[test]
    fn test_busy_or_unknown_browser_state_preserves_browsers_only() {
        for state in [Some(true), None] {
            let tmp = browser_cache();
            let (freed, _) = clean(tmp.path(), &[], state);
            assert_eq!(freed, block(), "{state:?}");
            assert!(tmp
                .path()
                .join("google-chrome/Default/Cache/chrome.data")
                .is_file());
            assert!(tmp
                .path()
                .join("mozilla/firefox/x.default/cache2/firefox.data")
                .is_file());
            assert!(!tmp.path().join("unrelated").exists());
        }
    }

    #[test]
    fn test_browser_starting_between_scan_and_removal_preserves_cache() {
        let tmp = tempfile::tempdir().unwrap();
        let data = tmp.path().join("chromium/Default/Cache/data");
        write(data.clone(), 19);
        let mut probes = 0;
        let mut starts_after_scan = |_: &[&str]| {
            probes += 1;
            Some(probes > 1)
        };

        let (manifest, _) = scan_cache(tmp.path(), &[], &mut starts_after_scan).unwrap();
        assert_eq!(remove_cache(manifest, false, &mut starts_after_scan), 0);

        assert!(data.is_file());
    }

    #[test]
    fn test_pnpm_store_under_user_cache_is_protected() {
        let script = r###"#!/bin/sh
case "$PNPM_CACHE_UNIT_MODE" in
  success) printf '%s\n' "$PNPM_CACHE_UNIT_ROOT/home/.cache/relocated-pnpm/store" ;;
  malformed) printf '\n' ;;
  multiline) printf '%s\n%s\n' "$PNPM_CACHE_UNIT_ROOT/home/.cache/relocated-pnpm/store" warning ;;
  failed) exit 9 ;;
esac
"###;

        for mode in ["success", "malformed", "multiline", "failed"] {
            // The child sees only the fake pnpm: no host yarn/pnpm, no host HOME.
            let Some(base) = crate::test_support::isolated(
                concat!(
                    module_path!(),
                    "::test_pnpm_store_under_user_cache_is_protected"
                ),
                mode,
                |base| {
                    crate::test_support::write_executable(&base.join("bin/pnpm"), script);
                    fs::create_dir_all(base.join("home")).unwrap();
                    vec![
                        ("HOME", base.join("home").into()),
                        ("PATH", base.join("bin").into()),
                        ("PNPM_CACHE_UNIT_ROOT", base.into()),
                        ("PNPM_CACHE_UNIT_MODE", mode.into()),
                    ]
                },
            ) else {
                continue;
            };
            let cache = base.join("home/.cache");
            let store_entry = cache.join("relocated-pnpm");
            let unrelated = cache.join("unrelated");
            fs::create_dir_all(store_entry.join("store")).unwrap();
            fs::create_dir_all(&unrelated).unwrap();
            fs::write(unrelated.join("data"), b"x").unwrap();
            fs::write(store_entry.join("store/data"), b"x").unwrap();

            if mode != "success" {
                let (keep, skip) = (keep::List::default(), skip::List::default());
                let freed = user_cache(RunOptions::default(), &[], false, &keep, &skip, false);
                assert_eq!(freed, 0);
                assert!(store_entry.is_dir() && unrelated.is_dir());
                return;
            }
            let skip = skip::List::default();
            let protected = protected_cache_names(&cache, &[], false, &skip).unwrap();
            let mut idle = |_: &[&str]| Some(false);
            let (manifest, skipped) = scan_cache(&cache, &protected.names, &mut idle).unwrap();
            assert!(skipped.contains(&"relocated-pnpm".to_string()));
            remove_cache(manifest, false, &mut idle);
            assert!(store_entry.is_dir());
            assert!(!unrelated.exists());
            return;
        }
    }
}
