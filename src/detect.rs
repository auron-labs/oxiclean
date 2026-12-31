//! Read-only facts about the host: distro, AUR helpers, package-system markers, disk type.

use crate::mounts::MountTable;
use std::fs;
use std::path::Path;
use std::sync::OnceLock;

#[derive(Debug, Clone, PartialEq)]
pub(crate) enum Distro {
    Arch,
    Debian,
    Fedora,
    Suse,
    Nix,
    Void,
    Alpine,
    Gentoo,
    Solus,
    Clear,
    Unknown,
}

impl Distro {
    pub(crate) fn name(&self) -> &str {
        match self {
            Self::Arch => "Arch Linux",
            Self::Debian => "Debian/Ubuntu",
            Self::Fedora => "Fedora/RHEL",
            Self::Suse => "openSUSE/SLES",
            Self::Nix => "NixOS",
            Self::Void => "Void Linux",
            Self::Alpine => "Alpine Linux",
            Self::Gentoo => "Gentoo",
            Self::Solus => "Solus",
            Self::Clear => "Clear Linux",
            Self::Unknown => "Unknown",
        }
    }

    pub(crate) fn pkg_manager(&self) -> &str {
        match self {
            Self::Arch => "pacman",
            Self::Debian => "apt",
            Self::Fedora => "dnf/yum",
            Self::Suse => "zypper",
            Self::Nix => "nix",
            Self::Void => "xbps",
            Self::Alpine => "apk",
            Self::Gentoo => "portage",
            Self::Solus => "eopkg",
            Self::Clear => "swupd",
            Self::Unknown => "N/A",
        }
    }
}

/// The os-release(5) fields oxiclean uses, parsed once.
struct OsRelease {
    id: String,
    id_like: String,
    pretty_name: Option<String>,
}

impl OsRelease {
    fn parse(content: &str) -> Self {
        // os-release(5) permits single or double quotes; later assignments win.
        let value = |line: &str, key: &str| {
            line.strip_prefix(key)
                .and_then(|rest| rest.strip_prefix('='))
                .map(|v| v.trim_matches(|c| c == '"' || c == '\'').to_string())
        };
        let mut release = Self {
            id: String::new(),
            id_like: String::new(),
            pretty_name: None,
        };
        for line in content.lines() {
            if let Some(v) = value(line, "ID") {
                release.id = v.to_lowercase();
            } else if let Some(v) = value(line, "ID_LIKE") {
                release.id_like = v.to_lowercase();
            } else if let Some(v) = value(line, "PRETTY_NAME") {
                release.pretty_name = Some(v);
            }
        }
        release
    }

    /// `/etc/os-release` read once; an unreadable file parses as empty.
    fn current() -> &'static Self {
        static CURRENT: OnceLock<OsRelease> = OnceLock::new();
        CURRENT
            .get_or_init(|| Self::parse(&fs::read_to_string("/etc/os-release").unwrap_or_default()))
    }
}

