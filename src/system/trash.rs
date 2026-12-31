use std::path::{Path, PathBuf};

use colored::Colorize;

use crate::cli::RunOptions;
use crate::{output, removal, roots};

pub(crate) fn trash(opts: RunOptions) -> u64 {
    output::section("Trash");

    let Some(home) = roots::home_dir() else {
        output::error("Cannot determine HOME directory");
        return 0;
    };

    let data_home = std::env::var_os("XDG_DATA_HOME");
    trash_at_home(&home, data_home.as_deref().map(Path::new), opts.dry_run)
}

/// Scan only the roots accepted by the shared HOME/root validator. Each root
/// keeps its path alongside its snapshot for the final action check.
fn trash_manifests(
    home: &Path,
    data_home: Option<&Path>,
) -> Vec<(PathBuf, removal::MeasuredContents)> {
    let data_home = roots::data_home(home, data_home);
    let mut manifests = Vec::new();
    for path in [
        data_home.join("Trash/files"),
        data_home.join("Trash/info"),
        home.join(".Trash"),
    ] {
        match roots::validate_user_cache_root(&path, home) {
            // Lenient: what cannot be read does not keep the rest in the trash,
            // and is reported when it cannot be removed.
            roots::UserCacheRoot::Safe(root) => {
                match removal::MeasuredContents::scan_selected_lenient(&root, |_, _| true) {
                    Ok(manifest) => manifests.push((path, manifest)),
                    Err(error) => {
                        output::error(&format!("Cannot read {}: {error}", path.display()));
                    }
                }
            }
            roots::UserCacheRoot::Missing => {}
            roots::UserCacheRoot::Unsafe(_) => output::skip(&format!(
                "Skipped Trash root {}: unsafe or unreadable",
                path.display()
            )),
        }
    }
    manifests
}

fn remove_trash_manifests(
    home: &Path,
    manifests: Vec<(PathBuf, removal::MeasuredContents)>,
) -> u64 {
    let mut freed = 0u64;
    for (path, manifest) in manifests {
        // An ancestor may have changed since scanning; refuse an unvalidated
        // path even if the root identity in the snapshot still matches.
        if matches!(
            roots::validate_user_cache_root(&path, home),
            roots::UserCacheRoot::Safe(_)
        ) {
            freed = freed.saturating_add(manifest.remove());
        }
    }
    freed
}

