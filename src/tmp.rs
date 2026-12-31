use std::ffi::{OsStr, OsString};
use std::io;
use std::os::fd::{AsFd, OwnedFd};
use std::os::unix::ffi::OsStrExt;
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime};

use crate::cli::RunOptions;
use crate::mounts::MountTable;
use crate::removal::{is_stale, FileIdentity, Footprint};
use crate::{output, roots};
use rustix::fs::{
    fstat, openat, statat, unlinkat, AtFlags, Dir, FileType, Mode, OFlags, Stat, CWD,
};

const MAX_AGE: Duration = Duration::from_hours(24);
const VAR_TMP_MAX_AGE: Duration = Duration::from_hours(72);

/// One cleanup run and what it treats as abandoned.
struct Pass {
    dry_run: bool,
    now: SystemTime,
    max_age: Duration,
    /// The time a file's age is counted from.
    last_used: fn(&Stat) -> SystemTime,
    /// What is mounted below a scanned root is not part of it, even where it is
    /// the same file system.
    mounts: Option<MountTable>,
}

impl Pass {
    fn tmp(dry_run: bool, now: SystemTime) -> Self {
        Self {
            dry_run,
            now,
            max_age: MAX_AGE,
            last_used: accessed,
            mounts: MountTable::load(),
        }
    }

    /// `/var/tmp` is for files that should outlive a reboot, so they are kept
    /// longer unless `deep`. The status-change time covers copies that preserve
    /// the original access and modification times (`cp -a`).
    fn var_tmp(dry_run: bool, now: SystemTime, deep: bool) -> Self {
        Self {
            dry_run,
            now,
            max_age: if deep { MAX_AGE } else { VAR_TMP_MAX_AGE },
            last_used: |stat| accessed(stat).max(modified(stat)).max(changed(stat)),
            mounts: MountTable::load(),
        }
    }

    fn is_stale(&self, latest: SystemTime) -> bool {
        is_stale(self.now, latest, self.max_age)
    }
}

/// Remove stale regular files and inactive empty directories in `/tmp` and
/// `/var/tmp`, plus orphaned temporary files in the home directory.
/// Returns bytes freed (zero for a dry run).
pub(crate) fn run(opts: RunOptions) -> u64 {
    let now = SystemTime::now();
    let tmp = Pass::tmp(opts.dry_run, now);
    output::section("Temporary Files");
    let mut freed = run_at(Path::new("/tmp"), &tmp).freed_bytes();
    // Some distributions link `/var/tmp` to `/tmp`.
    let var_tmp = Path::new("/var/tmp");
    if var_tmp
        .symlink_metadata()
        .is_ok_and(|metadata| metadata.is_dir())
    {
        let pass = Pass::var_tmp(opts.dry_run, now, opts.deep);
        freed = freed.saturating_add(run_at(var_tmp, &pass).freed_bytes());
    }
    if let Some(home) = roots::home_dir() {
        freed = freed.saturating_add(clean_home_tempfiles(&home, &tmp));
    }
    freed
}

/// Rust's `tempfile` crate names files `.tmp` plus six alphanumerics in the
/// directory it is given; a program that exits without persisting or deleting
/// one leaves it behind, often in `$HOME` when that was the working directory.
fn is_orphan_tempfile_name(name: &OsStr) -> bool {
    name.as_bytes()
        .strip_prefix(b".tmp")
        .is_some_and(|rest| rest.len() == 6 && rest.iter().all(u8::is_ascii_alphanumeric))
}

fn clean_home_tempfiles(home: &Path, pass: &Pass) -> u64 {
    // The home directory itself may legitimately be a symlink, so it is opened
    // with symlinks followed; every entry below it is addressed no-follow.
    let Ok(home_handle) = openat(
        CWD,
        home,
        OFlags::RDONLY | OFlags::DIRECTORY | OFlags::CLOEXEC,
        Mode::empty(),
    ) else {
        return 0;
    };
    let (Ok(home_stat), Ok(entries)) = (fstat(&home_handle), Dir::read_from(&home_handle)) else {
        return 0;
    };
    let mut outcome = ScanOutcome::default();
    for entry in entries.flatten() {
        let name = OsStr::from_bytes(entry.file_name().to_bytes());
        if !is_orphan_tempfile_name(name) {
            continue;
        }
        let Ok(stat) = lstat_at(&home_handle, name) else {
            continue;
        };
        // A file still being written has a recent modification time even when
        // nothing has read it.
        if FileType::from_raw_mode(stat.st_mode) != FileType::RegularFile
            || stat.st_uid != home_stat.st_uid
            || !pass.is_stale(modified(&stat))
        {
            continue;
        }
        inspect_file(
            &home_handle,
            name,
            &home.join(name),
            &stat,
            pass,
            &mut outcome,
        );
    }

    if pass.dry_run && outcome.candidates > 0 {
        output::success(&format!(
            "[DRY RUN] Would remove {} orphaned temporary file(s) from {}, freeing {}",
            outcome.candidates,
            home.display(),
            output::format_size(outcome.candidate_bytes())
        ));
    } else if outcome.removed > 0 {
        output::success(&format!(
            "Removed {} orphaned temporary file(s) from {}, freed {}",
            outcome.removed,
            home.display(),
            output::format_size(outcome.freed_bytes())
        ));
    }
    outcome.freed_bytes()
}

