//! Measured directory removal and the file-identity type used to detect that a
//! path was swapped between scanning and acting on it.

use std::collections::{BTreeSet, HashMap};
use std::ffi::OsStr;
use std::fs::{self, Metadata};
use std::io;
use std::os::unix::fs::{MetadataExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime};

use rustix::fs::{FileType, Stat};

use crate::mounts::MountTable;
use crate::{output, roots};

/// Whether something last touched at `latest` is at least `threshold` old at
/// `now`. A timestamp in the future is never stale.
pub(crate) fn is_stale(now: SystemTime, latest: SystemTime, threshold: Duration) -> bool {
    now.duration_since(latest).is_ok_and(|age| age >= threshold)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum FileKind {
    Directory,
    Symlink,
    File,
    Other,
}

/// What a path pointed at when it was inspected: kind plus device/inode, taken
/// without following symlinks. Two identities are equal only if the path still
/// names the same filesystem object.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct FileIdentity {
    kind: FileKind,
    device: u64,
    inode: u64,
}

impl FileIdentity {
    pub(crate) fn from_metadata(metadata: &Metadata) -> Self {
        let kind = if metadata.file_type().is_symlink() {
            FileKind::Symlink
        } else if metadata.is_dir() {
            FileKind::Directory
        } else if metadata.is_file() {
            FileKind::File
        } else {
            FileKind::Other
        };
        Self {
            kind,
            device: metadata.dev(),
            inode: metadata.ino(),
        }
    }

    /// The same, from an `fstatat`-style result.
    pub(crate) fn from_stat(stat: &Stat) -> Self {
        let kind = match FileType::from_raw_mode(stat.st_mode) {
            FileType::Symlink => FileKind::Symlink,
            FileType::Directory => FileKind::Directory,
            FileType::RegularFile => FileKind::File,
            _ => FileKind::Other,
        };
        Self {
            kind,
            device: stat.st_dev,
            inode: stat.st_ino,
        }
    }

    /// Whether `current` is this same object, and it is a regular file.
    pub(crate) fn is_same_file(&self, current: &Self) -> bool {
        self.kind == FileKind::File && self == current
    }

    /// Whether `current` is this same object, and it is a directory.
    pub(crate) fn is_same_directory(&self, current: &Self) -> bool {
        self.kind == FileKind::Directory && self == current
    }

    /// Whether `path` still names this object. An unreadable path does not.
    pub(crate) fn is_at(&self, path: &Path) -> bool {
        fs::symlink_metadata(path).is_ok_and(|metadata| Self::from_metadata(&metadata) == *self)
    }
}

/// A [`FileIdentity`] plus the fields that change when the object is modified
/// or re-owned: any difference between two stamps means the object was touched.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct FileStamp {
    identity: FileIdentity,
    ctime: i64,
    ctime_nsec: i64,
    mode: u32,
    uid: u32,
}

impl From<&Metadata> for FileStamp {
    fn from(metadata: &Metadata) -> Self {
        Self {
            identity: FileIdentity::from_metadata(metadata),
            ctime: metadata.ctime(),
            ctime_nsec: metadata.ctime_nsec(),
            mode: metadata.mode(),
            uid: metadata.uid(),
        }
    }
}

/// Whether an entry is the caller's to remove, as far as who owns it goes.
type Ours = fn(&Path, &Metadata) -> bool;

/// Root removes what it can reach, whoever owns it.
fn owned_by_caller(_path: &Path, metadata: &Metadata) -> bool {
    let me = roots::effective_uid();
    me == 0 || metadata.uid() == me
}

/// Another user's directory that only they can write to (a program run with
/// `sudo` leaves these in a user's cache): nothing in it is ours to free.
fn is_closed_to_us(metadata: &Metadata, path: &Path, ours: Ours) -> bool {
    metadata.is_dir() && !ours(path, metadata) && metadata.mode() & 0o022 == 0
}

/// [`is_closed_to_us`] with something in it: removing it can only fail. An
/// empty one goes like any other entry.
fn is_shut_to_us(metadata: &Metadata, path: &Path, ours: Ours) -> bool {
    is_closed_to_us(metadata, path, ours)
        && fs::read_dir(path).map_or(true, |mut entries| entries.next().is_some())
}

/// Name, under `--verbose`, what was left because another user owns it. No flag
/// would change that, so it is not worth a line on every run.
fn mention_foreign(paths: &mut [PathBuf]) {
    if !output::is_verbose() {
        return;
    }
    paths.sort();
    for path in paths {
        output::info(&format!(
            "Kept {}: it belongs to another user",
            path.display()
        ));
    }
}

/// What removing a set of files frees: the blocks their filesystem gave them
/// (`st_blocks`, always 512-byte units), not their length. A file with more than
/// one name frees nothing until the last goes, so it counts once, and only when
/// every name is added. Directories are never added.
#[derive(Default)]
pub(crate) struct Footprint {
    /// Files with a single name.
    whole: u64,
    /// Files with several, by device and inode.
    shared: HashMap<(u64, u64), Shared>,
}

struct Shared {
    bytes: u64,
    /// Names the filesystem says the file has, and names added so far.
    links: u64,
    seen: u64,
}

impl Footprint {
    pub(crate) fn add(&mut self, metadata: &Metadata) {
        self.add_file(
            (metadata.dev(), metadata.ino()),
            metadata.nlink(),
            metadata.blocks(),
        );
    }

    // The width and signedness of these fields differ by architecture.
    #[expect(clippy::unnecessary_cast, clippy::cast_sign_loss)]
    pub(crate) fn add_stat(&mut self, stat: &Stat) {
        self.add_file(
            (stat.st_dev, stat.st_ino),
            stat.st_nlink as u64,
            stat.st_blocks as u64,
        );
    }

