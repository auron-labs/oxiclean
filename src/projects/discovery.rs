//! Finding candidate artifact directories under the projects root.

use super::family::ArtifactFamily;
use super::inspect::{is_vcs_admin_dir, lstat, read_entries, recheck};
use super::{add_warning, CandidateReason, ProjectWarning};
use crate::mounts::MountTable;
use std::ffi::OsStr;
use std::fs::DirEntry;
use std::path::{Path, PathBuf};

/// Discovery output before activity, Git, and deletion decisions are applied.
#[derive(Debug)]
pub(super) struct Discovery {
    pub(super) candidates: Vec<DiscoveredCandidate>,
    /// Directories holding a `.git` file: linked worktrees, or submodules that
    /// later checks rule out.
    pub(super) worktrees: Vec<PathBuf>,
    pub(super) warnings: Vec<ProjectWarning>,
}

#[derive(Debug, Clone)]
pub(super) struct DiscoveredCandidate {
    pub(super) path: PathBuf,
    pub(super) project_marker: Option<PathBuf>,
    pub(super) family: ArtifactFamily,
    /// The marker lookup failed, so ownership is unknown rather than absent.
    pub(super) marker_error: Option<CandidateReason>,
}

/// Walk `root` in sorted order and collect every artifact directory a project
/// owns. Unrelated directories are descended into; mount points, symlinks and
/// VCS metadata are not.
pub(super) fn discover(root: &Path, mounts: &MountTable) -> Discovery {
    let mut discovery = Discovery {
        candidates: Vec::new(),
        worktrees: Vec::new(),
        warnings: Vec::new(),
    };
    walk_directory(root, root, mounts, &mut discovery);
    discovery
}

fn walk_directory(directory: &Path, root: &Path, mounts: &MountTable, discovery: &mut Discovery) {
    if let Err(reason) = scan_directory(directory, root, mounts, discovery) {
        add_warning(&mut discovery.warnings, root, directory, reason);
    }
}

fn scan_directory(
    directory: &Path,
    root: &Path,
    mounts: &MountTable,
    discovery: &mut Discovery,
) -> Result<(), CandidateReason> {
    let Some(before) = lstat(directory)? else {
        return Ok(());
    };
    if !before.is_dir() {
        return Ok(());
    }
    let Some(entries) = read_entries(directory)? else {
        return Ok(());
    };
    for entry in &entries {
        inspect_entry(entry, root, mounts, discovery);
    }
    recheck(directory, &before)?;
    Ok(())
}

fn inspect_entry(entry: &DirEntry, root: &Path, mounts: &MountTable, discovery: &mut Discovery) {
    let path = entry.path();
    let name = entry.file_name();
    if is_vcs_admin_dir(&name) || prune_discovery_subtree(&path, root) {
        return;
    }
    let metadata = match lstat(&path) {
        Ok(Some(metadata)) => metadata,
        Ok(None) => return,
        Err(reason) => {
            add_warning(&mut discovery.warnings, root, &path, reason);
            return;
        }
    };
    if !metadata.is_dir() && !metadata.file_type().is_symlink() {
        return;
    }

    let family = ArtifactFamily::of_artifact(&name);
    if family.is_none() && !metadata.is_dir() {
        return;
    }
    if mounts.is_nested_mountpoint(root, &path) {
        add_warning(
            &mut discovery.warnings,
            root,
            &path,
            CandidateReason::NestedMount,
        );
        return;
    }
    let Some(family) = family else {
        if lstat(&path.join(".git")).is_ok_and(|git| git.is_some_and(|git| git.is_file())) {
            discovery.worktrees.push(path.clone());
        }
        walk_directory(&path, root, mounts, discovery);
        return;
    };

    // Only `.terraform/providers` is removable; the rest of `.terraform` stays.
    let path = if family == ArtifactFamily::Terraform {
        if !metadata.is_dir() {
            return;
        }
        let providers = path.join("providers");
        match lstat(&providers) {
            Ok(Some(_)) => providers,
            Ok(None) => return,
            Err(reason) => {
                add_warning(&mut discovery.warnings, root, &providers, reason);
                return;
            }
        }
    } else {
        path
    };

    let (project_marker, marker_error) = match family.nearest_marker(&path, root) {
        Ok(marker) => (marker, None),
        Err(reason) => (None, Some(reason)),
    };
    // A known artifact name is a traversal boundary even without a supporting
    // marker. Unowned ones are not candidates, but a lookup that failed must
    // still be reported rather than hidden.
    if project_marker.is_none() && marker_error.is_none() {
        return;
    }
    discovery.candidates.push(DiscoveredCandidate {
        path,
        project_marker,
        family,
        marker_error,
    });
}

