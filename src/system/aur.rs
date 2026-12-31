use std::path::{Path, PathBuf};

use colored::Colorize;

use super::packages::cleanup_pacman_partial_downloads;
use super::should_deep;
use crate::cli::RunOptions;
use crate::detect::{AurHelper, Distro, SystemInfo};
use crate::{exec, output, removal, roots};

/// Clean the cache of every installed AUR helper.
///
/// One line per helper with its own freed figure, rather than a single merged
/// total: if a helper stops cleaning properly, a permanently-zero line next to
/// a working one makes that visible immediately, where a combined number would
/// hide it.
pub(crate) fn aur_cache(opts: RunOptions, sys: &SystemInfo) -> u64 {
    if sys.distro != Distro::Arch {
        if opts.explicit {
            output::section("AUR Cache");
            output::skip("Not an Arch-based system — skipped");
        }
        return 0;
    }

    output::section("AUR Cache");
    let helpers = &sys.aur_helpers;
    if helpers.is_empty() {
        output::skip("No AUR helper found — skipped");
        return 0;
    }

    if opts.dry_run {
        for h in helpers {
            match if opts.deep { h.deep_clean } else { h.clean } {
                Some(args) => output::info(&format!(
                    "[DRY RUN] Would run: {} {}",
                    h.bin,
                    args.join(" ")
                )),
                None => {
                    for dir in prune_targets(h, opts.deep) {
                        output::info(&format!("[DRY RUN] Would clear: {}/{}", h.bin, dir));
                    }
                }
            }
        }
        return 0;
    }

    // Every helper cleans the shared pacman cache as well, so an interrupted
    // download's leftovers would make each of them print the `Error reading
    // fd 7` noise. One sweep up front covers all of them.
    cleanup_pacman_partial_downloads();

    let cache_root = roots::user_cache_base_from_environment();
    helpers
        .iter()
        .map(|h| clean_helper(h, &cache_root, opts))
        .sum()
}

/// Subdirectories to clear for a helper we prune by hand. The re-download-
/// costing ones are only included under `--deep`, matching how `--dev` gates
/// its own caches.
fn prune_targets(h: &AurHelper, deep: bool) -> Vec<&'static str> {
    let mut dirs: Vec<&'static str> = h.prune_dirs.to_vec();
    if deep {
        dirs.extend_from_slice(h.prune_dirs_deep);
    }
    dirs
}

/// Clean one helper and report its result, only when the environment-derived
/// cache root passed the central validator. That check sits above command
/// dispatch so an unsafe `XDG_CACHE_HOME` cannot reach either a helper process
/// or a manual prune. A helper's cache dir is named after its binary.
fn clean_helper(h: &AurHelper, cache_root: &roots::UserCacheRoot, opts: RunOptions) -> u64 {
    // Helpers are detected on the user's `PATH`, but a command is only started
    // from a system directory. One cleaned by hand is never started.
    if h.clean.is_some() && !exec::which_trusted(h.bin) {
        output::skip(&format!(
            "{} is not in a system directory (/usr/bin and the like), so it is not run",
            h.bin
        ));
        return 0;
    }
    let roots::UserCacheRoot::Safe(cache_base) = cache_root else {
        output::error(&format!("{}: cannot determine cache directory", h.bin));
        return 0;
    };
    let cache_dir = cache_base.join(h.bin);
    let mark = output::failure_count();
    let size_before = removal::dir_size(&cache_dir);

    match h.clean {
        // Helpers with a real clean command: let the helper do it, so its own
        // bookkeeping stays consistent.
        Some(args) => {
            if !exec::run_quiet(h.bin, args, &[("XDG_CACHE_HOME", cache_base)]) {
                output::error(&format!("{} {} failed", h.bin, args.join(" ")));
                return 0;
            }
            if let Some(deep_args) = h.deep_clean {
                if should_deep(
                    opts,
                    &format!(
                        "Run {} {}? (removes ALL cached AUR packages) [y/N]:",
                        h.bin,
                        deep_args.join(" ")
                    ),
                ) && !exec::run_quiet(h.bin, deep_args, &[("XDG_CACHE_HOME", cache_base)])
                {
                    output::error(&format!("{} {} failed", h.bin, deep_args.join(" ")));
                }
            }
        }
        // Helpers with no usable clean command (aura): clear the specific
        // build/tarball subdirectories ourselves. Never the whole cache dir —
        // that would take `snapshots/` with it.
        None => {
            for dir in prune_targets(h, opts.deep) {
                if let Some(target) = validated_prune_target(cache_base, &cache_dir, dir) {
                    removal::rm_contents(&target);
                }
            }
        }
    }

    let freed = size_before.saturating_sub(removal::dir_size(&cache_dir));
    if let Some(line) = helper_summary(h.bin, freed, output::failure_count() > mark) {
        output::success(&line);
    }
    freed
}