/// Parameterized root and command time keep traversal behavior testable without
/// ever running cleanup against the machine's real `/tmp` in tests.
fn run_at(root: &Path, pass: &Pass) -> ScanOutcome {
    output::info(&format!(
        "Scanning {} for files unused for {} hours and inactive empty directories...",
        root.display(),
        pass.max_age.as_secs() / 3600
    ));

    let mut outcome = ScanOutcome::default();
    scan_tree(root, pass, &mut outcome);

    if pass.dry_run {
        if outcome.candidates > 0 || outcome.directory_candidates > 0 {
            output::success(&format!(
                "[DRY RUN] Would remove {} file(s) and {} empty directories, freeing {}",
                outcome.candidates,
                outcome.directory_candidates,
                output::format_size(outcome.candidate_bytes())
            ));
        } else if outcome.failures == 0 {
            output::success("No stale files or empty directories found");
        }
    } else if outcome.removed > 0 || outcome.directories_removed > 0 {
        output::success(&format!(
            "Removed {} stale file(s) and {} empty directories, freed {}",
            outcome.removed,
            outcome.directories_removed,
            output::format_size(outcome.freed_bytes())
        ));
    } else if outcome.failures == 0 {
        output::success("No stale files or empty directories found");
    }

    outcome
}

#[derive(Default)]
struct ScanOutcome {
    candidates: u64,
    candidate_files: Footprint,
    removed: u64,
    freed_files: Footprint,
    directory_candidates: u64,
    directories_removed: u64,
    failures: u64,
}

impl ScanOutcome {
    fn candidate_bytes(&self) -> u64 {
        self.candidate_files.total()
    }

    fn freed_bytes(&self) -> u64 {
        self.freed_files.total()
    }
}

struct DirectoryFrame {
    handle: OwnedFd,
    display_path: PathBuf,
    name_in_parent: Option<OsString>,
    scanned: FileIdentity,
    inactive: bool,
    would_be_empty: bool,
    entries: Dir,
}

impl DirectoryFrame {
    /// Starts a frame for an opened directory with nothing seen in it yet.
    fn new(
        handle: OwnedFd,
        display_path: PathBuf,
        name_in_parent: Option<OsString>,
        scanned: FileIdentity,
        inactive: bool,
    ) -> io::Result<Self> {
        let entries = Dir::read_from(&handle)?;
        Ok(Self {
            handle,
            display_path,
            name_in_parent,
            scanned,
            inactive,
            would_be_empty: true,
            entries,
        })
    }
}

fn scan_tree(root: &Path, pass: &Pass, outcome: &mut ScanOutcome) {
    let root_stat = match statat(CWD, root, AtFlags::SYMLINK_NOFOLLOW) {
        Ok(stat) => stat,
        Err(error) => {
            report_io_failure(outcome, root, "cannot inspect directory", &error.into());
            return;
        }
    };
    if FileType::from_raw_mode(root_stat.st_mode) != FileType::Directory {
        report_issue(
            outcome,
            &format!("{} is not a real directory; skipped", root.display()),
        );
        return;
    }

    let root_handle = match open_directory(CWD, root) {
        Ok(handle) => handle,
        Err(error) => {
            report_io_failure(outcome, root, "cannot open directory", &error);
            return;
        }
    };
    let opened_root_stat = match fstat(&root_handle) {
        Ok(stat) => stat,
        Err(error) => {
            report_io_failure(outcome, root, "cannot verify directory", &error.into());
            return;
        }
    };
    if !FileIdentity::from_stat(&root_stat)
        .is_same_directory(&FileIdentity::from_stat(&opened_root_stat))
    {
        report_issue(
            outcome,
            &format!("{} changed while opening; skipped", root.display()),
        );
        return;
    }

    let root_device = opened_root_stat.st_dev;
    let Some(mounts) = &pass.mounts else {
        outcome.failures += 1;
        output::error(&format!(
            "Could not read the list of mounts, so {} was left alone",
            root.display()
        ));
        return;
    };
    let apart = mounts.mount_points_below(root);
    let root_frame = match DirectoryFrame::new(
        root_handle,
        root.to_path_buf(),
        None,
        FileIdentity::from_stat(&root_stat),
        false,
    ) {
        Ok(frame) => frame,
        Err(error) => {
            report_io_failure(outcome, root, "cannot read directory", &error);
            return;
        }
    };
    let mut directories = vec![root_frame];

    // DFS drops completed frames before opening siblings; only active ancestors retain handles.
    while let Some(frame) = directories.last_mut() {
        let Some(entry) = frame.entries.next() else {
            if let Some(completed) = directories.pop() {
                let parent_handle = directories.last().map(|parent| &parent.handle);
                let absent = finish_directory(completed, parent_handle, pass.dry_run, outcome);
                if let Some(parent) = directories.last_mut() {
                    parent.would_be_empty &= absent;
                }
            }
            continue;
        };
        let parent_path = frame.display_path.clone();
        let entry = match entry {
            Ok(entry) => entry,
            Err(error) => {
                report_io_failure(
                    outcome,
                    &parent_path,
                    "cannot read directory entry",
                    &error.into(),
                );
                frame.would_be_empty = false;
                continue;
            }
        };

        let name_bytes = entry.file_name().to_bytes();
        if name_bytes == b"." || name_bytes == b".." {
            continue;
        }
        let name = OsStr::from_bytes(name_bytes).to_os_string();
        let display_path = parent_path.join(&name);
        let stat = match lstat_at(&frame.handle, &name) {
            Ok(stat) => stat,
            Err(error) if error.kind() == io::ErrorKind::NotFound => continue,
            Err(error) => {
                report_io_failure(outcome, &display_path, "cannot inspect entry", &error);
                frame.would_be_empty = false;
                continue;
            }
        };

        if apart.contains(&display_path) {
            output::warning(&format!(
                "Kept {}: another file system is mounted there",
                display_path.display()
            ));
            frame.would_be_empty = false;
            continue;
        }

        match FileType::from_raw_mode(stat.st_mode) {
            FileType::Directory => {
                if stat.st_dev != root_device {
                    frame.would_be_empty = false;
                    continue;
                }
                match open_directory(&frame.handle, &name) {
                    Ok(handle) => match fstat(&handle) {
                        Ok(opened)
                            if FileIdentity::from_stat(&stat)
                                .is_same_directory(&FileIdentity::from_stat(&opened)) =>
                        {
                            let inactive =
                                pass.is_stale(accessed(&stat)) && pass.is_stale(modified(&stat));
                            let child = DirectoryFrame::new(
                                handle,
                                display_path.clone(),
                                Some(name),
                                FileIdentity::from_stat(&stat),
                                inactive,
                            );
                            match child {
                                Ok(child) => directories.push(child),
                                Err(error) => {
                                    report_io_failure(
                                        outcome,
                                        &display_path,
                                        "cannot read directory",
                                        &error,
                                    );
                                    frame.would_be_empty = false;
                                }
                            }
                        }
                        Ok(_) => {
                            report_issue(
                                outcome,
                                &format!(
                                    "{} changed while opening; skipped",
                                    display_path.display()
                                ),
                            );
                            frame.would_be_empty = false;
                        }
                        Err(error) => {
                            report_io_failure(
                                outcome,
                                &display_path,
                                "cannot verify directory",
                                &error.into(),
                            );
                            frame.would_be_empty = false;
                        }
                    },
                    Err(error) if error.kind() == io::ErrorKind::NotFound => {}
                    Err(error) => {
                        report_io_failure(outcome, &display_path, "cannot open directory", &error);
                        frame.would_be_empty = false;
                    }
                }
            }
            FileType::RegularFile if stat.st_dev == root_device => {
                let absent =
                    inspect_file(&frame.handle, &name, &display_path, &stat, pass, outcome);
                frame.would_be_empty &= absent;
            }
            _ => frame.would_be_empty = false,
        }
    }
}