/// Leave cache and bundled dependency trees untouched during project discovery.
/// Only entries below the selected root are checked; activity assessment and
/// final revalidation deliberately do not use this pruning policy.
fn prune_discovery_subtree(path: &Path, root: &Path) -> bool {
    let Ok(relative) = path.strip_prefix(root) else {
        return false;
    };
    matches!(
        path.file_name().and_then(OsStr::to_str),
        Some(".cache" | ".vscode-test" | "Pods")
    ) || relative.ends_with("tmp/bun-cache")
        || relative.ends_with(".tmp-go/gomodcache")
}

#[cfg(test)]
pub(super) mod tests {
    use super::*;
    use crate::projects::tests::dry_run_report;
    use crate::projects::{relative_path, CandidateStatus, ProjectStatus};
    use crate::test_support::projects::{
        canonical_tempdir, cargo_project, marker_project, mount_table, old_dotnet_artifact,
    };
    use std::fs;

    pub(in crate::projects) fn discover_live(root: &Path) -> Discovery {
        discover(root, &MountTable::load().unwrap())
    }

    #[test]
    fn discovery_uses_nearest_cargo_marker_and_prunes_unknown_target() {
        let (_root_dir, root) = canonical_tempdir();
        let outer = cargo_project(&root, "outer");
        fs::create_dir(outer.join("target")).unwrap();
        let nested = cargo_project(&outer, "nested");
        fs::create_dir(nested.join("target")).unwrap();
        fs::create_dir_all(root.join("unknown/target")).unwrap();
        fs::create_dir_all(outer.join("target/nested/Cargo.toml")).unwrap();

        let discovery = discover_live(&root);
        assert_eq!(discovery.candidates.len(), 2);
        assert_eq!(
            discovery
                .candidates
                .iter()
                .find(|candidate| candidate.path == outer.join("target"))
                .and_then(|candidate| candidate.project_marker.as_ref()),
            Some(&outer.join("Cargo.toml"))
        );
        assert_eq!(
            discovery
                .candidates
                .iter()
                .find(|candidate| candidate.path == nested.join("target"))
                .and_then(|candidate| candidate.project_marker.as_ref()),
            Some(&nested.join("Cargo.toml"))
        );
        assert!(!discovery
            .candidates
            .iter()
            .any(|candidate| candidate.path == root.join("unknown/target")));
        assert!(root.join("unknown/target").exists());
    }