    fn add_file(&mut self, id: (u64, u64), links: u64, blocks: u64) {
        let bytes = blocks.saturating_mul(512);
        if links <= 1 {
            self.whole = self.whole.saturating_add(bytes);
            return;
        }
        let file = self.shared.entry(id).or_insert(Shared {
            bytes,
            links,
            seen: 0,
        });
        file.seen += 1;
    }

    pub(crate) fn total(&self) -> u64 {
        self.shared
            .values()
            .filter(|file| file.seen >= file.links)
            .fold(self.whole, |total, file| total.saturating_add(file.bytes))
    }
}

/// [`Footprint`] of the one directory entry `metadata` describes.
fn footprint_of(metadata: &Metadata) -> u64 {
    let mut footprint = Footprint::default();
    footprint.add(metadata);
    footprint.total()
}

struct TreeUsage {
    bytes: u64,
    /// The latest modification of anything in the tree.
    modified: SystemTime,
}

/// The mount points below `root`. They are not part of it: they are neither
/// counted nor entered.
fn mounted_below(mounts: Option<&MountTable>, root: &Path) -> Vec<PathBuf> {
    mounts.map_or_else(Vec::new, |mounts| mounts.mount_points_below(root))
}

/// Measure the tree below the directory `root`, leaving out the mounts `apart`
/// and the directories closed to us according to `ours`. A symlink counts as
/// itself and is never followed, so the figure matches what removing the tree
/// frees (see [`Footprint`]). With `lenient`, unreadable directories and entries are skipped
/// instead of failing the walk. Iterative so a deep tree cannot overflow the
/// stack.
fn tree_usage(root: &Path, lenient: bool, apart: &[PathBuf], ours: Ours) -> io::Result<TreeUsage> {
    let mut usage = TreeUsage {
        bytes: 0,
        modified: SystemTime::UNIX_EPOCH,
    };
    let mut footprint = Footprint::default();
    let mut stack = vec![root.to_path_buf()];
    while let Some(dir) = stack.pop() {
        let Some(entries) = tolerate(fs::read_dir(&dir), lenient)? else {
            continue;
        };
        for entry in entries {
            let Some(entry) = tolerate(entry, lenient)? else {
                continue;
            };
            if !apart.is_empty() && apart.contains(&entry.path()) {
                continue;
            }
            // `DirEntry::metadata` is an lstat: it describes a link, never its
            // target, and reuses the type the directory read already produced
            // instead of re-statting the path (this walks `~/.cache`).
            let Some(metadata) = tolerate(entry.metadata(), lenient)? else {
                continue;
            };
            if is_closed_to_us(&metadata, &entry.path(), ours) {
                continue;
            }
            usage.modified = usage.modified.max(metadata.modified()?);
            if metadata.is_dir() {
                stack.push(entry.path());
            } else {
                footprint.add(&metadata);
            }
        }
    }
    usage.bytes = footprint.total();
    Ok(usage)
}

fn tolerate<T>(result: io::Result<T>, lenient: bool) -> io::Result<Option<T>> {
    match result {
        Ok(value) => Ok(Some(value)),
        Err(_) if lenient => Ok(None),
        Err(error) => Err(error),
    }
}

/// What removing `path` frees on disk: the tree below a directory (see
/// [`tree_usage`]), else the file or link itself. Unreadable entries count as 0,
/// and so does what is mounted inside the tree.
pub(crate) fn dir_size(path: &Path) -> u64 {
    match fs::symlink_metadata(path) {
        Ok(metadata) if metadata.is_dir() => {
            let apart = mounted_below(MountTable::load().as_ref(), path);
            // Everything counts: what measures with this includes root's removals.
            tree_usage(path, true, &apart, |_, _| true).map_or(0, |usage| usage.bytes)
        }
        Ok(metadata) => footprint_of(&metadata),
        Err(_) => 0,
    }
}

/// Remove a file, a link or a tree, around the mounts `apart`. A tree with
/// read-only directories (Go's module cache) is given owner access and tried
/// once more. Returns what was left because another user owns it.
fn remove_entry(
    path: &Path,
    is_dir: bool,
    apart: &[PathBuf],
    ours: Ours,
) -> io::Result<Vec<PathBuf>> {
    let mut result = remove_once(path, is_dir, apart);
    if is_dir && matches!(&result, Err(error) if error.kind() == io::ErrorKind::PermissionDenied) {
        make_dirs_accessible(path, apart);
        result = remove_once(path, is_dir, apart);
    }
    match result {
        Ok(()) => Ok(Vec::new()),
        Err(error) if error.kind() == io::ErrorKind::PermissionDenied => {
            left_to_others(path, is_dir, apart, ours, error)
        }
        Err(error) => Err(error),
    }
}

