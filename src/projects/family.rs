//! Artifact families: which directory names are rebuildable, which project
//! manifest owns them, and what generated evidence an ambiguous name needs.

use super::inspect::{is_vcs_admin_dir, lstat, read_entries, recheck};
use super::CandidateReason;
use crate::mounts::MountTable;
use std::ffi::OsStr;
use std::path::{Path, PathBuf};

const DOTNET_EXTENSIONS: [&str; 3] = [".csproj", ".fsproj", ".vbproj"];

/// A marker-supported set of rebuildable artifact names. `CmakeOrMeson` is
/// `build`, which either build system produces; `.cxx` is CMake-only.
/// `NodeOrPython` is `dist`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum ArtifactFamily {
    Cargo,
    Cmake,
    CmakeOrMeson,
    Node,
    Python,
    NodeOrPython,
    Dotnet,
    Composer,
    Gradle,
    Terragrunt,
    Dart,
    Zig,
    Swift,
    /// `Pods`, owned by a `Podfile`.
    CocoaPods,
    /// `.vscode-test`: the VS Code builds `@vscode/test-electron` downloads.
    VscodeTest,
    /// `.terraform` names the family; the candidate is its `providers` child,
    /// since the rest of `.terraform` (backend state, modules) is not re-downloadable.
    Terraform,
    /// `logs` names the family; it is only a candidate as a Laravel project's
    /// `storage/logs`, and only its stale `.log` files go (see `logs.rs`).
    LaravelLogs,
}

pub(super) enum MarkerMatch {
    Found(PathBuf),
    Ambiguous,
    None,
}

impl ArtifactFamily {
    /// The family for an exact artifact directory name.
    pub(super) fn of_artifact(name: &OsStr) -> Option<Self> {
        Some(match name.to_str()? {
            "target" => Self::Cargo,
            "build" => Self::CmakeOrMeson,
            ".cxx" => Self::Cmake,
            "node_modules" | ".next" | ".nuxt" | ".output" | ".turbo" | ".parcel-cache"
            | ".angular" | ".svelte-kit" | ".astro" | "coverage" | ".expo" => Self::Node,
            "venv" | ".venv" | ".pytest_cache" | ".mypy_cache" | ".tox" | ".nox"
            | "__pycache__" => Self::Python,
            "dist" => Self::NodeOrPython,
            "bin" | "obj" => Self::Dotnet,
            "vendor" => Self::Composer,
            ".gradle" => Self::Gradle,
            ".terragrunt-cache" => Self::Terragrunt,
            ".dart_tool" => Self::Dart,
            ".zig-cache" | "zig-out" => Self::Zig,
            ".build" => Self::Swift,
            "Pods" => Self::CocoaPods,
            ".vscode-test" => Self::VscodeTest,
            ".terraform" => Self::Terraform,
            "logs" => Self::LaravelLogs,
            _ => return None,
        })
    }

    /// The manifest owning `artifact`: the nearest ancestor directory, up to
    /// and including `root`, that holds one. An ambiguous directory ends the
    /// search with no owner.
    pub(super) fn nearest_marker(
        self,
        artifact: &Path,
        root: &Path,
    ) -> Result<Option<PathBuf>, CandidateReason> {
        if self == Self::Terraform {
            // `<module>/.terraform/providers`: only the module itself owns it.
            let module = artifact.parent().and_then(Path::parent);
            return match module.filter(|module| module.starts_with(root)) {
                Some(module) => Ok(match terraform_marker(module)? {
                    MarkerMatch::Found(marker) => Some(marker),
                    _ => None,
                }),
                None => Ok(None),
            };
        }
        if self == Self::LaravelLogs {
            // `<project>/storage/logs`: only the project itself owns it.
            let project = artifact
                .parent()
                .filter(|storage| storage.file_name() == Some(OsStr::new("storage")))
                .and_then(Path::parent)
                .filter(|project| project.starts_with(root));
            return match project {
                Some(project) => Ok(match laravel_marker(project)? {
                    MarkerMatch::Found(marker) => Some(marker),
                    _ => None,
                }),
                None => Ok(None),
            };
        }
        let mut current = artifact.parent();
        while let Some(directory) = current {
            if !directory.starts_with(root) {
                return Ok(None);
            }
            match self.marker_in(directory)? {
                MarkerMatch::Found(marker) => return Ok(Some(marker)),
                MarkerMatch::Ambiguous => return Ok(None),
                MarkerMatch::None => {}
            }
            if directory == root {
                break;
            }
            current = directory.parent();
        }
        Ok(None)
    }