    #[test]
    fn discovery_uses_nearest_cmake_or_meson_marker_and_cmake_only_cxx() {
        let (_root_dir, root) = canonical_tempdir();
        let cmake = marker_project(&root, "cmake", "CMakeLists.txt");
        let cmake_build = cmake.join("build");
        let cmake_cxx = cmake.join(".cxx");
        fs::create_dir(&cmake_build).unwrap();
        fs::create_dir(&cmake_cxx).unwrap();

        let nested_meson = marker_project(&cmake, "meson", "meson.build");
        let nested_build = nested_meson.join("build");
        let nested_cxx = nested_meson.join(".cxx");
        fs::create_dir(&nested_build).unwrap();
        fs::create_dir(&nested_cxx).unwrap();

        let meson = marker_project(&root, "meson", "meson.build");
        let meson_build = meson.join("build");
        let meson_cxx = meson.join(".cxx");
        fs::create_dir(&meson_build).unwrap();
        fs::create_dir(&meson_cxx).unwrap();

        let markerless = root.join("markerless");
        let markerless_build = markerless.join("build");
        fs::create_dir_all(&markerless_build).unwrap();
        let near_miss_cmake = marker_project(&root, "near-miss-cmake", "CMakeLists.txt.bak");
        let near_miss_cmake_build = near_miss_cmake.join("build");
        fs::create_dir(&near_miss_cmake_build).unwrap();
        let near_miss_meson = marker_project(&root, "near-miss-meson", "meson.build.bak");
        let near_miss_meson_build = near_miss_meson.join("build");
        fs::create_dir(&near_miss_meson_build).unwrap();

        let discovery = discover_live(&root);
        let marker = |path: &Path| {
            discovery
                .candidates
                .iter()
                .find(|candidate| candidate.path == path)
                .and_then(|candidate| candidate.project_marker.as_deref())
        };
        assert_eq!(
            marker(&cmake_build),
            Some(cmake.join("CMakeLists.txt").as_path())
        );
        assert_eq!(
            marker(&cmake_cxx),
            Some(cmake.join("CMakeLists.txt").as_path())
        );
        assert_eq!(
            marker(&nested_build),
            Some(nested_meson.join("meson.build").as_path())
        );
        assert_eq!(
            marker(&nested_cxx),
            Some(cmake.join("CMakeLists.txt").as_path())
        );
        assert_eq!(
            marker(&meson_build),
            Some(meson.join("meson.build").as_path())
        );
        assert_eq!(marker(&meson_cxx), None);
        assert_eq!(marker(&markerless_build), None);
        assert_eq!(marker(&near_miss_cmake_build), None);
        assert_eq!(marker(&near_miss_meson_build), None);
        assert!(!discovery
            .candidates
            .iter()
            .any(|candidate| candidate.path == meson_cxx));
    }

    #[test]
    fn discovery_supports_dotnet_markers_and_excludes_solution_files() {
        let (_root_dir, root) = canonical_tempdir();
        let cases = [
            ("csharp", "App.csproj"),
            ("fsharp", "Lib.fsproj"),
            ("visual-basic", "Legacy.vbproj"),
        ];
        for (relative, marker) in cases.iter().copied() {
            let project = marker_project(&root, relative, marker);
            fs::create_dir(project.join("bin")).unwrap();
            fs::create_dir(project.join("obj")).unwrap();
        }
        let solution = marker_project(&root, "solution", "App.sln");
        fs::create_dir(solution.join("bin")).unwrap();
        fs::create_dir(solution.join("obj")).unwrap();
        let markerless = root.join("markerless");
        fs::create_dir_all(markerless.join("bin")).unwrap();
        fs::create_dir_all(markerless.join("obj")).unwrap();
        let near_miss = marker_project(&root, "near-miss", "App.csproj.bak");
        fs::create_dir(near_miss.join("bin")).unwrap();
        fs::create_dir(near_miss.join("obj")).unwrap();

        let discovery = discover_live(&root);
        for (relative, marker) in cases.iter().copied() {
            let project = root.join(relative);
            for artifact in ["bin", "obj"] {
                let candidate = discovery
                    .candidates
                    .iter()
                    .find(|candidate| candidate.path == project.join(artifact))
                    .unwrap_or_else(|| panic!("missing {relative}/{artifact}"));
                assert_eq!(candidate.family, ArtifactFamily::Dotnet);
                assert_eq!(candidate.project_marker, Some(project.join(marker)));
            }
        }
        for project in [solution, markerless, near_miss] {
            for artifact in ["bin", "obj"] {
                assert!(!discovery
                    .candidates
                    .iter()
                    .any(|candidate| candidate.path == project.join(artifact)));
                assert!(project.join(artifact).exists());
            }
        }
    }

    #[test]
    fn dotnet_nested_markers_own_artifacts_and_markerless_paths_are_pruned() {
        let (_root_dir, root) = canonical_tempdir();
        let outer = marker_project(&root, "outer", "App.csproj");
        let outer_bin = old_dotnet_artifact(&outer, "bin", "App.dll");
        let nested = marker_project(&outer, "nested", "Lib.fsproj");
        let nested_obj = old_dotnet_artifact(&nested, "obj", "project.assets.json");
        let markerless = root.join("markerless");
        let markerless_bin = markerless.join("bin");
        fs::create_dir_all(&markerless_bin).unwrap();

        let discovery = discover_live(&root);
        assert_eq!(
            discovery
                .candidates
                .iter()
                .find(|candidate| candidate.path == outer_bin)
                .and_then(|candidate| candidate.project_marker.as_deref()),
            Some(outer.join("App.csproj").as_path())
        );
        assert_eq!(
            discovery
                .candidates
                .iter()
                .find(|candidate| candidate.path == nested_obj)
                .and_then(|candidate| candidate.project_marker.as_deref()),
            Some(nested.join("Lib.fsproj").as_path())
        );

        let report = dry_run_report(&root);
        assert!(!report
            .candidates
            .iter()
            .any(|candidate| candidate.path == "markerless/bin"));
        assert_eq!(report.status, ProjectStatus::Ok);
        assert!(outer_bin.exists() && nested_obj.exists() && markerless_bin.exists());
    }

