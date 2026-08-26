use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

static NEXT_TEMP: AtomicU64 = AtomicU64::new(0);

fn oxiclean() -> Command {
    Command::new(env!("CARGO_BIN_EXE_oxiclean"))
}

fn temp_root(label: &str) -> PathBuf {
    let id = NEXT_TEMP.fetch_add(1, Ordering::Relaxed);
    let stamp = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let root = std::env::temp_dir().join(format!("oxiclean_cli_projects_{label}_{stamp}_{id}"));
    fs::create_dir_all(&root).unwrap();
    root
}

fn cargo_project(root: &Path, relative: &str) -> PathBuf {
    let project = root.join(relative);
    fs::create_dir_all(&project).unwrap();
    fs::write(
        project.join("Cargo.toml"),
        "[package]\nname = \"fixture\"\nversion = \"0.1.0\"\n",
    )
    .unwrap();
    project
}

fn marker_project(root: &Path, relative: &str, marker: &str) -> PathBuf {
    let project = root.join(relative);
    fs::create_dir_all(&project).unwrap();
    fs::write(project.join(marker), "fixture").unwrap();
    project
}

fn old_artifact(project: &Path, name: &str) -> PathBuf {
    let artifact = project.join(name);
    fs::create_dir_all(&artifact).unwrap();
    fs::write(artifact.join("artifact"), b"fixture artifact").unwrap();
    assert!(Command::new("touch")
        .args(["-d", "2000-01-01", "--"])
        .arg(artifact.join("artifact"))
        .arg(&artifact)
        .status()
        .unwrap()
        .success());
    artifact
}

fn old_target(project: &Path) -> PathBuf {
    old_artifact(project, "target")
}

fn assert_json_keys(value: &serde_json::Value, expected: &[&str]) {
    let object = value.as_object().expect("JSON value must be an object");
    let mut actual = object.keys().cloned().collect::<Vec<_>>();
    let mut expected = expected
        .iter()
        .map(|key| (*key).to_string())
        .collect::<Vec<_>>();
    actual.sort();
    expected.sort();
    assert_eq!(actual, expected);
}

fn assert_json_report_shape(json: &serde_json::Value) {
    assert_json_keys(
        json,
        &[
            "deep",
            "distro",
            "dry_run",
            "elapsed_secs",
            "operations",
            "projects",
            "total_freed_bytes",
            "version",
        ],
    );
    assert!(json["version"].is_string());
    assert!(json["distro"].is_string());
    assert!(json["dry_run"].is_boolean());
    assert!(json["deep"].is_boolean());
    assert!(json["elapsed_secs"].is_number());
    assert!(json["total_freed_bytes"].is_number());
    assert!(json["operations"].is_object());
    for value in json["operations"].as_object().unwrap().values() {
        assert!(value.is_number());
    }
}

fn assert_projects_shape(projects: &serde_json::Value) {
    assert_json_keys(
        projects,
        &["candidates", "min_age_days", "root", "status", "warnings"],
    );
    assert!(projects["root"].is_string());
    assert!(projects["min_age_days"].is_number());
    assert!(projects["status"].is_string());
    assert!(projects["candidates"].is_array());
    assert!(projects["warnings"].is_array());
}

fn assert_candidate_shape(candidate: &serde_json::Value) {
    assert_json_keys(
        candidate,
        &[
            "age_days",
            "bytes",
            "path",
            "reason",
            "status",
            "threshold_days",
        ],
    );
    assert!(candidate["bytes"].is_number());
    assert!(candidate["path"].is_string());
    assert!(candidate["status"].is_string());
    assert!(candidate["threshold_days"].is_number());
}

fn assert_warning_shape(warning: &serde_json::Value) {
    assert_json_keys(warning, &["path", "reason"]);
    assert!(warning["path"].is_string());
    assert!(warning["reason"].is_string());
}

#[test]
fn test_help_flag() {
    let output = oxiclean().arg("--help").output().unwrap();
    assert!(output.status.success());
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(stdout.contains("oxiclean"));
    assert!(stdout.contains("--cache"));
    assert!(stdout.contains("--all"));
    assert!(stdout.contains("--quiet"));
    assert!(stdout.contains("--generate-completion"));
    assert!(stdout.contains("--projects-root <DIR>"));
    assert!(stdout.contains("--projects-min-age <DAYS>"));
    assert!(stdout.contains("[default: 7]"));
    assert!(stdout.contains("not included in --all"));
}