    /// The family's manifest in `directory`, preferring earlier names. `dist`
    /// prefers the Node manifest over a Python one.
    fn marker_in(self, directory: &Path) -> Result<MarkerMatch, CandidateReason> {
        let names: &[&str] = match self {
            Self::Dotnet => return dotnet_marker(directory),
            Self::Terraform => return terraform_marker(directory),
            Self::LaravelLogs => return laravel_marker(directory),
            Self::Cargo => &["Cargo.toml"],
            Self::Cmake => &["CMakeLists.txt"],
            Self::CmakeOrMeson => &["CMakeLists.txt", "meson.build"],
            Self::Node => &["package.json"],
            Self::Python => &["pyproject.toml", "setup.py", "setup.cfg"],
            Self::NodeOrPython => &["package.json", "pyproject.toml", "setup.py", "setup.cfg"],
            Self::Composer => &["composer.json"],
            Self::Gradle => &[
                "settings.gradle",
                "settings.gradle.kts",
                "build.gradle",
                "build.gradle.kts",
            ],
            Self::Terragrunt => &["terragrunt.hcl"],
            Self::Dart => &["pubspec.yaml"],
            Self::Zig => &["build.zig"],
            Self::Swift => &["Package.swift"],
            Self::CocoaPods => &["Podfile"],
            Self::VscodeTest => &["package.json"],
        };
        for name in names {
            let marker = directory.join(name);
            if lstat(&marker)?.is_some_and(|metadata| metadata.is_file()) {
                return Ok(MarkerMatch::Found(marker));
            }
        }
        Ok(MarkerMatch::None)
    }

    /// Whether `artifact` shows the generated shape its name alone cannot
    /// prove. Families whose names are unambiguous need no evidence.
    pub(super) fn has_generated_shape(
        self,
        artifact: &Path,
        marker: &Path,
        root: &Path,
        mounts: &MountTable,
    ) -> Result<bool, CandidateReason> {
        match self {
            Self::Dotnet => dotnet_generated_shape(artifact, marker, root, mounts),
            Self::CmakeOrMeson => cmake_build_evidence(artifact),
            Self::Terraform => terraform_providers_shape(artifact),
            Self::CocoaPods => cocoapods_shape(artifact),
            Self::VscodeTest => vscode_test_shape(artifact),
            Self::Cargo
            | Self::Cmake
            | Self::Node
            | Self::Python
            | Self::NodeOrPython
            | Self::Composer
            | Self::Gradle
            | Self::Terragrunt
            | Self::Dart
            | Self::Zig
            | Self::Swift
            | Self::LaravelLogs => Ok(true),
        }
    }
}

/// The project stem of a `.csproj`/`.fsproj`/`.vbproj` file name.
fn dotnet_project_stem(name: &str) -> Option<&str> {
    DOTNET_EXTENSIONS
        .iter()
        .find_map(|extension| name.strip_suffix(extension))
        .filter(|stem| !stem.is_empty())
}

/// The single project file in `directory`; two or more are ambiguous.
fn dotnet_marker(directory: &Path) -> Result<MarkerMatch, CandidateReason> {
    let Some(entries) = read_entries(directory)? else {
        return Ok(MarkerMatch::None);
    };
    let mut markers = Vec::new();
    for entry in entries {
        if !entry
            .file_name()
            .to_str()
            .is_some_and(|name| dotnet_project_stem(name).is_some())
        {
            continue;
        }
        let path = entry.path();
        if lstat(&path)?.is_some_and(|metadata| metadata.is_file()) {
            markers.push(path);
        }
    }
    Ok(match markers.len() {
        0 => MarkerMatch::None,
        1 => MarkerMatch::Found(markers.remove(0)),
        _ => MarkerMatch::Ambiguous,
    })
}

