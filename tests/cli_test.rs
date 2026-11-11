use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Mutex;
use std::time::{SystemTime, UNIX_EPOCH};

static NEXT_TEMP: AtomicU64 = AtomicU64::new(0);
static MISE_TEST: Mutex<()> = Mutex::new(());
static NPM_TEST: Mutex<()> = Mutex::new(());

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

fn old_guarded_build(project: &Path, evidence: &str) -> PathBuf {
    let build = project.join("build");
    fs::create_dir_all(&build).unwrap();
    fs::write(build.join(evidence), b"generated build").unwrap();
    assert!(Command::new("touch")
        .args(["-d", "2000-01-01", "--"])
        .arg(build.join(evidence))
        .arg(&build)
        .status()
        .unwrap()
        .success());
    build
}

fn old_target(project: &Path) -> PathBuf {
    old_artifact(project, "target")
}

fn old_dotnet_artifact(project: &Path, artifact: &str, evidence: &str) -> PathBuf {
    let artifact_path = project.join(artifact);
    fs::create_dir_all(artifact_path.join("nested")).unwrap();
    let evidence_path = artifact_path.join("nested").join(evidence);
    fs::write(&evidence_path, b"generated").unwrap();
    assert!(Command::new("touch")
        .args(["-d", "2000-01-01", "--"])
        .arg(&evidence_path)
        .arg(artifact_path.join("nested"))
        .arg(&artifact_path)
        .status()
        .unwrap()
        .success());
    artifact_path
}