fn classify(release: &OsRelease) -> Distro {
    let OsRelease { id, id_like, .. } = release;

    const ARCH: &[&str] = &[
        "arch",
        "manjaro",
        "endeavouros",
        "garuda",
        "artix",
        "cachyos",
        "arcolinux",
        "archcraft",
        "parabola",
        "hyperbola",
        "crystal",
        "bluestar",
        "archbang",
    ];
    const DEBIAN: &[&str] = &[
        "debian",
        "ubuntu",
        "linuxmint",
        "pop",
        "elementary",
        "zorin",
        "kali",
        "parrot",
        "deepin",
        "mx",
        "antix",
        "lmde",
        "devuan",
        "raspbian",
        "neon",
        "pureos",
        "tails",
        "peppermint",
        "bodhi",
        "sparky",
        "bunsen",
    ];
    const FEDORA: &[&str] = &[
        "fedora",
        "rhel",
        "centos",
        "rocky",
        "alma",
        "nobara",
        "ultramarine",
        "oracle",
        "scientific",
        "amazon",
        "eurolinux",
    ];
    const SUSE: &[&str] = &["sles", "suse"];

    if ARCH.contains(&id.as_str()) {
        return Distro::Arch;
    }
    if DEBIAN.contains(&id.as_str()) {
        return Distro::Debian;
    }
    if FEDORA.contains(&id.as_str()) {
        return Distro::Fedora;
    }
    if SUSE.contains(&id.as_str()) || id.starts_with("opensuse") {
        return Distro::Suse;
    }

    match id.as_str() {
        "nixos" => return Distro::Nix,
        "void" => return Distro::Void,
        "alpine" | "postmarketos" => return Distro::Alpine,
        "gentoo" | "funtoo" | "calculate" => return Distro::Gentoo,
        "solus" => return Distro::Solus,
        "clear-linux-os" => return Distro::Clear,
        _ => {}
    }

    if id_like.contains("arch") {
        return Distro::Arch;
    }
    if id_like.contains("debian") || id_like.contains("ubuntu") {
        return Distro::Debian;
    }
    if id_like.contains("fedora") || id_like.contains("rhel") {
        return Distro::Fedora;
    }
    if id_like.contains("suse") {
        return Distro::Suse;
    }

    Distro::Unknown
}

pub(crate) fn distro() -> Distro {
    classify(OsRelease::current())
}

fn pretty_name() -> String {
    OsRelease::current()
        .pretty_name
        .clone()
        .unwrap_or_else(|| "Unknown Linux".into())
}

/// An AUR helper we know how to clean, with the flags that helper actually
/// wants. The flags differ between helpers (see `trizen` below), so they belong
/// in the table rather than at the call site.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct AurHelper {
    /// Binary name, also used as the display label and cache-dir name.
    pub(crate) bin: &'static str,
    /// Safe clean: drop cached sources/builds, keep what is still installed.
    /// `None` when the helper has no command that cleans *its own* cache — see
    /// `aura`, which is handled through `prune_dirs` instead.
    pub(crate) clean: Option<&'static [&'static str]>,
    /// Aggressive clean, gated behind `--deep`: drop everything cached.
    pub(crate) deep_clean: Option<&'static [&'static str]>,
    /// Subdirectories of the helper's cache dir that we clear ourselves, for
    /// helpers whose CLI has no equivalent command. Build leftovers only —
    /// always safe, nothing here re-downloads.
    pub(crate) prune_dirs: &'static [&'static str],
    /// Extra subdirectories cleared only under `--deep`, because emptying them
    /// costs a re-download on the next build.
    pub(crate) prune_dirs_deep: &'static [&'static str],
}