#[test]
fn test_version_flag() {
    let output = oxiclean().arg("--version").output().unwrap();
    assert!(output.status.success());
}

#[test]
fn test_no_args_fails() {
    let output = oxiclean().output().unwrap();
    assert!(!output.status.success());
}

#[test]
fn test_dry_run_cache() {
    let output = oxiclean().args(["--cache", "--dry-run"]).output().unwrap();
    assert!(output.status.success());
}

#[test]
fn test_dry_run_trash() {
    let output = oxiclean().args(["--trash", "--dry-run"]).output().unwrap();
    assert!(output.status.success());
}

#[test]
fn test_dry_run_all() {
    let output = oxiclean().args(["--all", "--dry-run"]).output().unwrap();
    assert!(output.status.success());
}

#[test]
fn test_dry_run_deep() {
    let output = oxiclean()
        .args(["--all", "--dry-run", "--deep"])
        .output()
        .unwrap();
    assert!(output.status.success());
}

#[test]
fn test_short_flags() {
    let output = oxiclean().args(["-c", "-t", "-n"]).output().unwrap();
    assert!(output.status.success());
}

#[test]
fn test_multiple_flags() {
    let output = oxiclean()
        .args(["--cache", "--trash", "--journal", "--dry-run"])
        .output()
        .unwrap();
    assert!(output.status.success());
}

// ── v1.0.5: assert on actual output, not just exit code ──

#[test]
fn test_dry_run_output_contains_marker() {
    // --dry-run must emit the [DRY RUN] marker so users know nothing changed.
    // Cache is user-level (no sudo), so this works in CI without root.
    let output = oxiclean().args(["--cache", "--dry-run"]).output().unwrap();
    assert!(output.status.success());
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(
        stdout.contains("[DRY RUN]") || stdout.contains("DRY RUN"),
        "dry-run output missing marker. stdout was:\n{}",
        stdout
    );
}

#[test]
fn test_no_args_shows_hint() {
    // When invoked with no flags, oxiclean must hint at --all
    // so the user knows how to proceed.
    let output = oxiclean().output().unwrap();
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(
        stdout.contains("--all"),
        "no-args output should hint at --all. stdout was:\n{}",
        stdout
    );
}

#[test]
fn test_generate_completion_bash() {
    let output = oxiclean()
        .args(["--generate-completion", "bash"])
        .output()
        .unwrap();
    assert!(output.status.success());
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(stdout.contains("oxiclean"));
    assert!(
        stdout.contains("complete -F") || stdout.contains("_oxiclean"),
        "bash completion output looks wrong. stdout was:\n{}",
        stdout
    );
}

#[test]
fn test_quiet_hides_banner_and_info_lines() {
    let output = oxiclean()
        .args(["--quiet", "--cache", "--dry-run"])
        .output()
        .unwrap();
    assert!(output.status.success());
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(
        !stdout.contains("Fast Cross-Distribution Linux System Cleaner"),
        "quiet mode should hide banner subtitle. stdout was:\n{}",
        stdout
    );
    assert!(
        !stdout.contains('ℹ'),
        "quiet mode should hide info lines. stdout was:\n{}",
        stdout
    );
}

// ── v1.6.0: --json output ──

#[test]
fn test_json_output_is_valid_json() {
    // The core contract of --json: stdout is a single, parseable JSON object
    // and nothing else. Cache is user-level so this runs without root in CI.
    let output = oxiclean()
        .args(["--cache", "--json", "--dry-run"])
        .output()
        .unwrap();
    assert!(output.status.success());
    let stdout = String::from_utf8_lossy(&output.stdout);

    let parsed: serde_json::Value = serde_json::from_str(stdout.trim()).unwrap_or_else(|e| {
        panic!("--json output did not parse as JSON ({e}). stdout was:\n{stdout}")
    });

    // Shape checks: the keys automation would rely on must be present and typed.
    assert!(parsed["version"].is_string(), "version must be a string");
    assert!(
        parsed["dry_run"].as_bool() == Some(true),
        "dry_run must be true here"
    );
    assert!(
        parsed["total_freed_bytes"].is_number(),
        "total_freed_bytes must be numeric"
    );
    assert!(
        parsed["operations"].is_object(),
        "operations must be an object"
    );
    // We asked for --cache, so that operation must appear.
    assert!(
        parsed["operations"]["cache"].is_number(),
        "cache op must be reported. got:\n{stdout}"
    );
}

