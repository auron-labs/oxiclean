use crate::cli::RunOptions;
use crate::detect::{DiskType, SystemInfo};
use crate::{exec, output};

/// Discard unused blocks on SSD/NVMe filesystems (`fstrim`). This is filesystem
/// *maintenance*, not cache cleanup, which is why it's a standalone `--trim`
/// flag and is NOT part of `--all` or `--deep`.
///
/// Safety choices baked in:
/// * `--fstab` trims only filesystems listed in `/etc/fstab` — the user's
///   permanent mounts — so transient removable/USB drives (whose bridge chips
///   often mishandle UNMAP) are skipped by construction.
/// * `fstrim` is synchronous, so it never hits the async-discard + NCQ firmware
///   corruption path that continuous `discard` mount options can.
/// * `fstrim` itself skips any filesystem that doesn't support discard, so this
///   is a safe no-op on HDDs.
pub(crate) fn trim(opts: RunOptions, sys: &SystemInfo) -> u64 {
    output::section("Filesystem Trim");

    if !exec::which_trusted("fstrim") {
        output::skip("fstrim not found (install util-linux) — skipped");
        return 0;
    }

    if opts.dry_run {
        output::info("[DRY RUN] Would run: fstrim --fstab --verbose");
        return 0;
    }

    if sys.disk_type == DiskType::HDD {
        output::info("Root disk looks like an HDD — TRIM only benefits SSD/NVMe");
    }

    output::info("Trimming fstab-listed filesystems (removable drives are skipped)...");
    if exec::elevated("fstrim", &["--fstab", "--verbose"]) {
        output::success("Filesystems trimmed");
    } else {
        output::error("fstrim failed (or no discard-capable filesystems)");
    }
    // TRIM frees blocks on the device, not measurable cache bytes.
    0
}