/// Every AUR helper we support. Every installed helper is cleaned; the order
/// is display only.
const AUR_HELPERS: &[AurHelper] = &[
    AurHelper {
        bin: "paru",
        clean: Some(&["-Sc", "--noconfirm"]),
        deep_clean: Some(&["-Scc", "--noconfirm"]),
        prune_dirs: &[],
        prune_dirs_deep: &[],
    },
    AurHelper {
        bin: "yay",
        clean: Some(&["-Sc", "--noconfirm"]),
        deep_clean: Some(&["-Scc", "--noconfirm"]),
        prune_dirs: &[],
        prune_dirs_deep: &[],
    },
    AurHelper {
        // `-a` restricts the clean to trizen's own AUR cache. Without it,
        // trizen's clean also runs `pacman -Scc` on the shared pacman cache —
        // which removes EVERY cached package, including ones still installed.
        // That is --deep behaviour, and pkg_cache() already ran `pacman -Sc`.
        // https://github.com/trizen/trizen/blob/master/TRIZEN.md
        bin: "trizen",
        clean: Some(&["-Sca", "--noconfirm"]),
        deep_clean: Some(&["-Scca", "--noconfirm"]),
        prune_dirs: &[],
        prune_dirs_deep: &[],
    },
    AurHelper {
        bin: "pikaur",
        clean: Some(&["-Sc", "--noconfirm"]),
        deep_clean: Some(&["-Scc", "--noconfirm"]),
        prune_dirs: &[],
        prune_dirs_deep: &[],
    },
    AurHelper {
        // aura has no command that cleans aura's own cache, so we clear the
        // directories ourselves.
        //
        // Its `-C` family is the *downgrade* namespace, and `-Cc` there means
        // "keep the N most recent versions of each package" — it takes a
        // mandatory count (`clean: Option<usize>` in aura's own flags.rs) and
        // operates on `env.caches()`, i.e. the **pacman** cache. So `-Cc`
        // would (a) fail outright without a number, (b) duplicate the
        // `pacman -Sc` that pkg_cache already ran, and (c) still never touch
        // aura's own cache. `-Sc` is passed straight through to pacman for the
        // same reason — aura is a pacman superset.
        //
        // What actually grows is `~/.cache/aura/builds` (unpacked build trees),
        // `~/.cache/aura/cache` (built tarballs) and `~/.cache/aura/packages`
        // (AUR git clones). The last two cost a rebuild or a re-clone, so they
        // wait for `--deep`, matching how `--dev` gates its own caches.
        //
        // Two sibling dirs are deliberately absent from both lists because they
        // are state, not cache: `snapshots/` holds user-saved restore points
        // that `-B` restores from, and `hashes/` is the bookkeeping that tells
        // aura when each AUR package was last built. Clearing `packages/` is
        // relative to the cache dir, so an `AURDEST` that relocates the clones
        // elsewhere simply finds nothing here rather than deleting the wrong
        // tree.
        // https://github.com/fosskers/aura → rust/aura-pm/src/dirs.rs
        bin: "aura",
        clean: None,
        deep_clean: None,
        prune_dirs: &["builds"],
        prune_dirs_deep: &["cache", "packages"],
    },
];

/// Everything detected once at startup and handed to the operations.
pub(crate) struct SystemInfo {
    pub(crate) pretty_name: String,
    pub(crate) distro: Distro,
    /// Empty off Arch, where AUR helpers do not apply.
    pub(crate) aur_helpers: Vec<AurHelper>,
    pub(crate) has_flatpak: bool,
    pub(crate) has_snap: bool,
    pub(crate) has_nix: bool,
    pub(crate) disk_type: DiskType,
}

impl SystemInfo {
    pub(crate) fn detect() -> Self {
        let distro = distro();
        Self {
            pretty_name: pretty_name(),
            aur_helpers: if distro == Distro::Arch {
                aur_helpers()
            } else {
                Vec::new()
            },
            distro,
            has_flatpak: has_flatpak(),
            has_snap: has_snap(),
            has_nix: has_nix(),
            disk_type: detect_root_disk_type(),
        }
    }
}

/// Every AUR helper installed on this system, in [`AUR_HELPERS`] order.
///
/// Looked up on the user's `PATH`, so that a helper kept outside the system
/// directories still has its cache protected. It is not run from there.
fn aur_helpers() -> Vec<AurHelper> {
    AUR_HELPERS
        .iter()
        .copied()
        .filter(|h| crate::exec::which(h.bin))
        .collect()
}

fn has_flatpak() -> bool {
    crate::exec::which_trusted("flatpak")
}

fn has_snap() -> bool {
    crate::exec::which_trusted("snap")
}

/// Check if Nix is installed (the /nix/store directory is the unambiguous marker)
fn has_nix() -> bool {
    Path::new("/nix/store").exists()
}

/// Detect if the Nix install is multi-user (has a daemon socket)
pub(crate) fn nix_is_multiuser() -> bool {
    Path::new("/nix/var/nix/daemon-socket/socket").exists()
        || Path::new("/run/nix-daemon.socket").exists()
}

/// True on an OSTree-based atomic system (Fedora Silverblue, Kinoite, Bazzite,
/// and other rpm-ostree variants). The kernel/initramfs drops `/run/ostree-booted`
/// only when booted into an OSTree deployment, so it's the unambiguous marker —
/// same spirit as the `/nix/store` check for Nix. These systems report as their
/// base distro (Fedora) by ID, but their storage is reclaimed with
/// `rpm-ostree cleanup`, not `dnf clean`.
pub(crate) fn is_ostree() -> bool {
    Path::new("/run/ostree-booted").exists()
}