    #[test]
    fn discovery_supports_exact_composer_gradle_and_terragrunt_markers() {
        let (_root_dir, root) = canonical_tempdir();
        let cases = [
            (
                "composer",
                "composer.json",
                "vendor",
                ArtifactFamily::Composer,
            ),
            (
                "gradle-settings",
                "settings.gradle",
                ".gradle",
                ArtifactFamily::Gradle,
            ),
            (
                "gradle-settings-kts",
                "settings.gradle.kts",
                ".gradle",
                ArtifactFamily::Gradle,
            ),
            (
                "gradle-build",
                "build.gradle",
                ".gradle",
                ArtifactFamily::Gradle,
            ),
            (
                "gradle-build-kts",
                "build.gradle.kts",
                ".gradle",
                ArtifactFamily::Gradle,
            ),
            (
                "terragrunt",
                "terragrunt.hcl",
                ".terragrunt-cache",
                ArtifactFamily::Terragrunt,
            ),
        ];
        for (relative, marker, artifact, family) in cases {
            let project = marker_project(&root, relative, marker);
            fs::create_dir(project.join(artifact)).unwrap();
            let candidate = discover_live(&root)
                .candidates
                .into_iter()
                .find(|candidate| candidate.path == project.join(artifact))
                .unwrap_or_else(|| panic!("missing candidate {relative}/{artifact}"));
            assert_eq!(candidate.family, family);
            assert_eq!(candidate.project_marker, Some(project.join(marker)));
        }

        let unowned_vendor = root.join("unowned/vendor");
        fs::create_dir_all(&unowned_vendor).unwrap();
        let discovery = discover_live(&root);
        assert!(!discovery
            .candidates
            .iter()
            .any(|candidate| candidate.path == unowned_vendor));

        let report = dry_run_report(&root);
        assert!(!report
            .candidates
            .iter()
            .any(|candidate| candidate.path == "unowned/vendor"));
        assert!(unowned_vendor.exists());
    }

    #[test]
    fn discovery_uses_nearest_marker_for_nested_mixed_new_families() {
        let (_root_dir, root) = canonical_tempdir();
        let composer = marker_project(&root, "workspace", "composer.json");
        fs::create_dir(composer.join("vendor")).unwrap();
        let gradle = marker_project(&composer, "gradle", "build.gradle.kts");
        fs::create_dir(gradle.join(".gradle")).unwrap();
        let terragrunt = marker_project(&gradle, "terragrunt", "terragrunt.hcl");
        fs::create_dir(terragrunt.join(".terragrunt-cache")).unwrap();
        let nested_composer = marker_project(&gradle, "composer", "composer.json");
        fs::create_dir(nested_composer.join("vendor")).unwrap();

        let discovery = discover_live(&root);
        let marker = |path: &Path| {
            discovery
                .candidates
                .iter()
                .find(|candidate| candidate.path == path)
                .and_then(|candidate| candidate.project_marker.as_deref())
        };
        assert_eq!(
            marker(&composer.join("vendor")),
            Some(composer.join("composer.json").as_path())
        );
        assert_eq!(
            marker(&gradle.join(".gradle")),
            Some(gradle.join("build.gradle.kts").as_path())
        );
        assert_eq!(
            marker(&terragrunt.join(".terragrunt-cache")),
            Some(terragrunt.join("terragrunt.hcl").as_path())
        );
        assert_eq!(
            marker(&nested_composer.join("vendor")),
            Some(nested_composer.join("composer.json").as_path())
        );
    }