#[expect(
    clippy::needless_pass_by_value,
    reason = "dropping the frame closes its descriptor"
)]
fn finish_directory(
    directory: DirectoryFrame,
    parent_handle: Option<&OwnedFd>,
    dry_run: bool,
    outcome: &mut ScanOutcome,
) -> bool {
    let Some(name) = directory.name_in_parent.as_deref() else {
        return false;
    };
    if !directory.inactive || !directory.would_be_empty {
        return false;
    }
    let Some(parent_handle) = parent_handle else {
        return false;
    };

    let current = match lstat_at(parent_handle, name) {
        Ok(stat) => stat,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return true,
        Err(error) => {
            report_io_failure(
                outcome,
                &directory.display_path,
                "cannot recheck directory before removal",
                &error,
            );
            return false;
        }
    };
    if !directory
        .scanned
        .is_same_directory(&FileIdentity::from_stat(&current))
    {
        return false;
    }

    outcome.directory_candidates += 1;
    if dry_run {
        output::detail(&format!(
            "Would remove empty directory {}",
            directory.display_path.display()
        ));
        return true;
    }

    match unlinkat(parent_handle, name, AtFlags::REMOVEDIR).map_err(io::Error::from) {
        Ok(()) => {
            outcome.directories_removed += 1;
            true
        }
        Err(error) if error.kind() == io::ErrorKind::NotFound => true,
        Err(error) if error.kind() == io::ErrorKind::DirectoryNotEmpty => false,
        Err(error) => {
            report_io_failure(
                outcome,
                &directory.display_path,
                "cannot remove directory",
                &error,
            );
            false
        }
    }
}

/// Re-stat `name` in `parent` right before removal and only unlink it if it is
/// still the file that was scanned and has not been used since.
fn inspect_file(
    parent: impl AsFd,
    name: &OsStr,
    display_path: &Path,
    scanned: &Stat,
    pass: &Pass,
    outcome: &mut ScanOutcome,
) -> bool {
    let scanned_used = (pass.last_used)(scanned);
    if !pass.is_stale(scanned_used) {
        return false;
    }

    if pass.dry_run {
        outcome.candidates += 1;
        outcome.candidate_files.add_stat(scanned);
        return true;
    }

    let current = match lstat_at(&parent, name) {
        Ok(stat) => stat,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return true,
        Err(error) => {
            report_io_failure(
                outcome,
                display_path,
                "cannot recheck before removal",
                &error,
            );
            return false;
        }
    };
    if !FileIdentity::from_stat(scanned).is_same_file(&FileIdentity::from_stat(&current)) {
        return false;
    }
    if (pass.last_used)(&current) != scanned_used {
        return false;
    }

    outcome.candidates += 1;
    outcome.candidate_files.add_stat(&current);
    match unlinkat(&parent, name, AtFlags::empty()).map_err(io::Error::from) {
        Ok(()) => {
            outcome.removed += 1;
            outcome.freed_files.add_stat(&current);
            true
        }
        Err(error) if error.kind() == io::ErrorKind::NotFound => true,
        Err(error) => {
            report_io_failure(outcome, display_path, "cannot remove file", &error);
            false
        }
    }
}

