use std::ffi::{OsStr, OsString};
use std::fs::{self, File, OpenOptions};
use std::io;
use std::os::fd::AsRawFd;
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::{MetadataExt, OpenOptionsExt};
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime};

use crate::utils;

const MAX_AGE: Duration = Duration::from_secs(24 * 60 * 60);

/// Remove stale regular files and inactive empty directories in `/tmp`, plus
/// orphaned temporary files in the home directory.
/// Returns bytes freed (zero for a dry run).
pub fn run(dry_run: bool) -> u64 {
    let now = SystemTime::now();
    let mut freed = run_at(Path::new("/tmp"), dry_run, now).freed_bytes;
    if let Some(home) = utils::home_dir() {
        freed = freed.saturating_add(clean_home_tempfiles(Path::new(&home), dry_run, now));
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

fn clean_home_tempfiles(home: &Path, dry_run: bool, now: SystemTime) -> u64 {
    let (Ok(home_metadata), Ok(entries)) = (fs::symlink_metadata(home), fs::read_dir(home)) else {
        return 0;
    };
    let mut outcome = ScanOutcome::default();
    for entry in entries.flatten() {
        if !is_orphan_tempfile_name(&entry.file_name()) {
            continue;
        }
        let path = entry.path();
        let Ok(metadata) = fs::symlink_metadata(&path) else {
            continue;
        };
        // A file still being written has a recent modification time even when
        // nothing has read it.
        if !metadata.is_file()
            || metadata.uid() != home_metadata.uid()
            || !metadata
                .modified()
                .is_ok_and(|modified| is_stale(modified, now))
        {
            continue;
        }
        inspect_file(&path, &path, &metadata, dry_run, now, &mut outcome);
    }

    if dry_run && outcome.candidates > 0 {
        utils::success(&format!(
            "[DRY RUN] Would remove {} orphaned temporary file(s) from {}, freeing {}",
            outcome.candidates,
            home.display(),
            utils::format_size(outcome.candidate_bytes)
        ));
    } else if outcome.removed > 0 {
        utils::success(&format!(
            "Removed {} orphaned temporary file(s) from {}, freed {}",
            outcome.removed,
            home.display(),
            utils::format_size(outcome.freed_bytes)
        ));
    }
    outcome.freed_bytes
}

/// Parameterized root and command time keep traversal behavior testable without
/// ever running cleanup against the machine's real `/tmp` in tests.
fn run_at(root: &Path, dry_run: bool, now: SystemTime) -> ScanOutcome {
    utils::section("Temporary Files");
    utils::info(&format!(
        "Scanning {} for files not accessed in 24 hours and inactive empty directories...",
        root.display()
    ));

    let mut outcome = ScanOutcome::default();
    scan_tree(root, dry_run, now, &mut outcome);

    if dry_run {
        if outcome.candidates > 0 || outcome.directory_candidates > 0 {
            utils::success(&format!(
                "[DRY RUN] Would remove {} file(s) and {} empty directories, freeing {}",
                outcome.candidates,
                outcome.directory_candidates,
                utils::format_size(outcome.candidate_bytes)
            ));
        } else if outcome.failures == 0 {
            utils::success("No stale files or empty directories found");
        }
    } else if outcome.removed > 0 || outcome.directories_removed > 0 {
        utils::success(&format!(
            "Removed {} stale file(s) and {} empty directories, freed {}",
            outcome.removed,
            outcome.directories_removed,
            utils::format_size(outcome.freed_bytes)
        ));
    } else if outcome.failures == 0 {
        utils::success("No stale files or empty directories found");
    }

    outcome
}

#[derive(Default)]
struct ScanOutcome {
    candidates: u64,
    candidate_bytes: u64,
    removed: u64,
    freed_bytes: u64,
    directory_candidates: u64,
    directories_removed: u64,
    failures: u64,
}

struct DirectoryFrame {
    handle: File,
    display_path: PathBuf,
    name_in_parent: Option<OsString>,
    scanned_metadata: fs::Metadata,
    inactive: bool,
    would_be_empty: bool,
    entries: fs::ReadDir,
}

fn scan_tree(root: &Path, dry_run: bool, now: SystemTime, outcome: &mut ScanOutcome) {
    let root_metadata = match fs::symlink_metadata(root) {
        Ok(metadata) => metadata,
        Err(error) => {
            report_io_failure(outcome, root, "cannot inspect /tmp", &error);
            return;
        }
    };
    if !root_metadata.is_dir() {
        report_issue(
            outcome,
            format!("{} is not a real directory; skipped", root.display()),
        );
        return;
    }

    let root_handle = match open_directory(root) {
        Ok(handle) => handle,
        Err(error) => {
            report_io_failure(outcome, root, "cannot open /tmp", &error);
            return;
        }
    };
    let opened_root_metadata = match root_handle.metadata() {
        Ok(metadata) => metadata,
        Err(error) => {
            report_io_failure(outcome, root, "cannot verify /tmp", &error);
            return;
        }
    };
    if !same_directory(&root_metadata, &opened_root_metadata) {
        report_issue(
            outcome,
            format!("{} changed while opening; skipped", root.display()),
        );
        return;
    }

    let root_device = opened_root_metadata.dev();
    let root_entries = match fs::read_dir(fd_path(&root_handle)) {
        Ok(entries) => entries,
        Err(error) => {
            report_io_failure(outcome, root, "cannot read directory", &error);
            return;
        }
    };
    let mut directories = vec![DirectoryFrame {
        handle: root_handle,
        display_path: root.to_path_buf(),
        name_in_parent: None,
        scanned_metadata: root_metadata,
        inactive: false,
        would_be_empty: true,
        entries: root_entries,
    }];

    // DFS drops completed frames before opening siblings; only active ancestors retain handles.
    while let Some(frame) = directories.last_mut() {
        let Some(entry) = frame.entries.next() else {
            if let Some(completed) = directories.pop() {
                let parent_handle = directories.last().map(|parent| &parent.handle);
                let absent = finish_directory(completed, parent_handle, dry_run, outcome);
                if let Some(parent) = directories.last_mut() {
                    parent.would_be_empty &= absent;
                }
            }
            continue;
        };
        let parent_path = frame.display_path.clone();
        let anchored_parent = fd_path(&frame.handle);
        let entry = match entry {
            Ok(entry) => entry,
            Err(error) => {
                report_io_failure(outcome, &parent_path, "cannot read directory entry", &error);
                frame.would_be_empty = false;
                continue;
            }
        };

        let name = entry.file_name();
        let path = anchored_parent.join(&name);
        let display_path = parent_path.join(&name);
        let metadata = match fs::symlink_metadata(&path) {
            Ok(metadata) => metadata,
            Err(error) if error.kind() == io::ErrorKind::NotFound => continue,
            Err(error) => {
                report_io_failure(outcome, &display_path, "cannot inspect entry", &error);
                frame.would_be_empty = false;
                continue;
            }
        };

        if metadata.is_dir() {
            if metadata.dev() != root_device {
                frame.would_be_empty = false;
                continue;
            }
            match open_directory(&path) {
                Ok(handle) => match handle.metadata() {
                    Ok(opened_metadata) if same_directory(&metadata, &opened_metadata) => {
                        let inactive =
                            directory_is_inactive(&metadata, &display_path, now, outcome);
                        match fs::read_dir(fd_path(&handle)) {
                            Ok(entries) => directories.push(DirectoryFrame {
                                handle,
                                display_path,
                                name_in_parent: Some(name),
                                scanned_metadata: metadata,
                                inactive,
                                would_be_empty: true,
                                entries,
                            }),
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
                            format!("{} changed while opening; skipped", display_path.display()),
                        );
                        frame.would_be_empty = false;
                    }
                    Err(error) => {
                        report_io_failure(
                            outcome,
                            &display_path,
                            "cannot verify directory",
                            &error,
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
        } else if metadata.is_file() && metadata.dev() == root_device {
            let absent = inspect_file(&path, &display_path, &metadata, dry_run, now, outcome);
            frame.would_be_empty &= absent;
        } else {
            frame.would_be_empty = false;
        }
    }
}

fn finish_directory(
    directory: DirectoryFrame,
    parent_handle: Option<&File>,
    dry_run: bool,
    outcome: &mut ScanOutcome,
) -> bool {
    let Some(name) = directory.name_in_parent.as_ref() else {
        return false;
    };
    if !directory.inactive || !directory.would_be_empty {
        return false;
    }
    let Some(parent_handle) = parent_handle else {
        return false;
    };

    let anchored_path = fd_path(parent_handle).join(name);
    let current = match fs::symlink_metadata(&anchored_path) {
        Ok(metadata) => metadata,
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
    if !same_directory(&directory.scanned_metadata, &current) {
        return false;
    }

    outcome.directory_candidates += 1;
    if dry_run {
        utils::detail(&format!(
            "Would remove empty directory {}",
            directory.display_path.display()
        ));
        return true;
    }

    match fs::remove_dir(&anchored_path) {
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

fn directory_is_inactive(
    metadata: &fs::Metadata,
    display_path: &Path,
    now: SystemTime,
    outcome: &mut ScanOutcome,
) -> bool {
    let accessed = match metadata.accessed() {
        Ok(accessed) => Some(accessed),
        Err(error) => {
            report_io_failure(
                outcome,
                display_path,
                "cannot read directory access time; preserved",
                &error,
            );
            None
        }
    };
    let modified = match metadata.modified() {
        Ok(modified) => Some(modified),
        Err(error) => {
            report_io_failure(
                outcome,
                display_path,
                "cannot read directory modification time; preserved",
                &error,
            );
            None
        }
    };
    accessed.is_some_and(|time| is_stale(time, now))
        && modified.is_some_and(|time| is_stale(time, now))
}

fn inspect_file(
    anchored_path: &Path,
    display_path: &Path,
    scanned_metadata: &fs::Metadata,
    dry_run: bool,
    now: SystemTime,
    outcome: &mut ScanOutcome,
) -> bool {
    let scanned_accessed = match scanned_metadata.accessed() {
        Ok(accessed) if is_stale(accessed, now) => accessed,
        Ok(_) => return false,
        Err(error) => {
            report_io_failure(
                outcome,
                display_path,
                "cannot read access time; preserved",
                &error,
            );
            return false;
        }
    };

    if dry_run {
        outcome.candidates += 1;
        outcome.candidate_bytes = outcome
            .candidate_bytes
            .saturating_add(scanned_metadata.len());
        return true;
    }

    let current = match fs::symlink_metadata(anchored_path) {
        Ok(metadata) => metadata,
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
    if !same_file(scanned_metadata, &current) {
        return false;
    }
    let current_accessed = match current.accessed() {
        Ok(accessed) => accessed,
        Err(error) => {
            report_io_failure(
                outcome,
                display_path,
                "cannot recheck access time; preserved",
                &error,
            );
            return false;
        }
    };
    if current_accessed != scanned_accessed || !is_stale(current_accessed, now) {
        return false;
    }

    outcome.candidates += 1;
    outcome.candidate_bytes = outcome.candidate_bytes.saturating_add(current.len());
    match fs::remove_file(anchored_path) {
        Ok(()) => {
            outcome.removed += 1;
            outcome.freed_bytes = outcome.freed_bytes.saturating_add(current.len());
            true
        }
        Err(error) if error.kind() == io::ErrorKind::NotFound => true,
        Err(error) => {
            report_io_failure(outcome, display_path, "cannot remove file", &error);
            false
        }
    }
}

fn is_stale(accessed: SystemTime, now: SystemTime) -> bool {
    now.duration_since(accessed).is_ok_and(|age| age >= MAX_AGE)
}

fn same_file(expected: &fs::Metadata, actual: &fs::Metadata) -> bool {
    expected.is_file()
        && actual.is_file()
        && expected.dev() == actual.dev()
        && expected.ino() == actual.ino()
}

fn same_directory(expected: &fs::Metadata, actual: &fs::Metadata) -> bool {
    expected.is_dir()
        && actual.is_dir()
        && expected.dev() == actual.dev()
        && expected.ino() == actual.ino()
}

fn fd_path(directory: &File) -> PathBuf {
    PathBuf::from(format!("/proc/self/fd/{}", directory.as_raw_fd()))
}

fn open_directory(path: &Path) -> io::Result<File> {
    // Linux O_DIRECTORY prevents a raced replacement with a FIFO from blocking
    // the cleaner; O_NOFOLLOW rejects symlink substitutions at the leaf.
    const O_DIRECTORY: i32 = 0o200000;
    const O_NOFOLLOW: i32 = 0o400000;
    OpenOptions::new()
        .read(true)
        .custom_flags(O_DIRECTORY | O_NOFOLLOW)
        .open(path)
}

fn report_io_failure(outcome: &mut ScanOutcome, path: &Path, action: &str, error: &io::Error) {
    report_issue(outcome, format!("{}: {action}: {error}", path.display()));
}

fn report_issue(outcome: &mut ScanOutcome, message: String) {
    outcome.failures += 1;
    utils::warning(&message);
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::symlink;
    use std::os::unix::net::UnixListener;
    use std::process::Command;
    use std::sync::atomic::{AtomicU64, Ordering};

    static NEXT_FIXTURE: AtomicU64 = AtomicU64::new(0);
    const LOW_FD_ROOT_ENV: &str = "OXICLEAN_TMP_LOW_FD_ROOT";
    const SIBLING_COUNT: usize = 256;
    const NESTED_EVERY: usize = 8;
    const STALE_FILE_BYTES: u64 = 5;
    const NESTED_FILE_BYTES: u64 = 12;

    struct Fixture(PathBuf);

    impl Fixture {
        fn new() -> Self {
            let base = PathBuf::from("/tmp/opencode");
            fs::create_dir_all(&base).unwrap();
            let id = NEXT_FIXTURE.fetch_add(1, Ordering::Relaxed);
            let path = base.join(format!("oxiclean_tmp_{}_{}", std::process::id(), id));
            let _ = fs::remove_dir_all(&path);
            fs::create_dir_all(&path).unwrap();
            Self(path)
        }

        fn root(&self) -> PathBuf {
            self.0.join("root")
        }
    }

    impl Drop for Fixture {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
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

    fn scanned_empty_directory(
        path: &Path,
        now: SystemTime,
        outcome: &mut ScanOutcome,
    ) -> DirectoryFrame {
        let metadata = fs::symlink_metadata(path).unwrap();
        let inactive = directory_is_inactive(&metadata, path, now, outcome);
        let handle = open_directory(path).unwrap();
        let entries = fs::read_dir(fd_path(&handle)).unwrap();
        DirectoryFrame {
            handle,
            display_path: path.to_path_buf(),
            name_in_parent: Some(path.file_name().unwrap().to_os_string()),
            scanned_metadata: metadata,
            inactive,
            would_be_empty: true,
            entries,
        }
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

        assert_eq!(clean_home_tempfiles(&home, true, now), 0);
        assert!(home.join(".tmpAb12Cd").exists());
        assert_eq!(clean_home_tempfiles(&home, false, now), 6);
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
        let size = b"stale by access time".len() as u64;
        stale_file(
            &path,
            now - MAX_AGE - Duration::from_secs(5),
            now - Duration::from_secs(1),
            b"stale by access time",
        );

        let outcome = run_at(&root, false, now);

        assert!(!path.exists());
        assert_eq!(outcome.removed, 1);
        assert_eq!(outcome.freed_bytes, size);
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
            now - Duration::from_secs(23 * 60 * 60),
            now - MAX_AGE - Duration::from_secs(5),
            b"recent by access time",
        );

        let outcome = run_at(&root, false, now);

        assert!(path.exists());
        assert_eq!(outcome.removed, 0);
    }

    #[test]
    fn access_age_includes_the_24_hour_boundary_and_preserves_future_times() {
        let now = SystemTime::UNIX_EPOCH + Duration::from_secs(2_000_000);
        assert!(is_stale(now - MAX_AGE, now));
        assert!(is_stale(now - MAX_AGE - Duration::from_secs(1), now));
        assert!(!is_stale(now - MAX_AGE + Duration::from_nanos(1), now));
        assert!(!is_stale(now + Duration::from_secs(1), now));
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

        let outcome = run_at(&root, false, now);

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

        let outcome = run_at(&root, false, now);

        assert!(root.is_dir(), "the selected root must never be removed");
        assert!(!empty.exists());
        assert!(!parent.exists());
        assert_eq!(outcome.removed, 1);
        assert_eq!(outcome.freed_bytes, b"stale bytes".len() as u64);
        assert_eq!(outcome.directory_candidates, 3);
        assert_eq!(outcome.directories_removed, 3);
    }

    #[test]
    fn directory_only_runs_report_counts_without_adding_file_bytes() {
        let fixture = Fixture::new();
        let dry_root = fixture.0.join("dry-root");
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

        let dry_run = run_at(&dry_root, true, now);
        let actual = run_at(&actual_root, false, now);

        assert!(dry_directory.is_dir());
        assert_eq!(dry_run.candidates, 0);
        assert_eq!(dry_run.candidate_bytes, 0);
        assert_eq!(dry_run.directory_candidates, 1);
        assert_eq!(dry_run.directories_removed, 0);
        assert!(actual_root.is_dir());
        assert!(!actual_directory.exists());
        assert_eq!(actual.removed, 0);
        assert_eq!(actual.freed_bytes, 0);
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

        let outcome = run_at(&root, false, now);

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
        let target = fixture.0.join("symlink-target");
        fs::write(&target, b"outside").unwrap();
        let link = directory.join("link");
        symlink(&target, &link).unwrap();
        let socket = directory.join("socket");
        let _listener = UnixListener::bind(&socket).unwrap();
        let old = now - MAX_AGE - Duration::from_secs(30);
        set_times(&directory, old, old);

        let outcome = run_at(&root, false, now);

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

        let outcome = run_at(&root, true, now);

        assert!(root.is_dir());
        assert!(empty.is_dir());
        assert!(parent.is_dir());
        assert!(child.is_dir());
        assert!(stale.is_file());
        assert_eq!(outcome.candidates, 1);
        assert_eq!(outcome.candidate_bytes, b"preview".len() as u64);
        assert_eq!(outcome.freed_bytes, 0);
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
        let dry_frame = scanned_empty_directory(&dry_directory, now, &mut outcome);
        let actual_frame = scanned_empty_directory(&actual_directory, now, &mut outcome);
        let parent_handle = open_directory(&root).unwrap();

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
        let frame = scanned_empty_directory(&directory, now, &mut outcome);
        let parent_handle = open_directory(&root).unwrap();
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

        let outcome = run_at(&root, true, now);

        assert!(path.exists());
        assert_eq!(outcome.candidates, 1);
        assert_eq!(outcome.candidate_bytes, b"preview".len() as u64);
        assert_eq!(outcome.freed_bytes, 0);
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

        let outcome = run_at(&root, true, now);

        assert_eq!(outcome.candidates, 1);
        assert_eq!(outcome.candidate_bytes, 0);
        assert!(path.exists());
    }

    #[test]
    fn symlinks_to_outside_files_and_directories_do_not_clean_their_targets() {
        let fixture = Fixture::new();
        let root = fixture.root();
        fs::create_dir(&root).unwrap();
        let outside_file = fixture.0.join("outside");
        let file_link = root.join("file-link");
        let outside_dir = fixture.0.join("outside-dir");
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

        run_at(&root, false, now);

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
        let path = fixture.0.join("accessed-after-scan");
        let now = SystemTime::now();
        stale_file(
            &path,
            now - MAX_AGE - Duration::from_secs(5),
            now,
            b"recently accessed",
        );
        let scanned_metadata = fs::symlink_metadata(&path).unwrap();
        set_times(&path, now - Duration::from_secs(60), now);
        let mut outcome = ScanOutcome::default();

        inspect_file(&path, &path, &scanned_metadata, false, now, &mut outcome);

        assert!(path.exists());
        assert_eq!(outcome.removed, 0);
        assert_eq!(outcome.candidates, 0);
    }

    #[test]
    fn socket_is_preserved() {
        let fixture = Fixture::new();
        let root = fixture.root();
        fs::create_dir(&root).unwrap();
        let socket = root.join("socket");
        let _listener = UnixListener::bind(&socket).unwrap();

        run_at(&root, false, SystemTime::now());

        assert!(socket.exists());
    }

    #[test]
    fn symlink_root_is_refused_without_traversing_its_target() {
        let fixture = Fixture::new();
        let target = fixture.0.join("target");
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

        let outcome = run_at(&root, false, now);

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
            let expected_bytes = SIBLING_COUNT as u64 * STALE_FILE_BYTES
                + expected_nested as u64 * NESTED_FILE_BYTES;

            let dry_run = run_at(&root, true, now);
            assert_eq!(dry_run.failures, 0, "dry run reported scan failures");
            assert_eq!(dry_run.candidates, expected_candidates);
            assert_eq!(dry_run.candidate_bytes, expected_bytes);
            assert_eq!(dry_run.freed_bytes, 0);
            assert!(root.join("sibling-000/recent").is_file());
            for index in 0..SIBLING_COUNT {
                let sibling = root.join(format!("sibling-{index:03}"));
                assert!(sibling.join("stale").is_file());
                if index % NESTED_EVERY == 0 {
                    assert!(sibling.join("nested/stale").is_file());
                }
            }

            let actual = run_at(&root, false, now);
            assert_eq!(actual.failures, 0, "real run reported scan failures");
            assert_eq!(actual.candidates, expected_candidates);
            assert_eq!(actual.candidate_bytes, expected_bytes);
            assert_eq!(actual.removed, expected_candidates);
            assert_eq!(actual.freed_bytes, expected_bytes);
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