#[test]
fn test_json_output_has_no_banner_or_color() {
    // JSON mode must emit ONLY the object — no banner text, no ANSI escapes.
    let output = oxiclean()
        .args(["--cache", "--json", "--dry-run"])
        .output()
        .unwrap();
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(
        !stdout.contains("Oxi"),
        "JSON mode must not print the banner. stdout was:\n{stdout}"
    );
    assert!(
        !stdout.contains('\u{1b}'),
        "JSON mode must not emit ANSI color codes. stdout was:\n{stdout}"
    );
    // Exactly one line of output.
    assert_eq!(
        stdout.trim().lines().count(),
        1,
        "JSON mode must print exactly one line. stdout was:\n{stdout}"
    );
}

#[test]
fn test_skip_without_all_errors() {
    // --skip only makes sense with --all; on its own it must fail loudly.
    let output = oxiclean()
        .args(["--cache", "--skip", "packages", "--dry-run"])
        .output()
        .unwrap();
    assert!(
        !output.status.success(),
        "--skip without --all should be a non-zero exit"
    );
}

#[test]
fn test_skip_unknown_name_errors() {
    let output = oxiclean()
        .args(["--all", "--skip", "notarealop", "--dry-run"])
        .output()
        .unwrap();
    assert!(
        !output.status.success(),
        "an unknown --skip name should be a non-zero exit"
    );
}

#[test]
fn test_projects_dry_run_reports_nested_cargo_targets() {
    let root = temp_root("nested");
    let outer = cargo_project(&root, "outer");
    let outer_target = old_target(&outer);
    let nested = cargo_project(&outer, "nested");
    let nested_target = old_target(&nested);

    let output = oxiclean()
        .args([
            "--projects-root",
            root.to_str().unwrap(),
            "--projects-min-age",
            "7",
            "--dry-run",
        ])
        .output()
        .unwrap();
    assert!(output.status.success());
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(stdout.contains("━━▶ Projects"));
    assert!(stdout.contains("outer/target"));
    assert!(stdout.contains("outer/nested/target"));
    assert!(stdout.contains("would remove"));
    assert!(outer_target.exists() && nested_target.exists());
    let _ = fs::remove_dir_all(root);
}

#[test]
fn test_projects_recent_is_retained_and_quiet_hides_non_actions() {
    let root = temp_root("recent");
    let project = cargo_project(&root, "recent");
    let target = project.join("target");
    fs::create_dir(&target).unwrap();
    fs::write(target.join("artifact"), b"recent").unwrap();

    let output = oxiclean()
        .args([
            "--projects-root",
            root.to_str().unwrap(),
            "--dry-run",
            "--quiet",
        ])
        .output()
        .unwrap();
    assert!(output.status.success());
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(stdout.contains("━━▶ Projects"));
    assert!(stdout.contains("No stale project artifacts found"));
    assert!(!stdout.contains("retained"));
    assert!(!stdout.contains("OxiClean"));
    assert!(target.exists());
    let _ = fs::remove_dir_all(root);
}

#[test]
fn test_projects_json_report_contains_relative_candidates_and_status() {
    let root = temp_root("json");
    let project = cargo_project(&root, "app");
    old_target(&project);

    let output = oxiclean()
        .args([
            "--projects-root",
            root.to_str().unwrap(),
            "--dry-run",
            "--json",
        ])
        .output()
        .unwrap();
    assert!(output.status.success());
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert_eq!(stdout.trim().lines().count(), 1);
    let json: serde_json::Value = serde_json::from_str(stdout.trim()).unwrap();
    assert_json_report_shape(&json);
    assert_projects_shape(&json["projects"]);
    assert_candidate_shape(&json["projects"]["candidates"][0]);
    assert!(json["projects"]["warnings"].as_array().unwrap().is_empty());
    assert!(json["projects"]["candidates"][0]["age_days"].is_number());
    assert_eq!(
        json["operations"]["projects"].as_u64().unwrap(),
        json["projects"]["candidates"][0]["bytes"].as_u64().unwrap()
    );
    assert_eq!(json["projects"]["status"], "ok");
    assert_eq!(json["projects"]["candidates"][0]["path"], "app/target");
    assert_eq!(json["projects"]["candidates"][0]["status"], "would_remove");
    assert!(json["projects"]["candidates"][0]["reason"].is_null());
    assert!(!json["projects"]["root"]
        .as_str()
        .unwrap()
        .contains("app/target"));
    let _ = fs::remove_dir_all(root);
}

