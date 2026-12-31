//! Where the user's files live and which of those locations are safe to touch:
//! home/XDG resolution, the invoking uid, and the protected system-path policy.

use std::env;
use std::fmt;
use std::fs;
use std::io;
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::MetadataExt;
use std::path::{Component, Path, PathBuf};

use crate::exec;

/// `$HOME` as set, without the passwd-database fallback `std` would apply: an
/// unset HOME means "unknown", not "look somewhere else", because the result
/// anchors deletion boundaries.
pub(crate) fn home_dir() -> Option<PathBuf> {
    env::var_os("HOME").map(PathBuf::from)
}

pub(crate) fn home_join(suffix: &str) -> Option<PathBuf> {
    home_dir().map(|home| home.join(suffix))
}

/// An absolute-or-not path from the environment, treating empty as unset.
pub(crate) fn env_path(var: &str) -> Option<PathBuf> {
    env::var_os(var)
        .filter(|path| !path.is_empty())
        .map(PathBuf::from)
}

/// `suffix` under `$XDG_CACHE_HOME`, else under `~/.cache`.
pub(crate) fn xdg_cache_join(suffix: &str) -> Option<PathBuf> {
    env_path("XDG_CACHE_HOME")
        .map(|path| path.join(suffix))
        .or_else(|| home_join(&format!(".cache/{suffix}")))
}

/// `suffix` under the XDG data home, see [`data_home`].
pub(crate) fn xdg_data_join(suffix: &str) -> Option<PathBuf> {
    let xdg_data_home = env::var_os("XDG_DATA_HOME").map(PathBuf::from);
    home_dir().map(|home| data_home(&home, xdg_data_home.as_deref()).join(suffix))
}

/// The user cache root for a whole-cache operation, validated before anything
/// is scanned or removed: `xdg_cache_home` when non-empty, else `home/.cache`.
///
/// A relative `XDG_CACHE_HOME` is refused ([`UserCacheRoot::Unsafe`]) rather
/// than replaced by the default: the user asked for a cache location we cannot
/// resolve, and wiping a different directory instead would be a surprise. The
/// trash data home takes the opposite rule, see [`data_home`].
pub(crate) fn user_cache_base(home: Option<&Path>, xdg_cache_home: Option<&Path>) -> UserCacheRoot {
    let Some(home) = home else {
        return UserCacheRoot::Unsafe(UserCacheRootReason::InvalidHomePath);
    };
    let cache = xdg_cache_home
        .filter(|path| !path.as_os_str().is_empty())
        .map(Path::to_path_buf)
        .unwrap_or_else(|| home.join(".cache"));
    validate_user_cache_root(&cache, home)
}

/// [`user_cache_base`] over the process environment.
pub(crate) fn user_cache_base_from_environment() -> UserCacheRoot {
    let xdg_cache_home = env::var_os("XDG_CACHE_HOME").map(PathBuf::from);
    user_cache_base(home_dir().as_deref(), xdg_cache_home.as_deref())
}

/// The XDG data home: `xdg_data_home` when it is a non-empty absolute path,
/// else `home/.local/share`. The XDG spec says relative values are invalid and
/// must be ignored, so unlike the cache root this falls back to the default.
pub(crate) fn data_home(home: &Path, xdg_data_home: Option<&Path>) -> PathBuf {
    xdg_data_home
        .filter(|path| path.is_absolute())
        .map(Path::to_path_buf)
        .unwrap_or_else(|| home.join(".local/share"))
}

pub(crate) fn effective_uid() -> u32 {
    rustix::process::geteuid().as_raw()
}

/// `$HOME`, when root is running and that directory is not root's alone, as
/// after `sudo -E`. Where a removal made there ends up is up to its owner, so
/// root does no work in it.
pub(crate) fn foreign_home() -> Option<PathBuf> {
    foreign_home_of(effective_uid(), home_dir(), exec::look_at_dir)
}

