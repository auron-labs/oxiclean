//! The kernel's mount table (`/proc/self/mountinfo`): which mount backs a path,
//! whether it is writable, and where mounts nest.

use std::ffi::OsString;
use std::fs;
use std::os::unix::ffi::OsStringExt;
use std::path::{Path, PathBuf};

#[derive(Debug, Clone)]
pub(crate) struct MountEntry {
    pub(crate) id: u64,
    pub(crate) mount_point: PathBuf,
    /// Device or pseudo-source the filesystem was mounted from.
    pub(crate) source: String,
    /// `None` when the options say neither `ro` nor `rw` at both levels.
    pub(crate) writable: Option<bool>,
}

#[derive(Debug, Clone)]
pub(crate) struct MountTable {
    entries: Vec<MountEntry>,
}

impl MountTable {
    /// `None` when the table cannot be read, is empty, or has a malformed line:
    /// callers must treat the mount layout as unknown rather than guess.
    pub(crate) fn load() -> Option<Self> {
        Self::parse(&fs::read_to_string("/proc/self/mountinfo").ok()?)
    }

    pub(crate) fn parse(text: &str) -> Option<Self> {
        let entries = text.lines().map(parse_line).collect::<Option<Vec<_>>>()?;
        (!entries.is_empty()).then_some(Self { entries })
    }

    /// The most specific mount covering `path`. On a tie the later line wins,
    /// matching the kernel's overmount order.
    pub(crate) fn covering(&self, path: &Path) -> Option<&MountEntry> {
        self.entries
            .iter()
            .filter(|entry| path.starts_with(&entry.mount_point))
            .max_by_key(|entry| entry.mount_point.components().count())
    }

    /// The topmost mount whose mount point is exactly `mount_point`.
    pub(crate) fn at(&self, mount_point: &Path) -> Option<&MountEntry> {
        self.entries
            .iter()
            .rev()
            .find(|entry| entry.mount_point == mount_point)
    }

    /// The mount points strictly below `root`, spelled under `root` even when a
    /// link leads there: the kernel lists real paths.
    pub(crate) fn mount_points_below(&self, root: &Path) -> Vec<PathBuf> {
        let real = fs::canonicalize(root).unwrap_or_else(|_| root.to_path_buf());
        self.entries
            .iter()
            .filter_map(|entry| entry.mount_point.strip_prefix(&real).ok())
            .filter(|relative| !relative.as_os_str().is_empty())
            .map(|relative| root.join(relative))
            .collect()
    }

    /// True when `path` is itself a mount point strictly below `root`.
    pub(crate) fn is_nested_mountpoint(&self, root: &Path, path: &Path) -> bool {
        path != root
            && path.starts_with(root)
            && self.entries.iter().any(|entry| entry.mount_point == path)
    }

    /// True when `path`, strictly below `root`, is or contains a mount point.
    pub(crate) fn contains_nested_mount(&self, root: &Path, path: &Path) -> bool {
        path != root
            && path.starts_with(root)
            && self
                .entries
                .iter()
                .any(|entry| entry.mount_point.starts_with(path))
    }
}

/// `36 35 98:0 /mnt1 /mnt2 rw,noatime master:1 - ext3 /dev/root rw,errors=continue`
fn parse_line(line: &str) -> Option<MountEntry> {
    let fields: Vec<&str> = line.split_whitespace().collect();
    let separator = fields.iter().position(|field| *field == "-")?;
    // Before the separator: id, parent, dev, root, mount point, options, then
    // optional tags. After it: fstype, source, super options.
    if separator < 6 || fields.len() < separator + 4 {
        return None;
    }
    Some(MountEntry {
        id: fields[0].parse().ok()?,
        mount_point: PathBuf::from(OsString::from_vec(unescape(fields[4])?)),
        source: String::from_utf8_lossy(&unescape(fields[separator + 2])?).into_owned(),
        writable: writable(fields[5], fields[separator + 3]),
    })
}

/// `ro` at either level wins; `rw` must be present at both.
fn writable(mount_options: &str, super_options: &str) -> Option<bool> {
    let has = |options: &str, wanted: &str| options.split(',').any(|option| option == wanted);
    let both = [mount_options, super_options];
    if both.iter().any(|options| has(options, "ro")) {
        Some(false)
    } else if both.iter().all(|options| has(options, "rw")) {
        Some(true)
    } else {
        None
    }
}