/// "Already clean" is not said over a failure that left the cache as it was.
fn helper_summary(bin: &str, freed: u64, failed: bool) -> Option<String> {
    if freed > 0 {
        Some(format!(
            "{bin} — freed {}",
            output::format_size(freed).green()
        ))
    } else {
        (!failed).then(|| format!("{bin} — already clean"))
    }
}

/// A manual-prune target only when it remains an owned, canonical directory
/// below the validated cache root. The validator's component walk rejects final
/// and ancestor symlinks before `rm_contents` can recursively traverse them.
fn validated_prune_target(cache_base: &Path, cache_dir: &Path, dir: &str) -> Option<PathBuf> {
    match roots::validate_user_cache_root(&cache_dir.join(dir), cache_base) {
        roots::UserCacheRoot::Safe(target) if target.starts_with(cache_base) => Some(target),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_support::{block, on_disk};
    use std::fs;
    use tempfile::TempDir;

    fn yes() -> RunOptions {
        RunOptions {
            yes: true,
            ..RunOptions::default()
        }
    }

    /// A tempdir with an owned `home/.cache`, and its validated cache root.
    fn cache_fixture() -> (TempDir, PathBuf, roots::UserCacheRoot) {
        let tmp = tempfile::tempdir().unwrap();
        let home = tmp.path().join("home");
        let cache = home.join(".cache");
        fs::create_dir_all(&cache).unwrap();
        let root = roots::user_cache_base(Some(&home), None);
        assert!(matches!(root, roots::UserCacheRoot::Safe(_)), "{root:?}");
        (tmp, cache, root)
    }

    fn aura(prune_dirs_deep: &'static [&'static str]) -> AurHelper {
        AurHelper {
            bin: "aura",
            clean: None,
            deep_clean: None,
            prune_dirs: &["builds"],
            prune_dirs_deep,
        }
    }

    /// A command-driven helper that runs the given shell scripts.
    fn shell_helper(clean: &str, deep_clean: &str) -> AurHelper {
        let args = |script: &str| -> &'static [&'static str] {
            let script: &'static str = script.to_string().leak();
            Vec::leak(vec!["-c", script])
        };
        AurHelper {
            bin: "sh",
            clean: Some(args(clean)),
            deep_clean: Some(args(deep_clean)),
            prune_dirs: &[],
            prune_dirs_deep: &[],
        }
    }

    #[test]
    fn test_a_deep_clean_runs_with_deep_and_never_on_yes_alone() {
        let (tmp, _cache, root) = cache_fixture();
        let marker = tmp.path().join("deep-ran");
        let helper = shell_helper("true", &format!("touch '{}'", marker.display()));

        clean_helper(&helper, &root, yes());
        assert!(!marker.exists());

        clean_helper(
            &helper,
            &root,
            RunOptions {
                deep: true,
                ..yes()
            },
        );
        assert!(marker.exists());
    }

    #[test]
    fn test_what_a_clean_command_removes_is_freed_and_a_failed_one_stops_there() {
        let (tmp, cache, root) = cache_fixture();
        let package = cache.join("sh/clone/pkg");
        fs::create_dir_all(package.parent().unwrap()).unwrap();
        fs::write(&package, [1u8; 8192]).unwrap();
        let size = on_disk(&package);
        let marker = tmp.path().join("deep-ran");
        let deep = format!("touch '{}'", marker.display());
        let opts = RunOptions {
            deep: true,
            ..yes()
        };

        assert_eq!(clean_helper(&shell_helper("exit 3", &deep), &root, opts), 0);
        assert!(
            !marker.exists(),
            "the deep command ran after a failed clean"
        );
        assert!(package.exists());

        let remove = format!("rm '{}'", package.display());
        assert_eq!(
            clean_helper(&shell_helper(&remove, "true"), &root, opts),
            size
        );
        assert!(!package.exists());
    }

    #[test]
    fn test_unsafe_cache_root_suppresses_helper_dispatch() {
        let tmp = tempfile::tempdir().unwrap();
        let marker = tmp.path().join("helper-ran");
        let marker: &'static str =
            Box::leak(marker.to_string_lossy().into_owned().into_boxed_str());
        let args: &'static [&'static str] = Box::leak(Box::new([
            "-c",
            "printf ran > \"$1\"",
            "oxiclean-helper",
            marker,
        ]));
        let helper = AurHelper {
            bin: "sh",
            clean: Some(args),
            deep_clean: None,
            prune_dirs: &[],
            prune_dirs_deep: &[],
        };

        let unsafe_root = roots::UserCacheRoot::Unsafe(roots::UserCacheRootReason::InvalidPath);
        assert_eq!(clean_helper(&helper, &unsafe_root, yes()), 0);
        assert!(!Path::new(marker).exists());
    }

    #[test]
    fn test_a_helper_outside_the_system_directories_is_not_reported_as_failed() {
        let (_tmp, _cache, root) = cache_fixture();
        let helper = AurHelper {
            bin: "oxiclean-test-helper",
            clean: Some(&["-Sc"]),
            deep_clean: None,
            prune_dirs: &[],
            prune_dirs_deep: &[],
        };
        let mark = output::failure_count();

        assert_eq!(clean_helper(&helper, &root, yes()), 0);
        assert!(output::failures_since(mark)
            .iter()
            .all(|failure| !failure.contains(helper.bin)));
    }

    #[test]
    fn test_helper_process_receives_validated_canonical_cache_root() {
        let (_tmp, cache, root) = cache_fixture();
        let helper = AurHelper {
            bin: "sh",
            clean: Some(&[
                "-c",
                "printf %s \"$XDG_CACHE_HOME\" > \"$XDG_CACHE_HOME/seen\"",
            ]),
            deep_clean: None,
            prune_dirs: &[],
            prune_dirs_deep: &[],
        };

        clean_helper(&helper, &root, yes());
        assert_eq!(
            fs::read_to_string(cache.join("seen")).unwrap(),
            fs::canonicalize(&cache).unwrap().to_string_lossy()
        );
    }

    #[test]
    fn test_aura_prune_rejects_final_and_ancestor_symlinks() {
        use std::os::unix::fs::symlink;

        let (tmp, cache, root) = cache_fixture();
        let helper = aura(&[]);

        let final_target = tmp.path().join("outside-final");
        fs::create_dir_all(&final_target).unwrap();
        fs::write(final_target.join("sentinel"), b"keep").unwrap();
        fs::create_dir_all(cache.join("aura")).unwrap();
        symlink(&final_target, cache.join("aura/builds")).unwrap();
        clean_helper(&helper, &root, yes());
        assert!(
            final_target.join("sentinel").is_file(),
            "a final symlink target must not be traversed or deleted"
        );

        fs::remove_dir_all(cache.join("aura")).unwrap();
        let ancestor_target = tmp.path().join("outside-ancestor");
        fs::create_dir_all(ancestor_target.join("builds")).unwrap();
        fs::write(ancestor_target.join("builds/sentinel"), b"keep").unwrap();
        symlink(&ancestor_target, cache.join("aura")).unwrap();
        clean_helper(&helper, &root, yes());
        assert!(
            ancestor_target.join("builds/sentinel").is_file(),
            "an ancestor symlink target must not be traversed or deleted"
        );
    }

    #[test]
    fn test_aura_prune_clears_build_leftovers_and_keeps_snapshots() {
        let (_tmp, cache, root) = cache_fixture();
        fs::create_dir_all(cache.join("aura/builds/pkg")).unwrap();
        fs::write(cache.join("aura/builds/pkg/a.o"), vec![0; 64]).unwrap();
        fs::create_dir_all(cache.join("aura/snapshots")).unwrap();
        fs::write(cache.join("aura/snapshots/restore.json"), b"state").unwrap();

        assert_eq!(clean_helper(&aura(&[]), &root, yes()), block());
        assert!(cache.join("aura/builds").is_dir());
        assert_eq!(fs::read_dir(cache.join("aura/builds")).unwrap().count(), 0);
        assert!(cache.join("aura/snapshots/restore.json").is_file());
    }

    #[test]
    fn test_a_helper_that_failed_is_not_called_already_clean() {
        assert_eq!(
            helper_summary("paru", 0, false).as_deref(),
            Some("paru — already clean")
        );
        assert_eq!(helper_summary("paru", 0, true), None);
        assert!(helper_summary("paru", 4096, true).is_some_and(|line| line.contains("freed")));
    }

    #[test]
    fn test_prune_targets_gate_redownload_dirs_behind_deep() {
        let helper = aura(&["cache"]);
        assert_eq!(prune_targets(&helper, false), ["builds"]);
        assert_eq!(prune_targets(&helper, true), ["builds", "cache"]);
    }
}