    #[test]
    fn discovery_supports_exact_node_python_markers_and_artifacts() {
        let (_root_dir, root) = canonical_tempdir();
        let node = marker_project(&root, "node", "package.json");
        let node_artifacts = [
            "node_modules",
            "dist",
            ".next",
            ".nuxt",
            ".output",
            ".turbo",
            ".parcel-cache",
            ".angular",
            ".svelte-kit",
            ".astro",
            "coverage",
            ".expo",
        ];
        for artifact in node_artifacts.iter().copied() {
            fs::create_dir(node.join(artifact)).unwrap();
        }

        let python_artifacts = [
            "venv",
            ".venv",
            ".pytest_cache",
            ".mypy_cache",
            ".tox",
            ".nox",
            "__pycache__",
            "dist",
        ];
        let python_projects: Vec<_> = ["pyproject.toml", "setup.py", "setup.cfg"]
            .into_iter()
            .enumerate()
            .map(|(index, marker)| {
                (
                    marker_project(&root, &format!("python-{index}"), marker),
                    marker,
                )
            })
            .collect();
        for (project, _) in &python_projects {
            for artifact in python_artifacts.iter().copied() {
                fs::create_dir(project.join(artifact)).unwrap();
            }
        }

        let discovery = discover_live(&root);
        for artifact in node_artifacts.iter().copied() {
            let candidate = discovery
                .candidates
                .iter()
                .find(|candidate| candidate.path == node.join(artifact))
                .unwrap_or_else(|| panic!("missing Node candidate {artifact}"));
            assert_eq!(
                candidate.project_marker.as_deref(),
                Some(node.join("package.json").as_path())
            );
        }
        for (project, marker) in &python_projects {
            for artifact in python_artifacts.iter().copied() {
                let candidate = discovery
                    .candidates
                    .iter()
                    .find(|candidate| candidate.path == project.join(artifact))
                    .unwrap_or_else(|| panic!("missing Python candidate {artifact}"));
                assert_eq!(
                    candidate.project_marker.as_deref(),
                    Some(project.join(marker).as_path())
                );
            }
        }
    }

    #[test]
    fn discovery_supports_exact_dart_zig_and_swift_markers_and_artifacts() {
        let (_root_dir, root) = canonical_tempdir();
        for (relative, marker, family, artifact) in [
            ("dart", "pubspec.yaml", ArtifactFamily::Dart, ".dart_tool"),
            (
                "zig-cache-project",
                "build.zig",
                ArtifactFamily::Zig,
                ".zig-cache",
            ),
            (
                "zig-out-project",
                "build.zig",
                ArtifactFamily::Zig,
                "zig-out",
            ),
            ("swift", "Package.swift", ArtifactFamily::Swift, ".build"),
        ] {
            let project = marker_project(&root, relative, marker);
            fs::create_dir(project.join(artifact)).unwrap();

            let discovery = discover_live(&root);
            let candidate_path = project.join(artifact);
            let candidate = discovery
                .candidates
                .iter()
                .find(|candidate| candidate.path == candidate_path)
                .unwrap_or_else(|| panic!("missing candidate {relative}/{artifact}"));
            assert_eq!(candidate.family, family);
            assert_eq!(candidate.project_marker, Some(project.join(marker)));
        }
    }