#[test]
fn test_projects_json_reports_all_node_and_python_artifacts() {
    let root = temp_root("node_python_families");
    let node = marker_project(&root, "node", "package.json");
    for artifact in [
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
    ] {
        old_artifact(&node, artifact);
    }

    let pyproject = marker_project(&root, "pyproject", "pyproject.toml");
    for artifact in [
        "venv",
        ".venv",
        ".pytest_cache",
        ".mypy_cache",
        ".tox",
        ".nox",
        "__pycache__",
        "dist",
    ] {
        old_artifact(&pyproject, artifact);
    }
    let setup_py = marker_project(&root, "setup-py", "setup.py");
    old_artifact(&setup_py, ".venv");
    let setup_cfg = marker_project(&root, "setup-cfg", "setup.cfg");
    old_artifact(&setup_cfg, "__pycache__");

    let output = oxiclean()
        .args([
            "--projects-root",
            root.to_str().unwrap(),
            "--dry-run",
            "--json",
        ])
        .output()
        .unwrap();
    assert!(output.status.success());
    let json: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(json["projects"]["status"], "ok");
    let candidates = json["projects"]["candidates"].as_array().unwrap();
    for path in [
        "node/node_modules",
        "node/dist",
        "node/.next",
        "node/.nuxt",
        "node/.output",
        "node/.turbo",
        "node/.parcel-cache",
        "node/.angular",
        "node/.svelte-kit",
        "node/.astro",
        "node/coverage",
        "node/.expo",
        "pyproject/venv",
        "pyproject/.venv",
        "pyproject/.pytest_cache",
        "pyproject/.mypy_cache",
        "pyproject/.tox",
        "pyproject/.nox",
        "pyproject/__pycache__",
        "pyproject/dist",
        "setup-py/.venv",
        "setup-cfg/__pycache__",
    ] {
        let candidate = candidates
            .iter()
            .find(|candidate| candidate["path"] == path)
            .unwrap_or_else(|| panic!("missing candidate {path}"));
        assert_eq!(candidate["status"], "would_remove");
    }
    assert_eq!(candidates.len(), 22);
    assert_eq!(
        json["operations"]["projects"].as_u64().unwrap(),
        candidates
            .iter()
            .map(|candidate| candidate["bytes"].as_u64().unwrap())
            .sum::<u64>()
    );
    assert!(node.join("dist").exists() && pyproject.join("dist").exists());
    let _ = fs::remove_dir_all(root);
}

#[test]
fn test_projects_node_tracked_descendant_is_preserved() {
    let root = temp_root("node_tracked");
    let project = marker_project(&root, "app", "package.json");
    let node_modules = old_artifact(&project, "node_modules");
    fs::write(node_modules.join("tracked.js"), "tracked").unwrap();
    assert!(Command::new("git")
        .arg("-C")
        .arg(&root)
        .args(["init", "-q"])
        .status()
        .unwrap()
        .success());
    assert!(Command::new("git")
        .arg("-C")
        .arg(&root)
        .args(["add", "app/node_modules/tracked.js"])
        .status()
        .unwrap()
        .success());

    let output = oxiclean()
        .args([
            "--projects-root",
            root.to_str().unwrap(),
            "--dry-run",
            "--json",
        ])
        .output()
        .unwrap();
    assert!(output.status.success());
    let json: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(json["projects"]["status"], "ok");
    assert_eq!(json["projects"]["candidates"][0]["status"], "skipped");
    assert_eq!(
        json["projects"]["candidates"][0]["reason"],
        "tracked_by_git"
    );
    assert!(node_modules.exists());
    let _ = fs::remove_dir_all(root);
}

#[test]
fn test_projects_python_git_uncertainty_is_reported_and_exits_one() {
    let root = temp_root("python_uncertain");
    let project = marker_project(&root, "app", "setup.cfg");
    old_artifact(&project, ".pytest_cache");

    let output = oxiclean()
        .env("PATH", "/definitely-no-project-tools")
        .args([
            "--projects-root",
            root.to_str().unwrap(),
            "--dry-run",
            "--json",
        ])
        .output()
        .unwrap();
    assert_eq!(output.status.code(), Some(1));
    let json: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(json["projects"]["status"], "incomplete");
    assert_eq!(
        json["projects"]["candidates"][0]["reason"],
        "git_check_failed"
    );
    assert!(project.join(".pytest_cache").exists());
    let _ = fs::remove_dir_all(root);
}

