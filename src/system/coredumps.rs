use std::path::{Path, PathBuf};

use colored::Colorize;

use super::{elevated_delete_under, elevated_rm, Delete};
use crate::cli::RunOptions;
use crate::{output, removal};

const SYSTEMD_COREDUMP_DIR: &str = "/var/lib/systemd/coredump";
const APPORT_CRASH_DIR: &str = "/var/crash";

/// Remove saved crash dumps. Two mechanisms are supported, each detected by the
/// existence of its directory:
///
///   * **systemd-coredump** — `/var/lib/systemd/coredump/`. Dumps are large
///     `.zst` blobs of a crashed process's memory. We remove the files directly
///     with a privileged `find … -type f -delete`. (`coredumpctl` has no
///     portable `delete` verb — it's absent on current systemd, e.g. v260 —
///     so relying on it silently fails. The journal keeps brief metadata that
///     shows as `COREFILE=missing` until the journal next rotates — cosmetic,
///     not data.)
///   * **Apport** — `/var/crash/` (Debian/Ubuntu). We delete only the top-level
///     `*.crash`/`*.uploaded` report *files*, never subdirectories: kdump stores
///     kernel `vmcore` dumps in dated subdirs there, and those are something the
///     admin configured on purpose — not routine cache.
///
/// Dumps can contain passwords and keys from the crashed process's memory, so
/// clearing them is also a small privacy win. Both directories are root-owned,
/// so deletion goes through sudo. Non-systemd, non-Apport systems (runit,
/// OpenRC, …) scatter `core` files in each process's cwd with no central
/// directory — nothing safe to sweep — so we simply report nothing to do.
pub(crate) fn coredumps(opts: RunOptions) -> u64 {
    output::section("Crash Dumps");

    let systemd_dir = Path::new(SYSTEMD_COREDUMP_DIR);
    let apport_dir = Path::new(APPORT_CRASH_DIR);
    if !systemd_dir.exists() && !apport_dir.exists() {
        output::skip("No crash-dump directory found — nothing to clean");
        return 0;
    }

    let mut freed = 0u64;
    if systemd_dir.exists() {
        freed += clear_systemd_coredumps(systemd_dir, opts.dry_run);
    }
    if apport_dir.exists() {
        freed += clear_apport_reports(apport_dir, opts.dry_run);
    }
    freed
}

fn clear_systemd_coredumps(dir: &Path, dry_run: bool) -> u64 {
    let size = removal::dir_size(dir);
    if size == 0 {
        output::success("systemd-coredump: already empty");
        return 0;
    }
    if dry_run {
        output::info(&format!(
            "[DRY RUN] Would clear systemd coredumps ({})",
            output::format_size(size)
        ));
        return 0;
    }

    let ok = elevated_delete_under(dir, Delete::Files);
    let freed = size.saturating_sub(removal::dir_size(dir));
    report_cleared("systemd coredumps", ok, freed);
    freed
}

fn clear_apport_reports(dir: &Path, dry_run: bool) -> u64 {
    // The same selection feeds measurement and deletion: kdump, unrelated files
    // and reports that do not match the owned suffixes must never affect the
    // tally or the `rm` arguments.
    let reports = apport_report_files(dir);
    if reports.is_empty() {
        output::success("Apport: no crash reports to clean");
        return 0;
    }
    let size = apport_report_size(&reports);
    if dry_run {
        output::info(&format!(
            "[DRY RUN] Would clear Apport crash reports ({})",
            output::format_size(size)
        ));
        return 0;
    }

    let ok = elevated_rm(&reports, false);
    let freed = size.saturating_sub(apport_report_size(&reports));
    report_cleared("Apport reports", ok, freed);
    freed
}

fn report_cleared(what: &str, ok: bool, freed: u64) {
    if ok {
        output::success(&format!(
            "{what} cleared ({})",
            output::format_size(freed).green()
        ));
    } else {
        output::error(&format!("Could not clear all {what}"));
    }
}

/// What removing the selected Apport report files frees.
fn apport_report_size(reports: &[PathBuf]) -> u64 {
    let mut footprint = removal::Footprint::default();
    for report in reports {
        if let Ok(metadata) = report.symlink_metadata() {
            footprint.add(&metadata);
        }
    }
    footprint.total()
}

/// The top-level regular files in `dir` whose UTF-8 names end exactly in
/// `.crash` or `.uploaded`. Symlinks, directories, special files, nested
/// entries and unreadable entries are excluded so callers fail closed.
fn apport_report_files(dir: &Path) -> Vec<PathBuf> {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return Vec::new();
    };

    entries
        .flatten()
        .filter(|entry| {
            #[expect(
                clippy::case_sensitive_file_extension_comparisons,
                reason = "apport writes these extensions in lower case"
            )]
            let is_report_name = entry
                .file_name()
                .to_str()
                .is_some_and(|name| name.ends_with(".crash") || name.ends_with(".uploaded"));
            is_report_name && entry.file_type().is_ok_and(|kind| kind.is_file())
        })
        .map(|entry| entry.path())
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_support::on_disk;
    use std::fs;

    #[test]
    fn test_apport_selection_takes_only_flat_report_files() {
        use std::ffi::OsString;
        use std::os::unix::ffi::OsStringExt;
        use std::os::unix::fs::symlink;

        let base = tempfile::tempdir().unwrap();
        let base = base.path();
        let crash_report = base.join("report.crash");
        let uploaded_report = base.join("report.uploaded");
        fs::write(&crash_report, b"crash").unwrap();
        fs::write(&uploaded_report, b"uploaded").unwrap();
        for keep in [
            "unrelated.txt",
            "report",
            "similar.crash.bak",
            "similar.uploaded.old",
            "similar.crash~",
            "similar.CRASH",
        ] {
            fs::write(base.join(keep), b"keep").unwrap();
        }
        fs::write(
            base.join(OsString::from_vec(b"non-utf8-\xff.crash".to_vec())),
            b"keep",
        )
        .unwrap();
        fs::create_dir_all(base.join("kdump.crash/nested")).unwrap();
        fs::write(base.join("kdump.crash/nested/vmcore.crash"), b"keep").unwrap();
        symlink(&crash_report, base.join("linked.crash")).unwrap();

        let mut selected = apport_report_files(base);
        selected.sort();
        assert_eq!(selected, [crash_report, uploaded_report]);
    }

    #[test]
    fn test_apport_size_counts_reports_only_and_zero_byte_reports_stay_selected() {
        let base = tempfile::tempdir().unwrap();
        let base = base.path();
        fs::write(base.join("_usr_bin_foo.1000.crash"), vec![0u8; 100]).unwrap();
        fs::write(base.join("_usr_bin_bar.1000.uploaded"), vec![0u8; 50]).unwrap();
        fs::write(base.join("empty.crash"), b"").unwrap();
        fs::create_dir_all(base.join("202607091200")).unwrap();
        fs::write(base.join("202607091200/vmcore"), vec![0u8; 100_000]).unwrap();

        let selected = apport_report_files(base);
        assert_eq!(selected.len(), 3);
        let reports = on_disk(&base.join("_usr_bin_foo.1000.crash"))
            + on_disk(&base.join("_usr_bin_bar.1000.uploaded"));
        assert_eq!(apport_report_size(&selected), reports);
    }
}