fn lstat_at(parent: impl AsFd, name: &OsStr) -> io::Result<Stat> {
    Ok(statat(parent, name, AtFlags::SYMLINK_NOFOLLOW)?)
}

/// Open `name` below `parent` as a directory. `DIRECTORY` stops a raced
/// replacement with a FIFO from blocking the cleaner; `NOFOLLOW` rejects a
/// symlink substituted at the leaf.
fn open_directory(parent: impl AsFd, name: impl rustix::path::Arg) -> io::Result<OwnedFd> {
    Ok(openat(
        parent,
        name,
        OFlags::RDONLY | OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC,
        Mode::empty(),
    )?)
}

// The width and signedness of the `Stat` time fields differ by architecture.
#[expect(clippy::unnecessary_cast, clippy::cast_possible_truncation)]
fn accessed(stat: &Stat) -> SystemTime {
    system_time(stat.st_atime as i64, stat.st_atime_nsec as u32)
}

#[expect(clippy::unnecessary_cast, clippy::cast_possible_truncation)]
fn modified(stat: &Stat) -> SystemTime {
    system_time(stat.st_mtime as i64, stat.st_mtime_nsec as u32)
}

#[expect(clippy::unnecessary_cast, clippy::cast_possible_truncation)]
fn changed(stat: &Stat) -> SystemTime {
    system_time(stat.st_ctime as i64, stat.st_ctime_nsec as u32)
}

fn system_time(secs: i64, nanos: u32) -> SystemTime {
    let nanos = Duration::new(0, nanos);
    if secs >= 0 {
        SystemTime::UNIX_EPOCH + Duration::from_secs(secs.unsigned_abs()) + nanos
    } else {
        SystemTime::UNIX_EPOCH - Duration::from_secs(secs.unsigned_abs()) + nanos
    }
}

fn report_io_failure(outcome: &mut ScanOutcome, path: &Path, action: &str, error: &io::Error) {
    report_issue(outcome, &format!("{}: {action}: {error}", path.display()));
}