/// Decode the kernel's `\ooo` octal escapes (space, tab, newline, backslash).
fn unescape(value: &str) -> Option<Vec<u8>> {
    let bytes = value.as_bytes();
    let mut output = Vec::with_capacity(bytes.len());
    let mut index = 0;
    while index < bytes.len() {
        if bytes[index] == b'\\' {
            let octal = value.get(index + 1..index + 4)?;
            output.push(u8::from_str_radix(octal, 8).ok()?);
            index += 4;
        } else {
            output.push(bytes[index]);
            index += 1;
        }
    }
    Some(output)
}

#[cfg(test)]
mod tests {
    use super::*;

    const TABLE: &str = "\
22 1 8:2 / / rw,relatime shared:1 - ext4 /dev/sda2 rw
23 22 8:3 / /home rw,relatime shared:2 - ext4 /dev/sda3 rw
24 22 8:4 / /usr ro,relatime - ext4 /dev/sda4 ro
25 23 0:30 / /home/user/with\\040space rw - tmpfs tmpfs rw
";

    #[test]
    fn covering_picks_the_most_specific_mount_and_reads_its_writability() {
        let table = MountTable::parse(TABLE).unwrap();
        let usr = table.covering(Path::new("/usr/bin")).unwrap();
        assert_eq!(usr.source, "/dev/sda4");
        assert_eq!(usr.writable, Some(false));
        let other = table.covering(Path::new("/usrlocal")).unwrap();
        assert_eq!(other.source, "/dev/sda2");
        assert_eq!(other.writable, Some(true));
    }

    #[test]
    fn mount_points_with_escaped_spaces_match_their_real_paths() {
        let table = MountTable::parse(TABLE).unwrap();
        let mounted = table
            .covering(Path::new("/home/user/with space/file"))
            .unwrap();
        assert_eq!(mounted.source, "tmpfs");
        assert_eq!(table.at(Path::new("/home/user/with space")).unwrap().id, 25);
    }

    #[test]
    fn writability_needs_rw_at_both_levels_and_ro_at_either() {
        assert_eq!(writable("rw,relatime", "rw,errors=remount-ro"), Some(true));
        assert_eq!(writable("rw", "ro"), Some(false));
        assert_eq!(writable("ro", "rw"), Some(false));
        assert_eq!(writable("rw", "relatime"), None);
    }

    #[test]
    fn nested_mount_queries_exclude_the_root_itself() {
        let table = MountTable::parse(TABLE).unwrap();
        let root = Path::new("/home");
        assert!(table.is_nested_mountpoint(root, Path::new("/home/user/with space")));
        assert!(!table.is_nested_mountpoint(root, root));
        assert!(table.contains_nested_mount(root, Path::new("/home/user")));
        assert!(!table.contains_nested_mount(root, root));
        assert!(!table.contains_nested_mount(root, Path::new("/home/other")));
    }

    #[test]
    fn mount_points_below_a_link_are_spelled_under_the_link() {
        let dir = tempfile::tempdir().unwrap();
        let real = fs::canonicalize(dir.path()).unwrap().join("real");
        fs::create_dir(&real).unwrap();
        let link = dir.path().join("link");
        std::os::unix::fs::symlink(&real, &link).unwrap();
        let table = MountTable::parse(&format!(
            "1 0 0:1 / {0} rw - tmpfs tmpfs rw\n2 1 0:2 / {0}/inner rw - tmpfs tmpfs rw\n",
            real.display()
        ))
        .unwrap();

        assert_eq!(table.mount_points_below(&link), [link.join("inner")]);
    }

    #[test]
    fn unreadable_tables_are_rejected_not_guessed() {
        assert!(MountTable::parse("").is_none());
        assert!(MountTable::parse("22 1 8:2 / / rw - ext4 /dev/sda2").is_none());
        assert!(MountTable::parse("x 1 8:2 / / rw - ext4 /dev/sda2 rw").is_none());
        assert!(MountTable::parse("22 1 8:2 / /bad\\04 rw - ext4 /dev/sda2 rw").is_none());
        assert!(MountTable::parse("22 1 8:2 / /bad\\089 rw - ext4 /dev/sda2 rw").is_none());
    }

    #[test]
    fn escapes_decode_to_raw_bytes() {
        assert_eq!(unescape("a\\040b").unwrap(), b"a b");
        assert_eq!(unescape("\\303\\251").unwrap(), "é".as_bytes());
    }

    #[test]
    fn the_live_table_loads() {
        let table = MountTable::load().expect("/proc/self/mountinfo is readable");
        assert!(table.covering(Path::new("/")).is_some());
    }
}