    #[test]
    fn discovery_preserves_markerless_artifacts_and_uses_nearest_mixed_ownership() {
        let (_root_dir, root) = canonical_tempdir();
        let outer_dart = marker_project(&root, "outer", "pubspec.yaml");
        let outer_dart_tool = outer_dart.join(".dart_tool");
        fs::create_dir(&outer_dart_tool).unwrap();
        let outer_build = outer_dart.join(".build");
        fs::create_dir(&outer_build).unwrap();

        let nested_dart = marker_project(&outer_dart, "nested", "pubspec.yaml");
        let nested_dart_tool = nested_dart.join(".dart_tool");
        fs::create_dir(&nested_dart_tool).unwrap();
        let nested_zig = marker_project(&nested_dart, "zig", "build.zig");
        let nested_zig_cache = nested_zig.join(".zig-cache");
        let nested_zig_out = nested_zig.join("zig-out");
        fs::create_dir(&nested_zig_cache).unwrap();
        fs::create_dir(&nested_zig_out).unwrap();
        let nested_swift = marker_project(&nested_zig, "swift", "Package.swift");
        let nested_swift_build = nested_swift.join(".build");
        fs::create_dir(&nested_swift_build).unwrap();

        let unowned = root.join("unowned");
        for artifact in [".dart_tool", ".zig-cache", "zig-out", ".build"] {
            fs::create_dir_all(unowned.join(artifact)).unwrap();
        }

        let discovery = discover_live(&root);
        let marker = |path: &Path| {
            discovery
                .candidates
                .iter()
                .find(|candidate| candidate.path == path)
                .and_then(|candidate| candidate.project_marker.as_deref())
        };
        assert_eq!(
            marker(&outer_dart_tool),
            Some(outer_dart.join("pubspec.yaml").as_path())
        );
        assert_eq!(marker(&outer_build), None);
        assert_eq!(
            marker(&nested_dart_tool),
            Some(nested_dart.join("pubspec.yaml").as_path())
        );
        assert_eq!(
            marker(&nested_zig_cache),
            Some(nested_zig.join("build.zig").as_path())
        );
        assert_eq!(
            marker(&nested_zig_out),
            Some(nested_zig.join("build.zig").as_path())
        );
        assert_eq!(
            marker(&nested_swift_build),
            Some(nested_swift.join("Package.swift").as_path())
        );
        for artifact in [".dart_tool", ".zig-cache", "zig-out", ".build"] {
            assert_eq!(marker(&unowned.join(artifact)), None);
        }

        let report = dry_run_report(&root);
        for path in [
            "outer/.build",
            "unowned/.dart_tool",
            "unowned/.zig-cache",
            "unowned/zig-out",
            "unowned/.build",
        ] {
            assert!(
                !report
                    .candidates
                    .iter()
                    .any(|candidate| candidate.path == path),
                "unexpected candidate {path}"
            );
            assert!(root.join(path).exists());
        }
        assert_eq!(
            report
                .candidates
                .iter()
                .find(|candidate| candidate.path == "outer/nested/zig/swift/.build")
                .map(|candidate| candidate.status),
            Some(CandidateStatus::WouldRemove)
        );
    }

    #[test]
    fn discovery_uses_nearest_family_marker_for_nested_mixed_projects_and_dist() {
        let (_root_dir, root) = canonical_tempdir();
        let outer_node = marker_project(&root, "outer", "package.json");
        fs::create_dir(outer_node.join("dist")).unwrap();
        fs::create_dir(outer_node.join("node_modules")).unwrap();

        let nested_python = marker_project(&outer_node, "python", "setup.py");
        fs::create_dir(nested_python.join("dist")).unwrap();
        fs::create_dir(nested_python.join(".venv")).unwrap();

        let nested_node = marker_project(&nested_python, "node", "package.json");
        fs::create_dir(nested_node.join("dist")).unwrap();
        fs::create_dir(nested_node.join(".next")).unwrap();

        let unowned_dist = root.join("dist");
        fs::create_dir(&unowned_dist).unwrap();

        let discovery = discover_live(&root);
        let marker = |path: &Path| {
            discovery
                .candidates
                .iter()
                .find(|candidate| candidate.path == path)
                .and_then(|candidate| candidate.project_marker.as_deref())
        };
        assert_eq!(
            marker(&outer_node.join("dist")),
            Some(outer_node.join("package.json").as_path())
        );
        assert_eq!(
            marker(&nested_python.join("dist")),
            Some(nested_python.join("setup.py").as_path())
        );
        assert_eq!(
            marker(&nested_node.join("dist")),
            Some(nested_node.join("package.json").as_path())
        );
        assert_eq!(marker(&unowned_dist), None);
        assert_eq!(
            discovery
                .candidates
                .iter()
                .filter(|candidate| candidate.path == unowned_dist)
                .count(),
            0
        );
        let report = dry_run_report(&root);
        assert!(!report
            .candidates
            .iter()
            .any(|candidate| candidate.path == "dist"));
        assert!(unowned_dist.exists());
    }