/// True when the root filesystem is mounted read-only — the hallmark of an
/// image-based immutable system (SteamOS, openSUSE MicroOS, …). We check `/usr`
/// specifically because that's the tree these systems lock down; on a normal
/// system `/usr` has no separate mount and this resolves to `/` (read-write).
/// Returns false if the mount table can't be read, so a normal system is never
/// mistaken for an immutable one.
pub(crate) fn is_readonly_rootfs() -> bool {
    MountTable::load().is_some_and(|mounts| path_is_readonly(&mounts, Path::new("/usr")))
}

// SSD/HDD/NVMe are universally recognised industry acronyms; the
// idiomatic Rust spellings (Ssd, Hdd, Nv_me) are harder to read.
#[allow(clippy::upper_case_acronyms)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum DiskType {
    NVMe,
    SSD,
    HDD,
    Unknown,
}

/// Classify a disk from `/sys/block/<name>/queue/rotational` and its block-device name.
///
/// NVMe is detected by name prefix because some NVMe drives report
/// `rotational=1` due to kernel quirks. Anything else falls back to the
/// rotational flag.
fn disk_type_from_rotational(rotational: &str, block_name: &str) -> DiskType {
    if block_name.starts_with("nvme") {
        return DiskType::NVMe;
    }
    match rotational.trim() {
        "0" => DiskType::SSD,
        "1" => DiskType::HDD,
        _ => DiskType::Unknown,
    }
}

/// The parent block-device name of a device path.
///
/// Examples:
/// * `/dev/sda3`       → `sda`
/// * `/dev/sdb`        → `sdb`
/// * `/dev/nvme0n1p2`  → `nvme0n1`
/// * `/dev/nvme0n1`    → `nvme0n1`
/// * `/dev/mmcblk0p1`  → `mmcblk0`
fn extract_block_name(device: &str) -> String {
    let name = device.trim_start_matches("/dev/");

    if name.starts_with("nvme") || name.starts_with("mmcblk") {
        if let Some(pos) = name.rfind('p') {
            if !name[pos + 1..].is_empty() && name[pos + 1..].chars().all(|c| c.is_ascii_digit()) {
                return name[..pos].to_string();
            }
        }
        return name.to_string();
    }

    name.trim_end_matches(|c: char| c.is_ascii_digit())
        .to_string()
}

/// The device backing the topmost mount at exactly `mount_point`, if any.
fn mount_device(mounts: &MountTable, mount_point: &str) -> Option<String> {
    mounts
        .at(Path::new(mount_point))
        .map(|entry| entry.source.clone())
}

/// Whether the mount covering `path` (longest prefix, so `/usr` resolves to its
/// own mount if one exists, otherwise `/`) is read-only. A mount whose options
/// are neither `ro` nor `rw` counts as writable.
fn path_is_readonly(mounts: &MountTable, path: &Path) -> bool {
    mounts
        .covering(path)
        .is_some_and(|entry| entry.writable == Some(false))
}