/// Explicit HOME seam: no test needs to change the process environment.
fn trash_at_home(home: &Path, data_home: Option<&Path>, dry_run: bool) -> u64 {
    let manifests = trash_manifests(home, data_home);
    let total_size = manifests.iter().fold(0u64, |total, (_, manifest)| {
        total.saturating_add(manifest.bytes())
    });

    if total_size == 0 {
        output::success("Trash is empty");
        return 0;
    }

    output::info(&format!(
        "Trash size: {}",
        output::format_size(total_size).yellow()
    ));

    if dry_run {
        output::info(&format!(
            "[DRY RUN] Would free {}",
            output::format_size(total_size)
        ));
        return 0;
    }

    let mark = output::failure_count();
    let freed = remove_trash_manifests(home, manifests);

    output::freed(freed, mark);
    freed
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_support::{block, on_disk};
    use std::fs;
    use tempfile::TempDir;

    fn fixture() -> (TempDir, PathBuf, PathBuf) {
        let tmp = tempfile::tempdir().unwrap();
        let base = tmp.path().to_path_buf();
        let home = base.join("home");
        fs::create_dir_all(&home).unwrap();
        (tmp, base, home)
    }

    #[test]
    fn test_trash_explicit_home_dry_run_and_action_use_all_three_roots() {
        use std::os::unix::fs::symlink;

        let (_tmp, base, home) = fixture();
        let files = home.join(".local/share/Trash/files");
        let info = home.join(".local/share/Trash/info");
        let legacy = home.join(".Trash");
        for dir in [&files, &info, &legacy] {
            fs::create_dir_all(dir).unwrap();
        }
        fs::create_dir(files.join("nested")).unwrap();
        fs::write(files.join("nested/item"), vec![0; 30]).unwrap();
        fs::write(info.join("item.trashinfo"), vec![0; 40]).unwrap();
        fs::write(legacy.join("old"), vec![0; 50]).unwrap();
        let outside = base.join("outside");
        fs::write(&outside, vec![0; 1000]).unwrap();
        symlink(&outside, files.join("linked")).unwrap();
        let expected = 3 * block() + on_disk(&files.join("linked"));

        let manifests = trash_manifests(&home, None);
        assert_eq!(manifests.len(), 3);
        assert_eq!(
            manifests
                .iter()
                .map(|(_, manifest)| manifest.bytes())
                .sum::<u64>(),
            expected
        );
        assert_eq!(trash_at_home(&home, None, true), 0);
        assert!(files.join("nested/item").exists());
        assert!(info.join("item.trashinfo").exists());
        assert!(legacy.join("old").exists());
        assert_eq!(trash_at_home(&home, None, false), expected);
        assert!(outside.exists());
        for dir in [&files, &info, &legacy] {
            assert!(dir.is_dir());
            assert_eq!(fs::read_dir(dir).unwrap().count(), 0);
        }
    }

    #[test]
    fn test_trash_custom_data_home_cleans_independent_entries_and_legacy() {
        let (_tmp, base, home) = fixture();
        let data_home = base.join("custom-data");
        let files = data_home.join("Trash/files");
        let info = data_home.join("Trash/info");
        let legacy = home.join(".Trash");
        for dir in [&files, &info, &legacy] {
            fs::create_dir_all(dir).unwrap();
        }
        fs::write(files.join("orphan"), vec![0; 20]).unwrap();
        fs::write(info.join("stray.trashinfo"), vec![0; 30]).unwrap();
        fs::write(legacy.join("old"), vec![0; 40]).unwrap();

        assert_eq!(trash_at_home(&home, Some(&data_home), false), 3 * block());
        for dir in [&files, &info, &legacy] {
            assert!(dir.is_dir());
            assert_eq!(fs::read_dir(dir).unwrap().count(), 0);
        }
    }

    #[test]
    fn test_trash_invalid_or_absent_data_home_uses_default() {
        let (_tmp, _, home) = fixture();
        let files = home.join(".local/share/Trash/files");
        let info = home.join(".local/share/Trash/info");
        fs::create_dir_all(&files).unwrap();
        fs::create_dir_all(&info).unwrap();

        for data_home in [None, Some(Path::new("")), Some(Path::new("relative"))] {
            let roots = trash_manifests(&home, data_home)
                .into_iter()
                .map(|(path, _)| path)
                .collect::<Vec<_>>();
            assert_eq!(roots, vec![files.clone(), info.clone()]);
        }
    }

    #[test]
    fn test_trash_unsafe_custom_data_home_skips_it_but_cleans_legacy() {
        use std::os::unix::fs::symlink;

        let (_tmp, base, home) = fixture();
        let outside_data = base.join("outside-data");
        let outside_files = outside_data.join("Trash/files");
        let outside_info = outside_data.join("Trash/info");
        fs::create_dir_all(&outside_files).unwrap();
        fs::create_dir_all(&outside_info).unwrap();
        fs::write(outside_files.join("sentinel"), b"keep").unwrap();
        fs::write(outside_info.join("sentinel.trashinfo"), b"keep").unwrap();
        let linked_data = base.join("linked-data");
        symlink(&outside_data, &linked_data).unwrap();
        let legacy = home.join(".Trash");
        fs::create_dir(&legacy).unwrap();
        fs::write(legacy.join("old"), vec![0; 40]).unwrap();

        assert_eq!(trash_at_home(&home, Some(&linked_data), false), block());
        assert!(outside_files.join("sentinel").exists());
        assert!(outside_info.join("sentinel.trashinfo").exists());
        assert!(legacy.is_dir());
        assert_eq!(fs::read_dir(&legacy).unwrap().count(), 0);
    }

    #[test]
    fn test_trash_refuses_unsafe_home_and_roots() {
        use std::os::unix::fs::symlink;

        let (_tmp, base, home) = fixture();
        let files = home.join(".local/share/Trash/files");
        let info = home.join(".local/share/Trash/info");
        fs::create_dir_all(&files).unwrap();
        fs::create_dir_all(&info).unwrap();
        fs::write(files.join("keep"), b"untouched").unwrap();
        fs::write(info.join("keep"), b"untouched").unwrap();
        let link_home = base.join("linked-home");
        symlink(&home, &link_home).unwrap();
        for unsafe_home in [
            Path::new("/"),
            Path::new("/var/log"),
            Path::new("relative"),
            &link_home,
        ] {
            assert!(trash_manifests(unsafe_home, None).is_empty());
            assert_eq!(trash_at_home(unsafe_home, None, false), 0);
        }

        let outside = base.join("outside");
        fs::create_dir(&outside).unwrap();
        fs::write(outside.join("keep"), b"untouched").unwrap();
        fs::remove_dir_all(&files).unwrap();
        symlink(&outside, &files).unwrap();
        fs::remove_dir_all(&info).unwrap();
        symlink(&outside, &info).unwrap();
        symlink(&outside, home.join(".Trash")).unwrap();
        assert!(trash_manifests(&home, None).is_empty());
        assert_eq!(trash_at_home(&home, None, false), 0);
        assert!(outside.join("keep").exists());
    }

    #[test]
    fn test_trash_manifest_action_skips_changed_entries_and_revalidated_roots() {
        use std::os::unix::fs::symlink;

        let (_tmp, _, home) = fixture();
        let files = home.join(".local/share/Trash/files");
        let info = home.join(".local/share/Trash/info");
        fs::create_dir_all(&files).unwrap();
        fs::create_dir_all(&info).unwrap();
        fs::write(files.join("gone"), vec![0; 20]).unwrap();
        fs::write(files.join("changed"), vec![0; 30]).unwrap();
        fs::write(files.join("matching"), vec![0; 40]).unwrap();
        fs::write(info.join("keep"), vec![0; 50]).unwrap();
        let manifests = trash_manifests(&home, None);
        fs::remove_file(files.join("gone")).unwrap();
        fs::rename(files.join("changed"), files.join("old")).unwrap();
        fs::write(files.join("changed"), vec![0; 60]).unwrap();
        fs::rename(&info, home.join("original-info")).unwrap();
        symlink(home.join("original-info"), &info).unwrap();
        assert_eq!(remove_trash_manifests(&home, manifests), block());
        assert!(files.join("changed").exists());
        assert!(files.join("old").exists());
        assert!(!files.join("matching").exists());
        assert!(info.join("keep").exists());
    }
}