/// A Laravel project has an `artisan` entry point beside its `composer.json`.
fn laravel_marker(directory: &Path) -> Result<MarkerMatch, CandidateReason> {
    let is_file = |name: &str| -> Result<bool, CandidateReason> {
        Ok(lstat(&directory.join(name))?.is_some_and(|metadata| metadata.is_file()))
    };
    Ok(if is_file("artisan")? && is_file("composer.json")? {
        MarkerMatch::Found(directory.join("composer.json"))
    } else {
        MarkerMatch::None
    })
}

/// A module holds `.tf`/`.tofu` sources or a dependency lock file.
fn terraform_marker(directory: &Path) -> Result<MarkerMatch, CandidateReason> {
    let Some(entries) = read_entries(directory)? else {
        return Ok(MarkerMatch::None);
    };
    for entry in entries {
        let name = entry.file_name();
        let path = Path::new(&name);
        let is_marker = name == ".terraform.lock.hcl"
            || path
                .extension()
                .is_some_and(|extension| extension == "tf" || extension == "tofu");
        if is_marker && lstat(&entry.path())?.is_some_and(|metadata| metadata.is_file()) {
            return Ok(MarkerMatch::Found(entry.path()));
        }
    }
    Ok(MarkerMatch::None)
}

/// `providers` holds only `<host>/<namespace>/<type>/<version>/<os_arch>`
/// directories, where `<host>` is a registry hostname. A plain file or any
/// other shape at those levels means it is not a pure provider download cache.
fn terraform_providers_shape(providers: &Path) -> Result<bool, CandidateReason> {
    const OS_ARCH_LEVEL: usize = 5;
    fn layout(directory: &Path, level: usize) -> Result<bool, CandidateReason> {
        if level == OS_ARCH_LEVEL {
            return Ok(true);
        }
        let Some(entries) = read_entries(directory)? else {
            return Ok(false);
        };
        if entries.is_empty() {
            return Ok(false);
        }
        for entry in entries {
            let child = entry.path();
            if !lstat(&child)?.is_some_and(|metadata| metadata.is_dir()) {
                return Ok(false);
            }
            let is_host = level != 0 || entry.file_name().to_str().is_some_and(|n| n.contains('.'));
            if !is_host || !layout(&child, level + 1)? {
                return Ok(false);
            }
        }
        Ok(true)
    }
    layout(providers, 0)
}

/// `pod install` records what it installed in `Pods/Manifest.lock`.
fn cocoapods_shape(pods: &Path) -> Result<bool, CandidateReason> {
    Ok(lstat(&pods.join("Manifest.lock"))?.is_some_and(|metadata| metadata.is_file()))
}

/// `@vscode/test-electron` unpacks each download into a `vscode-<platform>-<version>`
/// directory; without one the directory is not its download cache.
fn vscode_test_shape(artifact: &Path) -> Result<bool, CandidateReason> {
    let Some(entries) = read_entries(artifact)? else {
        return Ok(false);
    };
    for entry in entries {
        let is_download = entry
            .file_name()
            .to_str()
            .is_some_and(|name| name.starts_with("vscode-"));
        if is_download && lstat(&entry.path())?.is_some_and(|metadata| metadata.is_dir()) {
            return Ok(true);
        }
    }
    Ok(false)
}

/// `bin` needs a build output named after the project; `obj` needs restore
/// output. The evidence may sit at any depth.
fn dotnet_generated_shape(
    artifact: &Path,
    marker: &Path,
    root: &Path,
    mounts: &MountTable,
) -> Result<bool, CandidateReason> {
    let Some(marker_name) = marker.file_name().and_then(OsStr::to_str) else {
        return Ok(false);
    };
    let Some(stem) = dotnet_project_stem(marker_name) else {
        return Ok(false);
    };
    let expected: Vec<String> = match artifact.file_name().and_then(OsStr::to_str) {
        Some("obj") => vec![
            "project.assets.json".to_string(),
            format!("{marker_name}.nuget.g.props"),
            format!("{marker_name}.nuget.g.targets"),
        ],
        Some("bin") => [".dll", ".exe", ".pdb", ".deps.json", ".runtimeconfig.json"]
            .iter()
            .map(|suffix| format!("{stem}{suffix}"))
            .collect(),
        _ => return Ok(false),
    };
    scan_for_evidence(artifact, root, mounts, &expected)
}