/// The type of the disk that hosts `/home` (falling back to `/`);
/// `Unknown` if anything can't be read.
fn detect_root_disk_type() -> DiskType {
    let Some(mounts) = MountTable::load() else {
        return DiskType::Unknown;
    };

    let device = mount_device(&mounts, "/home")
        .or_else(|| mount_device(&mounts, "/"))
        .unwrap_or_default();

    let block_name = extract_block_name(&device);
    if block_name.is_empty() {
        return DiskType::Unknown;
    }

    let rotational = fs::read_to_string(format!("/sys/block/{}/queue/rotational", block_name))
        .unwrap_or_default();

    disk_type_from_rotational(&rotational, &block_name)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_support::{isolated, write_executable};

    fn distro_from_str(content: &str) -> Distro {
        classify(&OsRelease::parse(content))
    }

    // ── AUR helper table ──

    #[test]
    fn test_a_helper_outside_the_system_directories_is_still_detected() {
        let Some(_) = isolated(
            concat!(
                module_path!(),
                "::test_a_helper_outside_the_system_directories_is_still_detected"
            ),
            "",
            |dir| {
                write_executable(&dir.join("aura"), "#!/bin/sh\n");
                vec![("PATH", dir.into())]
            },
        ) else {
            return;
        };
        let names: Vec<&str> = aur_helpers().iter().map(|h| h.bin).collect();
        assert_eq!(names, ["aura"]);
    }

    #[test]
    fn test_pruned_dirs_never_include_user_state() {
        // `snapshots/` holds user-saved package restore points that aura's `-B`
        // restores from, and `hashes/` is build bookkeeping — both are state, not
        // cache. Nothing we prune may name either, in the safe or the deep list.
        for h in AUR_HELPERS {
            for dir in h.prune_dirs.iter().chain(h.prune_dirs_deep.iter()) {
                assert_ne!(*dir, "snapshots", "{} would delete restore points", h.bin);
                assert_ne!(*dir, "hashes", "{} would delete build bookkeeping", h.bin);
                assert!(
                    !dir.is_empty() && !dir.contains('/') && !dir.contains(".."),
                    "{} has a prune dir that is not a plain child name: {:?}",
                    h.bin,
                    dir
                );
            }
        }
    }

    #[test]
    fn test_hand_pruned_helpers_never_share_a_dir_between_modes() {
        // A dir listed in both lists would be cleared twice in a --deep run.
        for h in AUR_HELPERS {
            for d in h.prune_dirs_deep {
                assert!(
                    !h.prune_dirs.contains(d),
                    "{} lists {:?} in both prune lists",
                    h.bin,
                    d
                );
            }
        }
    }

    #[test]
    fn test_every_helper_is_cleanable_exactly_one_way() {
        // A helper must either drive its own clean command or be pruned by
        // directory — never both (double work) and never neither (silently
        // reports "already clean" forever).
        for h in AUR_HELPERS {
            let by_command = h.clean.is_some();
            let by_prune = !h.prune_dirs.is_empty();
            assert!(
                by_command != by_prune,
                "{} must be cleaned by exactly one mechanism",
                h.bin
            );
            // Deep flags only make sense alongside a safe counterpart.
            if h.clean.is_none() {
                assert!(h.deep_clean.is_none(), "{} has orphaned deep flags", h.bin);
            }
        }
    }

    #[test]
    fn test_command_helpers_are_noninteractive_and_distinct() {
        // A missing --noconfirm would hang a --yes/cron run waiting on stdin,
        // and a helper whose deep flags equal its safe flags would silently
        // apply deep behaviour to every plain run.
        for h in AUR_HELPERS {
            let (Some(clean), Some(deep)) = (h.clean, h.deep_clean) else {
                continue;
            };
            assert!(
                clean.contains(&"--noconfirm"),
                "{} safe clean would block on stdin",
                h.bin
            );
            assert!(
                deep.contains(&"--noconfirm"),
                "{} deep clean would block on stdin",
                h.bin
            );
            assert_ne!(
                clean, deep,
                "{} would apply deep behaviour on a plain run",
                h.bin
            );
        }
    }

    #[test]
    fn distro_from_exact_id() {
        assert_eq!(
            distro_from_str("ID=arch\nPRETTY_NAME=\"Arch Linux\"\n"),
            Distro::Arch
        );
        assert_eq!(distro_from_str("ID=cachyos\n"), Distro::Arch);
        assert_eq!(distro_from_str("ID=linuxmint\n"), Distro::Debian);
        assert_eq!(distro_from_str("ID=funtoo\n"), Distro::Gentoo);
    }

    #[test]
    fn opensuse_ids_match_by_prefix() {
        for id in ["opensuse-tumbleweed", "opensuse-leap", "opensuse-slowroll"] {
            assert_eq!(distro_from_str(&format!("ID={id}\n")), Distro::Suse, "{id}");
        }
        assert_eq!(distro_from_str("ID=sles\n"), Distro::Suse);
    }

    #[test]
    fn unlisted_derivative_falls_back_to_id_like() {
        assert_eq!(
            distro_from_str("ID=newmint\nID_LIKE=\"ubuntu debian\"\n"),
            Distro::Debian
        );
        assert_eq!(distro_from_str("ID=newarch\nID_LIKE=arch\n"), Distro::Arch);
    }

    #[test]
    fn unknown_or_missing_os_release_is_unknown() {
        assert_eq!(
            distro_from_str("ID=somethingweird\nID_LIKE=alsounknown\n"),
            Distro::Unknown
        );
        assert_eq!(distro_from_str(""), Distro::Unknown);
    }

    #[test]
    fn single_and_double_quoted_values_are_unquoted() {
        // Gentoo ships `ID='gentoo'`; os-release(5) allows either quote style.
        assert_eq!(distro_from_str("ID='gentoo'\nID_LIKE=''\n"), Distro::Gentoo);
        assert_eq!(distro_from_str("ID=\"gentoo\"\n"), Distro::Gentoo);
        assert_eq!(
            distro_from_str("ID=somenewthing\nID_LIKE='ubuntu debian'\n"),
            Distro::Debian
        );
    }

    #[test]
    fn pretty_name_is_unquoted_and_optional() {
        let release = OsRelease::parse("ID=arch\nPRETTY_NAME='Arch Linux'\n");
        assert_eq!(release.pretty_name.as_deref(), Some("Arch Linux"));
        assert_eq!(OsRelease::parse("ID=arch\n").pretty_name, None);
    }

    // ── DiskType: rotational parsing (pure) ──

    #[test]
    fn test_disk_type_rotational_with_trailing_newline() {
        // /sys/block/*/queue/rotational always ends with '\n' — must be trimmed.
        assert_eq!(disk_type_from_rotational("0\n", "sda"), DiskType::SSD);
        assert_eq!(disk_type_from_rotational("1\n", "sda"), DiskType::HDD);
    }

    #[test]
    fn test_disk_type_nvme_by_name() {
        // NVMe is identified by the block-name prefix, regardless of the
        // rotational flag (some buggy NVMe report rotational=1).
        assert_eq!(disk_type_from_rotational("0", "nvme0n1"), DiskType::NVMe);
        assert_eq!(disk_type_from_rotational("1", "nvme0n1"), DiskType::NVMe);
    }

    #[test]
    fn test_disk_type_unknown_on_garbage() {
        assert_eq!(
            disk_type_from_rotational("garbage", "sda"),
            DiskType::Unknown
        );
        assert_eq!(disk_type_from_rotational("", "sda"), DiskType::Unknown);
    }

    // ── block_name extraction (pure) ──

    #[test]
    fn test_extract_block_name_sata() {
        assert_eq!(extract_block_name("/dev/sda3"), "sda");
        assert_eq!(extract_block_name("/dev/sdb"), "sdb");
        assert_eq!(extract_block_name("/dev/sda12"), "sda");
    }

    #[test]
    fn test_extract_block_name_nvme() {
        assert_eq!(extract_block_name("/dev/nvme0n1p2"), "nvme0n1");
        assert_eq!(extract_block_name("/dev/nvme0n1"), "nvme0n1");
        assert_eq!(extract_block_name("/dev/nvme1n1p15"), "nvme1n1");
    }

    #[test]
    fn test_extract_block_name_mmcblk() {
        // SD cards, eMMC.
        assert_eq!(extract_block_name("/dev/mmcblk0p1"), "mmcblk0");
        assert_eq!(extract_block_name("/dev/mmcblk0"), "mmcblk0");
    }

    #[test]
    fn test_extract_block_name_empty() {
        // Empty / unparseable input must not panic and must round-trip cleanly.
        assert_eq!(extract_block_name(""), "");
    }

    #[test]
    fn test_readonly_requires_a_definite_ro_mount() {
        // Mount options that are neither `ro` nor `rw` leave writability unknown,
        // which must not be reported as a read-only root.
        let mounts = MountTable::parse("22 1 8:2 / / rw - ext4 /dev/sda2 relatime\n").unwrap();
        assert!(!path_is_readonly(&mounts, Path::new("/usr")));
    }
}
