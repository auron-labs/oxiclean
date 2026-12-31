//! Maven's local repository, which mixes what Maven downloaded with what was
//! installed on this machine (`mvn install`, `install:install-file`) and
//! cannot be downloaded again.
//!
//! Each version directory has a `_remote.repositories` record naming the
//! repository every file came from, left empty for what was installed here.
//! Only a version whose record names a repository for everything in it is
//! removed; anything else stays.

use std::collections::{BTreeMap, BTreeSet, HashSet};
use std::ffi::OsStr;
use std::fs;
use std::path::{Path, PathBuf};

use super::scope::{self, Ctx};
use super::{DevCache, Held, Tool};
use crate::mounts::MountTable;
use crate::output;
use crate::removal::MeasuredContents;

const RECORD: &str = "_remote.repositories";

/// No real record is anywhere near this size; a larger one is not read.
const RECORD_MAX: u64 = 64 * 1024;

/// What Maven keeps beside an artifact without listing it in the record.
const SIDECARS: [&str; 6] = ["sha1", "md5", "sha256", "sha512", "asc", "lastUpdated"];

/// The files a record lists (`name>repository=`), provided every one of them
/// names a repository. `None` for anything else.
fn downloaded_files(record: &str) -> Option<HashSet<&str>> {
    let mut files = HashSet::new();
    for line in record.lines().map(str::trim) {
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        let (name, rest) = line.rsplit_once('>')?;
        let (repository, _) = rest.split_once('=')?;
        if name.is_empty() || repository.is_empty() {
            return None;
        }
        files.insert(name);
    }
    (!files.is_empty()).then_some(files)
}

fn is_sidecar(name: &str) -> bool {
    name.rsplit_once('.')
        .is_some_and(|(_, extension)| SIDECARS.contains(&extension))
}

/// One directory of the repository. Links are neither files nor directories
/// here, so they are never entered.
#[derive(Default)]
struct Listing {
    files: Vec<String>,
    subdirs: Vec<PathBuf>,
}

impl Listing {
    fn read(dir: &Path) -> Option<Self> {
        let mut listing = Self::default();
        for entry in fs::read_dir(dir).ok()?.flatten() {
            match entry.file_type() {
                Ok(kind) if kind.is_dir() => listing.subdirs.push(entry.path()),
                Ok(kind) if kind.is_file() => listing
                    .files
                    .push(entry.file_name().to_string_lossy().into_owned()),
                _ => {}
            }
        }
        Some(listing)
    }

    fn has_record(&self) -> bool {
        self.files.iter().any(|file| file == RECORD)
    }

    /// Whether this is a version directory whose record shows that everything
    /// in it was downloaded.
    fn is_downloaded(&self, dir: &Path) -> bool {
        if !self.has_record() || !self.subdirs.is_empty() {
            return false;
        }
        let record = dir.join(RECORD);
        if !fs::symlink_metadata(&record)
            .is_ok_and(|metadata| metadata.is_file() && metadata.len() <= RECORD_MAX)
        {
            return false;
        }
        let Ok(text) = fs::read_to_string(&record) else {
            return false;
        };
        downloaded_files(&text).is_some_and(|listed| {
            self.files
                .iter()
                .all(|file| file == RECORD || listed.contains(file.as_str()) || is_sidecar(file))
        })
    }
}

#[derive(Default)]
struct Repository {
    /// The version directories that can be downloaded again.
    downloaded: Vec<PathBuf>,
    /// How many others there are.
    kept: usize,
}

/// Walk the repository below `root`, not entering the mount points `mounted`.
fn read_repository(root: &Path, mounted: &[PathBuf]) -> Repository {
    let mut repository = Repository::default();
    let mut stack = Listing::read(root).unwrap_or_default().subdirs;
    while let Some(dir) = stack.pop() {
        if mounted.contains(&dir) {
            continue;
        }
        let Some(listing) = Listing::read(&dir) else {
            continue;
        };
        #[expect(
            clippy::case_sensitive_file_extension_comparisons,
            reason = "Maven writes these extensions in lower case"
        )]
        let unrecorded_artifact = listing.subdirs.is_empty()
            && listing
                .files
                .iter()
                .any(|file| file.ends_with(".pom") || file.ends_with(".jar"));
        if listing.is_downloaded(&dir) {
            repository.downloaded.push(dir);
        } else if listing.has_record() || unrecorded_artifact {
            repository.kept += 1;
        } else {
            stack.extend(listing.subdirs);
        }
    }
    repository
}