fn new_family_artifacts(root: &Path) -> Vec<PathBuf> {
    [
        ("composer", "composer.json", "vendor"),
        ("gradle", "build.gradle", ".gradle"),
        ("terragrunt", "terragrunt.hcl", ".terragrunt-cache"),
    ]
    .into_iter()
    .map(|(relative, marker, artifact)| {
        let project = marker_project(root, relative, marker);
        old_artifact(&project, artifact)
    })
    .collect()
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

fn assert_invalid_projects_root_json(root: &Path, extra_args: &[&str], home: Option<&Path>) {
    let mut command = oxiclean();
    if let Some(home) = home {
        command.env("HOME", home);
    }
    let output = command
        .arg("--projects-root")
        .arg(root)
        .args(["--dry-run", "--json"])
        .args(extra_args)
        .output()
        .unwrap();

    assert_eq!(output.status.code(), Some(2));
    assert!(
        output.stderr.is_empty(),
        "JSON mode must not emit diagnostics or helper chatter. stderr was:\n{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert_eq!(stdout.trim().lines().count(), 1, "{stdout}");
    assert!(
        !stdout.contains('\u{1b}'),
        "JSON must not contain ANSI: {stdout}"
    );
    let json: serde_json::Value = serde_json::from_slice(&output.stdout)
        .unwrap_or_else(|error| panic!("expected full JSON report ({error}):\n{stdout}"));
    assert_json_report_shape(&json);
    assert_eq!(json["dry_run"], true);
    assert_eq!(json["total_freed_bytes"], 0);
    assert_eq!(json["operations"], serde_json::json!({"projects": 0}));
    assert_json_keys(&json["operations"], &["projects"]);

    let projects = &json["projects"];
    assert_projects_shape(projects);
    assert_eq!(projects["root"], root.to_string_lossy().as_ref());
    assert_eq!(projects["min_age_days"], 7);
    assert_eq!(projects["status"], "incomplete");
    assert!(projects["candidates"].as_array().unwrap().is_empty());
    assert_eq!(projects["warnings"].as_array().unwrap().len(), 1);
    assert_warning_shape(&projects["warnings"][0]);
    assert_eq!(projects["warnings"][0]["path"], ".");
    assert_eq!(projects["warnings"][0]["reason"], "incomplete_scan");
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
fn test_busy_browser_cache_reports_human_skip_without_json_chatter() {
    let root = temp_root("busy_browser_cache");
    let bin = root.join("bin");
    fs::create_dir_all(&bin).unwrap();
    let home = root.join("home");
    let cache = home.join(".cache");
    let browser_entry = cache.join("mozilla/firefox/test.default/cache2/entry");
    fs::create_dir_all(browser_entry.parent().unwrap()).unwrap();
    fs::write(&browser_entry, b"browser cache").unwrap();

    let mut browser_command = Command::new("/bin/sh");
    browser_command
        .arg0("firefox")
        .args(["-c", "read _"])
        .stdin(Stdio::piped());
    let mut browser = browser_command.spawn().unwrap();

    let human = oxiclean()
        .env("HOME", &home)
        .env("XDG_CACHE_HOME", &cache)
        .env("PATH", &bin)
        .args(["--cache", "--dry-run"])
        .output()
        .unwrap();
    let json = oxiclean()
        .env("HOME", &home)
        .env("XDG_CACHE_HOME", &cache)
        .env("PATH", &bin)
        .args(["--cache", "--dry-run", "--json"])
        .output()
        .unwrap();

    let _ = browser.kill();
    let _ = browser.wait();

    assert!(human.status.success(), "{human:?}");
    let human_stdout = String::from_utf8_lossy(&human.stdout);
    assert!(
        human_stdout.contains("mozilla: browser running — skipped"),
        "{human_stdout}"
    );
    assert!(json.status.success(), "{json:?}");
    assert!(
        json.stderr.is_empty(),
        "{}",
        String::from_utf8_lossy(&json.stderr)
    );
    let json_stdout = String::from_utf8_lossy(&json.stdout);
    assert_eq!(json_stdout.trim().lines().count(), 1, "{json_stdout}");
    let report: serde_json::Value = serde_json::from_slice(&json.stdout).unwrap();
    assert_json_report_shape(&report);
    assert_eq!(report["operations"], serde_json::json!({"cache": 0}));
    assert!(!json_stdout.contains("browser running"), "{json_stdout}");
    assert!(browser_entry.is_file());

    fs::remove_dir_all(root).unwrap();
}

#[test]
fn test_tmp_dry_run_json_reports_only_tmp_without_chatter() {
    let output = oxiclean()
        .args(["--tmp", "--dry-run", "--json"])
        .output()
        .unwrap();

    assert!(output.status.success(), "{output:?}");
    assert!(
        output.stderr.is_empty(),
        "tmp JSON dry-run must not emit helper or prompt chatter: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert_eq!(stdout.trim().lines().count(), 1, "{stdout}");
    let report: serde_json::Value = serde_json::from_slice(&output.stdout)
        .unwrap_or_else(|error| panic!("expected one JSON report ({error}):\n{stdout}"));
    assert_json_report_shape(&report);
    assert_eq!(report["dry_run"], true);
    assert_eq!(report["operations"], serde_json::json!({"tmp": 0}));
    assert_eq!(report["total_freed_bytes"], 0);
}

#[test]
fn test_update_json_conflict_exits_two() {
    let output = oxiclean().args(["--update", "--json"]).output().unwrap();
    assert_eq!(output.status.code(), Some(2));
    assert!(output.stdout.is_empty());
    assert!(String::from_utf8_lossy(&output.stderr).contains("cannot be used"));
}

fn dev_cache_fixture(label: &str) -> PathBuf {
    let root = temp_root(label);
    let home = root.join("home");
    let npm = home.join(".npm/_cacache");
    let maven = home.join(".m2/repository");
    fs::create_dir_all(&npm).unwrap();
    fs::create_dir_all(&maven).unwrap();
    fs::write(npm.join("entry"), b"npm cache entry").unwrap();
    fs::write(maven.join("entry"), b"maven cache entry").unwrap();
    root
}

fn dev_dry_run(root: &Path, mode: &str) -> std::process::Output {
    let home = root.join("home");
    oxiclean()
        .env("HOME", &home)
        .env("XDG_CACHE_HOME", home.join(".cache"))
        .env("XDG_DATA_HOME", home.join(".local/share"))
        .args(["--dev", "--dry-run", mode])
        .output()
        .unwrap()
}

fn fake_bun(root: &Path, script: &str) -> PathBuf {
    let bin = root.join("bin");
    fs::create_dir_all(&bin).unwrap();
    let bun = bin.join("bun");
    fs::write(&bun, script).unwrap();
    fs::set_permissions(&bun, fs::Permissions::from_mode(0o755)).unwrap();
    bin
}

fn fake_rustup(root: &Path) -> PathBuf {
    let bin = root.join("bin");
    fs::create_dir_all(&bin).unwrap();
    let rustup = bin.join("rustup");
    fs::write(
        &rustup,
        "#!/bin/sh\nprintf '%s\\n%s\\n' \"$*\" \"$RUSTUP_HOME\" >> \"$RUSTUP_LOG\"\n[ \"$*\" = 'toolchain list' ] || exit 8\n[ \"${RUSTUP_FAIL:-0}\" = 1 ] && exit 7\nprintf '%b' \"$RUSTUP_OUTPUT\"\n",
    )
    .unwrap();
    fs::set_permissions(&rustup, fs::Permissions::from_mode(0o755)).unwrap();
    bin
}

fn rustup_dev_command(root: &Path, path: &Path) -> Command {
    let home = root.join("home");
    fs::create_dir_all(&home).unwrap();
    let mut command = oxiclean();
    command
        .env_clear()
        .env("HOME", &home)
        .env("PATH", path)
        .env("XDG_CACHE_HOME", home.join(".cache"))
        .env("XDG_DATA_HOME", home.join(".local/share"))
        .env("RUSTUP_HOME", root.join("custom-rustup"))
        .env("RUSTUP_LOG", root.join("rustup.log"));
    command
}

fn bun_dev_command(root: &Path, path: &Path) -> Command {
    let home = root.join("home");
    let mut command = oxiclean();
    command
        .env_clear()
        .env("HOME", &home)
        .env("PATH", path)
        .env("XDG_CACHE_HOME", home.join(".cache"))
        .env("XDG_DATA_HOME", home.join(".local/share"));
    command
}

fn fake_corepack(root: &Path) -> PathBuf {
    let bin = root.join("bin");
    fs::create_dir_all(&bin).unwrap();
    let corepack = bin.join("corepack");
    fs::write(
        &corepack,
        "#!/bin/sh\nprintf '%s\\n%s\\n%s\\n' \"$*\" \"$COREPACK_HOME\" \"$COREPACK_ENABLE_DOWNLOAD_PROMPT\" > \"$COREPACK_LOG\"\n[ \"$*\" = 'cache clean' ] || exit 8\n[ \"$COREPACK_ENABLE_DOWNLOAD_PROMPT\" = 0 ] || exit 9\n[ \"${COREPACK_FAIL:-0}\" = 1 ] && exit 7\n/bin/rm -f \"$COREPACK_HOME/package\"\n",
    )
    .unwrap();
    fs::set_permissions(&corepack, fs::Permissions::from_mode(0o755)).unwrap();
    bin
}

fn corepack_dev_command(root: &Path, path: &Path) -> Command {
    let home = root.join("home");
    let mut command = oxiclean();
    command
        .env_clear()
        .env("HOME", &home)
        .env("PATH", path)
        .env("XDG_CACHE_HOME", home.join(".cache"))
        .env("XDG_DATA_HOME", home.join(".local/share"))
        .env("COREPACK_LOG", root.join("corepack.log"));
    command
}

fn fake_gh(root: &Path) -> PathBuf {
    let bin = root.join("bin");
    fs::create_dir_all(&bin).unwrap();
    let gh = bin.join("gh");
    fs::write(
        &gh,
        "#!/bin/sh\nprintf '%s\\n%s\\n' \"$*\" \"$XDG_CACHE_HOME\" >> \"$GH_LOG\"\n[ \"$*\" = 'config clear-cache' ] || exit 8\n[ \"${GH_FAIL:-0}\" = 1 ] && exit 7\n/bin/rm -f \"$XDG_CACHE_HOME/gh/entry\"\n",
    )
    .unwrap();
    fs::set_permissions(&gh, fs::Permissions::from_mode(0o755)).unwrap();
    bin
}

fn gh_dev_command(root: &Path, path: &Path) -> Command {
    let home = root.join("home");
    fs::create_dir_all(&home).unwrap();
    let mut command = oxiclean();
    command
        .env_clear()
        .env("HOME", &home)
        .env("PATH", path)
        .env("XDG_DATA_HOME", home.join(".local/share"))
        .env("GH_LOG", root.join("gh.log"));
    command
}

fn fake_mise(root: &Path) -> PathBuf {
    let bin = root.join("bin");
    fs::create_dir_all(&bin).unwrap();
    let mise = bin.join("mise");
    fs::write(
        &mise,
        "#!/bin/sh\n[ \"$*\" = 'ls --prunable --json' ] && { printf '%s' \"${MISE_FAKE_PRUNABLE:-}\"; exit 0; }\nprintf '%s\\n' \"$*\" >> \"$MISE_LOG\"\ncase \"$*\" in 'prune --tools') /bin/rm -rf \"$MISE_FAKE_PRUNE_DIR\"; exit 0 ;; 'cache path') ;; *) exit 8 ;; esac\n[ \"${MISE_FAKE_FAIL:-0}\" = 1 ] && exit 7\nprintf '%s' \"$MISE_FAKE_OUTPUT\"\n",
    )
    .unwrap();
    fs::set_permissions(&mise, fs::Permissions::from_mode(0o755)).unwrap();
    bin
}

fn mise_dev_command(root: &Path, path: &Path) -> Command {
    let home = root.join("home");
    let mut command = oxiclean();
    command
        .env_clear()
        .env("HOME", &home)
        .env("PATH", path)
        .env("XDG_CACHE_HOME", home.join(".cache"))
        .env("XDG_DATA_HOME", home.join(".local/share"))
        .env("MISE_LOG", root.join("mise.log"));
    command
}

fn fake_npm(root: &Path) -> PathBuf {
    let bin = root.join("bin");
    fs::create_dir_all(&bin).unwrap();
    let npm = bin.join("npm");
    fs::write(
        &npm,
        "#!/bin/sh\nprintf '%s\\n' \"$*\" >> \"$NPM_LOG\"\ncase \"$*\" in\n  'config get cache')\n    [ \"${NPM_SLEEP_CACHE:-0}\" = 1 ] && /bin/sleep 3\n    printf '%b' \"$NPM_CACHE_OUTPUT\"\n    ;;\n  'config get logs-dir') printf '%b' \"$NPM_LOGS_OUTPUT\" ;;\n  'cache verify') [ -n \"${NPM_VERIFY_REMOVE:-}\" ] && /bin/rm -f -- \"$NPM_VERIFY_REMOVE\" ;;\n  *) exit 8 ;;\nesac\n",
    )
    .unwrap();
    fs::set_permissions(&npm, fs::Permissions::from_mode(0o755)).unwrap();
    bin
}

fn npm_dev_command(root: &Path, path: &Path) -> Command {
    let home = root.join("home");
    let mut command = oxiclean();
    command
        .env_clear()
        .env("HOME", &home)
        .env("PATH", path)
        .env("XDG_CACHE_HOME", home.join(".cache"))
        .env("XDG_DATA_HOME", home.join(".local/share"))
        .env("NPM_LOG", root.join("npm.log"));
    command
}

fn fake_yarn(root: &Path) -> PathBuf {
    let bin = root.join("bin");
    fs::create_dir_all(&bin).unwrap();
    let yarn = bin.join("yarn");
    fs::write(
        &yarn,
        "#!/bin/sh\nprintf '%s\\n' \"$*\" >> \"$YARN_LOG\"\ncase \"$*\" in\n  '--version') [ \"${YARN_VERSION_FAIL:-0}\" = 1 ] && exit 7; printf '%b' \"$YARN_VERSION_OUTPUT\" ;;\n  'cache dir') [ \"${YARN_CACHE_FAIL:-0}\" = 1 ] && exit 7; printf '%b' \"$YARN_CACHE_OUTPUT\" ;;\n  *) exit 8 ;;\nesac\n",
    )
    .unwrap();
    fs::set_permissions(&yarn, fs::Permissions::from_mode(0o755)).unwrap();
    bin
}

fn yarn_dev_command(root: &Path, path: &Path) -> Command {
    let home = root.join("home");
    let mut command = oxiclean();
    command
        .env_clear()
        .env("HOME", &home)
        .env("PATH", path)
        .env("XDG_CACHE_HOME", home.join(".cache"))
        .env("XDG_DATA_HOME", home.join(".local/share"))
        .env("YARN_LOG", root.join("yarn.log"));
    command
}

fn fake_pip(root: &Path, name: &str) -> PathBuf {
    let bin = root.join("bin");
    fs::create_dir_all(&bin).unwrap();
    let pip = bin.join(name);
    fs::write(
        &pip,
        format!(
            "#!/bin/sh\nprintf '{} %s\\n' \"$*\" >> \"$PIP_LOG\"\ncase \"$*\" in\n  'cache dir') printf '%s\\n' \"$PIP_FAKE_CACHE\" ;;\n  'cache purge') /bin/rm -f -- \"$PIP_FAKE_ENTRY\" ;;\n  *) exit 8 ;;\nesac\n",
            name
        ),
    )
    .unwrap();
    fs::set_permissions(&pip, fs::Permissions::from_mode(0o755)).unwrap();
    bin
}

fn pip_dev_command(root: &Path, path: &Path, cache: &Path, entry: &Path) -> Command {
    let home = root.join("home");
    let mut command = oxiclean();
    command
        .env_clear()
        .env("HOME", &home)
        .env("PATH", path)
        .env("XDG_CACHE_HOME", home.join(".cache"))
        .env("XDG_DATA_HOME", home.join(".local/share"))
        .env("PIP_FAKE_CACHE", cache)
        .env("PIP_FAKE_ENTRY", entry)
        .env("PIP_LOG", root.join("pip.log"));
    command
}

fn wait_for_process_token(pid: u32, token: &[u8]) {
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(1);
    while !fs::read(format!("/proc/{pid}/cmdline"))
        .is_ok_and(|cmdline| cmdline.split(|byte| *byte == 0).any(|arg| arg == token))
    {
        assert!(
            std::time::Instant::now() < deadline,
            "fixture process did not start"
        );
        std::thread::sleep(std::time::Duration::from_millis(1));
    }
}

#[test]
fn test_npm_absent_uses_home_cache_and_logs() {
    let _lock = NPM_TEST.lock().unwrap_or_else(|error| error.into_inner());
    let root = temp_root("npm_absent");
    let cache_entry = root.join("home/.npm/_cacache/package");
    let npx_entry = root.join("home/.npm/_npx/package");
    let log_entry = root.join("home/.npm/_logs/debug.log");
    let empty_bin = root.join("empty-bin");
    fs::create_dir_all(&empty_bin).unwrap();
    for entry in [&cache_entry, &npx_entry, &log_entry] {
        fs::create_dir_all(entry.parent().unwrap()).unwrap();
        fs::write(entry, b"fixture").unwrap();
    }

    let output = npm_dev_command(&root, &empty_bin)
        .args(["--dev", "--dry-run"])
        .output()
        .unwrap();

    assert!(output.status.success(), "{output:?}");
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(stdout.contains("npm") && stdout.contains("npx"), "{stdout}");
    assert!(cache_entry.exists(), "shallow cleanup removed npm packages");
    assert!(npx_entry.exists(), "shallow cleanup removed npx packages");
    assert!(log_entry.exists(), "dry-run removed HOME fallback logs");
    assert!(!root.join("npm.log").exists(), "missing npm was invoked");
    fs::remove_dir_all(root).unwrap();
}

#[test]
fn test_pip_is_preferred_for_discovery_and_deep_purge() {
    let root = temp_root("pip_preferred");
    let cache = root.join("home/pip-cache");
    let entry = cache.join("package.whl");
    fs::create_dir_all(&cache).unwrap();
    fs::write(&entry, b"cached wheel").unwrap();
    let bin = fake_pip(&root, "pip3");
    fake_pip(&root, "pip");

    let output = pip_dev_command(&root, &bin, &cache, &entry)
        .args(["--dev", "--deep", "--yes"])
        .output()
        .unwrap();

    assert!(output.status.success(), "{output:?}");
    assert!(!entry.exists(), "selected pip did not purge its cache");
    assert_eq!(
        fs::read_to_string(root.join("pip.log")).unwrap(),
        "pip cache dir\npip cache dir\npip cache purge\n"
    );
    fs::remove_dir_all(root).unwrap();
}

#[test]
fn test_pip3_fallback_is_deep_only_and_dry_run_safe_json() {
    let root = temp_root("pip3_fallback");
    let cache = root.join("home/pip-cache");
    let entry = cache.join("package.whl");
    fs::create_dir_all(&cache).unwrap();
    fs::write(&entry, b"cached wheel").unwrap();
    let bin = fake_pip(&root, "pip3");

    let shallow = pip_dev_command(&root, &bin, &cache, &entry)
        .args(["--dev", "--yes"])
        .output()
        .unwrap();
    assert!(shallow.status.success(), "{shallow:?}");
    assert!(entry.exists(), "shallow cleanup purged pip3 cache");

    let dry_run = pip_dev_command(&root, &bin, &cache, &entry)
        .args(["--dev", "--deep", "--dry-run", "--json"])
        .output()
        .unwrap();
    assert!(dry_run.status.success(), "{dry_run:?}");
    let stdout = String::from_utf8_lossy(&dry_run.stdout);
    assert_eq!(stdout.lines().count(), 1, "{stdout}");
    let report: serde_json::Value = serde_json::from_slice(&dry_run.stdout).unwrap();
    assert_eq!(report["operations"]["dev"], 0);
    assert!(entry.exists(), "deep dry-run purged pip3 cache");
    assert!(!fs::read_to_string(root.join("pip.log"))
        .unwrap()
        .lines()
        .any(|line| line.ends_with("cache purge")));

    fs::write(root.join("pip.log"), b"").unwrap();
    let clean = pip_dev_command(&root, &bin, &cache, &entry)
        .args(["--dev", "--deep", "--yes"])
        .output()
        .unwrap();
    assert!(clean.status.success(), "{clean:?}");
    assert!(!entry.exists(), "pip3 fallback did not purge its cache");
    assert_eq!(
        fs::read_to_string(root.join("pip.log")).unwrap(),
        "pip3 cache dir\npip3 cache dir\npip3 cache purge\n"
    );
    fs::remove_dir_all(root).unwrap();
}

#[test]
fn test_npm_configured_dry_run_is_safe_json() {
    let _lock = NPM_TEST.lock().unwrap_or_else(|error| error.into_inner());
    let root = temp_root("npm_configured");
    let home = root.join("home");
    let cache = home.join("custom-cache");
    let logs = home.join("custom-logs");
    let referenced = cache.join("_cacache/content/referenced");
    let orphan = cache.join("_cacache/content/orphan");
    let npx = cache.join("_npx/run/package");
    let log = logs.join("debug.log");
    let sibling = cache.join("keep/sibling");
    let config = home.join(".npmrc");
    let default_cache = home.join(".npm/_cacache/default");
    for entry in [
        &referenced,
        &orphan,
        &npx,
        &log,
        &sibling,
        &config,
        &default_cache,
    ] {
        fs::create_dir_all(entry.parent().unwrap()).unwrap();
        fs::write(entry, b"fixture").unwrap();
    }
    let bin = fake_npm(&root);
    let configured = |command: &mut Command| {
        command
            .env("NPM_CACHE_OUTPUT", format!("{}\n", cache.display()))
            .env("NPM_LOGS_OUTPUT", format!("{}\n", logs.display()))
            .env("NPM_VERIFY_REMOVE", &orphan);
    };

    let mut dry_command = npm_dev_command(&root, &bin);
    configured(&mut dry_command);
    let dry_run = dry_command
        .args(["--dev", "--dry-run", "--json"])
        .output()
        .unwrap();
    assert!(dry_run.status.success(), "{dry_run:?}");
    let stdout = String::from_utf8_lossy(&dry_run.stdout);
    assert_eq!(stdout.trim().lines().count(), 1, "{stdout}");
    let report: serde_json::Value = serde_json::from_slice(&dry_run.stdout).unwrap();
    assert_eq!(report["operations"]["dev"], 0);
    assert!(referenced.exists() && orphan.exists() && npx.exists() && log.exists());
    assert!(!fs::read_to_string(root.join("npm.log"))
        .unwrap()
        .lines()
        .any(|line| line == "cache verify"));

    let probes = fs::read_to_string(root.join("npm.log")).unwrap();
    assert!(probes.lines().any(|line| line == "config get cache"));
    assert!(probes.lines().any(|line| line == "config get logs-dir"));
    assert!(!probes.lines().any(|line| line == "cache verify"));
    assert!(sibling.exists() && config.exists() && default_cache.exists());
    fs::remove_dir_all(root).unwrap();
}

#[test]
fn test_npm_invalid_probes_warn_and_never_fall_back() {
    let _lock = NPM_TEST.lock().unwrap_or_else(|error| error.into_inner());
    for (label, cache_output, logs_output, timeout, survivor) in [
        (
            "relative_cache",
            "relative/cache\n",
            "{logs}\n",
            false,
            "home/.npm/_cacache/default",
        ),
        (
            "multiline_logs",
            "{cache}\n",
            "/logs/one\n/logs/two\n",
            false,
            "home/.npm/_logs/default",
        ),
        (
            "timeout_cache",
            "{cache}\n",
            "{logs}\n",
            true,
            "home/.npm/_cacache/default",
        ),
    ] {
        let root = temp_root(&format!("npm_invalid_{label}"));
        let cache = root.join("home/custom-cache");
        let logs = root.join("home/custom-logs");
        let survivor = root.join(survivor);
        fs::create_dir_all(survivor.parent().unwrap()).unwrap();
        fs::write(&survivor, b"must survive").unwrap();
        let bin = fake_npm(&root);
        let output = npm_dev_command(&root, &bin)
            .env(
                "NPM_CACHE_OUTPUT",
                cache_output.replace("{cache}", &cache.to_string_lossy()),
            )
            .env(
                "NPM_LOGS_OUTPUT",
                logs_output.replace("{logs}", &logs.to_string_lossy()),
            )
            .env("NPM_SLEEP_CACHE", if timeout { "1" } else { "0" })
            .args(["--dev", "--deep", "--yes"])
            .output()
            .unwrap();

        assert!(output.status.success(), "{label}: {output:?}");
        let stdout = String::from_utf8_lossy(&output.stdout);
        assert!(stdout.contains("Skipped npm"), "{label}: {stdout}");
        assert!(survivor.exists(), "{label}: invalid probe used a fallback");
        fs::remove_dir_all(root).unwrap();
    }
}

#[test]
fn test_active_npm_and_npx_cache_processes_block_cleanup() {
    let _lock = NPM_TEST.lock().unwrap_or_else(|error| error.into_inner());
    let root = temp_root("npm_busy");
    let cache = root.join("home/cache");
    let logs = root.join("home/logs");
    let cacache_entry = cache.join("_cacache/package");
    let npx_entry = cache.join("_npx/run/package");
    let log_entry = logs.join("debug.log");
    for entry in [&cacache_entry, &npx_entry, &log_entry] {
        fs::create_dir_all(entry.parent().unwrap()).unwrap();
        fs::write(entry, b"fixture").unwrap();
    }
    let bin = fake_npm(&root);
    let run = |command: &mut Command| {
        command
            .env("NPM_CACHE_OUTPUT", format!("{}\n", cache.display()))
            .env("NPM_LOGS_OUTPUT", format!("{}\n", logs.display()));
    };

    let mut active_npm = Command::new("/bin/sh")
        .arg0("npm")
        .args(["-c", "read value"])
        .stdin(Stdio::piped())
        .spawn()
        .unwrap();
    wait_for_process_token(active_npm.id(), b"npm");
    let mut command = npm_dev_command(&root, &bin);
    run(&mut command);
    let blocked = command.args(["--dev", "--yes"]).output().unwrap();
    let _ = active_npm.kill();
    active_npm.wait().unwrap();
    assert!(blocked.status.success(), "{blocked:?}");
    assert!(log_entry.exists(), "active npm did not protect npm logs");
    assert!(String::from_utf8_lossy(&blocked.stdout).contains("is in use"));
    assert!(!fs::read_to_string(root.join("npm.log"))
        .unwrap()
        .lines()
        .any(|line| line == "cache verify"));

    let mut npx_tool = Command::new("/bin/sh")
        .arg0("fixture-worker")
        .args([
            "-c",
            "read value",
            cache.join("_npx/run/tool").to_str().unwrap(),
        ])
        .stdin(Stdio::piped())
        .spawn()
        .unwrap();
    wait_for_process_token(
        npx_tool.id(),
        cache.join("_npx/run/tool").to_str().unwrap().as_bytes(),
    );
    let mut command = npm_dev_command(&root, &bin);
    run(&mut command);
    let blocked = command.args(["--dev", "--deep", "--yes"]).output().unwrap();
    let _ = npx_tool.kill();
    npx_tool.wait().unwrap();
    assert!(blocked.status.success(), "{blocked:?}");
    assert!(
        npx_entry.exists(),
        "process executing from _npx did not protect it"
    );
    assert!(String::from_utf8_lossy(&blocked.stdout).contains("npx is in use"));
    fs::remove_dir_all(root).unwrap();
}

#[test]
fn test_mise_cache_precedence_and_shallow_cleanup_preserve_state() {
    let _lock = MISE_TEST.lock().unwrap();
    let root = temp_root("mise_configured");
    let configured = root.join("home/configured-mise-cache");
    let configured_entry = configured.join("downloads/tool.tar.gz");
    let probed_entry = root.join("home/probed-mise-cache/download");
    let xdg_entry = root.join("home/.cache/mise/download");
    let preserved = [
        root.join("home/.local/share/mise/installs/node/bin/node"),
        root.join("home/.local/share/mise/plugins/node/plugin.toml"),
        root.join("home/.config/mise/config.toml"),
        root.join("home/.local/state/mise/state.json"),
    ];
    for file in [&configured_entry, &probed_entry, &xdg_entry]
        .into_iter()
        .chain(preserved.iter())
    {
        fs::create_dir_all(file.parent().unwrap()).unwrap();
        fs::write(file, b"fixture").unwrap();
    }
    let bin = fake_mise(&root);

    let dry_run = mise_dev_command(&root, &bin)
        .env("MISE_CACHE_DIR", &configured)
        .env("MISE_FAKE_OUTPUT", probed_entry.parent().unwrap())
        .args(["--dev", "--dry-run", "--json"])
        .output()
        .unwrap();
    assert!(dry_run.status.success(), "{dry_run:?}");
    assert!(configured_entry.exists(), "dry-run removed mise cache data");
    assert!(
        !root.join("mise.log").exists(),
        "MISE_CACHE_DIR must bypass mise cache path"
    );

    let clean = mise_dev_command(&root, &bin)
        .env("MISE_CACHE_DIR", &configured)
        .env("MISE_FAKE_OUTPUT", probed_entry.parent().unwrap())
        .args(["--dev", "--yes"])
        .output()
        .unwrap();
    assert!(clean.status.success(), "{clean:?}");
    assert!(
        !configured_entry.exists(),
        "configured cache was not emptied"
    );
    assert!(configured.exists(), "mise cache root itself was removed");
    assert!(probed_entry.exists(), "probe overrode MISE_CACHE_DIR");
    assert!(xdg_entry.exists(), "XDG cache overrode MISE_CACHE_DIR");
    for file in preserved {
        assert!(file.exists(), "mise state was removed: {}", file.display());
    }
    assert!(!root.join("mise.log").exists());
    fs::remove_dir_all(root).unwrap();

    let root = temp_root("mise_probed");
    let probed = root.join("home/probed-mise-cache");
    let probed_entry = probed.join("download");
    let xdg_entry = root.join("home/.cache/mise/download");
    for file in [&probed_entry, &xdg_entry] {
        fs::create_dir_all(file.parent().unwrap()).unwrap();
        fs::write(file, b"fixture").unwrap();
    }
    let bin = fake_mise(&root);
    let output = mise_dev_command(&root, &bin)
        .env("MISE_FAKE_OUTPUT", format!("{}\n", probed.display()))
        .args(["--dev", "--yes"])
        .output()
        .unwrap();
    assert!(output.status.success(), "{output:?}");
    assert!(
        !probed_entry.exists(),
        "mise-reported cache was not emptied"
    );
    assert!(probed.exists(), "mise-reported cache root was removed");
    assert!(xdg_entry.exists(), "XDG fallback overrode mise cache path");
    assert_eq!(
        fs::read_to_string(root.join("mise.log")).unwrap(),
        "cache path\n"
    );
    fs::remove_dir_all(root).unwrap();

    let root = temp_root("mise_xdg");
    let xdg_cache = root.join("home/.cache/mise");
    let xdg_entry = xdg_cache.join("download");
    let empty_bin = root.join("empty-bin");
    fs::create_dir_all(&xdg_cache).unwrap();
    fs::create_dir_all(&empty_bin).unwrap();
    fs::write(&xdg_entry, b"fixture").unwrap();
    let output = mise_dev_command(&root, &empty_bin)
        .args(["--dev", "--yes"])
        .output()
        .unwrap();
    assert!(output.status.success(), "{output:?}");
    assert!(!xdg_entry.exists(), "missing mise did not use XDG fallback");
    assert!(xdg_cache.exists(), "XDG mise cache root was removed");
    fs::remove_dir_all(root).unwrap();
}

#[test]
fn test_mise_unused_versions_are_pruned_by_mise_outside_dry_run() {
    let _lock = MISE_TEST.lock().unwrap();
    let root = temp_root("mise_prune");
    let unused = root.join("home/.local/share/mise/installs/zig/0.16.0");
    fs::create_dir_all(&unused).unwrap();
    fs::write(unused.join("zig"), b"fixture").unwrap();
    let prunable = format!(
        r#"{{"zig":[{{"version":"0.16.0","install_path":"{}","installed":true,"active":false}}]}}"#,
        unused.display()
    );
    let bin = fake_mise(&root);
    let command = |args: &[&str]| {
        mise_dev_command(&root, &bin)
            .env("MISE_FAKE_OUTPUT", root.join("home/mise-cache"))
            .env("MISE_FAKE_PRUNABLE", &prunable)
            .env("MISE_FAKE_PRUNE_DIR", &unused)
            .args(args)
            .output()
            .unwrap()
    };

    let dry_run = command(&["--dev", "--dry-run"]);
    assert!(dry_run.status.success(), "{dry_run:?}");
    assert!(String::from_utf8_lossy(&dry_run.stdout).contains("mise unused versions"));
    assert!(unused.exists());

    let clean = command(&["--dev", "--yes"]);
    assert!(clean.status.success(), "{clean:?}");
    assert!(!unused.exists(), "mise prune was not run");
    assert!(fs::read_to_string(root.join("mise.log"))
        .unwrap()
        .lines()
        .any(|line| line == "prune --tools"));
    fs::remove_dir_all(root).unwrap();
}

#[test]
fn test_mise_failed_or_malformed_probe_never_falls_back_to_xdg() {
    let _lock = MISE_TEST.lock().unwrap();
    for (label, output, fail) in [
        ("failed", "", true),
        ("multiline", "/cache/one\n/cache/two\n", false),
    ] {
        let root = temp_root(&format!("mise_{label}"));
        let xdg_entry = root.join("home/.cache/mise/download");
        fs::create_dir_all(xdg_entry.parent().unwrap()).unwrap();
        fs::write(&xdg_entry, b"must survive").unwrap();
        let bin = fake_mise(&root);
        let result = mise_dev_command(&root, &bin)
            .env("MISE_FAKE_OUTPUT", output)
            .env("MISE_FAKE_FAIL", if fail { "1" } else { "0" })
            .args(["--dev", "--yes"])
            .output()
            .unwrap();

        assert!(result.status.success(), "{label}: {result:?}");
        assert!(xdg_entry.exists(), "{label}: probe fell back to XDG");
        assert_eq!(
            fs::read_to_string(root.join("mise.log")).unwrap(),
            "cache path\n"
        );
        fs::remove_dir_all(root).unwrap();
    }
}

#[test]
fn test_running_mise_blocks_measured_cleanup() {
    let _lock = MISE_TEST.lock().unwrap();
    let root = temp_root("mise_busy");
    let cache = root.join("home/mise-cache");
    let entry = cache.join("download");
    fs::create_dir_all(&cache).unwrap();
    fs::write(&entry, b"must survive").unwrap();
    let bin = fake_mise(&root);

    let mut busy = Command::new("/bin/sh")
        .arg0("mise")
        .args(["-c", "read value"])
        .stdin(Stdio::piped())
        .spawn()
        .unwrap();
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(1);
    while !fs::read(format!("/proc/{}/cmdline", busy.id()))
        .is_ok_and(|cmdline| cmdline.split(|byte| *byte == 0).any(|arg| arg == b"mise"))
    {
        assert!(
            std::time::Instant::now() < deadline,
            "mise fixture did not start"
        );
        std::thread::sleep(std::time::Duration::from_millis(1));
    }

    let output = mise_dev_command(&root, &bin)
        .env("MISE_FAKE_OUTPUT", format!("{}\n", cache.display()))
        .args(["--dev", "--yes"])
        .output()
        .unwrap();
    let _ = busy.kill();
    busy.wait().unwrap();

    assert!(output.status.success(), "{output:?}");
    assert!(entry.exists(), "running mise did not guard its cache");
    assert!(String::from_utf8_lossy(&output.stdout).contains("mise is in use"));
    fs::remove_dir_all(root).unwrap();
}

#[test]
fn test_gh_cache_cleanup_is_scoped_guarded_and_failure_safe() {
    for (label, custom_xdg) in [("default", false), ("custom", true)] {
        let root = temp_root(&format!("gh_{label}"));
        let home = root.join("home");
        let cache_home = if custom_xdg {
            root.join("xdg-cache")
        } else {
            home.join(".cache")
        };
        let entry = cache_home.join("gh/entry");
        fs::create_dir_all(entry.parent().unwrap()).unwrap();
        fs::write(&entry, b"GitHub CLI response cache").unwrap();
        let bin = fake_gh(&root);
        let mut command = gh_dev_command(&root, &bin);
        if custom_xdg {
            command.env("XDG_CACHE_HOME", &cache_home);
        }
        let output = command.args(["--dev", "--yes"]).output().unwrap();

        assert!(output.status.success(), "{label}: {output:?}");
        assert!(
            String::from_utf8_lossy(&output.stdout).contains("gh"),
            "{label}: gh was not shown as an ordinary shallow row"
        );
        assert!(!entry.exists(), "{label}: owner did not clear the cache");
        assert_eq!(
            fs::read_to_string(root.join("gh.log")).unwrap(),
            format!("config clear-cache\n{}\n", cache_home.display()),
            "{label}: owner command or scoped XDG_CACHE_HOME differed"
        );
        fs::remove_dir_all(root).unwrap();
    }

    for (label, fake_owner) in [("missing", false), ("unsupported", true)] {
        let root = temp_root(&format!("gh_{label}"));
        let cache = root.join("home/.cache/gh");
        let entry = cache.join("entry");
        fs::create_dir_all(&cache).unwrap();
        fs::write(&entry, b"keep on owner failure").unwrap();
        let path = if fake_owner {
            fake_gh(&root)
        } else {
            let path = root.join("empty-bin");
            fs::create_dir_all(&path).unwrap();
            path
        };
        let output = gh_dev_command(&root, &path)
            .env("GH_FAIL", "1")
            .args(["--dev", "--yes", "--json"])
            .output()
            .unwrap();

        assert!(output.status.success(), "{label}: {output:?}");
        let report: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
        assert_eq!(report["operations"]["dev"], 0, "{label}");
        assert!(entry.exists(), "{label}: cache was deleted directly");
        if fake_owner {
            assert_eq!(
                fs::read_to_string(root.join("gh.log")).unwrap(),
                format!(
                    "config clear-cache\n{}\n",
                    cache.parent().unwrap().display()
                )
            );
        } else {
            assert!(!root.join("gh.log").exists());
        }
        fs::remove_dir_all(root).unwrap();
    }

    let root = temp_root("gh_dry_run");
    let cache = root.join("home/.cache/gh");
    let entry = cache.join("entry");
    fs::create_dir_all(&cache).unwrap();
    fs::write(&entry, b"keep in dry run").unwrap();
    let bin = fake_gh(&root);
    let output = gh_dev_command(&root, &bin)
        .args(["--dev", "--dry-run"])
        .output()
        .unwrap();
    assert!(output.status.success(), "{output:?}");
    assert!(entry.exists());
    assert!(!root.join("gh.log").exists(), "dry-run invoked gh");

    let shell = Path::new("/bin/sh");
    let mut busy = Command::new(shell)
        .arg0("gh")
        .args(["-c", "read value"])
        .stdin(Stdio::piped())
        .spawn()
        .unwrap();
    let output = gh_dev_command(&root, &bin)
        .args(["--dev", "--yes"])
        .output()
        .unwrap();
    let _ = busy.kill();
    busy.wait().unwrap();
    assert!(output.status.success(), "{output:?}");
    assert!(entry.exists(), "active gh did not guard its cache");
    assert!(
        !root.join("gh.log").exists(),
        "active gh did not block owner command"
    );
    assert!(String::from_utf8_lossy(&output.stdout).contains("gh is in use"));
    fs::remove_dir_all(root).unwrap();
}

#[test]
fn test_bun_default_cache_is_measured_and_cleaned_only_with_deep() {
    let root = temp_root("bun_default");
    let cache_entry = root.join("home/.bun/install/cache/package");
    let empty_path = root.join("empty-bin");
    fs::create_dir_all(cache_entry.parent().unwrap()).unwrap();
    fs::create_dir_all(&empty_path).unwrap();
    fs::write(&cache_entry, b"cached package").unwrap();

    let shallow = bun_dev_command(&root, &empty_path)
        .args(["--dev", "--yes"])
        .output()
        .unwrap();
    assert!(shallow.status.success(), "{shallow:?}");
    assert!(
        cache_entry.exists(),
        "shallow dev cleanup removed Bun cache"
    );

    let deep = bun_dev_command(&root, &empty_path)
        .args(["--dev", "--deep", "--yes"])
        .output()
        .unwrap();
    assert!(deep.status.success(), "{deep:?}");
    assert!(
        !cache_entry.exists(),
        "deep cleanup left Bun cache contents"
    );
    fs::remove_dir_all(root).unwrap();
}

#[test]
fn test_yarn_defaults_are_deep_only_measured_and_project_caches_survive() {
    let root = temp_root("yarn_defaults");
    let classic = root.join("home/.cache/yarn/package");
    let berry = root.join("home/.yarn/berry/cache/package");
    let old_default = root.join("home/.yarn/cache/package");
    let project = root.join("project/.yarn/cache/package");
    let empty_path = root.join("empty-bin");
    fs::create_dir_all(&empty_path).unwrap();
    for (entry, contents) in [
        (&classic, &b"classic"[..]),
        (&berry, &b"berry"[..]),
        (&old_default, &b"keep"[..]),
        (&project, &b"project"[..]),
    ] {
        fs::create_dir_all(entry.parent().unwrap()).unwrap();
        fs::write(entry, contents).unwrap();
    }

    let shallow = yarn_dev_command(&root, &empty_path)
        .args(["--dev", "--yes"])
        .output()
        .unwrap();
    assert!(shallow.status.success(), "{shallow:?}");
    assert!(classic.exists() && berry.exists());

    let dry_run = yarn_dev_command(&root, &empty_path)
        .args(["--dev", "--deep", "--dry-run"])
        .output()
        .unwrap();
    assert!(dry_run.status.success(), "{dry_run:?}");
    assert!(
        String::from_utf8_lossy(&dry_run.stdout).contains("Would free up to 12 B"),
        "{}",
        String::from_utf8_lossy(&dry_run.stdout)
    );
    assert!(classic.exists() && berry.exists());

    let deep = yarn_dev_command(&root, &empty_path)
        .args(["--dev", "--deep", "--yes", "--json"])
        .output()
        .unwrap();
    assert!(deep.status.success(), "{deep:?}");
    let report: serde_json::Value = serde_json::from_slice(&deep.stdout).unwrap();
    assert_eq!(report["operations"]["dev"], 12);
    assert!(!classic.exists() && !berry.exists());
    assert!(old_default.exists() && project.exists());
    fs::remove_dir_all(root).unwrap();
}

#[test]
fn test_yarn_overrides_are_scoped_and_protected_from_generic_cache_cleanup() {
    let root = temp_root("yarn_overrides");
    let cache = root.join("home/.cache");
    let classic_root = cache.join("relocated-yarn");
    let berry_root = cache.join("relocated-berry");
    let classic = classic_root.join("package");
    let berry = berry_root.join("cache/package");
    let default_classic = cache.join("yarn/package");
    let default_berry = root.join("home/.yarn/berry/cache/package");
    let disposable = cache.join("disposable/package");
    let empty_path = root.join("empty-bin");
    fs::create_dir_all(&empty_path).unwrap();
    for entry in [
        &classic,
        &berry,
        &default_classic,
        &default_berry,
        &disposable,
    ] {
        fs::create_dir_all(entry.parent().unwrap()).unwrap();
        fs::write(entry, b"fixture").unwrap();
    }

    let protected = yarn_dev_command(&root, &empty_path)
        .env("YARN_CACHE_FOLDER", &classic_root)
        .env("YARN_GLOBAL_FOLDER", &berry_root)
        .args(["--cache", "--yes"])
        .output()
        .unwrap();
    assert!(protected.status.success(), "{protected:?}");
    assert!(classic.exists() && berry.exists());
    assert!(!disposable.exists());

    let deep = yarn_dev_command(&root, &empty_path)
        .env("YARN_CACHE_FOLDER", &classic_root)
        .env("YARN_GLOBAL_FOLDER", &berry_root)
        .args(["--dev", "--deep", "--yes"])
        .output()
        .unwrap();
    assert!(deep.status.success(), "{deep:?}");
    assert!(!classic.exists() && !berry.exists());
    assert!(default_classic.exists() && default_berry.exists());

    fs::remove_dir_all(default_classic.parent().unwrap()).unwrap();
    let later_disposable = cache.join("later-disposable/package");
    fs::create_dir_all(later_disposable.parent().unwrap()).unwrap();
    fs::write(&later_disposable, b"fixture").unwrap();
    let no_yarn = yarn_dev_command(&root, &empty_path)
        .args(["--cache", "--yes"])
        .output()
        .unwrap();
    assert!(no_yarn.status.success(), "{no_yarn:?}");
    assert!(
        !later_disposable.exists(),
        "a missing default Yarn cache disabled generic cleanup"
    );
    fs::remove_dir_all(root).unwrap();
}

#[test]
fn test_yarn_classic_probe_is_generation_aware_and_fail_closed() {
    for (label, version, cache_output, version_fail, cache_fail, selected) in [
        ("berry", "4.5.0\\n", "", false, false, "xdg"),
        (
            "classic",
            "1.22.22\\n",
            "{cache}\\n",
            false,
            false,
            "probed",
        ),
        (
            "relative",
            "1.22.22\\n",
            "relative/cache\\n",
            false,
            false,
            "none",
        ),
        (
            "multiline",
            "1.22.22\\n",
            "{cache}\\nwarning\\n",
            false,
            false,
            "none",
        ),
        (
            "cache_failure",
            "1.22.22\\n",
            "{cache}\\n",
            false,
            true,
            "none",
        ),
        ("version_failure", "", "{cache}\\n", true, false, "none"),
    ] {
        let root = temp_root(&format!("yarn_probe_{label}"));
        let bin = fake_yarn(&root);
        let probed = root.join("home/.cache/relocated-yarn");
        let probed_entry = probed.join("package");
        let xdg_entry = root.join("home/.cache/yarn/package");
        let disposable = root.join("home/.cache/disposable/package");
        for entry in [&probed_entry, &xdg_entry, &disposable] {
            fs::create_dir_all(entry.parent().unwrap()).unwrap();
            fs::write(entry, b"fixture").unwrap();
        }
        let output_value = cache_output.replace("{cache}", &probed.to_string_lossy());

        let generic = yarn_dev_command(&root, &bin)
            .env("YARN_VERSION_OUTPUT", version)
            .env("YARN_CACHE_OUTPUT", &output_value)
            .env("YARN_VERSION_FAIL", if version_fail { "1" } else { "0" })
            .env("YARN_CACHE_FAIL", if cache_fail { "1" } else { "0" })
            .args(["--cache", "--yes"])
            .output()
            .unwrap();
        assert!(generic.status.success(), "{label}: {generic:?}");
        assert_eq!(
            probed_entry.exists(),
            selected != "xdg",
            "{label}: generic cleanup handled the probed path incorrectly"
        );
        assert!(
            xdg_entry.exists(),
            "{label}: generic cleanup removed XDG Yarn"
        );
        assert_eq!(
            disposable.exists(),
            selected == "none",
            "{label}: generic cleanup did not fail closed only for unresolved discovery"
        );
        if selected == "none" {
            assert!(
                String::from_utf8_lossy(&generic.stdout).contains("user cache skipped"),
                "{label}: {}",
                String::from_utf8_lossy(&generic.stdout)
            );
        }
        for entry in [&probed_entry, &xdg_entry] {
            fs::create_dir_all(entry.parent().unwrap()).unwrap();
            fs::write(entry, b"fixture").unwrap();
        }
        fs::write(root.join("yarn.log"), b"").unwrap();

        let result = yarn_dev_command(&root, &bin)
            .env("YARN_VERSION_OUTPUT", version)
            .env("YARN_CACHE_OUTPUT", &output_value)
            .env("YARN_VERSION_FAIL", if version_fail { "1" } else { "0" })
            .env("YARN_CACHE_FAIL", if cache_fail { "1" } else { "0" })
            .args(["--dev", "--deep", "--yes"])
            .output()
            .unwrap();
        assert!(result.status.success(), "{label}: {result:?}");
        assert_eq!(probed_entry.exists(), selected != "probed", "{label}");
        assert_eq!(xdg_entry.exists(), selected != "xdg", "{label}");
        let calls = fs::read_to_string(root.join("yarn.log")).unwrap();
        if label == "berry" || label == "version_failure" {
            assert_eq!(calls, "--version\n", "{label}");
        } else {
            assert_eq!(calls, "--version\ncache dir\n", "{label}");
        }
        fs::remove_dir_all(root).unwrap();
    }
}

#[test]
fn test_bun_owner_uses_authoritative_custom_root_and_dry_run_does_not_clear() {
    let root = temp_root("bun_owner");
    let custom = root.join("custom-cache");
    let custom_entry = custom.join("package");
    let default_entry = root.join("home/.bun/install/cache/old-package");
    let installed_bun = root.join("home/.bun/bin/bun");
    let log = root.join("bun.log");
    fs::create_dir_all(&custom).unwrap();
    fs::create_dir_all(default_entry.parent().unwrap()).unwrap();
    fs::create_dir_all(installed_bun.parent().unwrap()).unwrap();
    fs::write(&custom_entry, b"custom package").unwrap();
    fs::write(&default_entry, b"old default").unwrap();
    fs::write(&installed_bun, b"installed binary").unwrap();
    let script = format!(
        "#!/bin/sh\nprintf '%s\\n' \"$*\" >> '{log}'\ncase \"$*\" in\n  'pm cache') printf '%s\\n' '{custom}' ;;\n  'pm cache rm') [ \"$BUN_INSTALL_CACHE_DIR\" = '{custom}' ] || exit 9; /bin/rm -f '{entry}' ;;\n  *) exit 2 ;;\nesac\n",
        log = log.display(),
        custom = custom.display(),
        entry = custom_entry.display(),
    );
    let bin = fake_bun(&root, &script);

    let dry_run = bun_dev_command(&root, &bin)
        .args(["--dev", "--deep", "--dry-run", "--json"])
        .output()
        .unwrap();
    assert!(dry_run.status.success(), "{dry_run:?}");
    let stdout = String::from_utf8_lossy(&dry_run.stdout);
    assert_eq!(stdout.lines().count(), 1, "{stdout}");
    let report: serde_json::Value = serde_json::from_slice(&dry_run.stdout).unwrap();
    assert_eq!(report["operations"]["dev"], 0);
    assert!(
        custom_entry.exists(),
        "dry-run called Bun's mutating command"
    );
    assert_eq!(fs::read_to_string(&log).unwrap(), "pm cache\n");

    fs::write(&log, b"").unwrap();
    let clean = bun_dev_command(&root, &bin)
        .args(["--dev", "--deep", "--yes"])
        .output()
        .unwrap();
    assert!(clean.status.success(), "{clean:?}");
    assert!(
        !custom_entry.exists(),
        "Bun owner did not clear its custom root"
    );
    assert!(
        default_entry.exists(),
        "custom Bun cleanup removed the old default"
    );
    assert!(
        installed_bun.exists(),
        "custom Bun cleanup removed an installed binary"
    );
    assert_eq!(
        fs::read_to_string(&log).unwrap(),
        "pm cache\npm cache\npm cache rm\n"
    );
    fs::remove_dir_all(root).unwrap();
}

#[test]
fn test_bun_invalid_discovery_warns_without_default_fallback() {
    for (label, output) in [
        ("empty", ""),
        ("multiline", "/cache/one\\n/cache/two\\n"),
        ("relative", "relative/cache\\n"),
    ] {
        let root = temp_root(&format!("bun_invalid_{label}"));
        let default_entry = root.join("home/.bun/install/cache/package");
        let log = root.join("bun.log");
        fs::create_dir_all(default_entry.parent().unwrap()).unwrap();
        fs::write(&default_entry, b"keep default").unwrap();
        let script = format!(
            "#!/bin/sh\nprintf '%s\\n' \"$*\" >> '{log}'\n[ \"$*\" = 'pm cache' ] || exit 8\nprintf '{output}'\n",
            log = log.display(),
        );
        let bin = fake_bun(&root, &script);

        let result = bun_dev_command(&root, &bin)
            .args(["--dev", "--deep", "--yes"])
            .output()
            .unwrap();
        assert!(result.status.success(), "{result:?}");
        let stdout = String::from_utf8_lossy(&result.stdout);
        assert!(
            stdout.contains("Skipped bun dev-cache scope"),
            "{label}: {stdout}"
        );
        assert!(
            default_entry.exists(),
            "{label} output fell back to the default"
        );
        assert_eq!(fs::read_to_string(&log).unwrap(), "pm cache\n");
        fs::remove_dir_all(root).unwrap();
    }
}

#[test]
fn test_bun_owner_failure_frees_nothing_and_never_deletes_directly() {
    let root = temp_root("bun_owner_failure");
    let custom = root.join("custom-cache");
    let custom_entry = custom.join("package");
    let log = root.join("bun.log");
    fs::create_dir_all(&custom).unwrap();
    fs::create_dir_all(root.join("home")).unwrap();
    fs::write(&custom_entry, b"keep after failure").unwrap();
    let script = format!(
        "#!/bin/sh\nprintf '%s\\n' \"$*\" >> '{log}'\n[ \"$*\" = 'pm cache' ] && printf '%s\\n' '{custom}' && exit 0\nexit 7\n",
        log = log.display(),
        custom = custom.display(),
    );
    let bin = fake_bun(&root, &script);

    let result = bun_dev_command(&root, &bin)
        .args(["--dev", "--deep", "--yes", "--json"])
        .output()
        .unwrap();
    assert!(result.status.success(), "{result:?}");
    let report: serde_json::Value = serde_json::from_slice(&result.stdout).unwrap();
    assert_eq!(report["operations"]["dev"], 0);
    assert!(
        custom_entry.exists(),
        "failed owner command fell back to deletion"
    );
    assert_eq!(
        fs::read_to_string(&log).unwrap(),
        "pm cache\npm cache\npm cache rm\n"
    );
    fs::remove_dir_all(root).unwrap();
}

#[test]
fn test_corepack_custom_root_is_deep_only_dry_run_safe_and_scoped() {
    let root = temp_root("corepack_custom");
    let custom = root.join("custom-corepack");
    let custom_entry = custom.join("package");
    let xdg_entry = root.join("xdg/node/corepack/package");
    let default_entry = root.join("home/.cache/node/corepack/package");
    let shim = root.join("home/.local/bin/corepack");
    for entry in [&custom_entry, &xdg_entry, &default_entry, &shim] {
        fs::create_dir_all(entry.parent().unwrap()).unwrap();
        fs::write(entry, b"keep unless selected").unwrap();
    }
    let bin = fake_corepack(&root);

    for args in [
        &["--dev", "--yes"][..],
        &["--dev", "--deep", "--dry-run", "--json"][..],
    ] {
        let output = corepack_dev_command(&root, &bin)
            .env("COREPACK_HOME", &custom)
            .env("XDG_CACHE_HOME", root.join("xdg"))
            .args(args)
            .output()
            .unwrap();
        assert!(output.status.success(), "{output:?}");
        assert!(custom_entry.exists());
        assert!(!root.join("corepack.log").exists());
    }

    let output = corepack_dev_command(&root, &bin)
        .env("COREPACK_HOME", &custom)
        .env("XDG_CACHE_HOME", root.join("xdg"))
        .env("COREPACK_ENABLE_DOWNLOAD_PROMPT", "1")
        .args(["--dev", "--deep", "--yes"])
        .output()
        .unwrap();
    assert!(output.status.success(), "{output:?}");
    assert!(
        !custom_entry.exists(),
        "owner did not clear configured root"
    );
    assert!(xdg_entry.exists() && default_entry.exists());
    assert!(shim.exists(), "Corepack shim was removed");
    assert_eq!(
        fs::read_to_string(root.join("corepack.log")).unwrap(),
        format!("cache clean\n{}\n0\n", custom.display())
    );
    fs::remove_dir_all(root).unwrap();
}

#[test]
fn test_corepack_root_precedence_falls_back_to_xdg_then_home() {
    for (label, empty_xdg) in [("xdg", false), ("home_empty_values", true)] {
        let root = temp_root(label);
        let home = root.join("home");
        let xdg = root.join("xdg");
        let selected = if empty_xdg {
            home.join(".cache/node/corepack")
        } else {
            xdg.join("node/corepack")
        };
        let entry = selected.join("package");
        fs::create_dir_all(&home).unwrap();
        fs::create_dir_all(&selected).unwrap();
        fs::write(&entry, b"cached manager").unwrap();
        let bin = fake_corepack(&root);
        let mut command = corepack_dev_command(&root, &bin);
        command.env("XDG_CACHE_HOME", &xdg);
        if empty_xdg {
            command.env("COREPACK_HOME", "").env("XDG_CACHE_HOME", "");
        }
        let output = command.args(["--dev", "--deep", "--yes"]).output().unwrap();

        assert!(output.status.success(), "{label}: {output:?}");
        assert!(!entry.exists(), "{label}: selected cache survived");
        assert_eq!(
            fs::read_to_string(root.join("corepack.log")).unwrap(),
            format!("cache clean\n{}\n0\n", selected.display()),
            "{label}"
        );
        fs::remove_dir_all(root).unwrap();
    }
}

#[test]
fn test_corepack_missing_or_failing_owner_preserves_cache_and_reports_zero() {
    for (label, owner_fails) in [("missing", false), ("failing", true)] {
        let root = temp_root(&format!("corepack_{label}"));
        let cache = root.join("home/.cache/node/corepack");
        let entry = cache.join("package");
        fs::create_dir_all(&cache).unwrap();
        fs::write(&entry, b"preserve on owner failure").unwrap();
        let path = if owner_fails {
            fake_corepack(&root)
        } else {
            let path = root.join("empty-bin");
            fs::create_dir_all(&path).unwrap();
            path
        };
        let output = corepack_dev_command(&root, &path)
            .env("COREPACK_FAIL", "1")
            .args(["--dev", "--deep", "--yes", "--json"])
            .output()
            .unwrap();

        assert!(output.status.success(), "{label}: {output:?}");
        let report: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
        assert_eq!(report["operations"]["dev"], 0, "{label}");
        assert!(entry.exists(), "{label}: cache was deleted directly");
        fs::remove_dir_all(root).unwrap();
    }
}

#[test]
fn test_corepack_invalid_roots_are_rejected_without_fallback() {
    for (label, configured) in [
        ("relative", PathBuf::from("relative/cache")),
        ("home", PathBuf::new()),
    ] {
        let root = temp_root(&format!("corepack_invalid_{label}"));
        let home = root.join("home");
        let default_entry = home.join(".cache/node/corepack/package");
        fs::create_dir_all(default_entry.parent().unwrap()).unwrap();
        fs::write(&default_entry, b"default must survive").unwrap();
        let bin = fake_corepack(&root);
        let configured = if configured.as_os_str().is_empty() {
            home.clone()
        } else {
            configured
        };
        let output = corepack_dev_command(&root, &bin)
            .env("COREPACK_HOME", configured)
            .args(["--dev", "--deep", "--yes"])
            .output()
            .unwrap();

        assert!(output.status.success(), "{label}: {output:?}");
        assert!(
            String::from_utf8_lossy(&output.stdout).contains("Skipped corepack dev-cache scope"),
            "{label}: {}",
            String::from_utf8_lossy(&output.stdout)
        );
        assert!(default_entry.exists(), "{label}: fell back to default");
        assert!(!root.join("corepack.log").exists(), "{label}: owner ran");
        fs::remove_dir_all(root).unwrap();
    }
}

#[test]
fn test_cache_keeps_default_and_relocated_dev_cache_data() {
    let root = temp_root("cache_corepack_protection");
    let home = root.join("home");
    let cache = home.join(".cache");
    let default_entry = cache.join("node/corepack/package");
    let relocated_entry = cache.join("relocated-corepack/package");
    let default_mise_entry = cache.join("mise/package");
    let relocated_mise_entry = cache.join("relocated-mise/package");
    let disposable = cache.join("disposable/entry");
    for entry in [
        &default_entry,
        &relocated_entry,
        &default_mise_entry,
        &relocated_mise_entry,
        &disposable,
    ] {
        fs::create_dir_all(entry.parent().unwrap()).unwrap();
        fs::write(entry, b"fixture").unwrap();
    }
    let empty_path = root.join("empty-bin");
    fs::create_dir_all(&empty_path).unwrap();

    let output = corepack_dev_command(&root, &empty_path)
        .env("COREPACK_HOME", relocated_entry.parent().unwrap())
        .env("MISE_CACHE_DIR", relocated_mise_entry.parent().unwrap())
        .args(["--cache", "--yes"])
        .output()
        .unwrap();
    assert!(output.status.success(), "{output:?}");
    assert!(default_entry.exists(), "default Corepack cache was removed");
    assert!(
        relocated_entry.exists(),
        "relocated Corepack cache was removed"
    );
    assert!(
        default_mise_entry.exists(),
        "default mise cache was removed"
    );
    assert!(
        relocated_mise_entry.exists(),
        "relocated mise cache was removed"
    );
    assert!(!disposable.exists(), "ordinary cache entry was not removed");
    fs::remove_dir_all(root).unwrap();
}

#[test]
fn test_dev_json() {
    let root = dev_cache_fixture("dev_json");
    for verbose in [false, true] {
        let home = root.join("home");
        let mut command = oxiclean();
        command
            .env("HOME", &home)
            .env("XDG_CACHE_HOME", home.join(".cache"))
            .env("XDG_DATA_HOME", home.join(".local/share"))
            .args(["--dev", "--dry-run", "--json"]);
        if verbose {
            command.arg("--verbose");
        }
        let output = command.output().unwrap();
        assert!(output.status.success(), "{output:?}");
        let stdout = String::from_utf8_lossy(&output.stdout);
        assert_eq!(stdout.lines().count(), 1, "{stdout}");
        assert!(
            !stdout.contains('\u{1b}') && !stdout.contains('•'),
            "{stdout}"
        );
        let report: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
        assert_json_report_shape(&report);
        assert_eq!(report["operations"]["dev"], 0);
        assert_eq!(report["dry_run"], true);
        assert!(root.join("home/.npm/_cacache/entry").exists());
    }
    fs::remove_dir_all(root).unwrap();
}

#[test]
fn test_rustup_toolchain_hint_is_review_only_and_suppressed_when_inapplicable() {
    let root = temp_root("rustup_hint");
    let bin = fake_rustup(&root);
    let output = rustup_dev_command(&root, &bin)
        .env(
            "RUSTUP_OUTPUT",
            "stable-x86_64-unknown-linux-gnu (default)\nnightly-x86_64-unknown-linux-gnu\n",
        )
        .args(["--dev", "--dry-run"])
        .output()
        .unwrap();

    assert!(output.status.success(), "{output:?}");
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(stdout.contains("No dev-tool caches detected"), "{stdout}");
    assert!(
        stdout.contains("2 Rust toolchains installed — review with `rustup toolchain list`"),
        "{stdout}"
    );
    assert_eq!(
        fs::read_to_string(root.join("rustup.log")).unwrap(),
        format!("toolchain list\n{}\n", root.join("custom-rustup").display())
    );

    for (label, output, fail, mode) in [
        (
            "one",
            "stable-x86_64-unknown-linux-gnu (active, default)\n",
            "0",
            "--verbose",
        ),
        ("failed", "stable\nnightly\n", "1", "--verbose"),
        ("quiet", "stable\nnightly\n", "0", "--quiet"),
    ] {
        fs::write(root.join("rustup.log"), b"").unwrap();
        let result = rustup_dev_command(&root, &bin)
            .env("RUSTUP_OUTPUT", output)
            .env("RUSTUP_FAIL", fail)
            .args(["--dev", "--dry-run", mode])
            .output()
            .unwrap();
        assert!(result.status.success(), "{label}: {result:?}");
        assert!(
            !String::from_utf8_lossy(&result.stdout).contains("Rust toolchains installed"),
            "{label}: {}",
            String::from_utf8_lossy(&result.stdout)
        );
        assert_eq!(
            fs::read_to_string(root.join("rustup.log")).unwrap(),
            format!("toolchain list\n{}\n", root.join("custom-rustup").display()),
            "{label}"
        );
    }
    fs::remove_dir_all(root).unwrap();
}

#[test]
fn test_rustup_toolchain_hint_does_not_change_json_or_accounting() {
    let root = temp_root("rustup_json");
    let bin = fake_rustup(&root);
    let output = rustup_dev_command(&root, &bin)
        .env("RUSTUP_OUTPUT", "stable\nnightly\n")
        .args(["--dev", "--dry-run", "--json"])
        .output()
        .unwrap();

    assert!(output.status.success(), "{output:?}");
    assert!(output.stderr.is_empty(), "{output:?}");
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert_eq!(stdout.trim().lines().count(), 1, "{stdout}");
    assert!(!stdout.contains("Rust toolchains installed"), "{stdout}");
    let report: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_json_report_shape(&report);
    assert_eq!(report["operations"], serde_json::json!({"dev": 0}));
    assert_eq!(report["total_freed_bytes"], 0);
    fs::remove_dir_all(root).unwrap();
}

#[test]
fn test_dev_dry_run_scans_relocated_codex_marketplace_staging() {
    let root = temp_root("codex_marketplace_staging");
    let home = root.join("home");
    let codex_home = root.join("relocated-codex");
    let candidate =
        codex_home.join(".tmp/marketplaces/.staging/marketplace-upgrade-abandoned/staged-package");
    fs::create_dir_all(&home).unwrap();
    fs::create_dir_all(candidate.parent().unwrap()).unwrap();
    fs::write(&candidate, b"staged package").unwrap();
    fs::File::open(candidate.parent().unwrap())
        .unwrap()
        .set_modified(std::time::SystemTime::now() - std::time::Duration::from_secs(25 * 60 * 60))
        .unwrap();

    let output = oxiclean()
        .env("HOME", &home)
        .env("CODEX_HOME", &codex_home)
        .env("XDG_CACHE_HOME", home.join(".cache"))
        .env("XDG_DATA_HOME", home.join(".local/share"))
        .args(["--dev", "--dry-run", "--verbose"])
        .output()
        .unwrap();

    assert!(output.status.success(), "{output:?}");
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(stdout.contains("codex marketplace staging"), "{stdout}");
    assert!(
        candidate.exists(),
        "dry run removed relocated Codex staging"
    );
    fs::remove_dir_all(root).unwrap();
}

#[test]
fn test_dev_quiet() {
    let root = dev_cache_fixture("dev_quiet");
    let human = dev_dry_run(&root, "--verbose");
    assert!(human.status.success(), "{human:?}");
    let human_stdout = String::from_utf8_lossy(&human.stdout);
    assert!(human_stdout.contains("• npm"), "{human_stdout}");
    assert!(human_stdout.contains("Total:"), "{human_stdout}");
    assert!(human_stdout.contains("Pass --deep"), "{human_stdout}");

    let output = dev_dry_run(&root, "--quiet");
    assert!(output.status.success(), "{output:?}");
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(stdout.contains("━━▶ Dev Cache"), "{stdout}");
    for hidden in [
        "Scanning...",
        "• npm",
        "Total:",
        "Pass --deep",
        "DRY RUN",
        "dry run",
        "•",
    ] {
        assert!(!stdout.contains(hidden), "unexpected {hidden}: {stdout}");
    }
    assert!(root.join("home/.npm/_cacache/entry").exists());
    fs::remove_dir_all(root).unwrap();
}

#[test]
fn test_unsafe_cache_json_is_single_document() {
    let root = temp_root("unsafe_cache_json");
    let home = root.join("home");
    let external_cache = root.join("external-cache");
    let sentinel = external_cache.join("sentinel");
    fs::create_dir_all(&home).unwrap();
    fs::create_dir_all(&external_cache).unwrap();
    fs::write(&sentinel, b"must not be scanned").unwrap();

    let output = oxiclean()
        .current_dir(&root)
        .env("HOME", &home)
        .env("XDG_CACHE_HOME", "external-cache")
        .args(["--cache", "--dry-run", "--json"])
        .output()
        .unwrap();

    assert!(
        output.status.success(),
        "unsafe cache root should be a no-op. stderr was:\n{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert_eq!(
        stdout.trim().lines().count(),
        1,
        "JSON mode must emit one document. stdout was:\n{stdout}"
    );
    let json: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap_or_else(|error| {
        panic!("stdout must be one JSON document ({error}). stdout was:\n{stdout}")
    });
    assert_json_report_shape(&json);
    assert_eq!(json["operations"]["cache"], 0);
    assert!(sentinel.exists(), "unsafe cache root must not be traversed");

    let _ = fs::remove_dir_all(root);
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
fn test_projects_output_modes_summarize_non_actions_and_explain_symlinks() {
    let root = temp_root("output_modes");
    let project = cargo_project(&root, "app");
    fs::create_dir(project.join("target")).unwrap();
    let dotnet = marker_project(&root, "dotnet", "App.csproj");
    fs::create_dir(dotnet.join("bin")).unwrap();
    let linked = cargo_project(&root, "linked");
    let outside = temp_root("linked_artifacts");
    fs::write(outside.join("sentinel"), b"untouched").unwrap();
    std::os::unix::fs::symlink(&outside, linked.join("target")).unwrap();

    for mode in [None, Some("--quiet"), Some("--verbose"), Some("--json")] {
        let mut command = oxiclean();
        command.arg("--projects-root").arg(&root).arg("--dry-run");
        if let Some(mode) = mode {
            command.arg(mode);
        }
        let output = command.output().unwrap();
        assert!(output.status.success(), "{output:?}");
        let stdout = String::from_utf8_lossy(&output.stdout);
        match mode {
            Some("--json") => {
                let json: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
                assert_json_report_shape(&json);
                let candidates = json["projects"]["candidates"].as_array().unwrap();
                assert_eq!(candidates.len(), 3);
                let linked = candidates
                    .iter()
                    .find(|c| c["path"] == "linked/target")
                    .unwrap();
                assert_eq!(linked["status"], "skipped");
                assert_eq!(linked["reason"], "symlink");
            }
            Some("--verbose") => {
                assert!(stdout.contains("app/target — retained"), "{stdout}");
                assert!(stdout.contains("dotnet/bin — skipped"), "{stdout}");
                assert!(
                    stdout.contains("linked/target — skipped; reason=symlink"),
                    "{stdout}"
                );
            }
            _ => {
                assert!(!stdout.contains("app/target"), "{stdout}");
                assert!(!stdout.contains("dotnet/bin"), "{stdout}");
                assert!(!stdout.contains("linked/target"), "{stdout}");
                if mode.is_none() {
                    assert!(
                        stdout.contains("1 recent artifacts retained; 2 safely excluded"),
                        "{stdout}"
                    );
                    assert!(stdout.contains("--verbose"), "{stdout}");
                } else {
                    assert!(!stdout.contains("safely excluded"), "{stdout}");
                }
            }
        }
    }
    assert!(project.join("target").exists());
    assert!(linked.join("target").is_symlink());
    assert!(outside.join("sentinel").exists());
    let output = oxiclean()
        .arg("--projects-root")
        .arg(&root)
        .args(["--dry-run", "--quiet", "--verbose"])
        .output()
        .unwrap();
    assert!(output.status.success());
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(!stdout.contains("app/target"), "{stdout}");
    assert!(!stdout.contains("linked/target"), "{stdout}");
    fs::remove_dir_all(root).unwrap();
    fs::remove_dir_all(outside).unwrap();
}

#[test]
fn test_projects_prune_bundles_and_caches_but_keep_nested_and_hidden_projects() {
    let root = temp_root("pruning");
    let excluded = [
        "app/.cache/android/gradle/caches/transforms/library",
        "app/.vscode-test/Visual Studio Code.app/Contents/Resources/app",
        "app/ios/Pods/hermes-engine/destroot",
        "app/tmp/bun-cache/package@1.0.0",
        "app/.tmp-go/gomodcache/package",
    ];
    for path in excluded {
        let project = cargo_project(&root, path);
        old_target(&project);
    }
    let kept = [
        "app/nested",
        "app/.hidden/project",
        "app/.worktrees/feature",
        "app/.references/project",
        "app/tmp/project",
        "app/storage/project",
        "app/gomodcache/project",
        "app/bun-cache/project",
    ];
    for path in kept {
        old_target(&cargo_project(&root, path));
    }
    let source = cargo_project(&root, "source");
    fs::create_dir_all(source.join("src/bin/nested/target")).unwrap();
    fs::write(source.join("src/bin/nested/Cargo.toml"), "fixture").unwrap();
    fs::write(source.join("build"), "source file").unwrap();

    let output = oxiclean()
        .arg("--projects-root")
        .arg(&root)
        .args(["--dry-run", "--json", "--verbose"])
        .output()
        .unwrap();
    assert!(output.status.success(), "{output:?}");
    let json: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
    let candidates = json["projects"]["candidates"].as_array().unwrap();
    assert_eq!(candidates.len(), kept.len());
    for path in kept {
        let expected = format!("{path}/target");
        assert!(
            candidates.iter().any(|c| c["path"] == expected),
            "missing {expected}"
        );
        assert!(root.join(expected).exists());
    }
    for path in excluded {
        assert!(root.join(path).join("target").exists());
    }
    assert!(source.join("src/bin/nested/target").exists());
    assert!(source.join("build").exists());

    // An explicitly selected cache directory is a traversal boundary, not an exclusion.
    let output = oxiclean()
        .arg("--projects-root")
        .arg(root.join("app/.cache"))
        .args(["--dry-run", "--json"])
        .output()
        .unwrap();
    assert!(output.status.success());
    let json: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(json["projects"]["candidates"].as_array().unwrap().len(), 1);
    fs::remove_dir_all(root).unwrap();
}

#[test]
fn test_projects_git_warnings_are_not_printed_twice() {
    let root = temp_root("dedup_warnings");
    let project = marker_project(&root, "app", "package.json");
    old_artifact(&project, "dist");
    old_artifact(&project, "node_modules");
    for mode in [None, Some("--quiet"), Some("--verbose"), Some("--json")] {
        let mut command = oxiclean();
        command
            .env("PATH", "/definitely-no-project-tools")
            .arg("--projects-root")
            .arg(&root)
            .arg("--dry-run");
        if let Some(mode) = mode {
            command.arg(mode);
        }
        let output = command.output().unwrap();
        assert_eq!(output.status.code(), Some(1));
        let stdout = String::from_utf8_lossy(&output.stdout);
        if mode == Some("--json") {
            let json: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
            assert_eq!(json["projects"]["status"], "incomplete");
            assert_eq!(json["projects"]["warnings"].as_array().unwrap().len(), 2);
        } else if mode == Some("--verbose") {
            assert_eq!(stdout.matches("git_check_failed").count(), 2, "{stdout}");
            assert_eq!(stdout.matches("app/dist").count(), 1, "{stdout}");
            assert_eq!(stdout.matches("app/node_modules").count(), 1, "{stdout}");
        } else {
            assert!(
                stdout.contains("Projects scan incomplete: app; reason=git_check_failed; count=2"),
                "{stdout}"
            );
            assert_eq!(stdout.matches("git_check_failed").count(), 1, "{stdout}");
        }
    }
    assert!(project.join("dist").exists() && project.join("node_modules").exists());
    fs::remove_dir_all(root).unwrap();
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
fn test_projects_dotnet_markers_guards_json_dry_run_and_deletion() {
    let root = temp_root("dotnet_families");
    let csharp = marker_project(&root, "csharp", "App.csproj");
    let csharp_bin = old_dotnet_artifact(&csharp, "bin", "App.dll");
    let csharp_obj = old_dotnet_artifact(&csharp, "obj", "App.csproj.nuget.g.props");
    let fsharp = marker_project(&root, "fsharp", "Lib.fsproj");
    let fsharp_bin = old_dotnet_artifact(&fsharp, "bin", "Lib.runtimeconfig.json");
    let fsharp_obj = old_dotnet_artifact(&fsharp, "obj", "project.assets.json");
    let visual_basic = marker_project(&root, "visual-basic", "Legacy.vbproj");
    let vb_bin = old_dotnet_artifact(&visual_basic, "bin", "Legacy.pdb");
    let vb_obj = old_dotnet_artifact(&visual_basic, "obj", "Legacy.vbproj.nuget.g.targets");

    let invalid = marker_project(&root, "invalid", "App.csproj");
    let invalid_bin = old_dotnet_artifact(&invalid, "bin", "Other.dll");
    let invalid_obj = old_dotnet_artifact(&invalid, "obj", "App.fsproj.nuget.g.props");
    let solution = marker_project(&root, "solution", "App.sln");
    let solution_bin = old_dotnet_artifact(&solution, "bin", "App.dll");
    let solution_obj = old_dotnet_artifact(&solution, "obj", "project.assets.json");
    let markerless = root.join("markerless");
    let markerless_bin = old_dotnet_artifact(&markerless, "bin", "anything.dll");
    let markerless_obj = old_dotnet_artifact(&markerless, "obj", "project.assets.json");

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
        "csharp/bin",
        "csharp/obj",
        "fsharp/bin",
        "fsharp/obj",
        "visual-basic/bin",
        "visual-basic/obj",
    ] {
        let candidate = candidates
            .iter()
            .find(|candidate| candidate["path"] == path)
            .unwrap_or_else(|| panic!("missing candidate {path}"));
        assert_eq!(candidate["status"], "would_remove");
        assert!(candidate["reason"].is_null());
    }
    for path in ["invalid/bin", "invalid/obj"] {
        let candidate = candidates
            .iter()
            .find(|candidate| candidate["path"] == path)
            .unwrap_or_else(|| panic!("missing candidate {path}"));
        assert_eq!(candidate["status"], "skipped");
        assert_eq!(candidate["reason"], "artifact_guard_failed");
    }
    for path in [
        "solution/bin",
        "solution/obj",
        "markerless/bin",
        "markerless/obj",
    ] {
        assert!(!candidates.iter().any(|candidate| candidate["path"] == path));
    }
    assert_eq!(candidates.len(), 8);
    assert_eq!(
        json["operations"]["projects"],
        candidates
            .iter()
            .filter(|candidate| candidate["status"] == "would_remove")
            .map(|candidate| candidate["bytes"].as_u64().unwrap())
            .sum::<u64>()
    );
    for artifact in [
        &csharp_bin,
        &csharp_obj,
        &fsharp_bin,
        &fsharp_obj,
        &vb_bin,
        &vb_obj,
        &invalid_bin,
        &invalid_obj,
        &solution_bin,
        &solution_obj,
        &markerless_bin,
        &markerless_obj,
    ] {
        assert!(
            artifact.exists(),
            "dry-run must preserve {}",
            artifact.display()
        );
    }

    let output = oxiclean()
        .args(["--projects-root", root.to_str().unwrap()])
        .output()
        .unwrap();
    assert!(output.status.success());
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(stdout.contains("csharp/bin"));
    assert!(stdout.contains("removed"));
    for artifact in [
        &csharp_bin,
        &csharp_obj,
        &fsharp_bin,
        &fsharp_obj,
        &vb_bin,
        &vb_obj,
    ] {
        assert!(!artifact.exists());
    }
    for artifact in [
        &invalid_bin,
        &invalid_obj,
        &solution_bin,
        &solution_obj,
        &markerless_bin,
        &markerless_obj,
    ] {
        assert!(artifact.exists());
    }
    let _ = fs::remove_dir_all(root);
}

#[test]
fn test_projects_dotnet_nested_ownership_and_tracked_descendant() {
    let root = temp_root("dotnet_nested");
    let outer = marker_project(&root, "outer", "App.csproj");
    let outer_bin = old_dotnet_artifact(&outer, "bin", "App.dll");
    let nested = marker_project(&outer, "nested", "Lib.fsproj");
    let nested_obj = old_dotnet_artifact(&nested, "obj", "project.assets.json");
    let tracked = marker_project(&root, "tracked", "Legacy.vbproj");
    let tracked_bin = old_dotnet_artifact(&tracked, "bin", "Legacy.dll");
    let tracked_file = tracked_bin.join("tracked.pdb");
    fs::write(&tracked_file, b"tracked").unwrap();
    assert!(Command::new("touch")
        .args(["-d", "2000-01-01", "--"])
        .arg(&tracked_file)
        .arg(&tracked_bin)
        .status()
        .unwrap()
        .success());
    let markerless = root.join("markerless");
    let markerless_bin = old_dotnet_artifact(&markerless, "bin", "anything.dll");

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
        .args(["add", "-f", "--", "tracked/bin/tracked.pdb"])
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
    let candidates = json["projects"]["candidates"].as_array().unwrap();
    assert_eq!(
        candidates
            .iter()
            .map(|candidate| candidate["path"].as_str().unwrap())
            .collect::<Vec<_>>(),
        vec!["outer/bin", "outer/nested/obj", "tracked/bin",]
    );
    assert_eq!(candidates[0]["status"], "would_remove");
    assert_eq!(candidates[1]["status"], "would_remove");
    assert_eq!(candidates[2]["reason"], "tracked_by_git");
    assert!(outer_bin.exists() && nested_obj.exists() && markerless_bin.exists());
    let _ = fs::remove_dir_all(root);
}

#[test]
fn test_projects_dotnet_git_uncertainty_is_reported_and_preserved() {
    let root = temp_root("dotnet_git_uncertainty");
    let project = marker_project(&root, "app", "App.csproj");
    let bin = old_dotnet_artifact(&project, "bin", "App.dll");
    let obj = old_dotnet_artifact(&project, "obj", "project.assets.json");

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
    let candidates = json["projects"]["candidates"].as_array().unwrap();
    assert_eq!(candidates.len(), 2);
    for candidate in candidates {
        assert_eq!(candidate["status"], "skipped");
        assert_eq!(candidate["reason"], "git_check_failed");
    }
    assert!(bin.exists() && obj.exists());
    let _ = fs::remove_dir_all(root);
}

#[test]
fn test_projects_composer_gradle_terragrunt_json_order_and_deletion() {
    let root = temp_root("composer_gradle_terragrunt");
    let composer = marker_project(&root, "composer", "composer.json");
    let composer_vendor = old_artifact(&composer, "vendor");

    let mut gradle_caches = Vec::new();
    for (relative, marker) in [
        ("gradle-build", "build.gradle"),
        ("gradle-build-kts", "build.gradle.kts"),
        ("gradle-settings", "settings.gradle"),
        ("gradle-settings-kts", "settings.gradle.kts"),
    ] {
        let project = marker_project(&root, relative, marker);
        gradle_caches.push(old_artifact(&project, ".gradle"));
    }

    let mixed = marker_project(&root, "mixed", "composer.json");
    let mixed_vendor = old_artifact(&mixed, "vendor");
    let nested_gradle = marker_project(&mixed, "nested-gradle", "settings.gradle");
    let nested_gradle_cache = old_artifact(&nested_gradle, ".gradle");
    let nested_terragrunt = marker_project(&nested_gradle, "nested-terragrunt", "terragrunt.hcl");
    let nested_terragrunt_cache = old_artifact(&nested_terragrunt, ".terragrunt-cache");

    let terragrunt = marker_project(&root, "terragrunt", "terragrunt.hcl");
    let terragrunt_cache = old_artifact(&terragrunt, ".terragrunt-cache");
    let unowned = root.join("unowned");
    let unowned_gradle = old_artifact(&unowned, ".gradle");
    let unowned_terragrunt = old_artifact(&unowned, ".terragrunt-cache");
    let unowned_vendor = old_artifact(&unowned, "vendor");

    let expected_paths = [
        "composer/vendor",
        "gradle-build/.gradle",
        "gradle-build-kts/.gradle",
        "gradle-settings/.gradle",
        "gradle-settings-kts/.gradle",
        "mixed/nested-gradle/.gradle",
        "mixed/nested-gradle/nested-terragrunt/.terragrunt-cache",
        "mixed/vendor",
        "terragrunt/.terragrunt-cache",
    ];
    let output = oxiclean()
        .args([
            "--projects-root",
            root.to_str().unwrap(),
            "--projects-min-age",
            "7",
            "--dry-run",
            "--json",
        ])
        .output()
        .unwrap();
    assert!(output.status.success());
    assert_eq!(
        String::from_utf8_lossy(&output.stdout)
            .trim()
            .lines()
            .count(),
        1
    );
    let json: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_json_report_shape(&json);
    assert_projects_shape(&json["projects"]);
    assert_eq!(json["projects"]["status"], "ok");
    assert!(json["projects"]["warnings"].as_array().unwrap().is_empty());
    let candidates = json["projects"]["candidates"].as_array().unwrap();
    assert_eq!(
        candidates
            .iter()
            .map(|candidate| candidate["path"].as_str().unwrap())
            .collect::<Vec<_>>(),
        expected_paths.to_vec()
    );
    for candidate in candidates.iter() {
        assert_candidate_shape(candidate);
        assert_eq!(candidate["status"], "would_remove");
        assert!(candidate["reason"].is_null());
    }
    assert_eq!(
        json["operations"]["projects"],
        candidates
            .iter()
            .filter(|candidate| candidate["status"] == "would_remove")
            .map(|candidate| candidate["bytes"].as_u64().unwrap())
            .sum::<u64>()
    );
    assert!(unowned_gradle.exists() && unowned_terragrunt.exists() && unowned_vendor.exists());

    let output = oxiclean()
        .args([
            "--projects-root",
            root.to_str().unwrap(),
            "--projects-min-age",
            "7",
        ])
        .output()
        .unwrap();
    assert!(output.status.success());
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(stdout.contains("composer/vendor"));
    assert!(stdout.contains("removed"));
    for artifact in [
        composer_vendor,
        nested_gradle_cache,
        nested_terragrunt_cache,
        mixed_vendor,
        terragrunt_cache,
    ] {
        assert!(!artifact.exists());
    }
    for artifact in gradle_caches {
        assert!(!artifact.exists());
    }
    assert!(unowned_gradle.exists() && unowned_terragrunt.exists() && unowned_vendor.exists());
    let _ = fs::remove_dir_all(root);
}

#[test]
fn test_projects_dart_zig_swift_json_dry_run_and_deletion() {
    let root = temp_root("dart_zig_swift");
    let dart = marker_project(&root, "dart", "pubspec.yaml");
    let dart_tool = old_artifact(&dart, ".dart_tool");
    let swift = marker_project(&root, "swift", "Package.swift");
    let swift_build = old_artifact(&swift, ".build");
    let zig = marker_project(&root, "zig", "build.zig");
    let zig_cache = old_artifact(&zig, ".zig-cache");
    let zig_out = old_artifact(&zig, "zig-out");
    let expected_paths = [
        "dart/.dart_tool",
        "swift/.build",
        "zig/.zig-cache",
        "zig/zig-out",
    ];

    let output = oxiclean()
        .args([
            "--projects-root",
            root.to_str().unwrap(),
            "--projects-min-age",
            "7",
            "--dry-run",
            "--json",
        ])
        .output()
        .unwrap();
    assert!(output.status.success());
    assert_eq!(
        String::from_utf8_lossy(&output.stdout)
            .trim()
            .lines()
            .count(),
        1
    );
    let json: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_json_report_shape(&json);
    assert_projects_shape(&json["projects"]);
    assert_eq!(json["projects"]["status"], "ok");
    let candidates = json["projects"]["candidates"].as_array().unwrap();
    assert_eq!(candidates.len(), expected_paths.len());
    assert_eq!(
        candidates
            .iter()
            .map(|candidate| candidate["path"].as_str().unwrap())
            .collect::<Vec<_>>(),
        expected_paths.to_vec()
    );
    for candidate in candidates {
        assert_candidate_shape(candidate);
        assert_eq!(candidate["status"], "would_remove");
        assert!(candidate["reason"].is_null());
        assert!(candidate["bytes"].as_u64().unwrap() > 0);
    }
    assert_eq!(
        json["operations"]["projects"],
        candidates
            .iter()
            .map(|candidate| candidate["bytes"].as_u64().unwrap())
            .sum::<u64>()
    );
    assert_eq!(json["total_freed_bytes"], json["operations"]["projects"]);
    assert!(dart_tool.exists() && swift_build.exists() && zig_cache.exists() && zig_out.exists());

    let output = oxiclean()
        .args([
            "--projects-root",
            root.to_str().unwrap(),
            "--projects-min-age",
            "7",
        ])
        .output()
        .unwrap();
    assert!(output.status.success());
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(stdout.contains("dart/.dart_tool"));
    assert!(stdout.contains("removed"));
    assert!(
        !dart_tool.exists() && !swift_build.exists() && !zig_cache.exists() && !zig_out.exists()
    );
    let _ = fs::remove_dir_all(root);
}

#[test]
fn test_projects_dart_zig_swift_nested_ownership_and_swift_only_build() {
    let root = temp_root("nested_dart_zig_swift");
    let outer = marker_project(&root, "outer", "pubspec.yaml");
    let outer_dart_tool = old_artifact(&outer, ".dart_tool");
    let foreign = marker_project(&outer, "foreign", "pubspec.yaml");
    let foreign_build = old_artifact(&foreign, ".build");

    let nested = marker_project(&outer, "nested", "pubspec.yaml");
    let nested_dart_tool = old_artifact(&nested, ".dart_tool");
    let nested_swift = marker_project(&nested, "swift", "Package.swift");
    let nested_swift_build = old_artifact(&nested_swift, ".build");
    let nested_zig = marker_project(&nested, "zig", "build.zig");
    let nested_zig_cache = old_artifact(&nested_zig, ".zig-cache");
    let nested_zig_out = old_artifact(&nested_zig, "zig-out");
    let expected_paths = [
        "outer/.dart_tool",
        "outer/nested/.dart_tool",
        "outer/nested/swift/.build",
        "outer/nested/zig/.zig-cache",
        "outer/nested/zig/zig-out",
    ];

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
    assert_eq!(
        candidates
            .iter()
            .map(|candidate| candidate["path"].as_str().unwrap())
            .collect::<Vec<_>>(),
        expected_paths.to_vec()
    );
    assert!(!candidates
        .iter()
        .any(|candidate| candidate["path"] == "outer/foreign/.build"));
    for candidate in candidates {
        assert_eq!(candidate["status"], "would_remove");
        assert!(candidate["reason"].is_null());
    }
    assert_eq!(
        json["operations"]["projects"],
        candidates
            .iter()
            .filter(|candidate| candidate["status"] == "would_remove")
            .map(|candidate| candidate["bytes"].as_u64().unwrap())
            .sum::<u64>()
    );
    assert!(outer_dart_tool.exists());
    assert!(foreign_build.exists());
    assert!(nested_dart_tool.exists());
    assert!(nested_swift_build.exists());
    assert!(nested_zig_cache.exists() && nested_zig_out.exists());
    let _ = fs::remove_dir_all(root);
}

#[test]
fn test_projects_new_families_git_uncertainty_is_reported_and_exits_one() {
    let root = temp_root("new_family_git_uncertainty");
    let artifacts = new_family_artifacts(&root);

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
    assert_eq!(
        String::from_utf8_lossy(&output.stdout)
            .trim()
            .lines()
            .count(),
        1
    );
    let json: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_json_report_shape(&json);
    assert_projects_shape(&json["projects"]);
    assert_eq!(json["projects"]["status"], "incomplete");
    assert_eq!(json["operations"]["projects"], 0);
    assert_eq!(json["projects"]["candidates"].as_array().unwrap().len(), 3);
    for artifact in &artifacts {
        let relative = artifact
            .strip_prefix(&root)
            .unwrap()
            .to_str()
            .unwrap()
            .to_string();
        let candidate = json["projects"]["candidates"]
            .as_array()
            .unwrap()
            .iter()
            .find(|candidate| candidate["path"] == relative)
            .unwrap_or_else(|| panic!("missing candidate {relative}"));
        assert_candidate_shape(candidate);
        assert_eq!(candidate["status"], "skipped");
        assert_eq!(candidate["reason"], "git_check_failed");
        assert!(artifact.exists(), "dry-run must preserve {relative}");
    }
    let _ = fs::remove_dir_all(root);
}

#[test]
fn test_projects_dart_zig_swift_git_uncertainty_is_reported_and_exits_one() {
    let root = temp_root("dart_zig_swift_git_uncertainty");
    let artifacts = [
        old_artifact(&marker_project(&root, "dart", "pubspec.yaml"), ".dart_tool"),
        old_artifact(
            &marker_project(&root, "zig-cache-project", "build.zig"),
            ".zig-cache",
        ),
        old_artifact(
            &marker_project(&root, "zig-out-project", "build.zig"),
            "zig-out",
        ),
        old_artifact(&marker_project(&root, "swift", "Package.swift"), ".build"),
    ];
    for artifact in &artifacts {
        fs::create_dir(artifact.join(".git")).unwrap();
    }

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
    assert_eq!(json["operations"]["projects"], 0);
    assert_eq!(json["projects"]["candidates"].as_array().unwrap().len(), 4);
    for artifact in &artifacts {
        let relative = artifact
            .strip_prefix(&root)
            .unwrap()
            .to_str()
            .unwrap()
            .to_string();
        let candidate = json["projects"]["candidates"]
            .as_array()
            .unwrap()
            .iter()
            .find(|candidate| candidate["path"] == relative)
            .unwrap_or_else(|| panic!("missing candidate {relative}"));
        assert_eq!(candidate["status"], "skipped");
        assert_eq!(candidate["reason"], "git_check_failed");
        assert!(artifact.exists());
    }
    let _ = fs::remove_dir_all(root);
}

#[test]
fn test_projects_new_families_filesystem_uncertainty_is_quiet_and_preserved() {
    use std::os::unix::fs::PermissionsExt;

    if std::fs::read_to_string("/proc/self/status")
        .ok()
        .and_then(|status| {
            status.lines().find_map(|line| {
                line.strip_prefix("Uid:")
                    .and_then(|value| value.split_whitespace().next())
                    .and_then(|value| value.parse::<u32>().ok())
            })
        })
        == Some(0)
    {
        return;
    }

    let root = temp_root("new_family_filesystem_uncertainty");
    let artifacts = new_family_artifacts(&root);
    let unreadable_descendants = artifacts
        .iter()
        .map(|artifact| {
            let descendant = artifact.join("unreadable");
            fs::create_dir(&descendant).unwrap();
            fs::set_permissions(&descendant, fs::Permissions::from_mode(0o000)).unwrap();
            descendant
        })
        .collect::<Vec<_>>();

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
    assert!(stdout.contains("Projects"));
    assert!(stdout.contains("unreadable"));
    assert!(!stdout.contains("OxiClean"));
    for artifact in &artifacts {
        let relative = artifact
            .strip_prefix(&root)
            .unwrap()
            .to_str()
            .unwrap()
            .to_string();
        assert!(
            stdout.contains(&format!(
                "Projects scan incomplete: {relative}; reason=unreadable"
            )),
            "missing warning for {relative}. stdout was:\n{stdout}"
        );
        assert!(artifact.exists(), "dry-run must preserve {relative}");
    }

    for descendant in unreadable_descendants {
        fs::set_permissions(descendant, fs::Permissions::from_mode(0o755)).unwrap();
    }
    let _ = fs::remove_dir_all(root);
}

#[test]
fn test_projects_magic_path_is_literal() {
    let root = temp_root("magic_path");
    let magic_project = cargo_project(&root, ":(top)app");
    let tracked_target = old_target(&magic_project);
    let tracked_file = tracked_target.join("tracked.js");
    fs::write(&tracked_file, b"tracked").unwrap();

    let untracked_project = cargo_project(&root, "!sibling");
    let untracked_target = old_target(&untracked_project);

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
        .args(["--literal-pathspecs", "add", "-f", "--"])
        .arg(":(top)app/target/tracked.js")
        .status()
        .unwrap()
        .success());

    let output = oxiclean()
        .args([
            "--projects-root",
            root.to_str().unwrap(),
            "--projects-min-age",
            "7",
            "--verbose",
        ])
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "project cleanup failed. stdout:\n{}\nstderr:\n{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(
        stdout.contains(":(top)app/target") && stdout.contains("tracked_by_git"),
        "tracked artifact should be reported as preserved. stdout was:\n{stdout}"
    );
    assert!(
        stdout.contains("!sibling/target") && stdout.contains("removed"),
        "untracked sibling artifact should be removed. stdout was:\n{stdout}"
    );
    assert!(
        tracked_target.join("tracked.js").exists(),
        "tracked descendant must be preserved"
    );
    assert!(
        tracked_target.exists(),
        "tracked project artifact must be preserved"
    );
    assert!(
        !untracked_target.exists(),
        "untracked punctuation-leading sibling artifact should be removed"
    );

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
fn test_invalid_projects_roots_emit_full_json_report_without_running_other_operations() {
    let root = temp_root("invalid_root_json");
    let missing = root.join("missing");
    // Even a combined --all invocation must stop at root validation, before
    // any system cleanup or privilege-acquisition path can run.
    assert_invalid_projects_root_json(&missing, &["--all", "--verbose"], None);

    let not_a_directory = root.join("not-a-directory");
    fs::write(&not_a_directory, "fixture").unwrap();
    assert_invalid_projects_root_json(&not_a_directory, &[], None);

    let protected_home = root.join("protected-home");
    fs::create_dir(&protected_home).unwrap();
    assert_invalid_projects_root_json(&protected_home, &[], Some(&protected_home));

    let _ = fs::remove_dir_all(root);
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

#[test]
fn test_projects_cmake_meson_guarded_build_and_cxx_smoke() {
    let root = temp_root("cmake_meson_smoke");
    let cmake = marker_project(&root, "cmake", "CMakeLists.txt");
    let cmake_build = old_guarded_build(&cmake, "CMakeCache.txt");
    let cmake_cxx = old_artifact(&cmake, ".cxx");
    let unguarded_build = old_artifact(&cmake.join("ordinary"), "build");

    let meson = marker_project(&root, "meson", "meson.build");
    let meson_build = old_guarded_build(&meson, "build.ninja");
    let meson_cxx = old_artifact(&meson, ".cxx");

    let output = oxiclean()
        .args([
            "--projects-root",
            root.to_str().unwrap(),
            "--projects-min-age",
            "7",
            "--dry-run",
            "--json",
        ])
        .output()
        .unwrap();
    assert!(output.status.success());
    let json: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
    let candidates = json["projects"]["candidates"].as_array().unwrap();
    for (path, status) in [
        ("cmake/.cxx", "would_remove"),
        ("cmake/build", "would_remove"),
        ("cmake/ordinary/build", "skipped"),
        ("meson/build", "would_remove"),
    ] {
        let candidate = candidates
            .iter()
            .find(|candidate| candidate["path"] == path)
            .unwrap_or_else(|| panic!("missing candidate {path}"));
        assert_eq!(candidate["status"], status, "{path}");
        if status == "skipped" {
            assert_eq!(candidate["reason"], "artifact_guard_failed", "{path}");
        } else {
            assert!(candidate["reason"].is_null(), "{path}");
        }
    }
    assert!(!candidates
        .iter()
        .any(|candidate| candidate["path"] == "meson/.cxx"));
    assert_eq!(candidates.len(), 4);
    assert_eq!(
        json["operations"]["projects"],
        candidates
            .iter()
            .filter(|candidate| candidate["status"] == "would_remove")
            .map(|candidate| candidate["bytes"].as_u64().unwrap())
            .sum::<u64>()
    );
    assert!(cmake_build.exists() && cmake_cxx.exists() && meson_build.exists());
    assert!(meson_cxx.exists() && unguarded_build.exists());

    let output = oxiclean()
        .args([
            "--projects-root",
            root.to_str().unwrap(),
            "--projects-min-age",
            "7",
        ])
        .output()
        .unwrap();
    assert!(output.status.success());
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(stdout.contains("cmake/build") && stdout.contains("meson/build"));
    assert!(!cmake_build.exists() && !cmake_cxx.exists() && !meson_build.exists());
    assert!(meson_cxx.exists() && unguarded_build.exists());
    let _ = fs::remove_dir_all(root);
}

#[test]
fn test_projects_mixed_monorepo_ownership_order_and_aggregate_contract() {
    let root = temp_root("mixed_monorepo");
    let mut removable = Vec::new();
    let mut record = |path: PathBuf| removable.push(path);

    let cargo = marker_project(&root, "a-cargo", "Cargo.toml");
    record(old_target(&cargo));
    let node = marker_project(&cargo, "node", "package.json");
    record(old_artifact(&node, "node_modules"));
    record(old_artifact(&node, "dist"));
    let python = marker_project(&node, "python", "pyproject.toml");
    record(old_artifact(&python, ".pytest_cache"));
    record(old_artifact(&python, "dist"));
    record(old_artifact(&python, "node_modules"));
    let hybrid = marker_project(&node, "hybrid", "package.json");
    fs::write(hybrid.join("pyproject.toml"), "fixture").unwrap();
    record(old_artifact(&hybrid, "dist"));

    let composer = marker_project(&root, "b-composer", "composer.json");
    record(old_artifact(&composer, "vendor"));
    let gradle = marker_project(&composer, "gradle", "settings.gradle");
    record(old_artifact(&gradle, ".gradle"));
    record(old_artifact(&gradle, "vendor"));
    let terragrunt = marker_project(&gradle, "terragrunt", "terragrunt.hcl");
    record(old_artifact(&terragrunt, ".terragrunt-cache"));

    let dart = marker_project(&root, "c-dart", "pubspec.yaml");
    record(old_artifact(&dart, ".dart_tool"));
    let zig = marker_project(&dart, "zig", "build.zig");
    record(old_artifact(&zig, ".zig-cache"));
    record(old_artifact(&zig, "zig-out"));
    let swift = marker_project(&zig, "swift", "Package.swift");
    record(old_artifact(&swift, ".build"));

    let dotnet = marker_project(&root, "d-dotnet", "App.csproj");
    record(old_dotnet_artifact(&dotnet, "bin", "App.dll"));
    record(old_dotnet_artifact(
        &dotnet,
        "obj",
        "App.csproj.nuget.g.props",
    ));
    let nested_dotnet = marker_project(&dotnet, "nested", "Lib.fsproj");
    record(old_dotnet_artifact(
        &nested_dotnet,
        "bin",
        "Lib.runtimeconfig.json",
    ));
    record(old_dotnet_artifact(
        &nested_dotnet,
        "obj",
        "project.assets.json",
    ));

    let cmake = marker_project(&root, "e-cmake", "CMakeLists.txt");
    record(old_guarded_build(&cmake, "CMakeCache.txt"));
    record(old_artifact(&cmake, ".cxx"));
    let meson_in_cmake = marker_project(&cmake, "meson", "meson.build");
    record(old_guarded_build(&meson_in_cmake, "build.ninja"));
    record(old_artifact(&meson_in_cmake, ".cxx"));

    let meson = marker_project(&root, "f-meson", "meson.build");
    record(old_guarded_build(&meson, "build.ninja"));
    let meson_cxx = old_artifact(&meson, ".cxx");
    let unguarded_build = old_artifact(&meson.join("unowned"), "build");

    let preserved = root.join("g-preserved");
    for name in ["DerivedData", "Pods"] {
        fs::create_dir_all(preserved.join(name)).unwrap();
        fs::write(preserved.join(name).join("source"), b"preserve").unwrap();
    }
    let solution = marker_project(&preserved, "solution-only", "App.sln");
    let solution_bin = old_dotnet_artifact(&solution, "bin", "App.dll");
    let solution_obj = old_dotnet_artifact(&solution, "obj", "project.assets.json");
    let unowned = preserved.join("unowned");
    let unowned_artifacts = [
        ".build",
        ".dart_tool",
        ".gradle",
        ".terragrunt-cache",
        ".zig-cache",
        "bin",
        "build",
        "dist",
        "node_modules",
        "obj",
        "target",
        "vendor",
        "zig-out",
    ]
    .into_iter()
    .map(|name| old_artifact(&unowned, name))
    .collect::<Vec<_>>();
    let whole_project = marker_project(&preserved, "whole-project", "package.json");
    fs::write(whole_project.join("source"), b"preserve").unwrap();
    let worktree = preserved.join("worktree");
    fs::create_dir_all(worktree.join(".git")).unwrap();
    fs::write(worktree.join(".git").join("HEAD"), b"preserve").unwrap();

    let after = marker_project(&root, "h-after", "Cargo.toml");
    record(old_target(&after));

    let expected_paths = vec![
        "a-cargo/node/dist",
        "a-cargo/node/hybrid/dist",
        "a-cargo/node/node_modules",
        "a-cargo/node/python/.pytest_cache",
        "a-cargo/node/python/dist",
        "a-cargo/node/python/node_modules",
        "a-cargo/target",
        "b-composer/gradle/.gradle",
        "b-composer/gradle/terragrunt/.terragrunt-cache",
        "b-composer/gradle/vendor",
        "b-composer/vendor",
        "c-dart/.dart_tool",
        "c-dart/zig/.zig-cache",
        "c-dart/zig/swift/.build",
        "c-dart/zig/zig-out",
        "d-dotnet/bin",
        "d-dotnet/nested/bin",
        "d-dotnet/nested/obj",
        "d-dotnet/obj",
        "e-cmake/.cxx",
        "e-cmake/build",
        "e-cmake/meson/.cxx",
        "e-cmake/meson/build",
        "f-meson/build",
        "f-meson/unowned/build",
        "h-after/target",
    ];
    let output = oxiclean()
        .args([
            "--all",
            "--skip",
            "cache,packages,orphans,aur,flatpak,snap,journal,trash,coredumps,tmp",
            "--projects-root",
            root.to_str().unwrap(),
            "--projects-min-age",
            "7",
            "--dry-run",
            "--json",
        ])
        .output()
        .unwrap();
    assert!(output.status.success());
    assert!(String::from_utf8_lossy(&output.stderr).is_empty());
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert_eq!(stdout.trim().lines().count(), 1);
    let json: serde_json::Value = serde_json::from_str(stdout.trim()).unwrap();
    assert_json_report_shape(&json);
    assert_projects_shape(&json["projects"]);
    assert_eq!(json["dry_run"], true);
    assert_eq!(json["projects"]["status"], "ok");
    assert!(json["projects"]["warnings"].as_array().unwrap().is_empty());
    assert_eq!(
        json["operations"]
            .as_object()
            .unwrap()
            .keys()
            .collect::<Vec<_>>(),
        vec!["projects"]
    );

    let candidates = json["projects"]["candidates"].as_array().unwrap();
    assert_eq!(
        candidates
            .iter()
            .map(|candidate| candidate["path"].as_str().unwrap())
            .collect::<Vec<_>>(),
        expected_paths
    );
    for candidate in candidates {
        assert_candidate_shape(candidate);
        if candidate["path"] == "f-meson/unowned/build" {
            assert_eq!(candidate["status"], "skipped", "{}", candidate["path"]);
            assert_eq!(candidate["reason"], "artifact_guard_failed");
        } else {
            assert_eq!(candidate["status"], "would_remove", "{}", candidate["path"]);
            assert!(candidate["reason"].is_null());
            assert!(candidate["bytes"].as_u64().unwrap() > 0);
        }
        assert!(!candidate["path"]
            .as_str()
            .unwrap()
            .contains(root.to_str().unwrap()));
    }
    // Only Lib.runtimeconfig.json exists below the nested bin. If the parent
    // App.csproj owned this candidate, its App.* generated-shape guard would
    // skip it instead of allowing the nested Lib.fsproj artifact.
    let nested_bin = candidates
        .iter()
        .find(|candidate| candidate["path"] == "d-dotnet/nested/bin")
        .expect("nested .NET bin candidate");
    assert_eq!(nested_bin["status"], "would_remove");
    assert!(nested_bin["reason"].is_null());
    let expected_bytes = candidates
        .iter()
        .filter(|candidate| candidate["status"] == "would_remove")
        .map(|candidate| candidate["bytes"].as_u64().unwrap())
        .sum::<u64>();
    assert!(expected_bytes > 0);
    assert_eq!(
        json["operations"]["projects"].as_u64(),
        Some(expected_bytes)
    );
    assert_eq!(json["total_freed_bytes"].as_u64(), Some(expected_bytes));

    for artifact in &removable {
        assert!(
            artifact.exists(),
            "dry-run must preserve {}",
            artifact.display()
        );
    }
    assert!(solution_bin.exists() && solution_obj.exists() && unguarded_build.exists());
    assert!(meson_cxx.exists());
    assert!(preserved.join("DerivedData").exists() && preserved.join("Pods").exists());
    assert!(whole_project.exists() && worktree.exists());
    for artifact in &unowned_artifacts {
        assert!(
            artifact.exists(),
            "dry-run must preserve {}",
            artifact.display()
        );
    }

    let output = oxiclean()
        .args(["--projects-root", root.to_str().unwrap()])
        .output()
        .unwrap();
    assert!(output.status.success());
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(stdout.contains("a-cargo/node/dist") && stdout.contains("h-after/target"));
    assert!(!stdout.contains("Requesting privileges"));
    for artifact in &removable {
        assert!(
            !artifact.exists(),
            "normal run must remove {}",
            artifact.display()
        );
    }
    assert!(solution_bin.exists() && solution_obj.exists() && unguarded_build.exists());
    assert!(meson_cxx.exists());
    assert!(preserved.join("DerivedData").exists() && preserved.join("Pods").exists());
    assert!(whole_project.exists() && worktree.exists());
    for artifact in &unowned_artifacts {
        assert!(
            artifact.exists(),
            "normal run must preserve {}",
            artifact.display()
        );
    }
    let _ = fs::remove_dir_all(root);
}
