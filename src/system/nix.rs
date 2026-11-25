use colored::Colorize;

use super::{should_deep, BINARY_SIZE};
use crate::cli::RunOptions;
use crate::detect::{self, DiskType};
use crate::{exec, output};

/// Run Nix garbage collection on a distro other than NixOS that has `/nix`.
pub(super) fn nix_gc(opts: RunOptions, disk_type: DiskType) -> u64 {
    output::section("Nix GC");

    if opts.dry_run {
        output::info("[DRY RUN] Would run: nix-collect-garbage");
        if opts.deep {
            output::info("[DRY RUN] Would also delete old generations (-d)");
        }
        return 0;
    }

    collect_garbage(opts, disk_type)
}

/// The collection itself, shared with the NixOS package-cache step. Detects
/// multi-user installs and skips `nix store --optimise` on HDDs, where it can
/// take hours.
///
/// Nix prints what it freed on its last stdout line, counted from each store
/// path as it deletes it. That is exact and free, where measuring it means
/// walking a store that is routinely tens of gigabytes. Runs whose output is
/// captured contribute their reported total; the ones that stay visible (they
/// can take minutes, and silence would read as a hang) contribute nothing
/// rather than a guess.
pub(super) fn collect_garbage(opts: RunOptions, disk_type: DiskType) -> u64 {
    let multiuser = detect::nix_is_multiuser();
    let mut freed = 0u64;

    output::info("Collecting garbage (user)...");
    match exec::capture_trusted("nix-collect-garbage", &[]) {
        Some(out) => freed += parse_nix_freed(&out).unwrap_or(0),
        None => output::error("Nix garbage collection (user) failed"),
    }

    if multiuser {
        output::info("Collecting garbage (system)...");
        if !exec::elevated("nix-collect-garbage", &[]) {
            output::error("Nix garbage collection (system) failed");
        }
    }

    if should_deep(
        opts,
        "Delete old Nix generations? (removes all but current) [y/N]:",
    ) {
        output::info("Removing old generations...");
        let user_ok = exec::run("nix-collect-garbage", &["-d"]);
        let system_ok = !multiuser || exec::elevated("nix-collect-garbage", &["-d"]);
        if user_ok && system_ok {
            output::success("Old generations removed");
        } else {
            output::error("Removing old generations failed");
        }

        // `nix-collect-garbage -d` cleans the classic (nix-env) profile
        // generations but not flake-profile history, which accumulates
        // separately. `nix profile wipe-history` drops the non-current
        // versions of the default profile so their store paths become
        // collectable. It needs the new `nix` CLI with flakes enabled, so a
        // failure is a warning, not an error.
        if exec::which_trusted("nix") && !exec::run("nix", &["profile", "wipe-history"]) {
            output::warning("nix profile wipe-history failed (flakes may be disabled)");
        }

        if disk_type == DiskType::HDD {
            output::info(
                "Skipping store optimise on HDD (too slow). Run manually: nix store --optimise",
            );
        } else {
            output::info("Optimising Nix store (hard-linking identical files)...");
            if exec::elevated("nix", &["store", "--optimise"]) {
                output::success("Store optimised");
            } else {
                output::error("Store optimise failed");
            }
        }
    }

    if freed > 0 {
        output::success(&format!(
            "Nix store freed: {}",
            output::format_size(freed).green()
        ));
    }
    freed
}

/// Pull the freed byte count out of `nix-collect-garbage` output, whose last
/// line reads `1110 store paths deleted, 2.3 MiB freed`.
///
/// Anchored on the trailing `freed` and read backwards, because the line starts
/// with a different number (the path count) that a first-number-wins parser
/// would grab. `None` when the wording changes; the caller then reports
/// nothing instead of a fabricated total.
fn parse_nix_freed(text: &str) -> Option<u64> {
    let line = text
        .lines()
        .rev()
        .find(|line| line.split_whitespace().next_back() == Some("freed"))?;
    let mut tokens = line.split_whitespace().rev().skip(1);
    let unit = tokens.next()?;
    let number = tokens.next()?.trim_end_matches(',');
    BINARY_SIZE.parse_size(format!("{number} {unit}")).ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_parse_nix_freed_reads_the_size_not_the_path_count() {
        // Exact lines captured from nix-collect-garbage 2.35.2 in a container.
        let out = "deleting '/nix/store/abc-foo'\n\
                   deleting unused links...\n\
                   note: hard linking is currently saving 0.0 KiB\n\
                   1110 store paths deleted, 2.3 MiB freed";
        assert_eq!(parse_nix_freed(out), Some(2_411_725));
        assert_eq!(
            parse_nix_freed("1481 store paths deleted, 76.1 MiB freed"),
            Some(79_796_634)
        );
        assert_eq!(
            parse_nix_freed("0 store paths deleted, 0.0 KiB freed"),
            Some(0)
        );
    }

    #[test]
    fn test_parse_nix_freed_unparseable_is_none() {
        assert_eq!(parse_nix_freed(""), None);
        assert_eq!(parse_nix_freed("deleting '/nix/store/abc'"), None);
        assert_eq!(parse_nix_freed("something freed"), None);
        assert_eq!(parse_nix_freed("2.3 QiB freed"), None);
    }
}