/// The row's size is that of the versions a clean would remove.
pub(super) fn scan(
    ctx: &Ctx,
    tool: &'static Tool,
    paths: Option<Vec<PathBuf>>,
) -> Option<DevCache> {
    let Some(roots) = paths.and_then(|paths| ctx.validate(paths)) else {
        ctx.warn(tool.name);
        return None;
    };
    let root = roots.first()?;
    let mounted =
        MountTable::load().map_or_else(Vec::new, |mounts| mounts.mount_points_below(root));
    let mut versions: BTreeMap<PathBuf, HashSet<_>> = BTreeMap::new();
    for version in read_repository(root, &mounted).downloaded {
        let (parent, name) = version.parent().zip(version.file_name())?;
        versions
            .entry(parent.to_path_buf())
            .or_default()
            .insert(name.to_os_string());
    }
    let snapshots = versions
        .iter()
        .map(|(parent, names)| {
            MeasuredContents::scan_selected(parent, |name: &OsStr, _| names.contains(name))
        })
        .collect::<Result<Vec<_>, _>>();
    let Ok(snapshots) = snapshots else {
        ctx.warn(tool.name);
        return None;
    };
    let size: u64 = snapshots.iter().map(MeasuredContents::bytes).sum();
    (size > 0).then(|| DevCache::new(tool, size, roots.clone(), roots, Held::Measured(snapshots)))
}

/// Remove the scanned versions that can still be downloaded again, and the
/// groupId directories that leaves empty.
pub(super) fn clean(c: &mut DevCache, ctx: &Ctx) -> u64 {
    let Some(root) = c.roots.first().cloned() else {
        return 0;
    };
    let Some(mounts) = MountTable::load() else {
        output::error(&format!(
            "Could not read the list of mounts, so {} was left alone",
            root.display()
        ));
        return 0;
    };
    let repository = read_repository(&root, &mounts.mount_points_below(&root));
    let freed = scope::clean_measured(c, ctx, |version, _| {
        Listing::read(version).is_some_and(|listing| listing.is_downloaded(version))
    });
    remove_empty_parents(&repository.downloaded, &root);
    if repository.kept > 0 {
        output::info(&format!(
            "{}: kept {} artifact(s) installed on this machine or of unknown origin — they cannot be downloaded again",
            c.name, repository.kept
        ));
    }
    freed
}