/// What to make of a refusal: another user's entry stays without being a
/// failure, and in a tree of ours everything but theirs still goes. `refusal`
/// is returned when it is not about another user's files.
fn left_to_others(
    path: &Path,
    is_dir: bool,
    apart: &[PathBuf],
    ours: Ours,
    refusal: io::Error,
) -> io::Result<Vec<PathBuf>> {
    let metadata = match fs::symlink_metadata(path) {
        Ok(metadata) => metadata,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(_) => return Err(refusal),
    };
    if !ours(path, &metadata) {
        return Ok(vec![path.to_path_buf()]);
    }
    if !is_dir {
        return Err(refusal);
    }
    let Ok(entries) = fs::read_dir(path) else {
        return Err(refusal);
    };
    // One entry at a time: `remove_dir_all` stops at the first refusal.
    let mut foreign = Vec::new();
    let mut first_failure = None;
    for entry in entries {
        let result = entry.and_then(|entry| {
            let child = entry.path();
            if apart.contains(&child) {
                return Ok(Vec::new());
            }
            remove_entry(&child, entry.file_type()?.is_dir(), apart, ours)
        });
        match result {
            Ok(kept) => foreign.extend(kept),
            Err(error) => {
                first_failure.get_or_insert(error);
            }
        }
    }
    if let Some(error) = first_failure {
        return Err(error);
    }
    if foreign.is_empty() && !apart.iter().any(|mount| mount.starts_with(path)) {
        fs::remove_dir(path)?;
    }
    Ok(foreign)
}

fn remove_once(path: &Path, is_dir: bool, apart: &[PathBuf]) -> io::Result<()> {
    if !is_dir {
        fs::remove_file(path)
    } else if apart.iter().any(|mount| mount.starts_with(path)) {
        remove_around_mounts(path, apart)
    } else {
        fs::remove_dir_all(path)
    }
}

/// Remove what is in `dir` except the mounts and the directories leading to
/// them. A failure does not stop the rest; the first is returned.
fn remove_around_mounts(dir: &Path, apart: &[PathBuf]) -> io::Result<()> {
    let mut first_failure = None;
    for entry in fs::read_dir(dir)? {
        let result = entry.and_then(|entry| {
            let path = entry.path();
            if apart.contains(&path) {
                return Ok(());
            }
            remove_once(&path, entry.file_type()?.is_dir(), apart)
        });
        if let Err(error) = result {
            first_failure.get_or_insert(error);
        }
    }
    first_failure.map_or(Ok(()), Err)
}

/// Give the owner `rwx` on the directories of a tree that is being deleted.
/// Links are neither entered nor changed through, and mounts are left alone.
fn make_dirs_accessible(root: &Path, apart: &[PathBuf]) {
    let mut stack = vec![root.to_path_buf()];
    while let Some(dir) = stack.pop() {
        // Before listing: without search permission nothing below is reachable.
        if let Ok(seen) = fs::symlink_metadata(&dir) {
            grant_owner_access(&dir, &seen);
        }
        let Ok(entries) = fs::read_dir(&dir) else {
            continue;
        };
        stack.extend(
            entries
                .flatten()
                .filter(|entry| entry.file_type().is_ok_and(|kind| kind.is_dir()))
                .map(|entry| entry.path())
                .filter(|path| !apart.contains(path)),
        );
    }
}

/// `chmod u+rwx` on the directory `seen` describes, and only if opening `dir`
/// still reaches it: something put in its place since is not changed through.
fn grant_owner_access(dir: &Path, seen: &Metadata) {
    // Only a directory is opened: opening a FIFO would wait for a writer.
    if !seen.is_dir() {
        return;
    }
    let Ok(file) = fs::File::open(dir) else {
        return;
    };
    let Ok(opened) = file.metadata() else {
        return;
    };
    let same =
        FileIdentity::from_metadata(seen).is_same_directory(&FileIdentity::from_metadata(&opened));
    let mode = opened.mode() & 0o7777;
    if same && mode & 0o700 != 0o700 {
        // Best effort: what stays inaccessible is reported by the removal.
        let _ = file.set_permissions(fs::Permissions::from_mode(mode | 0o700));
    }
}

/// Remove everything inside `path`, keeping `path` itself. What cannot be read
/// or removed is reported as an error. Returns the bytes actually removed.
pub(crate) fn rm_contents(path: &Path) -> u64 {
    match MeasuredContents::scan_selected_lenient(path, |_, _| true) {
        Ok(contents) => contents.remove(),
        // Nothing there, or not a real directory: nothing to empty.
        Err(error)
            if matches!(
                error.kind(),
                io::ErrorKind::NotFound | io::ErrorKind::InvalidInput
            ) =>
        {
            0
        }
        Err(error) => {
            output::error(&format!("Cannot read {}: {error}", path.display()));
            0
        }
    }
}

/// A snapshot of the immediate children of a validated directory. Scan and
/// removal must use the same root; this is not a substitute for validating an
/// environment-derived cache root. Bytes are the scan-time [`Footprint`] of each
/// entry, not a claim of exact space reclaimed under concurrent modification.
pub(crate) struct MeasuredContents {
    root: PathBuf,
    root_identity: FileIdentity,
    entries: Vec<MeasuredEntry>,
    bytes: u64,
    /// Whether unreadable entries were tolerated at scan time; removal then
    /// measures what a failed directory removal left behind the same way.
    lenient: bool,
    ours: Ours,
}

struct MeasuredEntry {
    path: PathBuf,
    usage: TreeUsage,
    identity: FileIdentity,
}

/// A pure accounting rule: never credit an entry absent at removal time or one
/// whose identity cannot be established. A failed directory removal can credit
/// only the observed difference from its scan-time snapshot.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum RemovalObservation {
    Removed,
    Partial { remaining_bytes: u64 },
    Missing,
    Changed,
    Unknown,
}

fn credited_bytes(recorded: u64, observation: RemovalObservation) -> u64 {
    match observation {
        RemovalObservation::Removed => recorded,
        RemovalObservation::Partial { remaining_bytes } => recorded.saturating_sub(remaining_bytes),
        RemovalObservation::Missing | RemovalObservation::Changed | RemovalObservation::Unknown => {
            0
        }
    }
}