    #[test]
    fn dist_with_both_markers_uses_node_marker_for_identity_and_revalidation() {
        let (_root_dir, root) = canonical_tempdir();
        let _outer = marker_project(&root, "outer", "package.json");
        let project = marker_project(&root, "outer/project", "package.json");
        let node_marker = project.join("package.json");
        fs::write(project.join("setup.cfg"), "fixture").unwrap();
        let dist = project.join("dist");
        fs::create_dir(&dist).unwrap();

        let discovery = discover_live(&root);
        assert_eq!(
            discovery
                .candidates
                .iter()
                .find(|candidate| candidate.path == dist)
                .and_then(|candidate| candidate.project_marker.as_deref()),
            Some(node_marker.as_path())
        );
        let report = dry_run_report(&root);
        assert_eq!(report.candidates.len(), 1);
        assert_eq!(report.candidates[0].path, "outer/project/dist");
        assert_eq!(report.candidates[0].status, CandidateStatus::WouldRemove);
        assert_eq!(report.candidates[0].reason, None);
        assert!(dist.exists());
    }

    #[test]
    fn discovery_traverses_hidden_dirs_and_prunes_symlinks_and_vcs_dirs() {
        let (_root_dir, root) = canonical_tempdir();
        let hidden = cargo_project(&root, ".hidden/project");
        fs::create_dir(hidden.join("target")).unwrap();

        let (_outside_dir, outside) = canonical_tempdir();
        let linked_project = cargo_project(&outside, "linked");
        fs::create_dir(linked_project.join("target")).unwrap();
        std::os::unix::fs::symlink(&outside, root.join("linked")).unwrap();

        fs::create_dir_all(root.join("repo/.git/build/target")).unwrap();
        fs::write(
            root.join("repo/Cargo.toml"),
            "[package]\nname = \"repo\"\nversion = \"0.1.0\"\n",
        )
        .unwrap();
        fs::write(root.join("repo/.git/Cargo.toml"), "not a project").unwrap();
        fs::write(root.join("repo/.git/build/Cargo.toml"), "not a project").unwrap();

        let discovery = discover_live(&root);
        assert!(discovery
            .candidates
            .iter()
            .any(|candidate| candidate.path == hidden.join("target")));
        assert!(!discovery
            .candidates
            .iter()
            .any(|candidate| candidate.path.starts_with(root.join("linked"))));
        assert!(!discovery
            .candidates
            .iter()
            .any(|candidate| candidate.path.starts_with(root.join("repo/.git"))));
    }

    #[test]
    fn mounted_subtrees_are_pruned_but_ancestors_are_still_traversed() {
        let (_dir, root) = canonical_tempdir();
        let project = cargo_project(&root, "repo");
        fs::create_dir(project.join("target")).unwrap();
        fs::create_dir_all(project.join("vendor/target")).unwrap();
        let vendor = project.join("vendor");
        let mounts = mount_table(&[(&vendor, Some(true))]);

        let discovery = discover(&root, &mounts);
        assert!(discovery
            .candidates
            .iter()
            .any(|candidate| candidate.path == project.join("target")));
        assert!(!discovery
            .candidates
            .iter()
            .any(|candidate| candidate.path.starts_with(&vendor)));
        assert!(discovery.warnings.iter().any(|warning| {
            warning.path == relative_path(&root, &vendor)
                && warning.reason == CandidateReason::NestedMount
        }));

        // `repository` shares a string prefix with `repo` but is a different path.
        let similarly_named = mount_table(&[(&root.join("repository"), Some(true))]);
        assert!(!similarly_named.is_nested_mountpoint(&root, &root.join("repo")));
        assert!(!similarly_named.contains_nested_mount(&root, &root.join("repo")));
    }

    #[test]
    fn a_mount_point_candidate_is_pruned_and_reported() {
        let (_dir, root) = canonical_tempdir();
        let target = cargo_project(&root, "repo").join("target");
        fs::create_dir(&target).unwrap();
        let mounts = mount_table(&[(&target, Some(true))]);

        let discovery = discover(&root, &mounts);
        assert!(discovery.candidates.is_empty());
        assert!(discovery.warnings.iter().any(|warning| {
            warning.path == relative_path(&root, &target)
                && warning.reason == CandidateReason::NestedMount
        }));
    }
}