/// `build` is generated only when the build tool's own file sits directly in it.
fn cmake_build_evidence(artifact: &Path) -> Result<bool, CandidateReason> {
    let mut found = false;
    for name in ["CMakeCache.txt", "build.ninja"] {
        found |= lstat(&artifact.join(name))?.is_some_and(|metadata| metadata.is_file());
    }
    Ok(found)
}

/// Search `directory` for a regular file named in `expected`. The whole tree is
/// walked even after a hit so a nested mount or concurrent change is still
/// reported.
fn scan_for_evidence(
    directory: &Path,
    boundary: &Path,
    mounts: &MountTable,
    expected: &[String],
) -> Result<bool, CandidateReason> {
    let Some(before) = lstat(directory)? else {
        return Ok(false);
    };
    if !before.is_dir() {
        return Ok(false);
    }
    if mounts.contains_nested_mount(boundary, directory) {
        return Err(CandidateReason::NestedMount);
    }
    let Some(entries) = read_entries(directory)? else {
        return Ok(false);
    };
    let mut found = false;
    for entry in entries {
        let name = entry.file_name();
        if is_vcs_admin_dir(&name) {
            continue;
        }
        let child = entry.path();
        let Some(child_before) = lstat(&child)? else {
            continue;
        };
        if child_before.is_file() {
            found |= name
                .to_str()
                .is_some_and(|name| expected.iter().any(|item| item == name));
        } else if child_before.is_dir() {
            found |= scan_for_evidence(&child, boundary, mounts, expected)?;
        }
        recheck(&child, &child_before)?;
    }
    recheck(directory, &before)?;
    Ok(found)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::projects::tests::dry_run_report;
    use crate::projects::{CandidateStatus, ProjectStatus};
    use crate::test_support::projects::{
        canonical_tempdir, make_old, marker_project, old_dotnet_artifact,
    };
    use crate::test_support::{permissions_enforced, ModeGuard};
    use std::fs;

    #[test]
    fn near_miss_names_are_not_artifacts() {
        for name in [
            "Target",
            "node-modules",
            "node_modules.bak",
            "pytest_cache",
            "__pycache__.bak",
            "Vendor",
            "vendor.bak",
            ".gradle.bak",
            "terragrunt-cache",
            "dart_tool",
            "zig-cache",
            "zig-out.bak",
            ".Build",
            "Build",
            "build.bak",
            ".cxx.bak",
            "CMakeLists.txt",
            "Bin",
            "obj.bak",
            "bin-old",
        ] {
            assert_eq!(
                ArtifactFamily::of_artifact(OsStr::new(name)),
                None,
                "{name}"
            );
        }
    }

    #[test]
    fn ambiguous_names_belong_to_their_shared_families() {
        assert_eq!(
            ArtifactFamily::of_artifact(OsStr::new("dist")),
            Some(ArtifactFamily::NodeOrPython)
        );
        assert_eq!(
            ArtifactFamily::of_artifact(OsStr::new("build")),
            Some(ArtifactFamily::CmakeOrMeson)
        );
        assert_eq!(
            ArtifactFamily::of_artifact(OsStr::new(".cxx")),
            Some(ArtifactFamily::Cmake)
        );
    }

    #[test]
    fn dotnet_stems_need_a_name_before_the_extension() {
        assert_eq!(dotnet_project_stem("App.csproj"), Some("App"));
        assert_eq!(dotnet_project_stem("Lib.fsproj"), Some("Lib"));
        assert_eq!(dotnet_project_stem(".vbproj"), None);
        assert_eq!(dotnet_project_stem("App.csproj.bak"), None);
        assert_eq!(dotnet_project_stem("App.sln"), None);
    }

    #[test]
    fn build_guard_requires_exact_immediate_generated_evidence() {
        for (label, marker_name, evidence, nested) in [
            (
                "cmake-cache",
                "CMakeLists.txt",
                Some("CMakeCache.txt"),
                false,
            ),
            ("meson-ninja", "meson.build", Some("build.ninja"), false),
            ("meson-missing", "meson.build", None, false),
            (
                "nested-cmake-cache",
                "CMakeLists.txt",
                Some("CMakeCache.txt"),
                true,
            ),
            ("missing", "CMakeLists.txt", None, false),
        ] {
            let (_root_dir, root) = canonical_tempdir();
            let project = marker_project(&root, "project", marker_name);
            let build = project.join("build");
            fs::create_dir(&build).unwrap();
            if let Some(evidence) = evidence {
                let evidence_path = if nested {
                    let nested_dir = build.join("nested");
                    fs::create_dir(&nested_dir).unwrap();
                    nested_dir.join(evidence)
                } else {
                    build.join(evidence)
                };
                fs::write(evidence_path, "generated").unwrap();
            }

            let report = dry_run_report(&root);
            let candidate = report
                .candidates
                .iter()
                .find(|candidate| candidate.path == "project/build")
                .unwrap();
            if nested {
                assert_eq!(candidate.status, CandidateStatus::Skipped, "{label}");
                assert_eq!(
                    candidate.reason,
                    Some(CandidateReason::ArtifactGuardFailed),
                    "{label}"
                );
            } else if evidence.is_some() {
                assert_eq!(candidate.status, CandidateStatus::WouldRemove, "{label}");
                assert_eq!(candidate.reason, None, "{label}");
            } else {
                assert_eq!(candidate.status, CandidateStatus::Skipped, "{label}");
                assert_eq!(
                    candidate.reason,
                    Some(CandidateReason::ArtifactGuardFailed),
                    "{label}"
                );
            }
            assert!(build.exists());
        }
    }

    #[test]
    fn build_guard_uncertainty_is_reported_and_preserved() {
        if !permissions_enforced() {
            return;
        }
        let (_root_dir, root) = canonical_tempdir();
        let project = marker_project(&root, "project", "CMakeLists.txt");
        let build = project.join("build");
        fs::create_dir(&build).unwrap();
        let _locked = ModeGuard::set(&build, 0o000, 0o755);

        let report = dry_run_report(&root);
        let candidate = report
            .candidates
            .iter()
            .find(|candidate| candidate.path == "project/build")
            .unwrap();
        assert_eq!(candidate.status, CandidateStatus::Skipped);
        assert_eq!(candidate.reason, Some(CandidateReason::Unreadable));
        assert_eq!(report.status, ProjectStatus::Incomplete);
        assert!(report.warnings.iter().any(|warning| {
            warning.path == "project/build" && warning.reason == CandidateReason::Unreadable
        }));
        assert!(build.exists());
    }

    #[test]
    fn dotnet_generated_shape_matrix_requires_exact_marker_stems_and_extensions() {
        for (label, marker, artifact, evidence, valid) in [
            ("csproj-bin-dll", "App.csproj", "bin", "App.dll", true),
            ("csproj-bin-exe", "App.csproj", "bin", "App.exe", true),
            ("csproj-bin-pdb", "App.csproj", "bin", "App.pdb", true),
            (
                "csproj-bin-deps",
                "App.csproj",
                "bin",
                "App.deps.json",
                true,
            ),
            (
                "csproj-bin-runtime",
                "App.csproj",
                "bin",
                "App.runtimeconfig.json",
                true,
            ),
            (
                "fsproj-obj-assets",
                "Lib.fsproj",
                "obj",
                "project.assets.json",
                true,
            ),
            (
                "vbproj-obj-targets",
                "Legacy.vbproj",
                "obj",
                "Legacy.vbproj.nuget.g.targets",
                true,
            ),
            (
                "fsproj-obj-props",
                "Lib.fsproj",
                "obj",
                "Lib.fsproj.nuget.g.props",
                true,
            ),
            (
                "fsproj-obj-targets",
                "Lib.fsproj",
                "obj",
                "Lib.fsproj.nuget.g.targets",
                true,
            ),
            (
                "csproj-obj-props",
                "App.csproj",
                "obj",
                "App.csproj.nuget.g.props",
                true,
            ),
            (
                "csproj-obj-targets",
                "App.csproj",
                "obj",
                "App.csproj.nuget.g.targets",
                true,
            ),
            (
                "vbproj-obj-props",
                "Legacy.vbproj",
                "obj",
                "Legacy.vbproj.nuget.g.props",
                true,
            ),
            ("wrong-bin-stem", "App.csproj", "bin", "Other.dll", false),
            ("wrong-bin-suffix", "App.csproj", "bin", "App.json", false),
            (
                "wrong-obj-stem",
                "App.csproj",
                "obj",
                "Other.csproj.nuget.g.props",
                false,
            ),
            (
                "wrong-obj-extension",
                "App.csproj",
                "obj",
                "App.fsproj.nuget.g.props",
                false,
            ),
            (
                "wrong-obj-suffix",
                "App.csproj",
                "obj",
                "App.csproj.nuget.g.props.bak",
                false,
            ),
        ] {
            let (_root_dir, root) = canonical_tempdir();
            let project = marker_project(&root, "project", marker);
            let artifact_path = old_dotnet_artifact(&project, artifact, evidence);
            let report = dry_run_report(&root);
            let candidate = report
                .candidates
                .iter()
                .find(|candidate| candidate.path == format!("project/{artifact}"))
                .unwrap();
            if valid {
                assert_eq!(candidate.status, CandidateStatus::WouldRemove, "{label}");
                assert_eq!(candidate.reason, None, "{label}");
            } else {
                assert_eq!(candidate.status, CandidateStatus::Skipped, "{label}");
                assert_eq!(
                    candidate.reason,
                    Some(CandidateReason::ArtifactGuardFailed),
                    "{label}"
                );
            }
            assert!(artifact_path.exists());
        }
    }

    #[test]
    fn pods_and_vscode_test_require_their_generated_shape() {
        for (label, marker, artifact, evidence, valid) in [
            ("pods-manifest", "Podfile", "Pods", "Manifest.lock", true),
            (
                "pods-without-manifest",
                "Podfile",
                "Pods",
                "Podfile.lock",
                false,
            ),
            (
                "vscode-download",
                "package.json",
                ".vscode-test",
                "vscode-linux-x64-1.96.0",
                true,
            ),
            (
                "vscode-user-data-only",
                "package.json",
                ".vscode-test",
                "user-data",
                false,
            ),
        ] {
            let (_root_dir, root) = canonical_tempdir();
            let project = marker_project(&root, "project", marker);
            let artifact_path = project.join(artifact);
            let evidence_path = artifact_path.join(evidence);
            let mut aged = Vec::new();
            if artifact == "Pods" {
                fs::create_dir(&artifact_path).unwrap();
                fs::write(&evidence_path, "generated").unwrap();
            } else {
                fs::create_dir_all(&evidence_path).unwrap();
                fs::write(evidence_path.join("code"), "generated").unwrap();
                aged.push(evidence_path.join("code"));
            }
            aged.extend([evidence_path, artifact_path.clone()]);
            make_old(&aged.iter().map(PathBuf::as_path).collect::<Vec<_>>());

            let report = dry_run_report(&root);
            let candidate = report
                .candidates
                .iter()
                .find(|candidate| candidate.path == format!("project/{artifact}"))
                .unwrap();
            if valid {
                assert_eq!(candidate.status, CandidateStatus::WouldRemove, "{label}");
            } else {
                assert_eq!(
                    candidate.reason,
                    Some(CandidateReason::ArtifactGuardFailed),
                    "{label}"
                );
            }
            assert!(artifact_path.exists(), "{label}");
        }
    }

    #[test]
    fn terraform_candidate_is_only_the_providers_directory_of_a_module() {
        for (label, marker, top, valid) in [
            ("tf-source", "main.tf", "registry.terraform.io", true),
            ("tofu-source", "main.tofu", "registry.opentofu.org", true),
            (
                "lock-file",
                ".terraform.lock.hcl",
                "registry.terraform.io",
                true,
            ),
            (
                "no-module-files",
                "notes.txt",
                "registry.terraform.io",
                false,
            ),
            ("non-host-top-level", "main.tf", "hashicorp", false),
        ] {
            let (_root_dir, root) = canonical_tempdir();
            let module = marker_project(&root, "project", marker);
            let terraform = module.join(".terraform");
            let providers = terraform.join("providers");
            let binary_dir = providers
                .join(top)
                .join("hashicorp/aws/5.35.0/darwin_arm64");
            fs::create_dir_all(&binary_dir).unwrap();
            let binary = binary_dir.join("terraform-provider-aws_v5.35.0");
            fs::write(&binary, "generated").unwrap();
            fs::write(terraform.join("terraform.tfstate"), "{}").unwrap();
            let mut aged = vec![binary.as_path()];
            aged.extend(binary.ancestors().skip(1).take_while(|p| *p != module));
            make_old(&aged);

            let report = dry_run_report(&root);
            assert!(
                !report
                    .candidates
                    .iter()
                    .any(|c| c.path == "project/.terraform"),
                "{label}"
            );
            let candidate = report
                .candidates
                .iter()
                .find(|c| c.path == "project/.terraform/providers");
            match (valid, candidate) {
                (true, Some(c)) => assert_eq!(c.status, CandidateStatus::WouldRemove, "{label}"),
                (false, Some(c)) => assert_eq!(
                    c.reason,
                    Some(CandidateReason::ArtifactGuardFailed),
                    "{label}"
                ),
                (false, None) => {}
                (true, None) => panic!("{label}: missing candidate"),
            }
            assert!(terraform.join("terraform.tfstate").exists(), "{label}");
        }
    }

    #[test]
    fn terraform_providers_with_plain_files_or_no_providers_are_not_removed() {
        let (_root_dir, root) = canonical_tempdir();
        let plain = marker_project(&root, "plain", "main.tf");
        let providers = plain.join(".terraform/providers");
        fs::create_dir_all(providers.join("registry.terraform.io/hashicorp/aws/5.0.0/linux_amd64"))
            .unwrap();
        fs::write(providers.join("stray.txt"), "x").unwrap();
        let stateful = marker_project(&root, "stateful", "main.tf");
        fs::create_dir_all(stateful.join(".terraform")).unwrap();
        fs::write(stateful.join(".terraform/terraform.tfstate"), "{}").unwrap();

        let report = dry_run_report(&root);
        let stray = report
            .candidates
            .iter()
            .find(|c| c.path == "plain/.terraform/providers")
            .unwrap();
        assert_eq!(stray.status, CandidateStatus::Skipped);
        assert_eq!(stray.reason, Some(CandidateReason::ArtifactGuardFailed));
        assert!(!report
            .candidates
            .iter()
            .any(|c| c.path.starts_with("stateful")));
    }

    #[test]
    fn dotnet_guard_traversal_uncertainty_is_reported() {
        if !permissions_enforced() {
            return;
        }
        let (_root_dir, root) = canonical_tempdir();
        let project = marker_project(&root, "project", "App.csproj");
        let obj = project.join("obj");
        fs::create_dir_all(obj.join("unreadable")).unwrap();
        fs::write(obj.join("App.csproj.nuget.g.props"), "generated").unwrap();
        let _locked = ModeGuard::set(&obj.join("unreadable"), 0o000, 0o755);

        let report = dry_run_report(&root);
        let candidate = report
            .candidates
            .iter()
            .find(|candidate| candidate.path == "project/obj")
            .unwrap();
        assert_eq!(candidate.status, CandidateStatus::Skipped);
        assert_eq!(candidate.reason, Some(CandidateReason::Unreadable));
        assert_eq!(report.status, ProjectStatus::Incomplete);
    }
}