#[test]
fn test_json_unselected_projects_is_null() {
    let output = oxiclean()
        .args(["--cache", "--dry-run", "--json"])
        .output()
        .unwrap();
    assert!(output.status.success());
    let json: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_json_report_shape(&json);
    assert!(json["projects"].is_null());
}

#[test]
fn test_projects_incomplete_scan_reports_before_exit_one() {
    let root = temp_root("incomplete");
    let project = cargo_project(&root, "app");
    old_target(&project);

    let output = oxiclean()
        .env("PATH", "/definitely-no-project-tools")
        .args([
            "--projects-root",
            root.to_str().unwrap(),
            "--dry-run",
            "--json",
        ])
        .output()
        .unwrap();
    assert_eq!(output.status.code(), Some(1));
    let json: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_json_report_shape(&json);
    assert_projects_shape(&json["projects"]);
    assert_candidate_shape(&json["projects"]["candidates"][0]);
    assert_warning_shape(&json["projects"]["warnings"][0]);
    assert!(json["projects"]["candidates"][0]["age_days"].is_null());
    assert!(json["projects"]["candidates"][0]["reason"].is_string());
    assert_eq!(json["projects"]["status"], "incomplete");
    assert_eq!(
        json["projects"]["warnings"][0]["reason"],
        "git_check_failed"
    );
    let _ = fs::remove_dir_all(root);
}

#[test]
fn test_projects_quiet_incomplete_scan_keeps_warnings_but_hides_recent_info() {
    let root = temp_root("quiet_incomplete");
    let failing = cargo_project(&root, "failing");
    let failing_target = old_target(&failing);
    fs::create_dir(failing_target.join(".hg")).unwrap();

    let recent = cargo_project(&root, "recent");
    let recent_target = recent.join("target");
    fs::create_dir(&recent_target).unwrap();
    fs::write(recent_target.join("artifact"), b"recent").unwrap();

    let output = oxiclean()
        .args([
            "--projects-root",
            root.to_str().unwrap(),
            "--dry-run",
            "--quiet",
        ])
        .output()
        .unwrap();
    assert_eq!(output.status.code(), Some(1));
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(stdout.contains("Projects scan incomplete"));
    assert!(stdout.contains("failing/target"));
    assert!(stdout.contains("git_check_failed"));
    assert!(!stdout.contains("recent/target"));
    assert!(!stdout.contains("retained"));
    assert!(!stdout.contains("No stale project artifacts found"));
    assert!(failing_target.exists() && recent_target.exists());
    let _ = fs::remove_dir_all(root);
}

#[test]
fn test_projects_argument_and_root_validation_exit_two() {
    let no_root = oxiclean()
        .args(["--projects-min-age", "7"])
        .output()
        .unwrap();
    assert_eq!(no_root.status.code(), Some(2));
    assert!(String::from_utf8_lossy(&no_root.stderr).contains("--projects-root"));

    let invalid_age = oxiclean()
        .args(["--projects-root", "/tmp", "--projects-min-age", "0"])
        .output()
        .unwrap();
    assert_eq!(invalid_age.status.code(), Some(2));

    let invalid_root = oxiclean()
        .args(["--projects-root", "/tmp/oxiclean-no-such-project-root"])
        .output()
        .unwrap();
    assert_eq!(invalid_root.status.code(), Some(2));
    assert!(String::from_utf8_lossy(&invalid_root.stdout).contains("invalid projects root"));
}

#[test]
fn test_projects_conflicts_with_update_and_skip_name() {
    let update = oxiclean()
        .args(["--update", "--projects-root", "/tmp"])
        .output()
        .unwrap();
    assert_eq!(update.status.code(), Some(2));
    assert!(String::from_utf8_lossy(&update.stderr).contains("cannot be used"));

    let skip = oxiclean()
        .args(["--all", "--skip", "projects", "--dry-run"])
        .output()
        .unwrap();
    assert_eq!(skip.status.code(), Some(2));
    assert!(String::from_utf8_lossy(&skip.stdout).contains("unknown --skip operation 'projects'"));
}

#[test]
fn test_projects_only_does_not_request_privileges() {
    let root = temp_root("privilege");
    let project = cargo_project(&root, "app");
    old_target(&project);

    let output = oxiclean()
        .args(["--projects-root", root.to_str().unwrap()])
        .output()
        .unwrap();
    assert!(output.status.success());
    assert!(!String::from_utf8_lossy(&output.stdout).contains("Requesting privileges"));
    assert!(!project.join("target").exists());
    let _ = fs::remove_dir_all(root);
}