/// A home that is missing or not a directory holds nothing to clean; one that
/// cannot be looked at is not known to be root's.
fn foreign_home_of(
    uid: u32,
    home: Option<PathBuf>,
    look: impl FnOnce(&Path) -> io::Result<(bool, u32, u32)>,
) -> Option<PathBuf> {
    if uid != 0 {
        return None;
    }
    let home = home?;
    let foreign = match look(&home) {
        Ok((true, owner, mode)) => !exec::only_root_can_change(owner, mode),
        Ok((false, ..)) => false,
        Err(error) => error.kind() != io::ErrorKind::NotFound,
    };
    foreign.then_some(home)
}

/// Outcome of checking an environment-derived user-cache root before traversal
/// or recursive deletion.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum UserCacheRoot {
    /// An existing, owned directory represented by its canonical path.
    Safe(PathBuf),
    /// The requested cache path does not exist, so there is nothing to clean.
    Missing,
    /// The path must not be traversed or deleted.
    Unsafe(UserCacheRootReason),
}

/// Why a user-cache root is unsafe.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum UserCacheRootReason {
    InvalidHomePath,
    HomeMissing,
    HomeNotDirectory,
    HomeSymlink,
    HomeNotOwned,
    BroadHome,
    RootHomeRequiresRoot,
    InvalidPath,
    NotDirectory,
    Symlink,
    NotOwned,
    ProtectedPath,
    BroadPath,
    HomeOrAncestor,
    Reserved,
    WritableByOthers,
    CanonicalMismatch,
    CannotInspect,
}

impl fmt::Display for UserCacheRootReason {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::InvalidHomePath => "$HOME is not set, or is not an absolute path",
            Self::HomeMissing => "$HOME does not exist",
            Self::HomeNotDirectory => "$HOME is not a directory",
            Self::HomeSymlink => "$HOME is, or passes through, a symlink",
            Self::HomeNotOwned => "$HOME belongs to another user",
            Self::BroadHome => "$HOME is a system or top-level directory",
            Self::RootHomeRequiresRoot => "$HOME is /root and this is not root",
            Self::InvalidPath => "not an absolute path without . or ..",
            Self::NotDirectory => "not a directory",
            Self::Symlink => "is, or passes through, a symlink",
            Self::NotOwned => "belongs to another user",
            Self::ProtectedPath => "a system directory",
            Self::BroadPath => "a top-level directory",
            Self::HomeOrAncestor => "your home directory, or one above it",
            Self::Reserved => "a directory of settings, data, keys or personal files",
            Self::WritableByOthers => "other users can write to it",
            Self::CanonicalMismatch => "leads somewhere other than it says",
            Self::CannotInspect => "cannot be looked at",
        })
    }
}

/// Validate a user-cache root derived from `XDG_CACHE_HOME` or `HOME`.
///
/// The caller receives either an existing canonical directory, a harmless
/// missing result, or a reason to skip it.
pub(crate) fn validate_user_cache_root(cache: &Path, home: &Path) -> UserCacheRoot {
    validate_user_cache_root_for_uid(cache, home, effective_uid())
}