impl MeasuredContents {
    /// Take a complete scan or fail without a usable manifest. The root must
    /// be a real directory; callers retain responsibility for root validation.
    pub(crate) fn scan(root: &Path) -> io::Result<Self> {
        Self::scan_selected(root, |_, _| true)
    }

    /// Take a complete scan of selected direct children or fail without a
    /// usable manifest. Selection receives each child's no-follow metadata.
    pub(crate) fn scan_selected(
        root: &Path,
        select: impl Fn(&OsStr, &Metadata) -> bool,
    ) -> io::Result<Self> {
        Self::scan_with(
            root,
            false,
            MountTable::load().as_ref(),
            owned_by_caller,
            select,
        )
    }

    /// Like [`Self::scan_selected`], but entries that cannot be read are left
    /// out of the manifest (and unreadable subtrees measured as far as they
    /// can be read) instead of failing the scan. For trees such as `~/.cache`
    /// where one foreign-owned entry must not block cleaning the rest. Only
    /// the root itself must be readable.
    pub(crate) fn scan_selected_lenient(
        root: &Path,
        select: impl Fn(&OsStr, &Metadata) -> bool,
    ) -> io::Result<Self> {
        Self::scan_with(
            root,
            true,
            MountTable::load().as_ref(),
            owned_by_caller,
            select,
        )
    }