/// `remove_dir` takes only an empty directory, so whatever still holds something
/// stays. `root` itself is never removed.
fn remove_empty_parents(versions: &[PathBuf], root: &Path) {
    let parents: BTreeSet<&Path> = versions
        .iter()
        .flat_map(|version| {
            version
                .ancestors()
                .skip(1)
                .take_while(|parent| *parent != root)
        })
        .collect();
    // A directory sorts after the one it is in, so the innermost come first.
    for parent in parents.iter().rev() {
        let _ = fs::remove_dir(parent);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::dev::clean_row;
    use crate::dev::scope::tests::{cache_in, ctx, idle};
    use crate::dev::tools::MAVEN;
    use crate::removal::dir_size;
    use std::os::unix::fs::symlink;
    use tempfile::TempDir;

    const DOWNLOADED: &str = "org/apache/lang/3.12.0";

    /// Files of versions installed here, without a record, and downloaded but
    /// with a file the record does not list.
    const KEPT_FILES: [&str; 5] = [
        "com/me/app/1.0/app-1.0.jar",
        "com/me/app/1.0/_remote.repositories",
        "com/me/lib/2.0/lib-2.0.jar",
        "io/x/y/1.0/y-1.0.jar",
        "io/x/y/1.0/y-1.0-extra.jar",
    ];

    /// One version of each kind.
    fn mixed_repository(base: &TempDir) -> PathBuf {
        cache_in(
            base,
            "repository",
            &[
                (
                    "org/apache/lang/3.12.0/_remote.repositories",
                    b"#note\nlang.jar>central=\nlang.pom>other=\n",
                ),
                ("org/apache/lang/3.12.0/lang.jar", b"jar"),
                ("org/apache/lang/3.12.0/lang.pom", b"pom"),
                ("org/apache/lang/3.12.0/lang.jar.sha1", b"sum"),
                ("org/apache/lang/3.12.0/lang.pom.lastUpdated", b"note"),
                ("org/apache/lang/maven-metadata-central.xml", b"meta"),
                ("com/me/app/1.0/_remote.repositories", b"app-1.0.jar>=\n"),
                ("com/me/app/1.0/app-1.0.jar", b"jar"),
                ("com/me/lib/2.0/lib-2.0.jar", b"jar"),
                ("io/x/y/1.0/_remote.repositories", b"y-1.0.jar>central=\n"),
                ("io/x/y/1.0/y-1.0.jar", b"jar"),
                ("io/x/y/1.0/y-1.0-extra.jar", b"mine"),
            ],
        )
    }

    fn deep_ctx(base: &TempDir) -> Ctx {
        let mut ctx = ctx(base, idle);
        ctx.deep = true;
        ctx
    }

    fn row(ctx: &Ctx, repository: &Path) -> Option<DevCache> {
        scan(ctx, &MAVEN, Some(vec![repository.to_path_buf()]))
    }

    #[test]
    fn a_record_counts_only_when_every_file_names_a_repository() {
        assert_eq!(
            downloaded_files("#c\r\n\n a.jar>central= \r\nb.pom>other=\n"),
            Some(HashSet::from(["a.jar", "b.pom"]))
        );
        for record in [
            "a.jar>=\n",
            "a.jar>central=\na.pom>=\n",
            "",
            "# only a comment\n",
            "a.jar\n",
            "a.jar>central\n",
            ">central=\n",
            "garbage\na.jar>central=\n",
        ] {
            assert_eq!(downloaded_files(record), None, "{record:?}");
        }
    }

    #[test]
    fn an_oversized_record_or_a_nested_directory_keeps_the_version() {
        let base = tempfile::tempdir().unwrap();
        let big = format!("a.jar>central=\n#{}\n", "x".repeat(70_000));
        let repository = cache_in(
            &base,
            "repository",
            &[
                ("g/a/1.0/_remote.repositories", big.as_bytes()),
                ("g/a/1.0/a.jar", b"jar"),
                ("g/b/1.0/_remote.repositories", b"b.jar>central=\n"),
                ("g/b/1.0/b.jar", b"jar"),
                ("g/b/1.0/deeper/c.jar", b"inside"),
            ],
        );

        let read = read_repository(&repository, &[]);
        assert!(read.downloaded.is_empty(), "{:?}", read.downloaded);
        assert_eq!(read.kept, 2);
    }

    #[test]
    fn only_downloaded_versions_are_counted_and_removed() {
        let base = tempfile::tempdir().unwrap();
        let ctx = deep_ctx(&base);
        let repository = mixed_repository(&base);
        let downloaded = dir_size(&repository.join(DOWNLOADED));
        assert_eq!(read_repository(&repository, &[]).kept, 3);

        let mut row = row(&ctx, &repository).unwrap();
        assert_eq!(row.size, downloaded);
        assert_eq!(clean_row(&mut row, &ctx), downloaded);

        assert!(!repository.join(DOWNLOADED).exists());
        assert!(repository
            .join("org/apache/lang/maven-metadata-central.xml")
            .is_file());
        for kept in KEPT_FILES {
            assert!(repository.join(kept).is_file(), "{kept} was removed");
        }
    }

    #[test]
    fn emptied_group_directories_go_and_the_repository_stays() {
        let base = tempfile::tempdir().unwrap();
        let ctx = deep_ctx(&base);
        let repository = cache_in(
            &base,
            "repository",
            &[
                ("org/a/1.0/_remote.repositories", b"a.jar>central=\n"),
                ("org/a/1.0/a.jar", b"jar"),
                ("org/a/2.0/_remote.repositories", b"a.jar>central=\n"),
                ("org/a/2.0/a.jar", b"jar"),
            ],
        );

        let mut row = row(&ctx, &repository).unwrap();
        assert!(clean_row(&mut row, &ctx) > 0);
        assert!(repository.is_dir());
        assert_eq!(fs::read_dir(&repository).unwrap().count(), 0);
    }

    #[test]
    fn a_version_installed_over_since_the_scan_is_kept() {
        let base = tempfile::tempdir().unwrap();
        let ctx = deep_ctx(&base);
        let repository = mixed_repository(&base);
        let mut row = row(&ctx, &repository).unwrap();
        let version = repository.join(DOWNLOADED);
        fs::write(version.join(RECORD), "lang.jar>=\nlang.pom>=\n").unwrap();

        assert_eq!(clean_row(&mut row, &ctx), 0);
        assert!(version.join("lang.jar").is_file());
    }

    #[test]
    fn links_and_mount_points_are_not_entered() {
        let base = tempfile::tempdir().unwrap();
        let ctx = deep_ctx(&base);
        let repository = mixed_repository(&base);
        let outside = cache_in(
            &base,
            "outside",
            &[
                ("1.0/_remote.repositories", b"a.jar>central=\n"),
                ("1.0/a.jar", b"jar"),
            ],
        );
        symlink(&outside, repository.join("outside")).unwrap();

        let mounted = read_repository(&repository, &[repository.join(DOWNLOADED)]);
        assert!(mounted.downloaded.is_empty(), "{:?}", mounted.downloaded);

        clean_row(&mut row(&ctx, &repository).unwrap(), &ctx);
        assert!(outside.join("1.0/a.jar").is_file());
        assert!(repository.join("outside").is_symlink());
    }

    #[test]
    fn a_repository_of_local_installs_has_no_row() {
        let base = tempfile::tempdir().unwrap();
        let ctx = deep_ctx(&base);
        let repository = cache_in(
            &base,
            "repository",
            &[
                ("com/me/app/1.0/_remote.repositories", b"app.jar>=\n"),
                ("com/me/app/1.0/app.jar", b"x"),
            ],
        );

        assert!(row(&ctx, &repository).is_none());
    }
}