fn validate_user_cache_root_for_uid(cache: &Path, home: &Path, uid: u32) -> UserCacheRoot {
    let home = match validate_home_boundary(home, uid) {
        Ok(home) => home,
        Err(reason) => return UserCacheRoot::Unsafe(reason),
    };

    if !is_absolute_lexical_path(cache) {
        return UserCacheRoot::Unsafe(UserCacheRootReason::InvalidPath);
    }
    if is_protected_system_path(cache) {
        return UserCacheRoot::Unsafe(UserCacheRootReason::ProtectedPath);
    }
    if is_broad_root(cache) {
        return UserCacheRoot::Unsafe(UserCacheRootReason::BroadPath);
    }
    if home.starts_with(cache) {
        return UserCacheRoot::Unsafe(UserCacheRootReason::HomeOrAncestor);
    }

    match inspect_path_without_symlinks(cache) {
        Ok(false) => return UserCacheRoot::Missing,
        Err(reason) => return UserCacheRoot::Unsafe(reason),
        Ok(true) => {}
    }

    let canonical = match fs::canonicalize(cache) {
        Ok(path) => path,
        Err(_) => return UserCacheRoot::Unsafe(UserCacheRootReason::CannotInspect),
    };
    if cache != canonical {
        return UserCacheRoot::Unsafe(UserCacheRootReason::CanonicalMismatch);
    }
    if is_protected_system_path(&canonical) {
        return UserCacheRoot::Unsafe(UserCacheRootReason::ProtectedPath);
    }
    if is_broad_root(&canonical) {
        return UserCacheRoot::Unsafe(UserCacheRootReason::BroadPath);
    }
    if home.starts_with(&canonical) {
        return UserCacheRoot::Unsafe(UserCacheRootReason::HomeOrAncestor);
    }

    let metadata = match fs::symlink_metadata(&canonical) {
        Ok(metadata) => metadata,
        Err(_) => return UserCacheRoot::Unsafe(UserCacheRootReason::CannotInspect),
    };
    if !metadata.is_dir() {
        return UserCacheRoot::Unsafe(UserCacheRootReason::NotDirectory);
    }
    if metadata.uid() != uid {
        return UserCacheRoot::Unsafe(UserCacheRootReason::NotOwned);
    }
    if is_reserved(&canonical, &home) {
        return UserCacheRoot::Unsafe(UserCacheRootReason::Reserved);
    }
    // Every default location is under HOME, so a root outside it was named by
    // the environment or a tool.
    if !canonical.starts_with(&home) && is_writable_by_others(&metadata) {
        return UserCacheRoot::Unsafe(UserCacheRootReason::WritableByOthers);
    }

    UserCacheRoot::Safe(canonical)
}

/// Places inside system trees where a system keeps caches of its own. Portage
/// used `/usr/portage/distfiles` before `/var/cache/distfiles`.
const SYSTEM_CACHE_PLACES: &[&str] = &["/var/cache", "/usr/portage"];

/// Check a cache the system keeps and root empties: Gentoo's `DISTDIR`, which
/// portage takes from the environment before make.conf. Unlike a user cache it
/// may be a link, lie below [`SYSTEM_CACHE_PLACES`] and belong to anyone; a
/// [`UserCacheRoot::Safe`] path is the real one.
pub(crate) fn validate_system_cache_root(dir: &Path, home: Option<&Path>) -> UserCacheRoot {
    if !dir.is_absolute() {
        return UserCacheRoot::Unsafe(UserCacheRootReason::InvalidPath);
    }
    let real = match fs::canonicalize(dir) {
        Ok(real) => real,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return UserCacheRoot::Missing,
        Err(_) => return UserCacheRoot::Unsafe(UserCacheRootReason::CannotInspect),
    };
    if !real.is_dir() {
        return UserCacheRoot::Unsafe(UserCacheRootReason::NotDirectory);
    }
    let home = home.and_then(|home| fs::canonicalize(home).ok());
    match system_cache_root_refusal(&real, home.as_deref()) {
        Some(reason) => UserCacheRoot::Unsafe(reason),
        None => UserCacheRoot::Safe(real),
    }
}

fn system_cache_root_refusal(real: &Path, home: Option<&Path>) -> Option<UserCacheRootReason> {
    if is_broad_root(real) || real == Path::new("/root") {
        return Some(UserCacheRootReason::BroadPath);
    }
    if let Some(home) = home {
        if home.starts_with(real) {
            return Some(UserCacheRootReason::HomeOrAncestor);
        }
        if is_reserved(real, home) {
            return Some(UserCacheRootReason::Reserved);
        }
        // A home inside a system tree (a service account) is its owner's.
        if home != Path::new("/") && real.starts_with(home) {
            return None;
        }
    }
    let kept_cache = SYSTEM_CACHE_PLACES
        .iter()
        .any(|place| real != Path::new(place) && real.starts_with(place));
    (!kept_cache && is_protected_system_path(real)).then_some(UserCacheRootReason::ProtectedPath)
}