    fn scan_with(
        root: &Path,
        lenient: bool,
        mounts: Option<&MountTable>,
        ours: Ours,
        select: impl Fn(&OsStr, &Metadata) -> bool,
    ) -> io::Result<Self> {
        let metadata = fs::symlink_metadata(root)?;
        if !metadata.is_dir() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "measured root must be a real directory",
            ));
        }
        let root_identity = FileIdentity::from_metadata(&metadata);
        let apart = mounted_below(mounts, root);
        let mut entries = Vec::new();
        let mut foreign = Vec::new();
        let mut bytes = 0u64;
        for entry in fs::read_dir(root)? {
            let Some(entry) = tolerate(entry, lenient)? else {
                continue;
            };
            let path = entry.path();
            let Some(metadata) = tolerate(fs::symlink_metadata(&path), lenient)? else {
                continue;
            };
            if !select(&entry.file_name(), &metadata) {
                continue;
            }
            // Not measured and not tried, so a dry run does not count it.
            if is_shut_to_us(&metadata, &path, ours) {
                foreign.push(path);
                continue;
            }
            let identity = FileIdentity::from_metadata(&metadata);
            let modified = metadata.modified()?;
            // A mounted entry stays listed so that removal can say it was kept.
            let usage = if apart.contains(&path) {
                TreeUsage { bytes: 0, modified }
            } else if identity.kind == FileKind::Directory {
                let tree = tree_usage(&path, lenient, &apart, ours)?;
                TreeUsage {
                    modified: tree.modified.max(modified),
                    ..tree
                }
            } else {
                TreeUsage {
                    bytes: footprint_of(&metadata),
                    modified,
                }
            };
            bytes = bytes.checked_add(usage.bytes).ok_or_else(|| {
                io::Error::new(io::ErrorKind::InvalidData, "measured size overflow")
            })?;
            entries.push(MeasuredEntry {
                path,
                usage,
                identity,
            });
        }
        mention_foreign(&mut foreign);
        Ok(Self {
            root: root.to_path_buf(),
            root_identity,
            entries,
            bytes,
            lenient,
            ours,
        })
    }

    /// Scan-time bytes on disk, without what links lead to.
    pub(crate) fn bytes(&self) -> u64 {
        self.bytes
    }

    /// The entries a removal would take on, with their scan-time bytes.
    pub(crate) fn entry_sizes(&self) -> impl Iterator<Item = (&Path, u64)> {
        self.entries
            .iter()
            .map(|entry| (entry.path.as_path(), entry.usage.bytes))
    }

    /// Leave out entries with anything modified less than `threshold` before
    /// `now`. Returns their bytes.
    pub(crate) fn keep_recent(&mut self, now: SystemTime, threshold: Duration) -> u64 {
        let kept: u64 = self
            .entries
            .extract_if(.., |entry| !is_stale(now, entry.usage.modified, threshold))
            .map(|entry| entry.usage.bytes)
            .sum();
        self.bytes -= kept;
        kept
    }

    /// Remove matching entries only. Successful removals use recorded bytes
    /// without a second recursive walk; failed directory removals are rescanned
    /// only when the same directory remains and can be observed completely.
    pub(crate) fn remove(self) -> u64 {
        self.remove_selected(|_, _| true)
    }

    /// Remove matching entries accepted by a final no-follow metadata check.
    /// Entries that could not be removed are reported as one error. What is
    /// mounted inside the root is kept and named; when the list of mounts
    /// cannot be read, nothing is removed.
    pub(crate) fn remove_selected(self, remove: impl FnMut(&Path, &Metadata) -> bool) -> u64 {
        self.remove_around(MountTable::load().as_ref(), remove)
    }

    fn remove_around(
        self,
        mounts: Option<&MountTable>,
        mut remove: impl FnMut(&Path, &Metadata) -> bool,
    ) -> u64 {
        let Some(mounts) = mounts else {
            output::error(&format!(
                "Could not read the list of mounts, so {} was left alone",
                self.root.display()
            ));
            return 0;
        };
        let apart = mounts.mount_points_below(&self.root);
        let mut kept = BTreeSet::new();
        let mut foreign = Vec::new();
        let mut freed = 0u64;
        let mut tried = 0usize;
        let mut failed = 0usize;
        let mut first_failure = None;
        for entry in self.entries {
            if !self.root_identity.is_at(&self.root) {
                break;
            }
            let observation = match fs::symlink_metadata(&entry.path) {
                Ok(metadata)
                    if FileIdentity::from_metadata(&metadata) == entry.identity
                        && remove(&entry.path, &metadata) =>
                {
                    kept.extend(apart.iter().filter(|mount| mount.starts_with(&entry.path)));
                    if apart.contains(&entry.path) {
                        continue;
                    }
                    tried += 1;
                    let result = remove_entry(
                        &entry.path,
                        entry.identity.kind == FileKind::Directory,
                        &apart,
                        self.ours,
                    );
                    let removed = matches!(&result, Ok(theirs) if theirs.is_empty());
                    match result {
                        Ok(theirs) => foreign.extend(theirs),
                        Err(error) if error.kind() == io::ErrorKind::NotFound => {}
                        Err(error) => {
                            failed += 1;
                            first_failure.get_or_insert_with(|| {
                                format!("{}: {error}", entry.path.display())
                            });
                        }
                    }
                    if removed {
                        RemovalObservation::Removed
                    } else if entry.identity.kind == FileKind::Directory
                        && self.root_identity.is_at(&self.root)
                        && entry.identity.is_at(&entry.path)
                    {
                        match tree_usage(&entry.path, self.lenient, &apart, self.ours) {
                            Ok(remaining) => RemovalObservation::Partial {
                                remaining_bytes: remaining.bytes,
                            },
                            Err(_) => RemovalObservation::Unknown,
                        }
                    } else {
                        RemovalObservation::Unknown
                    }
                }
                Ok(_) => RemovalObservation::Changed,
                Err(error) if error.kind() == io::ErrorKind::NotFound => {
                    RemovalObservation::Missing
                }
                Err(error) => {
                    tried += 1;
                    failed += 1;
                    first_failure
                        .get_or_insert_with(|| format!("{}: {error}", entry.path.display()));
                    RemovalObservation::Unknown
                }
            };
            freed = freed.saturating_add(credited_bytes(entry.usage.bytes, observation));
        }
        for mount in &kept {
            // One line for a mount, not another for each mount inside it.
            if !kept
                .iter()
                .any(|outer| outer != mount && mount.starts_with(outer))
            {
                output::warning(&format!(
                    "Kept {}: another file system is mounted there",
                    mount.display()
                ));
            }
        }
        mention_foreign(&mut foreign);
        if let Some(first) = first_failure {
            output::error(&format!(
                "Could not remove {failed} of {tried} item(s) in {}: {first}",
                self.root.display()
            ));
        }
        freed
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_support::{block, on_disk};
    use tempfile::TempDir;

    fn fixture() -> (TempDir, PathBuf) {
        let base = tempfile::tempdir().unwrap();
        let root = base.path().join("root");
        fs::create_dir(&root).unwrap();
        (base, root)
    }

    #[test]
    fn test_file_identity_detects_a_replaced_path_and_does_not_follow_links() {
        use std::os::unix::fs::symlink;
        let (base, root) = fixture();
        let identity = FileIdentity::from_metadata(&fs::symlink_metadata(&root).unwrap());
        assert_eq!(identity.kind, FileKind::Directory);
        assert!(identity.is_at(&root));

        fs::rename(&root, base.path().join("moved")).unwrap();
        fs::create_dir(&root).unwrap();
        assert!(!identity.is_at(&root), "a new directory is a new identity");
        assert!(identity.is_at(&base.path().join("moved")));

        let link = base.path().join("link");
        symlink(base.path().join("moved"), &link).unwrap();
        assert!(
            !identity.is_at(&link),
            "a link to the object is not the object"
        );
        assert_eq!(
            FileIdentity::from_metadata(&fs::symlink_metadata(&link).unwrap()).kind,
            FileKind::Symlink
        );
    }

    #[test]
    fn test_file_stamp_changes_with_mode_but_identity_does_not() {
        let (_base, root) = fixture();
        let file = root.join("file");
        fs::write(&file, b"x").unwrap();
        let before = fs::symlink_metadata(&file).unwrap();
        fs::set_permissions(&file, fs::Permissions::from_mode(0o600)).unwrap();
        let after = fs::symlink_metadata(&file).unwrap();
        assert_eq!(
            FileIdentity::from_metadata(&before),
            FileIdentity::from_metadata(&after)
        );
        assert_ne!(FileStamp::from(&before), FileStamp::from(&after));
    }

    #[test]
    fn test_dir_size_nonexistent() {
        let base = tempfile::tempdir().unwrap();
        assert_eq!(dir_size(&base.path().join("missing")), 0);
    }

    #[test]
    fn test_dir_size_and_rm() {
        let base = tempfile::tempdir().unwrap();
        let test_dir = base.path().to_path_buf();
        fs::write(test_dir.join("a.txt"), "hello").unwrap();
        fs::write(test_dir.join("b.txt"), "world!!!").unwrap();
        let sub = test_dir.join("subdir");
        fs::create_dir_all(&sub).unwrap();
        fs::write(sub.join("c.txt"), "test data").unwrap();

        assert_eq!(dir_size(&test_dir), 3 * block());

        let freed = rm_contents(&test_dir);
        assert_eq!(freed, 3 * block());
        assert!(test_dir.exists());
        assert_eq!(dir_size(&test_dir), 0);
    }

    #[test]
    fn test_dir_size_and_rm_count_links_as_themselves_and_never_follow_them() {
        use std::os::unix::fs::symlink;
        let base = tempfile::tempdir().unwrap();
        let outside = base.path().join("outside");
        let tree = base.path().join("tree");
        fs::create_dir_all(&outside).unwrap();
        fs::create_dir_all(tree.join("sub")).unwrap();
        fs::write(outside.join("big.bin"), vec![0u8; 100_000]).unwrap();
        fs::write(tree.join("real.txt"), vec![0u8; 500]).unwrap();
        fs::write(tree.join("sub/inner.txt"), vec![0u8; 300]).unwrap();
        let links = [
            (outside.join("big.bin"), tree.join("link_to_big")),
            (outside.clone(), tree.join("link_to_dir")),
            ("/nonexistent/xyz".into(), tree.join("broken")),
        ];
        let mut expected = 2 * block();
        for (target, link) in &links {
            symlink(target, link).unwrap();
            expected += on_disk(link);
        }

        assert_eq!(dir_size(&tree), expected);
        assert_eq!(rm_contents(&tree), expected);
        assert!(tree.is_dir(), "the directory itself must survive");
        assert_eq!(fs::read_dir(&tree).unwrap().count(), 0);
        assert!(
            outside.join("big.bin").is_file(),
            "a symlink was followed and its target deleted"
        );
    }

    #[test]
    fn test_sizes_are_what_files_occupy_and_directories_add_nothing() {
        let base = tempfile::tempdir().unwrap();
        fs::create_dir_all(base.path().join("a/b/c")).unwrap();
        assert_eq!(dir_size(base.path()), 0);

        let sparse = base.path().join("a/sparse");
        fs::File::create(&sparse).unwrap().set_len(8 << 20).unwrap();
        assert_eq!(dir_size(base.path()), on_disk(&sparse));
    }

    #[test]
    fn test_a_file_with_several_names_counts_once_and_only_when_all_are_going() {
        let base = tempfile::tempdir().unwrap();
        let tree = base.path().join("tree");
        let outside = base.path().join("outside");
        fs::create_dir_all(tree.join("sub")).unwrap();
        fs::write(tree.join("own"), b"own").unwrap();
        fs::hard_link(tree.join("own"), tree.join("sub/own-again")).unwrap();
        fs::write(&outside, b"shared").unwrap();
        fs::hard_link(&outside, tree.join("shared")).unwrap();
        fs::hard_link(&outside, tree.join("sub/shared-again")).unwrap();

        assert_eq!(dir_size(&tree), block());
        assert_eq!(dir_size(&tree.join("shared")), 0);
        assert_eq!(rm_contents(&tree), 0);
        assert_eq!(fs::read(&outside).unwrap(), b"shared");
        assert_eq!(dir_size(&outside), block());
    }

    #[test]
    fn test_dir_size_of_a_symlink_is_its_own_blocks() {
        use std::os::unix::fs::symlink;
        let base = tempfile::tempdir().unwrap();
        fs::write(base.path().join("target.bin"), vec![0u8; 50_000]).unwrap();
        let link = base.path().join("thelink");
        symlink(base.path().join("target.bin"), &link).unwrap();

        assert_eq!(dir_size(&link), on_disk(&link));
        assert!(dir_size(&base.path().join("target.bin")) >= 50_000);
    }

    #[test]
    fn test_lenient_scan_survives_an_unreadable_entry_that_fails_a_strict_scan() {
        if !crate::test_support::permissions_enforced() {
            return;
        }
        let (_base, root) = fixture();
        fs::write(root.join("readable"), vec![0; 10]).unwrap();
        let locked = root.join("locked");
        fs::create_dir(&locked).unwrap();
        fs::write(locked.join("hidden"), vec![0; 99]).unwrap();
        let _locked = crate::test_support::ModeGuard::set(&locked, 0o000, 0o755);

        assert!(MeasuredContents::scan(&root).is_err());
        let manifest = MeasuredContents::scan_selected_lenient(&root, |_, _| true).unwrap();
        assert_eq!(manifest.bytes(), block());
        assert_eq!(manifest.remove(), block());
        assert!(!root.join("readable").exists());
    }

    #[test]
    fn test_what_is_mounted_inside_a_tree_is_neither_counted_nor_removed() {
        use crate::test_support::projects::mount_table;
        let (_base, root) = fixture();
        for (file, length) in [
            ("tree/own", 10),
            ("tree/sub/mnt/theirs", 20),
            ("mnt/theirs", 30),
            ("file-mount", 40),
        ] {
            fs::create_dir_all(root.join(file).parent().unwrap()).unwrap();
            fs::write(root.join(file), vec![0; length]).unwrap();
        }
        let root = fs::canonicalize(&root).unwrap();
        let mounted = ["tree/sub/mnt", "mnt", "file-mount"].map(|path| root.join(path));
        let mounts = mount_table(&[
            (&mounted[0], Some(true)),
            (&mounted[1], Some(true)),
            (&mounted[2], Some(true)),
        ]);

        let manifest =
            MeasuredContents::scan_with(&root, false, Some(&mounts), owned_by_caller, |_, _| true)
                .unwrap();
        assert_eq!(manifest.bytes(), block());
        assert_eq!(manifest.remove_around(Some(&mounts), |_, _| true), block());

        assert!(!root.join("tree/own").exists());
        assert!(root.join("tree/sub/mnt/theirs").exists());
        assert!(root.join("mnt/theirs").exists());
        assert!(root.join("file-mount").exists());
    }

    #[test]
    fn test_nothing_is_removed_without_the_list_of_mounts() {
        let (_base, root) = fixture();
        fs::write(root.join("entry"), b"data").unwrap();
        let manifest = MeasuredContents::scan(&root).unwrap();

        assert_eq!(manifest.remove_around(None, |_, _| true), 0);
        assert!(root.join("entry").exists());
    }

    #[test]
    fn test_read_only_directories_are_removed_without_touching_what_links_lead_to() {
        use std::os::unix::fs::symlink;
        let (base, root) = fixture();
        let outside = base.path().join("outside");
        fs::create_dir(&outside).unwrap();
        fs::write(outside.join("keep"), b"keep").unwrap();
        let module = root.join("mod/pkg@v1");
        fs::create_dir_all(&module).unwrap();
        fs::write(module.join("source"), vec![0; 10]).unwrap();
        symlink(&outside, module.join("link")).unwrap();
        let expected = block() + on_disk(&module.join("link"));
        for dir in [&outside, &module, &root.join("mod")] {
            fs::set_permissions(dir, fs::Permissions::from_mode(0o555)).unwrap();
        }

        assert_eq!(rm_contents(&root), expected);
        assert_eq!(fs::read_dir(&root).unwrap().count(), 0);
        assert!(outside.join("keep").exists());
        assert_eq!(fs::metadata(&outside).unwrap().mode() & 0o777, 0o555);
        fs::set_permissions(&outside, fs::Permissions::from_mode(0o755)).unwrap();
    }

    #[test]
    fn test_only_the_directory_that_was_looked_at_is_given_access() {
        let (base, root) = fixture();
        let seen = fs::symlink_metadata(&root).unwrap();
        let other = base.path().join("other");
        fs::create_dir(&other).unwrap();
        let _mode = crate::test_support::ModeGuard::set(&other, 0o500, 0o755);

        grant_owner_access(&other, &seen);
        assert_eq!(fs::metadata(&other).unwrap().mode() & 0o777, 0o500);
    }

    #[test]
    fn test_what_stays_is_reported_and_not_counted_as_freed() {
        if !crate::test_support::permissions_enforced() {
            return;
        }
        let (_base, root) = fixture();
        fs::write(root.join("stuck"), vec![0; 10]).unwrap();
        let _mode = crate::test_support::ModeGuard::set(&root, 0o555, 0o755);
        let mark = output::failure_count();

        assert_eq!(rm_contents(&root), 0);
        // The record is shared with tests running alongside.
        assert!(output::failures_since(mark)
            .iter()
            .any(|failure| failure.starts_with(&format!(
                "Could not remove 1 of 1 item(s) in {}",
                root.display()
            ))));
        assert_eq!(fs::metadata(&root).unwrap().mode() & 0o777, 0o555);
    }

    /// A test cannot make another user's files, so it says which names are.
    fn all_but_theirs(path: &Path, _: &Metadata) -> bool {
        !path
            .file_name()
            .is_some_and(|name| name.as_encoded_bytes().starts_with(b"theirs"))
    }

    fn scan_as(root: &Path, ours: Ours) -> MeasuredContents {
        let mounts = MountTable::load();
        MeasuredContents::scan_with(root, true, mounts.as_ref(), ours, |_, _| true).unwrap()
    }

    #[test]
    fn test_what_is_shut_to_us_is_neither_counted_nor_tried() {
        let (_base, root) = fixture();
        for file in ["theirs/a", "tree/own", "tree/theirs/b"] {
            fs::create_dir_all(root.join(file).parent().unwrap()).unwrap();
            fs::write(root.join(file), vec![0; 10]).unwrap();
        }
        for dir in ["theirs", "tree/theirs"] {
            fs::set_permissions(root.join(dir), fs::Permissions::from_mode(0o755)).unwrap();
        }

        let manifest = scan_as(&root, all_but_theirs);
        assert_eq!(manifest.bytes(), block());
        assert_eq!(scan_as(&root, owned_by_caller).bytes(), 3 * block());

        // Others can write to it, so it may well be removable.
        fs::set_permissions(root.join("theirs"), fs::Permissions::from_mode(0o775)).unwrap();
        assert_eq!(scan_as(&root, all_but_theirs).bytes(), 2 * block());
    }

    #[test]
    fn test_another_users_directory_stays_and_our_own_siblings_still_go() {
        if !crate::test_support::permissions_enforced() {
            return;
        }
        let (_base, root) = fixture();
        for file in ["tree/a", "tree/sub/b", "tree/theirs/c", "tree/z"] {
            fs::create_dir_all(root.join(file).parent().unwrap()).unwrap();
            fs::write(root.join(file), vec![0; 10]).unwrap();
        }
        // Unopenable, so no access can be given back.
        let _mode = crate::test_support::ModeGuard::set(&root.join("tree/theirs"), 0o000, 0o755);

        let apart = [];
        let tree = root.join("tree");
        assert_eq!(
            remove_entry(&tree, true, &apart, all_but_theirs).unwrap(),
            [tree.join("theirs")]
        );
        assert_eq!(fs::read_dir(&tree).unwrap().count(), 1, "siblings stayed");
        // Were it ours, the same refusal would be a failure.
        assert_eq!(
            remove_entry(&tree, true, &apart, |_, _| true)
                .unwrap_err()
                .kind(),
            io::ErrorKind::PermissionDenied
        );
    }

    #[test]
    fn test_another_users_file_that_cannot_be_unlinked_is_not_a_failure() {
        if !crate::test_support::permissions_enforced() {
            return;
        }
        let (_base, root) = fixture();
        fs::write(root.join("theirs"), vec![0; 10]).unwrap();
        let manifest = scan_as(&root, all_but_theirs);
        let _mode = crate::test_support::ModeGuard::set(&root, 0o555, 0o755);

        assert_eq!(manifest.remove(), 0);
        assert_eq!(
            remove_entry(&root.join("theirs"), false, &[], all_but_theirs).unwrap(),
            [root.join("theirs")]
        );
        assert!(root.join("theirs").exists());
    }

    #[test]
    fn test_rm_contents_empty() {
        let base = tempfile::tempdir().unwrap();
        assert_eq!(rm_contents(base.path()), 0);
    }

    #[test]
    fn test_measured_removal_accounting() {
        let cases = [
            (RemovalObservation::Removed, 100),
            (
                RemovalObservation::Partial {
                    remaining_bytes: 40,
                },
                60,
            ),
            (
                RemovalObservation::Partial {
                    remaining_bytes: 100,
                },
                0,
            ),
            (
                RemovalObservation::Partial {
                    remaining_bytes: 150,
                },
                0,
            ),
            (RemovalObservation::Missing, 0),
            (RemovalObservation::Changed, 0),
            (RemovalObservation::Unknown, 0),
        ];
        for (observation, expected) in cases {
            assert_eq!(
                credited_bytes(100, observation),
                expected,
                "{observation:?}"
            );
        }
    }

    #[test]
    fn test_measured_contents_removes_matching_entries_without_following_links() {
        use std::os::unix::fs::symlink;
        let (base, root) = fixture();
        let outside = base.path().join("outside");
        fs::create_dir(&outside).unwrap();
        fs::write(outside.join("untouched"), vec![0; 100_000]).unwrap();
        fs::create_dir(root.join("nested")).unwrap();
        fs::write(root.join("nested/data"), vec![0; 70]).unwrap();
        symlink(&outside, root.join("nested/link")).unwrap();
        symlink(&outside, root.join("link")).unwrap();
        let expected = block() + on_disk(&root.join("nested/link")) + on_disk(&root.join("link"));

        let manifest = MeasuredContents::scan(&root).unwrap();
        assert_eq!(manifest.bytes(), expected);
        assert_eq!(manifest.remove(), expected);
        assert!(root.is_dir());
        assert_eq!(fs::read_dir(&root).unwrap().count(), 0);
        assert!(outside.join("untouched").exists());
    }

    #[test]
    fn test_measured_contents_selects_direct_children_with_no_follow_metadata() {
        use std::cell::RefCell;
        use std::os::unix::fs::symlink;

        let (base, root) = fixture();
        let outside = base.path().join("outside");
        fs::write(&outside, vec![0; 40]).unwrap();
        fs::write(root.join("selected"), vec![0; 10]).unwrap();
        fs::write(root.join("unselected"), vec![0; 20]).unwrap();
        fs::create_dir(root.join("nested")).unwrap();
        fs::write(root.join("nested/child"), vec![0; 30]).unwrap();
        symlink(&outside, root.join("linked-file")).unwrap();

        let observed = RefCell::new(Vec::new());
        let manifest = MeasuredContents::scan_selected(&root, |name, metadata| {
            observed.borrow_mut().push((
                name.to_string_lossy().into_owned(),
                metadata.is_file(),
                metadata.file_type().is_symlink(),
            ));
            name == "selected"
        })
        .unwrap();

        assert_eq!(manifest.bytes(), block());
        assert_eq!(manifest.remove(), block());
        assert!(!root.join("selected").exists());
        assert!(root.join("unselected").exists());
        assert!(root.join("nested/child").exists());
        assert!(root.join("linked-file").is_symlink());
        assert!(outside.exists());

        let mut observed = observed.into_inner();
        observed.sort_by(|left, right| left.0.cmp(&right.0));
        assert_eq!(
            observed
                .iter()
                .map(|entry| entry.0.as_str())
                .collect::<Vec<_>>(),
            ["linked-file", "nested", "selected", "unselected"]
        );
        let linked = observed
            .iter()
            .find(|entry| entry.0 == "linked-file")
            .unwrap();
        assert!(
            !linked.1,
            "symlink metadata must not describe its file target"
        );
        assert!(linked.2);
    }

    #[test]
    fn test_measured_contents_skips_missing_and_replaced_entries() {
        let (_base, root) = fixture();
        let missing = root.join("missing");
        let replaced = root.join("replaced");
        let matching = root.join("matching");
        fs::write(&missing, vec![0; 30]).unwrap();
        fs::write(&replaced, vec![0; 40]).unwrap();
        fs::write(&matching, vec![0; 50]).unwrap();
        let manifest = MeasuredContents::scan(&root).unwrap();
        fs::remove_file(&missing).unwrap();
        fs::rename(&replaced, root.join("old")).unwrap();
        fs::create_dir(&replaced).unwrap();
        fs::write(replaced.join("keep"), vec![0; 100]).unwrap();

        assert_eq!(manifest.remove_selected(|_, _| true), block());
        assert!(replaced.join("keep").exists());
        assert!(root.join("old").exists());
        assert!(!matching.exists());
    }

    #[test]
    fn test_measured_contents_refuses_changed_root_and_symlink_root() {
        use std::os::unix::fs::symlink;
        let (base, root) = fixture();
        fs::write(root.join("entry"), vec![0; 10]).unwrap();
        let manifest = MeasuredContents::scan(&root).unwrap();
        fs::rename(&root, base.path().join("original")).unwrap();
        fs::create_dir(&root).unwrap();
        fs::write(root.join("entry"), vec![0; 20]).unwrap();
        assert_eq!(manifest.remove_selected(|_, _| true), 0);
        assert!(root.join("entry").exists());
        assert!(base.path().join("original/entry").exists());

        let link = base.path().join("linked-root");
        symlink(&root, &link).unwrap();
        assert!(MeasuredContents::scan(&link).is_err());
    }
}