fn report_issue(outcome: &mut ScanOutcome, message: &str) {
    outcome.failures += 1;
    output::warning(message);
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs::{self, File};
    use std::os::unix::fs::symlink;
    use std::os::unix::net::UnixListener;
    use std::process::Command;
    use tempfile::TempDir;

    use crate::test_support::block;

    const LOW_FD_ROOT_ENV: &str = "OXICLEAN_TMP_LOW_FD_ROOT";
    const SIBLING_COUNT: usize = 256;
    const NESTED_EVERY: usize = 8;

    /// A scratch directory whose `root()` is the tree under test, leaving room
    /// beside it for files that must stay outside the scan.
    struct Fixture(TempDir);

    impl Fixture {
        fn new() -> Self {
            Self(tempfile::tempdir().unwrap())
        }

        fn root(&self) -> PathBuf {
            self.0.path().join("root")
        }
    }

    fn set_times(path: &Path, accessed: SystemTime, modified: SystemTime) {
        let times = fs::FileTimes::new()
            .set_accessed(accessed)
            .set_modified(modified);
        File::open(path).unwrap().set_times(times).unwrap();
    }

    fn stale_file(path: &Path, accessed: SystemTime, modified: SystemTime, bytes: &[u8]) {
        fs::write(path, bytes).unwrap();
        set_times(path, accessed, modified);
    }

    fn scanned_empty_directory(path: &Path, now: SystemTime) -> DirectoryFrame {
        let stat = statat(CWD, path, AtFlags::SYMLINK_NOFOLLOW).unwrap();
        let inactive =
            is_stale(now, accessed(&stat), MAX_AGE) && is_stale(now, modified(&stat), MAX_AGE);
        DirectoryFrame::new(
            open_directory(CWD, path).unwrap(),
            path.to_path_buf(),
            Some(path.file_name().unwrap().to_os_string()),
            FileIdentity::from_stat(&stat),
            inactive,
        )
        .unwrap()
    }

    #[test]
    fn home_tempfiles_are_removed_only_when_stale_and_tempfile_named() {
        let fixture = Fixture::new();
        let home = fixture.root();
        fs::create_dir(&home).unwrap();
        let now = SystemTime::now();
        let old = now - MAX_AGE * 2;
        stale_file(&home.join(".tmpAb12Cd"), old, old, b"orphan");
        stale_file(&home.join(".tmpWrit3s"), old, now, b"in progress");
        stale_file(&home.join(".tmp1234567"), old, old, b"seven");
        stale_file(&home.join("notes.tmp"), old, old, b"notes");

        assert_eq!(clean_home_tempfiles(&home, &Pass::tmp(true, now)), 0);
        assert!(home.join(".tmpAb12Cd").exists());
        assert_eq!(clean_home_tempfiles(&home, &Pass::tmp(false, now)), block());
        assert!(!home.join(".tmpAb12Cd").exists());
        for kept in [".tmpWrit3s", ".tmp1234567", "notes.tmp"] {
            assert!(home.join(kept).exists(), "removed {kept}");
        }
    }

    #[test]
    fn old_access_time_removes_file_even_when_modification_is_recent() {
        let fixture = Fixture::new();
        let root = fixture.root();
        fs::create_dir(&root).unwrap();
        let path = root.join("old-access-recent-modification");
        let now = SystemTime::now();
        stale_file(
            &path,
            now - MAX_AGE - Duration::from_secs(5),
            now - Duration::from_secs(1),
            b"stale by access time",
        );

        let outcome = run_at(&root, &Pass::tmp(false, now));

        assert!(!path.exists());
        assert_eq!(outcome.removed, 1);
        assert_eq!(outcome.freed_bytes(), block());
    }

    #[test]
    fn var_tmp_files_must_be_unread_unmodified_and_unmoved_for_three_days() {
        let fixture = Fixture::new();
        let root = fixture.root();
        fs::create_dir(&root).unwrap();
        // Only the clock can age a status-change time, so `now` moves instead.
        let written = SystemTime::now();
        let old = written - VAR_TMP_MAX_AGE * 2;
        let day = Duration::from_hours(24);
        let modified_later = root.join("modified-later");
        let copied = root.join("copied-with-old-times");
        stale_file(&modified_later, old, written + day * 2, b"in use");
        stale_file(&copied, old, old, b"copied");

        let early = run_at(&root, &Pass::var_tmp(false, written + day * 2, false));
        assert_eq!(early.removed, 0);
        let deep = run_at(&root, &Pass::var_tmp(true, written + day * 2, true));
        assert_eq!(deep.candidates, 1, "a deep run waits one day");

        let later = run_at(&root, &Pass::var_tmp(false, written + day * 4, false));
        assert_eq!(later.removed, 1);
        assert!(modified_later.exists());
        assert!(!copied.exists());
    }

    #[test]
    fn recent_access_time_preserves_file_even_when_modification_is_old() {
        let fixture = Fixture::new();
        let root = fixture.root();
        fs::create_dir(&root).unwrap();
        let path = root.join("recent-access-old-modification");
        let now = SystemTime::now();
        stale_file(
            &path,
            now - Duration::from_hours(23),
            now - MAX_AGE - Duration::from_secs(5),
            b"recent by access time",
        );

        let outcome = run_at(&root, &Pass::tmp(false, now));

        assert!(path.exists());
        assert_eq!(outcome.removed, 0);
    }

    #[test]
    fn access_age_includes_the_24_hour_boundary_and_preserves_future_times() {
        let now = SystemTime::UNIX_EPOCH + Duration::from_secs(2_000_000);
        let stale = |latest| is_stale(now, latest, MAX_AGE);
        assert!(stale(now - MAX_AGE));
        assert!(stale(now - MAX_AGE - Duration::from_secs(1)));
        assert!(!stale(now - MAX_AGE + Duration::from_nanos(1)));
        assert!(!stale(now + Duration::from_secs(1)));
    }

    #[test]
    fn nested_stale_sibling_is_removed_while_recent_file_and_directories_are_preserved() {
        let fixture = Fixture::new();
        let root = fixture.root();
        let nested = root.join("nested/child");
        fs::create_dir_all(&nested).unwrap();
        let recent = nested.join("recent");
        let stale = nested.join("stale");
        let now = SystemTime::now();
        stale_file(
            &recent,
            now - Duration::from_secs(60),
            now - MAX_AGE - Duration::from_secs(10),
            b"keep",
        );
        stale_file(
            &stale,
            now - MAX_AGE - Duration::from_secs(10),
            now,
            b"remove",
        );

        let outcome = run_at(&root, &Pass::tmp(false, now));

        assert!(recent.exists());
        assert!(!stale.exists());
        assert!(nested.is_dir());
        assert!(root.join("nested").is_dir());
        assert_eq!(outcome.removed, 1);
    }

    #[test]
    fn old_empty_and_bottom_up_emptied_directories_are_removed_but_root_is_kept() {
        let fixture = Fixture::new();
        let root = fixture.root();
        let empty = root.join("already-empty");
        let parent = root.join("parent");
        let child = parent.join("child");
        fs::create_dir_all(&child).unwrap();
        fs::create_dir(&empty).unwrap();
        let now = SystemTime::now();
        stale_file(
            &child.join("stale"),
            now - MAX_AGE - Duration::from_secs(10),
            now,
            b"stale bytes",
        );
        let old = now - MAX_AGE - Duration::from_secs(30);
        set_times(&child, old, old);
        set_times(&parent, old, old);
        set_times(&empty, old, old);
        set_times(&root, old, old);

        let outcome = run_at(&root, &Pass::tmp(false, now));

        assert!(root.is_dir(), "the selected root must never be removed");
        assert!(!empty.exists());
        assert!(!parent.exists());
        assert_eq!(outcome.removed, 1);
        assert_eq!(outcome.freed_bytes(), block());
        assert_eq!(outcome.directory_candidates, 3);
        assert_eq!(outcome.directories_removed, 3);
    }

    #[test]
    fn directory_only_runs_report_counts_without_adding_file_bytes() {
        let fixture = Fixture::new();
        let dry_root = fixture.0.path().join("dry-root");
        let actual_root = fixture.root();
        let dry_directory = dry_root.join("empty");
        let actual_directory = actual_root.join("empty");
        fs::create_dir_all(&dry_directory).unwrap();
        fs::create_dir_all(&actual_directory).unwrap();
        let now = SystemTime::now();
        let old = now - MAX_AGE - Duration::from_secs(30);
        set_times(&dry_directory, old, old);
        set_times(&actual_directory, old, old);
        set_times(&dry_root, old, old);
        set_times(&actual_root, old, old);

        let dry_run = run_at(&dry_root, &Pass::tmp(true, now));
        let actual = run_at(&actual_root, &Pass::tmp(false, now));

        assert!(dry_directory.is_dir());
        assert_eq!(dry_run.candidates, 0);
        assert_eq!(dry_run.candidate_bytes(), 0);
        assert_eq!(dry_run.directory_candidates, 1);
        assert_eq!(dry_run.directories_removed, 0);
        assert!(actual_root.is_dir());
        assert!(!actual_directory.exists());
        assert_eq!(actual.removed, 0);
        assert_eq!(actual.freed_bytes(), 0);
        assert_eq!(actual.directories_removed, 1);
    }

    #[test]
    fn recent_directory_access_or_modification_preserves_empty_directory() {
        let fixture = Fixture::new();
        let root = fixture.root();
        fs::create_dir_all(&root).unwrap();
        let recent_access = root.join("recent-access");
        let recent_modification = root.join("recent-modification");
        let future_access = root.join("future-access");
        let future_modification = root.join("future-modification");
        let nested_parent = root.join("old-parent");
        let nested_recent = nested_parent.join("recent-empty-child");
        fs::create_dir(&recent_access).unwrap();
        fs::create_dir(&recent_modification).unwrap();
        fs::create_dir(&future_access).unwrap();
        fs::create_dir(&future_modification).unwrap();
        fs::create_dir_all(&nested_recent).unwrap();
        let now = SystemTime::now();
        let old = now - MAX_AGE - Duration::from_secs(30);
        set_times(&recent_access, now - Duration::from_secs(60), old);
        set_times(&recent_modification, old, now - Duration::from_secs(60));
        set_times(&future_access, now + Duration::from_secs(60), old);
        set_times(&future_modification, old, now + Duration::from_secs(60));
        set_times(&nested_recent, now - Duration::from_secs(60), old);
        set_times(&nested_parent, old, old);

        let outcome = run_at(&root, &Pass::tmp(false, now));

        assert!(recent_access.is_dir());
        assert!(recent_modification.is_dir());
        assert!(future_access.is_dir());
        assert!(future_modification.is_dir());
        assert!(nested_recent.is_dir());
        assert!(nested_parent.is_dir());
        assert_eq!(outcome.directories_removed, 0);
        assert_eq!(outcome.failures, 0);
    }

    #[test]
    fn recent_files_symlinks_and_sockets_keep_their_ancestor_directory() {
        let fixture = Fixture::new();
        let root = fixture.root();
        let directory = root.join("busy");
        fs::create_dir_all(&directory).unwrap();
        let now = SystemTime::now();
        let recent = directory.join("recent");
        stale_file(&recent, now - Duration::from_secs(60), now, b"keep");
        let target = fixture.0.path().join("symlink-target");
        fs::write(&target, b"outside").unwrap();
        let link = directory.join("link");
        symlink(&target, &link).unwrap();
        let socket = directory.join("socket");
        let _listener = UnixListener::bind(&socket).unwrap();
        let old = now - MAX_AGE - Duration::from_secs(30);
        set_times(&directory, old, old);

        let outcome = run_at(&root, &Pass::tmp(false, now));

        assert!(directory.is_dir());
        assert!(recent.is_file());
        assert!(fs::symlink_metadata(&link)
            .unwrap()
            .file_type()
            .is_symlink());
        assert!(socket.exists());
        assert_eq!(outcome.directories_removed, 0);
    }

    #[test]
    fn dry_run_includes_old_empty_and_virtually_emptied_directories_without_changes() {
        let fixture = Fixture::new();
        let root = fixture.root();
        let empty = root.join("empty");
        let parent = root.join("parent");
        let child = parent.join("child");
        fs::create_dir_all(&child).unwrap();
        fs::create_dir(&empty).unwrap();
        let stale = child.join("stale");
        let now = SystemTime::now();
        stale_file(
            &stale,
            now - MAX_AGE - Duration::from_secs(5),
            now,
            b"preview",
        );
        let old = now - MAX_AGE - Duration::from_secs(30);
        set_times(&child, old, old);
        set_times(&parent, old, old);
        set_times(&empty, old, old);
        set_times(&root, old, old);

        let outcome = run_at(&root, &Pass::tmp(true, now));

        assert!(root.is_dir());
        assert!(empty.is_dir());
        assert!(parent.is_dir());
        assert!(child.is_dir());
        assert!(stale.is_file());
        assert_eq!(outcome.candidates, 1);
        assert_eq!(outcome.candidate_bytes(), block());
        assert_eq!(outcome.freed_bytes(), 0);
        assert_eq!(outcome.directory_candidates, 3);
        assert_eq!(outcome.directories_removed, 0);
    }

    #[test]
    fn replaced_directory_is_not_removed_after_scan() {
        let fixture = Fixture::new();
        let root = fixture.root();
        let dry_directory = root.join("dry-candidate");
        let actual_directory = root.join("actual-candidate");
        fs::create_dir_all(&dry_directory).unwrap();
        fs::create_dir_all(&actual_directory).unwrap();
        let now = SystemTime::now();
        let old = now - MAX_AGE - Duration::from_secs(30);
        set_times(&dry_directory, old, old);
        set_times(&actual_directory, old, old);
        let mut outcome = ScanOutcome::default();
        let dry_frame = scanned_empty_directory(&dry_directory, now);
        let actual_frame = scanned_empty_directory(&actual_directory, now);
        let parent_handle = open_directory(CWD, &root).unwrap();

        fs::rename(&dry_directory, root.join("scanned-dry-directory")).unwrap();
        fs::create_dir(&dry_directory).unwrap();
        fs::rename(&actual_directory, root.join("scanned-actual-directory")).unwrap();
        fs::create_dir(&actual_directory).unwrap();

        assert!(!finish_directory(
            dry_frame,
            Some(&parent_handle),
            true,
            &mut outcome
        ));
        assert!(!finish_directory(
            actual_frame,
            Some(&parent_handle),
            false,
            &mut outcome
        ));
        assert!(dry_directory.is_dir());
        assert!(actual_directory.is_dir());
        assert_eq!(outcome.directory_candidates, 0);
        assert_eq!(outcome.directories_removed, 0);
    }

    #[test]
    fn contents_added_before_final_rmdir_are_preserved_without_failure() {
        let fixture = Fixture::new();
        let root = fixture.root();
        let directory = root.join("candidate");
        fs::create_dir_all(&directory).unwrap();
        let now = SystemTime::now();
        let old = now - MAX_AGE - Duration::from_secs(30);
        set_times(&directory, old, old);
        let mut outcome = ScanOutcome::default();
        let frame = scanned_empty_directory(&directory, now);
        let parent_handle = open_directory(CWD, &root).unwrap();
        let concurrent = directory.join("concurrent");
        fs::write(&concurrent, b"keep").unwrap();

        assert!(!finish_directory(
            frame,
            Some(&parent_handle),
            false,
            &mut outcome
        ));
        assert!(directory.is_dir());
        assert!(concurrent.is_file());
        assert_eq!(outcome.directories_removed, 0);
        assert_eq!(outcome.failures, 0);
    }

    #[test]
    fn dry_run_reports_candidates_without_changing_files_or_returning_freed_bytes() {
        let fixture = Fixture::new();
        let root = fixture.root();
        fs::create_dir(&root).unwrap();
        let path = root.join("candidate");
        let now = SystemTime::now();
        stale_file(
            &path,
            now - MAX_AGE - Duration::from_secs(5),
            now,
            b"preview",
        );

        let outcome = run_at(&root, &Pass::tmp(true, now));

        assert!(path.exists());
        assert_eq!(outcome.candidates, 1);
        assert_eq!(outcome.candidate_bytes(), block());
        assert_eq!(outcome.freed_bytes(), 0);
    }

    #[test]
    fn dry_run_counts_zero_size_candidate_even_with_zero_bytes() {
        let fixture = Fixture::new();
        let root = fixture.root();
        fs::create_dir(&root).unwrap();
        let path = root.join("empty");
        File::create(&path).unwrap();
        let now = SystemTime::now();
        set_times(&path, now - MAX_AGE - Duration::from_secs(1), now);

        let outcome = run_at(&root, &Pass::tmp(true, now));

        assert_eq!(outcome.candidates, 1);
        assert_eq!(outcome.candidate_bytes(), 0);
        assert!(path.exists());
    }

    #[test]
    fn symlinks_to_outside_files_and_directories_do_not_clean_their_targets() {
        let fixture = Fixture::new();
        let root = fixture.root();
        fs::create_dir(&root).unwrap();
        let outside_file = fixture.0.path().join("outside");
        let file_link = root.join("file-link");
        let outside_dir = fixture.0.path().join("outside-dir");
        let outside_nested_file = outside_dir.join("old");
        let directory_link = root.join("directory-link");
        let now = SystemTime::now();
        stale_file(
            &outside_file,
            now - MAX_AGE - Duration::from_secs(5),
            now,
            b"outside",
        );
        fs::create_dir(&outside_dir).unwrap();
        stale_file(
            &outside_nested_file,
            now - MAX_AGE - Duration::from_secs(5),
            now,
            b"outside directory",
        );
        symlink(&outside_file, &file_link).unwrap();
        symlink(&outside_dir, &directory_link).unwrap();

        run_at(&root, &Pass::tmp(false, now));

        assert!(file_link
            .symlink_metadata()
            .unwrap()
            .file_type()
            .is_symlink());
        assert!(directory_link
            .symlink_metadata()
            .unwrap()
            .file_type()
            .is_symlink());
        assert!(outside_file.exists());
        assert!(outside_nested_file.exists());
    }

    #[test]
    fn inspect_file_preserves_file_whose_access_time_changed_since_scan() {
        let fixture = Fixture::new();
        let path = fixture.0.path().join("accessed-after-scan");
        let now = SystemTime::now();
        stale_file(
            &path,
            now - MAX_AGE - Duration::from_secs(5),
            now,
            b"recently accessed",
        );
        let parent = open_directory(CWD, fixture.0.path()).unwrap();
        let name = OsStr::new("accessed-after-scan");
        let scanned = lstat_at(&parent, name).unwrap();
        set_times(&path, now - Duration::from_secs(60), now);
        let mut outcome = ScanOutcome::default();

        inspect_file(
            &parent,
            name,
            &path,
            &scanned,
            &Pass::tmp(false, now),
            &mut outcome,
        );

        assert!(path.exists());
        assert_eq!(outcome.removed, 0);
        assert_eq!(outcome.candidates, 0);
    }

    #[test]
    fn what_is_mounted_below_the_root_is_neither_entered_nor_removed() {
        let fixture = Fixture::new();
        let root = fixture.root();
        let now = SystemTime::now();
        let old = now - MAX_AGE * 2;
        fs::create_dir_all(root.join("mnt")).unwrap();
        stale_file(&root.join("mnt/theirs"), old, old, b"theirs");
        stale_file(&root.join("bound"), old, old, b"bound");
        stale_file(&root.join("own"), old, old, b"own");

        let mut pass = Pass::tmp(false, now);
        let real = fs::canonicalize(&root).unwrap();
        pass.mounts = Some(crate::test_support::projects::mount_table(&[
            (&real.join("mnt"), Some(true)),
            (&real.join("bound"), Some(true)),
        ]));
        let outcome = run_at(&root, &pass);

        assert_eq!(outcome.removed, 1);
        assert!(!root.join("own").exists());
        assert!(root.join("mnt/theirs").exists() && root.join("bound").exists());

        pass.mounts = None;
        stale_file(&root.join("own"), old, old, b"own");
        assert_eq!(run_at(&root, &pass).removed, 0);
        assert!(root.join("own").exists());
    }

    #[test]
    fn socket_is_preserved() {
        let fixture = Fixture::new();
        let root = fixture.root();
        fs::create_dir(&root).unwrap();
        let socket = root.join("socket");
        let _listener = UnixListener::bind(&socket).unwrap();

        run_at(&root, &Pass::tmp(false, SystemTime::now()));

        assert!(socket.exists());
    }

    #[test]
    fn symlink_root_is_refused_without_traversing_its_target() {
        let fixture = Fixture::new();
        let target = fixture.0.path().join("target");
        fs::create_dir(&target).unwrap();
        let outside = target.join("old");
        let now = SystemTime::now();
        stale_file(
            &outside,
            now - MAX_AGE - Duration::from_secs(5),
            now,
            b"safe",
        );
        let root = fixture.root();
        symlink(&target, &root).unwrap();

        let outcome = run_at(&root, &Pass::tmp(false, now));

        assert!(outside.exists());
        assert_eq!(outcome.removed, 0);
        assert_eq!(outcome.failures, 1);
    }

    #[test]
    fn many_sibling_directories_fit_under_a_low_file_descriptor_limit() {
        if let Some(root) = std::env::var_os(LOW_FD_ROOT_ENV) {
            let root = PathBuf::from(root);
            let now = SystemTime::now();
            let expected_nested = SIBLING_COUNT.div_ceil(NESTED_EVERY);
            let expected_candidates = (SIBLING_COUNT + expected_nested) as u64;
            let expected_bytes = expected_candidates * block();

            let dry_run = run_at(&root, &Pass::tmp(true, now));
            assert_eq!(dry_run.failures, 0, "dry run reported scan failures");
            assert_eq!(dry_run.candidates, expected_candidates);
            assert_eq!(dry_run.candidate_bytes(), expected_bytes);
            assert_eq!(dry_run.freed_bytes(), 0);
            assert!(root.join("sibling-000/recent").is_file());
            for index in 0..SIBLING_COUNT {
                let sibling = root.join(format!("sibling-{index:03}"));
                assert!(sibling.join("stale").is_file());
                if index % NESTED_EVERY == 0 {
                    assert!(sibling.join("nested/stale").is_file());
                }
            }

            let actual = run_at(&root, &Pass::tmp(false, now));
            assert_eq!(actual.failures, 0, "real run reported scan failures");
            assert_eq!(actual.candidates, expected_candidates);
            assert_eq!(actual.candidate_bytes(), expected_bytes);
            assert_eq!(actual.removed, expected_candidates);
            assert_eq!(actual.freed_bytes(), expected_bytes);
            assert!(root.join("sibling-000/recent").is_file());
            for index in 0..SIBLING_COUNT {
                let sibling = root.join(format!("sibling-{index:03}"));
                assert!(!sibling.join("stale").exists());
                assert!(sibling.is_dir());
                if index % NESTED_EVERY == 0 {
                    assert!(!sibling.join("nested/stale").exists());
                    assert!(sibling.join("nested").is_dir());
                }
            }
            return;
        }

        let fixture = Fixture::new();
        let root = fixture.root();
        fs::create_dir(&root).unwrap();
        let stale_access = SystemTime::now() - MAX_AGE - Duration::from_secs(60);
        let modified = SystemTime::now();
        for index in 0..SIBLING_COUNT {
            let sibling = root.join(format!("sibling-{index:03}"));
            fs::create_dir(&sibling).unwrap();
            stale_file(&sibling.join("stale"), stale_access, modified, b"stale");
            if index % NESTED_EVERY == 0 {
                let nested = sibling.join("nested");
                fs::create_dir(&nested).unwrap();
                stale_file(
                    &nested.join("stale"),
                    stale_access,
                    modified,
                    b"nested-stale",
                );
            }
        }
        let recent = root.join("sibling-000/recent");
        stale_file(
            &recent,
            modified - Duration::from_secs(60),
            modified,
            b"recent",
        );

        let output = Command::new("sh")
            .arg("-c")
            .arg("ulimit -n 64 || exit; exec \"$@\"")
            .arg("sh")
            .arg(std::env::current_exe().unwrap())
            .arg("--exact")
            .arg("tmp::tests::many_sibling_directories_fit_under_a_low_file_descriptor_limit")
            .arg("--nocapture")
            .env(LOW_FD_ROOT_ENV, &root)
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "low-file-descriptor child failed (status {}):\n{}\n{}",
            output.status,
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
    }
}