/// Whether `root` is itself a directory of settings, data, keys or personal
/// files. Only the directory: what lies under one may well be a cache.
fn is_reserved(root: &Path, home: &Path) -> bool {
    RESERVED_UNDER_HOME
        .iter()
        .map(|dir| home.join(dir))
        .chain(
            RESERVED_ENV
                .iter()
                .filter_map(|var| env_path(var))
                .filter(|dir| dir.is_absolute()),
        )
        .any(|dir| fs::canonicalize(dir).is_ok_and(|dir| dir == root))
}

/// World-writable, or writable by a group other than the caller's own.
fn is_writable_by_others(metadata: &fs::Metadata) -> bool {
    let mode = metadata.mode();
    mode & 0o002 != 0
        || (mode & 0o020 != 0 && metadata.gid() != rustix::process::getegid().as_raw())
}

fn validate_home_boundary(home: &Path, uid: u32) -> Result<PathBuf, UserCacheRootReason> {
    validate_home_location(home, uid)?;
    match inspect_path_without_symlinks(home) {
        Ok(true) => {}
        Ok(false) => return Err(UserCacheRootReason::HomeMissing),
        Err(UserCacheRootReason::Symlink) => return Err(UserCacheRootReason::HomeSymlink),
        Err(_) => return Err(UserCacheRootReason::CannotInspect),
    }

    let canonical = fs::canonicalize(home).map_err(|_| UserCacheRootReason::CannotInspect)?;
    if home != canonical {
        return Err(UserCacheRootReason::CanonicalMismatch);
    }
    let metadata =
        fs::symlink_metadata(&canonical).map_err(|_| UserCacheRootReason::CannotInspect)?;
    if !metadata.is_dir() {
        return Err(UserCacheRootReason::HomeNotDirectory);
    }
    if metadata.uid() != uid {
        return Err(UserCacheRootReason::HomeNotOwned);
    }
    Ok(canonical)
}

fn validate_home_location(home: &Path, uid: u32) -> Result<(), UserCacheRootReason> {
    if !is_absolute_lexical_path(home) {
        return Err(UserCacheRootReason::InvalidHomePath);
    }
    if is_protected_system_path(home) || is_broad_root(home) {
        return Err(UserCacheRootReason::BroadHome);
    }
    if home == Path::new("/root") && uid != 0 {
        return Err(UserCacheRootReason::RootHomeRequiresRoot);
    }
    Ok(())
}

/// Reject anything whose spelling can change the directory being checked.
fn is_absolute_lexical_path(path: &Path) -> bool {
    let bytes = path.as_os_str().as_bytes();
    !bytes.is_empty()
        && bytes[0] == b'/'
        && bytes
            .split(|byte| *byte == b'/')
            .all(|component| component != b"." && component != b"..")
}

/// Check every existing component with lstat semantics. This catches a link in
/// an ancestor even when its eventual target does not exist.
fn inspect_path_without_symlinks(path: &Path) -> Result<bool, UserCacheRootReason> {
    let mut current = PathBuf::from("/");
    for component in path.components() {
        match component {
            Component::RootDir => continue,
            Component::Normal(name) => current.push(name),
            _ => return Err(UserCacheRootReason::InvalidPath),
        }
        match fs::symlink_metadata(&current) {
            Ok(metadata) if metadata.file_type().is_symlink() => {
                return Err(UserCacheRootReason::Symlink)
            }
            Ok(_) => {}
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(false),
            Err(_) => return Err(UserCacheRootReason::CannotInspect),
        }
    }
    Ok(true)
}

const RESERVED_UNDER_HOME: &[&str] = &[
    ".config",
    ".local",
    ".local/share",
    ".local/state",
    ".gnupg",
    ".ssh",
    "Desktop",
    "Documents",
    "Downloads",
    "Music",
    "Pictures",
    "Public",
    "Templates",
    "Videos",
];

/// Variables naming directories that are never a cache.
const RESERVED_ENV: &[&str] = &[
    "XDG_CONFIG_HOME",
    "XDG_DATA_HOME",
    "XDG_STATE_HOME",
    "XDG_RUNTIME_DIR",
];

/// System trees no cleaner may operate in, cache or project.
const SYSTEM_TREES: &[&str] = &[
    "/etc",
    "/boot",
    "/dev",
    "/proc",
    "/sys",
    "/run",
    "/bin",
    "/sbin",
    "/var/lib",
    "/var/log",
    "/var/cache",
    "/var/spool",
    "/lost+found",
    "/nix/store",
];

/// `/usr` trees that hold the distribution's files. A cache root may not be
/// anywhere in `/usr`, but a projects root may sit in `/usr/local` or
/// `/usr/src`.
const USR_SYSTEM_TREES: &[&str] = &["/usr/bin", "/usr/sbin", "/usr/share", "/usr/include"];

fn is_under_any(path: &Path, trees: &[&str]) -> bool {
    trees.iter().any(|tree| path.starts_with(tree))
}

/// A `lib*` directory (`lib`, `lib64`, `libexec`, ...) directly under `/`.
fn is_top_level_lib(path: &Path) -> bool {
    path.strip_prefix("/").is_ok_and(starts_with_lib)
}

/// A `lib*` directory directly under `/usr`.
fn is_usr_lib(path: &Path) -> bool {
    path.strip_prefix("/usr").is_ok_and(starts_with_lib)
}

fn starts_with_lib(relative: &Path) -> bool {
    matches!(
        relative.components().next(),
        Some(Component::Normal(name)) if name.as_bytes().starts_with(b"lib")
    )
}

fn is_protected_system_path(path: &Path) -> bool {
    is_under_any(path, SYSTEM_TREES) || path.starts_with("/usr") || is_top_level_lib(path)
}

/// Whether `root` is a place a projects scan must never start from: `/`, the
/// invoking user's home itself, `/root`, or a system or binary tree. Unlike a
/// cache root, a projects root may be a broad directory such as `/home` or
/// `/opt`, whose project trees the scan descends into.
pub(crate) fn is_protected_projects_root(root: &Path) -> bool {
    root == Path::new("/")
        || home_dir()
            .and_then(|home| fs::canonicalize(home).ok())
            .as_deref()
            == Some(root)
        || root.starts_with("/root")
        || is_under_any(root, SYSTEM_TREES)
        || is_top_level_lib(root)
        || is_under_any(root, USR_SYSTEM_TREES)
        || is_usr_lib(root)
}

fn is_broad_root(path: &Path) -> bool {
    [
        "/", "/tmp", "/var/tmp", "/mnt", "/media", "/srv", "/opt", "/home", "/var", "/nix",
    ]
    .iter()
    .any(|root| path == Path::new(root))
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::TempDir;

    fn cache_root_fixture() -> (TempDir, PathBuf, PathBuf) {
        let base = tempfile::tempdir().unwrap();
        let home = base.path().join("home");
        let cache = home.join("cache");
        fs::create_dir_all(&cache).unwrap();
        (base, home, cache)
    }

    #[test]
    fn test_only_root_in_a_home_that_is_not_roots_alone_is_in_a_foreign_one() {
        let home = || Some(PathBuf::from("/home/u"));
        let foreign =
            |found: io::Result<(bool, u32, u32)>| foreign_home_of(0, home(), |_| found).is_some();
        for mode in [0o700, 0o750, 0o755] {
            assert!(!foreign(Ok((true, 0, mode))), "{mode:o}");
        }
        assert!(foreign(Ok((true, 1000, 0o700))));
        for mode in [0o720, 0o702, 0o775, 0o1777] {
            assert!(foreign(Ok((true, 0, mode))), "{mode:o}");
        }
        assert!(!foreign(Ok((false, 1000, 0o644))));
        assert!(!foreign(Err(io::ErrorKind::NotFound.into())));
        assert!(foreign(Err(io::ErrorKind::PermissionDenied.into())));

        let never = |_: &Path| -> io::Result<(bool, u32, u32)> { panic!("home was looked at") };
        assert_eq!(foreign_home_of(1000, home(), never), None);
        assert_eq!(foreign_home_of(0, None, never), None);
    }

    #[test]
    fn test_effective_uid_matches_owner_of_new_files() {
        let dir = tempfile::tempdir().unwrap();
        assert_eq!(fs::metadata(dir.path()).unwrap().uid(), effective_uid());
    }

    #[test]
    fn test_destructive_cache_root_accepts_owned_home_and_relocated_descendants() {
        let (base, home, cache) = cache_root_fixture();
        let relocated = base.path().join("home-relocated/cache");
        fs::create_dir_all(&relocated).unwrap();

        assert_eq!(
            validate_user_cache_root(&cache, &home),
            UserCacheRoot::Safe(fs::canonicalize(&cache).unwrap())
        );
        // `home-relocated` merely shares a string prefix with HOME. A component
        // comparison must treat it as a legitimate relocated cache instead.
        assert_eq!(
            validate_user_cache_root(&relocated, &home),
            UserCacheRoot::Safe(fs::canonicalize(&relocated).unwrap())
        );
    }

    #[test]
    fn test_destructive_cache_root_rejects_unsafe_paths_and_noops_when_missing() {
        use std::os::unix::fs::symlink;

        let (base, home, cache) = cache_root_fixture();
        let parent_component = PathBuf::from(format!("{}/../cache", home.display()));
        let current_component = PathBuf::from(format!("{}/./cache", home.display()));
        let file = home.join("not-a-directory");
        fs::write(&file, b"not a cache directory").unwrap();
        let final_link = home.join("cache-link");
        symlink(&cache, &final_link).unwrap();
        let ancestor_link = base.path().join("linked-home");
        symlink(&home, &ancestor_link).unwrap();

        for path in [PathBuf::from("cache"), parent_component, current_component] {
            assert_eq!(
                validate_user_cache_root(&path, &home),
                UserCacheRoot::Unsafe(UserCacheRootReason::InvalidPath),
                "{} must be rejected before filesystem traversal",
                path.display()
            );
        }
        assert_eq!(
            validate_user_cache_root(Path::new("/"), &home),
            UserCacheRoot::Unsafe(UserCacheRootReason::BroadPath)
        );
        assert_eq!(
            validate_user_cache_root(Path::new("/tmp"), &home),
            UserCacheRoot::Unsafe(UserCacheRootReason::BroadPath)
        );
        assert_eq!(
            validate_user_cache_root(Path::new("/etc/oxiclean-cache"), &home),
            UserCacheRoot::Unsafe(UserCacheRootReason::ProtectedPath)
        );
        assert_eq!(
            validate_user_cache_root(&home, &home),
            UserCacheRoot::Unsafe(UserCacheRootReason::HomeOrAncestor)
        );
        assert_eq!(
            validate_user_cache_root(base.path(), &home),
            UserCacheRoot::Unsafe(UserCacheRootReason::HomeOrAncestor)
        );
        assert_eq!(
            validate_user_cache_root(&final_link, &home),
            UserCacheRoot::Unsafe(UserCacheRootReason::Symlink)
        );
        assert_eq!(
            validate_user_cache_root(&ancestor_link.join("cache"), &home),
            UserCacheRoot::Unsafe(UserCacheRootReason::Symlink)
        );
        assert_eq!(
            validate_user_cache_root(&file, &home),
            UserCacheRoot::Unsafe(UserCacheRootReason::NotDirectory)
        );
        assert_eq!(
            validate_user_cache_root(&home.join("missing"), &home),
            UserCacheRoot::Missing
        );
    }

    #[test]
    fn test_destructive_cache_root_validates_home_before_using_it_as_a_boundary() {
        let (_base, _home, cache) = cache_root_fixture();
        let non_root_uid = effective_uid() + u32::from(effective_uid() == 0);

        assert_eq!(
            validate_user_cache_root(&cache, Path::new("/")),
            UserCacheRoot::Unsafe(UserCacheRootReason::BroadHome)
        );
        assert_eq!(
            validate_user_cache_root(&cache, Path::new("/var")),
            UserCacheRoot::Unsafe(UserCacheRootReason::BroadHome)
        );
        assert_eq!(
            validate_home_boundary(Path::new("/root"), non_root_uid),
            Err(UserCacheRootReason::RootHomeRequiresRoot)
        );
        assert_eq!(validate_home_location(Path::new("/root"), 0), Ok(()));
    }

    #[test]
    fn test_destructive_cache_root_rejects_a_root_owned_by_another_uid() {
        let (_base, home, cache) = cache_root_fixture();
        let other_uid = if effective_uid() == 0 { 1 } else { 0 };
        assert_eq!(
            validate_user_cache_root_for_uid(&cache, &home, other_uid),
            UserCacheRoot::Unsafe(UserCacheRootReason::HomeNotOwned)
        );
        assert_eq!(
            validate_user_cache_root_for_uid(&cache, &home, effective_uid()),
            UserCacheRoot::Safe(fs::canonicalize(&cache).unwrap())
        );
    }

    #[test]
    fn test_destructive_cache_root_rejects_reserved_directories_but_not_what_is_under_them() {
        let (_base, home, _) = cache_root_fixture();
        let trash = home.join(".local/share/Trash/files");
        fs::create_dir_all(&trash).unwrap();

        for reserved in [
            ".config",
            ".local",
            ".local/share",
            ".local/state",
            ".ssh",
            ".gnupg",
            "Documents",
            "Downloads",
            "Desktop",
        ] {
            let dir = home.join(reserved);
            fs::create_dir_all(&dir).unwrap();
            assert_eq!(
                validate_user_cache_root(&dir, &home),
                UserCacheRoot::Unsafe(UserCacheRootReason::Reserved),
                "{reserved}"
            );
        }
        assert_eq!(
            validate_user_cache_root(&trash, &home),
            UserCacheRoot::Safe(fs::canonicalize(&trash).unwrap())
        );
    }

    #[test]
    fn test_destructive_cache_root_outside_home_must_not_be_writable_by_others() {
        use crate::test_support::ModeGuard;

        let (base, home, _) = cache_root_fixture();
        let outside = base.path().join("shared");
        fs::create_dir_all(&outside).unwrap();
        for (mode, safe) in [(0o700, true), (0o775, true), (0o777, false)] {
            let _mode = ModeGuard::set(&outside, mode, 0o700);
            let expected = if safe {
                UserCacheRoot::Safe(fs::canonicalize(&outside).unwrap())
            } else {
                UserCacheRoot::Unsafe(UserCacheRootReason::WritableByOthers)
            };
            assert_eq!(
                validate_user_cache_root(&outside, &home),
                expected,
                "{mode:o}"
            );
        }
    }

    #[test]
    fn test_system_cache_root_allows_distfiles_but_not_system_or_home_directories() {
        let home = Path::new("/home/u");
        let refused = |path: &str| system_cache_root_refusal(Path::new(path), Some(home)).is_some();

        for allowed in [
            "/var/cache/distfiles",
            "/usr/portage/distfiles",
            "/srv/distfiles",
            "/home/u/distfiles",
        ] {
            assert!(!refused(allowed), "{allowed}");
        }
        for system in [
            "/",
            "/var",
            "/var/cache",
            "/var/lib/portage",
            "/usr",
            "/usr/portage",
            "/usr/share",
            "/etc",
            "/lib64",
            "/root",
            "/home",
            "/home/u",
        ] {
            assert!(refused(system), "{system}");
        }
    }

    #[test]
    fn test_system_path_matching_is_component_aware() {
        assert!(is_protected_system_path(Path::new("/lib64")));
        assert!(is_protected_system_path(Path::new("/var/cache/pacman")));
        assert!(!is_protected_system_path(Path::new("/etcetera/cache")));
        assert!(!is_protected_system_path(Path::new("/var/cacheish/cache")));
        assert!(is_protected_system_path(Path::new("/lost+found")));
        assert!(is_broad_root(Path::new("/var/tmp")));
        assert!(!is_broad_root(Path::new("/tmp/owned-cache")));
        assert!(!is_broad_root(Path::new("/var/tmp/owned-cache")));
    }

    #[test]
    fn test_projects_root_policy_allows_broad_dirs_but_not_system_trees() {
        for protected in [
            "/",
            "/root",
            "/root/code",
            "/etc",
            "/var/lib/x",
            "/usr/lib/x",
            "/usr/lib64",
            "/usr/libexec",
            "/usr/share",
            "/usr/include/x",
            "/lib64",
            "/lib32",
        ] {
            assert!(
                is_protected_projects_root(Path::new(protected)),
                "{protected} must be protected"
            );
        }
        for allowed in [
            "/home",
            "/opt",
            "/tmp/work",
            "/usr/local/src",
            "/usr/src",
            "/srv",
        ] {
            assert!(
                !is_protected_projects_root(Path::new(allowed)),
                "{allowed} must be allowed"
            );
        }
        assert!(!is_protected_projects_root(Path::new("/etcetera")));
    }

    #[test]
    fn test_user_cache_base_resolves_default_and_relocated_roots() {
        let (base, home, _) = cache_root_fixture();
        let default_cache = home.join(".cache");
        let relocated = base.path().join("relocated-cache");
        fs::create_dir_all(&default_cache).unwrap();
        fs::create_dir_all(&relocated).unwrap();
        let safe = |path: &Path| UserCacheRoot::Safe(fs::canonicalize(path).unwrap());

        assert_eq!(user_cache_base(Some(&home), None), safe(&default_cache));
        assert_eq!(
            user_cache_base(Some(&home), Some(Path::new(""))),
            safe(&default_cache)
        );
        assert_eq!(
            user_cache_base(Some(&home), Some(&relocated)),
            safe(&relocated)
        );
    }

    #[test]
    fn test_user_cache_base_refuses_relative_and_homeless_and_does_not_create_missing() {
        let (base, home, _) = cache_root_fixture();
        let missing = base.path().join("missing-cache");

        assert_eq!(
            user_cache_base(Some(&home), Some(&missing)),
            UserCacheRoot::Missing
        );
        assert!(!missing.exists());
        assert_eq!(
            user_cache_base(Some(&home), Some(Path::new("relative-cache"))),
            UserCacheRoot::Unsafe(UserCacheRootReason::InvalidPath)
        );
        assert_eq!(
            user_cache_base(None, Some(&missing)),
            UserCacheRoot::Unsafe(UserCacheRootReason::InvalidHomePath)
        );
    }

    #[test]
    fn test_data_home_ignores_relative_and_empty_values() {
        let home = Path::new("/home/u");
        let default = PathBuf::from("/home/u/.local/share");
        assert_eq!(data_home(home, None), default);
        assert_eq!(data_home(home, Some(Path::new(""))), default);
        assert_eq!(data_home(home, Some(Path::new("relative"))), default);
        assert_eq!(
            data_home(home, Some(Path::new("/srv/data"))),
            PathBuf::from("/srv/data")
        );
    }
}
