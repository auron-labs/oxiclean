#[expect(dead_code)] // each test crate uses a subset
mod common;

use common::*;
use std::ffi::OsStr;
use std::fs;
use std::io::Write;
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

fn oxiclean() -> Command {
    Command::new(env!("CARGO_BIN_EXE_oxiclean"))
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
            "errors",
            "operations",
            "projects",
            "schema",
            "status",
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
    assert!(
        projects["candidates"].as_array().unwrap().is_empty(),
        "{:?}",
        projects["candidates"].as_array().unwrap()
    );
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
    assert!(stdout.contains("(default: 7)"));
    assert!(stdout.contains("not included in --all"));
}

#[test]
fn test_version_flag_prints_the_package_version() {
    let output = oxiclean().arg("--version").output().unwrap();
    assert!(output.status.success());
    assert_eq!(
        String::from_utf8_lossy(&output.stdout),
        concat!("oxiclean ", env!("CARGO_PKG_VERSION"), "\n")
    );
}

#[test]
fn test_no_operation_exits_one_with_a_hint() {
    let output = oxiclean().output().unwrap();
    assert_eq!(output.status.code(), Some(1));
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(stdout.contains("No operation selected"), "{stdout}");
    assert!(stdout.contains("--all"), "{stdout}");
}

/// How the output names `blocks` small files' worth of disk.
#[expect(clippy::cast_precision_loss, reason = "a few small test files")]
fn kb(blocks: u64) -> String {
    format!("{:.2} KB", (blocks * block()) as f64 / 1024.0)
}

/// A HOME with a long unused cache file and a trashed file, and the paths of
/// both.
fn cache_and_trash_fixture(root: &Path) -> [PathBuf; 2] {
    let cache_file = root.join("home/.cache/app/data");
    let trash_file = root.join("home/.local/share/Trash/files/old");
    for file in [&cache_file, &trash_file] {
        fs::create_dir_all(file.parent().unwrap()).unwrap();
        fs::write(file, b"fixture").unwrap();
        make_old(&[file, file.parent().unwrap()]);
    }
    [cache_file, trash_file]
}

#[test]
fn test_dry_run_reports_what_it_would_free_and_deletes_nothing() {
    let root = temp_root();
    let files = cache_and_trash_fixture(&root);
    let output = isolated_command(&root, &root.join("bin"), NO_ENVS)
        .args(["--cache", "--trash", "--dry-run"])
        .output()
        .unwrap();

    assert!(output.status.success(), "{output:?}");
    let stdout = String::from_utf8_lossy(&output.stdout);
    let would_free = format!("[DRY RUN] Would free {}", kb(1));
    assert_eq!(stdout.matches(&would_free).count(), 2, "{stdout}");
    assert!(files.iter().all(|file| file.exists()));
}

#[test]
fn test_short_flags_select_the_same_operations_as_long_flags() {
    let root = temp_root();
    cache_and_trash_fixture(&root);
    let operations = |args: &[&str]| {
        let output = isolated_command(&root, &root.join("bin"), NO_ENVS)
            .args(args)
            .args(["--json"])
            .output()
            .unwrap();
        assert!(output.status.success(), "{output:?}");
        let report: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
        report["operations"].clone()
    };

    let short = operations(&["-c", "-t", "-n"]);
    assert_eq!(short, serde_json::json!({"cache": 0, "trash": 0}));
    assert_eq!(short, operations(&["--cache", "--trash", "--dry-run"]));
}

#[test]
fn test_all_dry_run_leaves_out_dev_and_trim_and_reports_deep() {
    let root = temp_root();
    for (extra, deep) in [(&[][..], false), (&["--deep"][..], true)] {
        let output = isolated_command(&root, &root.join("bin"), NO_ENVS)
            .args(["--all", "--dry-run", "--json"])
            .args(extra)
            .output()
            .unwrap();

        assert!(output.status.success(), "{output:?}");
        let report: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
        assert_eq!(report["deep"], deep);
        let operations = report["operations"].as_object().unwrap();
        assert!(operations.contains_key("cache") && operations.contains_key("trash"));
        assert!(!operations.contains_key("dev") && !operations.contains_key("trim"));
    }
}

#[test]
fn test_full_dry_run_covers_every_operation_in_deep_mode() {
    let root = temp_root();
    let output = isolated_command(&root, &root.join("bin"), NO_ENVS)
        .args(["--full", "--skip", "trash", "--dry-run", "--json"])
        .output()
        .unwrap();

    assert!(output.status.success(), "{output:?}");
    let report: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(report["deep"], true);
    let operations = report["operations"].as_object().unwrap();
    for name in ["cache", "tmp", "dev", "docker", "trim"] {
        assert!(operations.contains_key(name), "missing {name}");
    }
    assert!(!operations.contains_key("trash") && !operations.contains_key("projects"));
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
        "bash completion output looks wrong. stdout was:\n{stdout}"
    );
}

#[test]
fn test_quiet_hides_banner_and_info_lines_but_keeps_the_summary() {
    let root = temp_root();
    cache_and_trash_fixture(&root);
    let run = |args: &[&str]| {
        let output = isolated_command(&root, &root.join("bin"), NO_ENVS)
            .args(["--cache", "--dry-run", "--deep"])
            .args(args)
            .output()
            .unwrap();
        assert!(output.status.success(), "{output:?}");
        String::from_utf8_lossy(&output.stdout).into_owned()
    };

    let normal = run(&[]);
    assert!(normal.contains("System:") && normal.contains("Distro:"));
    assert!(normal.contains("Fast Cross-Distribution Linux System Cleaner"));
    assert!(normal.contains('ℹ'));

    let quiet = run(&["--quiet"]);
    assert!(!quiet.contains("Oxi Clean"), "{quiet}");
    assert!(!quiet.contains("Fast Cross-Distribution"), "{quiet}");
    assert!(!quiet.contains('ℹ'), "{quiet}");
    assert!(
        !quiet.contains("System:") && !quiet.contains("Distro:"),
        "{quiet}"
    );
    assert!(quiet.contains("DEEP CLEAN MODE"), "{quiet}");
    assert!(quiet.contains("Total freed"), "{quiet}");
}

#[test]
fn test_cache_dry_run_names_the_biggest_entries_unless_quiet() {
    let root = temp_root();
    for (name, len) in [("small", 4096), ("big", 65536)] {
        let dir = root.join("home/.cache").join(name);
        fs::create_dir_all(&dir).unwrap();
        fs::write(dir.join("data"), vec![1u8; len]).unwrap();
        make_old(&[&dir.join("data"), &dir]);
    }
    let run = |args: &[&str]| {
        let output = isolated_command(&root, &root.join("bin"), NO_ENVS)
            .args(["--cache", "--dry-run"])
            .args(args)
            .output()
            .unwrap();
        assert!(output.status.success(), "{output:?}");
        String::from_utf8_lossy(&output.stdout).into_owned()
    };

    let normal = run(&[]);
    let names: Vec<&str> = normal
        .lines()
        .filter(|line| line.trim_start().starts_with('\u{2022}'))
        .filter_map(|line| line.split_whitespace().last())
        .collect();
    assert_eq!(names, ["big", "small"], "{normal}");
    assert!(!run(&["--quiet"]).contains('\u{2022}'));
}

#[test]
fn test_json_output_is_exactly_one_plain_json_document() {
    let root = temp_root();
    cache_and_trash_fixture(&root);
    let output = isolated_command(&root, &root.join("bin"), NO_ENVS)
        .args(["--cache", "--json", "--dry-run"])
        .output()
        .unwrap();

    assert!(output.status.success(), "{output:?}");
    assert!(output.stderr.is_empty(), "{output:?}");
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert_eq!(stdout.trim().lines().count(), 1, "{stdout}");
    assert!(!stdout.contains('\u{1b}'), "{stdout}");
    let report: serde_json::Value = serde_json::from_str(&stdout)
        .unwrap_or_else(|error| panic!("not a single JSON document ({error}):\n{stdout}"));
    assert_json_report_shape(&report);
    assert_eq!(report["dry_run"], true);
    assert_eq!(report["operations"], serde_json::json!({"cache": 0}));
    assert!(report["projects"].is_null());
}

#[test]
fn test_busy_browser_cache_reports_human_skip_without_json_chatter() {
    let root = temp_root();
    let bin = root.join("bin");
    fs::create_dir_all(&bin).unwrap();
    let home = root.join("home");
    let cache = home.join(".cache");
    let browser_entry = cache.join("mozilla/firefox/test.default/cache2/entry");
    fs::create_dir_all(browser_entry.parent().unwrap()).unwrap();
    fs::write(&browser_entry, b"browser cache").unwrap();

    let browser = busy_process("firefox", &[]);

    let human = isolated_command(&root, &bin, NO_ENVS)
        .args(["--cache", "--dry-run"])
        .output()
        .unwrap();
    let json = isolated_command(&root, &bin, NO_ENVS)
        .args(["--cache", "--dry-run", "--json"])
        .output()
        .unwrap();

    drop(browser);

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
}

#[test]
fn test_tmp_dry_run_json_reports_only_tmp_without_chatter() {
    let root = temp_root();
    let output = isolated_command(&root, &root.join("bin"), NO_ENVS)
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

fn dev_cache_fixture() -> Root {
    let root = temp_root();
    let home = root.join("home");
    let npm = home.join(".npm/_cacache");
    let maven = home.join(".m2/repository");
    fs::create_dir_all(&npm).unwrap();
    fs::create_dir_all(&maven).unwrap();
    fs::write(npm.join("entry"), b"npm cache entry").unwrap();
    fs::write(maven.join("entry"), b"maven cache entry").unwrap();
    root
}

/// A repository with a downloaded version and a larger one installed here.
fn maven_repository(root: &Path) -> [PathBuf; 2] {
    let repository = root.join("home/.m2/repository");
    let downloaded = repository.join("org/apache/lang/3.12.0");
    let installed = repository.join("com/example/app/1.0");
    for (version, record, jar, length) in [
        (&downloaded, "lang.jar>central=\n", "lang.jar", 256 * 1024),
        (&installed, "app.jar>=\n", "app.jar", 1024 * 1024),
    ] {
        fs::create_dir_all(version).unwrap();
        fs::write(version.join("_remote.repositories"), record).unwrap();
        fs::write(version.join(jar), vec![1u8; length]).unwrap();
    }
    [downloaded.join("lang.jar"), installed.join("app.jar")]
}

#[test]
fn test_deep_maven_clean_frees_downloads_and_keeps_local_installs() {
    let root = temp_root();
    let [downloaded, installed] = maven_repository(&root);
    let run = |args: &[&str]| {
        let output = isolated_command(&root, &root.join("bin"), NO_ENVS)
            .args(args)
            .output()
            .unwrap();
        assert!(output.status.success(), "{output:?}");
        String::from_utf8_lossy(&output.stdout).into_owned()
    };

    run(&["--dev", "--yes"]);
    assert!(downloaded.exists() && installed.exists());

    let dry_run = run(&["--dev", "--deep", "--dry-run"]);
    let row = dry_run
        .lines()
        .find(|line| line.contains("• maven (.m2)"))
        .unwrap_or_else(|| panic!("{dry_run}"));
    assert!(row.contains("KB") && !row.contains("MB"), "{row}");
    assert!(row.contains("installed here is kept"), "{row}");
    assert!(downloaded.exists() && installed.exists());

    let deep = run(&["--dev", "--deep", "--yes"]);
    assert!(!downloaded.exists(), "{deep}");
    assert!(installed.exists(), "{deep}");
    assert!(
        deep.contains("kept 1 artifact(s) installed on this machine"),
        "{deep}"
    );
}

fn dev_dry_run(root: &Path, mode: &str) -> std::process::Output {
    isolated_command(root, &root.join("bin"), NO_ENVS)
        .args(["--dev", "--dry-run", mode])
        .output()
        .unwrap()
}

fn fake_corepack(root: &Path) -> PathBuf {
    fake_tool(
        root,
        "corepack",
        "#!/bin/sh\nprintf '%s\\n%s\\n%s\\n' \"$*\" \"$COREPACK_HOME\" \"$COREPACK_ENABLE_DOWNLOAD_PROMPT\" > \"$COREPACK_LOG\"\n[ \"$*\" = 'cache clean' ] || exit 8\n[ \"$COREPACK_ENABLE_DOWNLOAD_PROMPT\" = 0 ] || exit 9\n[ \"${COREPACK_FAIL:-0}\" = 1 ] && exit 7\n/bin/rm -f \"$COREPACK_HOME/package\"\n",
    )
}

fn fake_gh(root: &Path) -> PathBuf {
    fake_tool(
        root,
        "gh",
        "#!/bin/sh\nprintf '%s\\n%s\\n' \"$*\" \"$XDG_CACHE_HOME\" >> \"$GH_LOG\"\n[ \"$*\" = 'config clear-cache' ] || exit 8\n/bin/rm -f \"$XDG_CACHE_HOME/gh/entry\"\n",
    )
}

fn fake_mise(root: &Path) -> PathBuf {
    fake_tool(
        root,
        "mise",
        "#!/bin/sh\n[ \"$*\" = 'ls --prunable --json' ] && { printf '%s' \"${MISE_FAKE_PRUNABLE:-}\"; exit 0; }\nprintf '%s\\n' \"$*\" >> \"$MISE_LOG\"\ncase \"$*\" in 'prune --tools zig') /bin/rm -rf \"$MISE_FAKE_PRUNE_DIR\"; exit 0 ;; 'cache path') ;; *) exit 8 ;; esac\n[ \"${MISE_FAKE_FAIL:-0}\" = 1 ] && exit 7\nprintf '%s' \"$MISE_FAKE_OUTPUT\"\n",
    )
}

fn fake_npm(root: &Path) -> PathBuf {
    fake_tool(
        root,
        "npm",
        "#!/bin/sh\nprintf '%s\\n' \"$*\" >> \"$NPM_LOG\"\ncase \"$*\" in\n  'config get cache')\n    printf '%b' \"$NPM_CACHE_OUTPUT\"\n    ;;\n  'config get logs-dir') printf '%b' \"$NPM_LOGS_OUTPUT\" ;;\n  'cache verify') [ -n \"${NPM_VERIFY_REMOVE:-}\" ] && /bin/rm -f -- \"$NPM_VERIFY_REMOVE\" ;;\n  *) exit 8 ;;\nesac\n",
    )
}

fn fake_yarn(root: &Path) -> PathBuf {
    fake_tool(
        root,
        "yarn",
        "#!/bin/sh\nprintf '%s\\n' \"$*\" >> \"$YARN_LOG\"\ncase \"$*\" in\n  '--version') [ \"${YARN_VERSION_FAIL:-0}\" = 1 ] && exit 7; printf '%b' \"$YARN_VERSION_OUTPUT\" ;;\n  'cache dir') [ \"${YARN_CACHE_FAIL:-0}\" = 1 ] && exit 7; printf '%b' \"$YARN_CACHE_OUTPUT\" ;;\n  *) exit 8 ;;\nesac\n",
    )
}

fn fake_pip(root: &Path, name: &str) -> PathBuf {
    fake_tool(
        root,
        name,
        &format!(
            "#!/bin/sh
printf '{name} %s\n' \"$*\" >> \"$PIP_LOG\"
case \"$*\" in
  'cache dir') printf '%s\n' \"$PIP_FAKE_CACHE\" ;;
  'cache purge') /bin/rm -f -- \"$PIP_FAKE_ENTRY\" ;;
  *) exit 8 ;;
esac
"
        ),
    )
}

fn pip_dev_command(root: &Path, path: &Path, cache: &Path, entry: &Path) -> Command {
    isolated_command(
        root,
        path,
        [
            ("PIP_FAKE_CACHE", cache),
            ("PIP_FAKE_ENTRY", entry),
            ("PIP_LOG", &root.join("pip.log")),
        ],
    )
}

/// The binary under test with `<TOOL>_LOG` pointing at `root/<tool>.log`.
fn logged_command(root: &Path, path: &Path, tool: &str) -> Command {
    isolated_command(
        root,
        path,
        [(
            format!("{}_LOG", tool.to_uppercase()),
            root.join(format!("{tool}.log")),
        )],
    )
}

#[test]
fn test_npm_absent_uses_home_cache_and_logs() {
    let root = temp_root();
    let cache_entry = root.join("home/.npm/_cacache/package");
    let npx_entry = root.join("home/.npm/_npx/package");
    let log_entry = root.join("home/.npm/_logs/debug.log");
    let empty_bin = root.join("empty-bin");
    fs::create_dir_all(&empty_bin).unwrap();
    for entry in [&cache_entry, &npx_entry, &log_entry] {
        fs::create_dir_all(entry.parent().unwrap()).unwrap();
        fs::write(entry, b"fixture").unwrap();
    }

    let output = logged_command(&root, &empty_bin, "npm")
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
}

#[test]
fn test_pip_is_preferred_for_discovery_and_deep_purge() {
    let root = temp_root();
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
}

#[test]
fn test_pip3_fallback_is_deep_only_and_dry_run_safe_json() {
    let root = temp_root();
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
}

#[test]
fn test_npm_configured_dry_run_is_safe_json() {
    let root = temp_root();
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

    let mut dry_command = logged_command(&root, &bin, "npm");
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
}

#[test]
fn test_npm_invalid_probe_warns_and_never_falls_back() {
    let root = temp_root();
    let survivor = root.join("home/.npm/_cacache/default");
    fs::create_dir_all(survivor.parent().unwrap()).unwrap();
    fs::write(&survivor, b"must survive").unwrap();
    let bin = fake_npm(&root);
    let output = logged_command(&root, &bin, "npm")
        .env("NPM_CACHE_OUTPUT", "relative/cache\n")
        .env(
            "NPM_LOGS_OUTPUT",
            format!("{}\n", root.join("home/logs").display()),
        )
        .args(["--dev", "--deep", "--yes"])
        .output()
        .unwrap();

    assert!(output.status.success(), "{output:?}");
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(stdout.contains("Skipped npm"), "{stdout}");
    assert!(survivor.exists(), "invalid probe used a fallback");
}

#[test]
fn test_a_process_running_from_the_npx_cache_blocks_cleanup() {
    let root = temp_root();
    let cache = root.join("home/cache");
    let logs = root.join("home/logs");
    let npx_entry = cache.join("_npx/run/package");
    let log_entry = logs.join("debug.log");
    for entry in [&npx_entry, &log_entry] {
        fs::create_dir_all(entry.parent().unwrap()).unwrap();
        fs::write(entry, b"fixture").unwrap();
    }
    let bin = fake_npm(&root);
    let run = |command: &mut Command| {
        command
            .env("NPM_CACHE_OUTPUT", format!("{}\n", cache.display()))
            .env("NPM_LOGS_OUTPUT", format!("{}\n", logs.display()));
    };

    let npx_tool = busy_process(
        "fixture-worker",
        &[cache.join("_npx/run/tool").to_str().unwrap()],
    );
    let mut command = logged_command(&root, &bin, "npm");
    run(&mut command);
    let blocked = command.args(["--dev", "--deep", "--yes"]).output().unwrap();
    drop(npx_tool);
    assert!(blocked.status.success(), "{blocked:?}");
    assert!(
        npx_entry.exists(),
        "process executing from _npx did not protect it"
    );
    assert!(String::from_utf8_lossy(&blocked.stdout).contains("npx is in use"));
}

/// Dry-run returns before the busy-process check, so the cache root mise
/// resolves is observable through the size it would free, independent of
/// whatever mise processes the host is running.
#[test]
fn test_mise_cache_root_precedence_is_configured_then_probed_then_xdg() {
    for (label, configured, probed, expected_blocks, expected_log) in [
        ("configured", true, true, 1, None),
        ("probed", false, true, 2, Some("cache path\n")),
        ("xdg", false, false, 4, None),
    ] {
        let root = temp_root();
        for (relative, blocks) in [
            ("home/configured-mise-cache/downloads/tool.tar.gz", 1),
            ("home/probed-mise-cache/download", 2),
            ("home/.cache/mise/download", 4),
        ] {
            let file = root.join(relative);
            fs::create_dir_all(file.parent().unwrap()).unwrap();
            fs::write(
                &file,
                vec![b'x'; usize::try_from(blocks * block()).unwrap()],
            )
            .unwrap();
        }
        let bin = if probed {
            fake_mise(&root)
        } else {
            let empty = root.join("empty-bin");
            fs::create_dir_all(&empty).unwrap();
            empty
        };
        let mut command = logged_command(&root, &bin, "mise");
        command
            .env("MISE_FAKE_OUTPUT", root.join("home/probed-mise-cache"))
            .args(["--dev", "--dry-run"]);
        if configured {
            command.env("MISE_CACHE_DIR", root.join("home/configured-mise-cache"));
        }
        let output = command.output().unwrap();

        assert!(output.status.success(), "{label}: {output:?}");
        let stdout = String::from_utf8_lossy(&output.stdout);
        assert!(
            stdout.contains(&format!("Would free up to {}", kb(expected_blocks))),
            "{label}: {stdout}"
        );
        assert_eq!(
            fs::read_to_string(root.join("mise.log")).ok().as_deref(),
            expected_log,
            "{label}"
        );
    }
}

#[test]
fn test_mise_unused_versions_are_pruned_by_mise_outside_dry_run() {
    let root = temp_root();
    let unused = root.join("home/.local/share/mise/installs/zig/0.16.0");
    fs::create_dir_all(&unused).unwrap();
    fs::write(unused.join("zig"), b"fixture").unwrap();
    let cargo_bin = root.join("home/.cargo/bin");
    let linked = root.join("home/.local/share/mise/installs/rust/1.95.0");
    fs::create_dir_all(&cargo_bin).unwrap();
    fs::create_dir_all(linked.parent().unwrap()).unwrap();
    std::os::unix::fs::symlink(&cargo_bin, &linked).unwrap();
    let prunable = format!(
        r#"{{"rust":[{{"version":"1.95.0","install_path":"{}","installed":true,"active":false}}],
            "zig":[{{"version":"0.16.0","install_path":"{}","installed":true,"active":false}}]}}"#,
        linked.display(),
        unused.display()
    );
    let bin = fake_mise(&root);
    let command = |args: &[&str]| {
        logged_command(&root, &bin, "mise")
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
        .any(|line| line == "prune --tools zig"));
}

#[test]
fn test_mise_failed_probe_never_falls_back_to_xdg() {
    let root = temp_root();
    let xdg_entry = root.join("home/.cache/mise/download");
    fs::create_dir_all(xdg_entry.parent().unwrap()).unwrap();
    fs::write(&xdg_entry, b"must survive").unwrap();
    let bin = fake_mise(&root);
    let result = logged_command(&root, &bin, "mise")
        .env("MISE_FAKE_FAIL", "1")
        .args(["--dev", "--yes"])
        .output()
        .unwrap();

    assert!(result.status.success(), "{result:?}");
    assert!(xdg_entry.exists(), "probe fell back to XDG");
    assert_eq!(
        fs::read_to_string(root.join("mise.log")).unwrap(),
        "cache path\n"
    );
}

/// The cleaning itself (owner run in the scanned XDG scope, owner failure
/// keeping the cache) is covered by a unit test; the process guard makes real
/// cleanups depend on the host's processes, so only guarded and no-op paths are
/// asserted here.
#[test]
fn test_gh_cache_is_left_alone_without_gh_while_dry_running_and_while_gh_runs() {
    let root = temp_root();
    let cache = root.join("home/.cache/gh");
    let entry = cache.join("entry");
    fs::create_dir_all(&cache).unwrap();
    fs::write(&entry, b"keep").unwrap();

    let empty_bin = root.join("empty-bin");
    fs::create_dir_all(&empty_bin).unwrap();
    let output = logged_command(&root, &empty_bin, "gh")
        .args(["--dev", "--yes", "--json"])
        .output()
        .unwrap();
    assert!(output.status.success(), "{output:?}");
    let report: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(report["operations"]["dev"], 0);
    assert!(entry.exists(), "cache was deleted without its owner tool");

    let bin = fake_gh(&root);
    let output = logged_command(&root, &bin, "gh")
        .args(["--dev", "--dry-run"])
        .output()
        .unwrap();
    assert!(output.status.success(), "{output:?}");
    assert!(String::from_utf8_lossy(&output.stdout).contains("gh"));
    assert!(entry.exists());
    assert!(!root.join("gh.log").exists(), "dry-run invoked gh");

    let busy = busy_process("gh", &[]);
    let output = logged_command(&root, &bin, "gh")
        .args(["--dev", "--yes"])
        .output()
        .unwrap();
    drop(busy);
    assert!(output.status.success(), "{output:?}");
    assert!(entry.exists(), "active gh did not guard its cache");
    assert!(
        !root.join("gh.log").exists(),
        "active gh did not block owner command"
    );
    assert!(String::from_utf8_lossy(&output.stdout).contains("gh is in use"));
}

#[test]
fn test_bun_default_cache_is_measured_and_cleaned_only_with_deep() {
    let root = temp_root();
    let cache_entry = root.join("home/.bun/install/cache/package");
    let empty_path = root.join("empty-bin");
    fs::create_dir_all(cache_entry.parent().unwrap()).unwrap();
    fs::create_dir_all(&empty_path).unwrap();
    fs::write(&cache_entry, b"cached package").unwrap();

    let shallow = isolated_command(&root, &empty_path, NO_ENVS)
        .args(["--dev", "--yes"])
        .output()
        .unwrap();
    assert!(shallow.status.success(), "{shallow:?}");
    assert!(
        cache_entry.exists(),
        "shallow dev cleanup removed Bun cache"
    );

    let deep = isolated_command(&root, &empty_path, NO_ENVS)
        .args(["--dev", "--deep", "--yes"])
        .output()
        .unwrap();
    assert!(deep.status.success(), "{deep:?}");
    assert!(
        !cache_entry.exists(),
        "deep cleanup left Bun cache contents"
    );
}

#[test]
fn test_yarn_defaults_are_deep_only_measured_and_project_caches_survive() {
    let root = temp_root();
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

    let shallow = logged_command(&root, &empty_path, "yarn")
        .args(["--dev", "--yes"])
        .output()
        .unwrap();
    assert!(shallow.status.success(), "{shallow:?}");
    assert!(classic.exists() && berry.exists());

    let dry_run = logged_command(&root, &empty_path, "yarn")
        .args(["--dev", "--deep", "--dry-run"])
        .output()
        .unwrap();
    assert!(dry_run.status.success(), "{dry_run:?}");
    assert!(
        String::from_utf8_lossy(&dry_run.stdout).contains(&format!("Would free up to {}", kb(2))),
        "{}",
        String::from_utf8_lossy(&dry_run.stdout)
    );
    assert!(classic.exists() && berry.exists());

    let deep = logged_command(&root, &empty_path, "yarn")
        .args(["--dev", "--deep", "--yes", "--json"])
        .output()
        .unwrap();
    assert!(deep.status.success(), "{deep:?}");
    let report: serde_json::Value = serde_json::from_slice(&deep.stdout).unwrap();
    assert_eq!(report["operations"]["dev"], 2 * block());
    assert!(!classic.exists() && !berry.exists());
    assert!(old_default.exists() && project.exists());
}

#[test]
fn test_yarn_overrides_are_scoped_and_protected_from_generic_cache_cleanup() {
    let root = temp_root();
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
        make_old(&[entry, entry.parent().unwrap()]);
    }

    let protected = logged_command(&root, &empty_path, "yarn")
        .env("YARN_CACHE_FOLDER", &classic_root)
        .env("YARN_GLOBAL_FOLDER", &berry_root)
        .args(["--cache", "--yes"])
        .output()
        .unwrap();
    assert!(protected.status.success(), "{protected:?}");
    assert!(classic.exists() && berry.exists());
    assert!(!disposable.exists());

    let deep = logged_command(&root, &empty_path, "yarn")
        .env("YARN_CACHE_FOLDER", &classic_root)
        .env("YARN_GLOBAL_FOLDER", &berry_root)
        .args(["--dev", "--deep", "--yes"])
        .output()
        .unwrap();
    assert!(deep.status.success(), "{deep:?}");
    assert!(!classic.exists() && !berry.exists());
    assert!(default_classic.exists() && default_berry.exists());

    let later_disposable = cache.join("later-disposable/package");
    fs::create_dir_all(later_disposable.parent().unwrap()).unwrap();
    fs::write(&later_disposable, b"fixture").unwrap();
    make_old(&[&later_disposable, later_disposable.parent().unwrap()]);
    let no_yarn = logged_command(&root, &empty_path, "yarn")
        .args(["--cache", "--yes"])
        .output()
        .unwrap();
    assert!(no_yarn.status.success(), "{no_yarn:?}");
    assert!(
        !later_disposable.exists(),
        "a missing default Yarn cache disabled generic cleanup"
    );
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
            "cache_failure",
            "1.22.22\\n",
            "{cache}\\n",
            false,
            true,
            "none",
        ),
        ("version_failure", "", "{cache}\\n", true, false, "none"),
    ] {
        let root = temp_root();
        let bin = fake_yarn(&root);
        let probed = root.join("home/.cache/relocated-yarn");
        let probed_entry = probed.join("package");
        let xdg_entry = root.join("home/.cache/yarn/package");
        let disposable = root.join("home/.cache/disposable/package");
        for entry in [&probed_entry, &xdg_entry, &disposable] {
            fs::create_dir_all(entry.parent().unwrap()).unwrap();
            fs::write(entry, b"fixture").unwrap();
            make_old(&[entry, entry.parent().unwrap()]);
        }
        let output_value = cache_output.replace("{cache}", &probed.to_string_lossy());

        let generic = logged_command(&root, &bin, "yarn")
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

        let result = logged_command(&root, &bin, "yarn")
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
    }
}

#[test]
fn test_yarn_shim_without_an_active_version_does_not_block_cache_cleanup() {
    for (active, cleaned) in [(false, true), (true, false)] {
        let root = temp_root();
        let which = if active { "exit 0" } else { "exit 1" };
        let bin = fake_tool(
            &root,
            "mise",
            &format!("#!/bin/sh\n[ \"$*\" = 'which yarn' ] && {which}\nexit 1\n"),
        );
        std::os::unix::fs::symlink(bin.join("mise"), bin.join("yarn")).unwrap();
        let yarn = root.join("home/.cache/yarn/package");
        let disposable = root.join("home/.cache/disposable/package");
        for entry in [&yarn, &disposable] {
            fs::create_dir_all(entry.parent().unwrap()).unwrap();
            fs::write(entry, b"fixture").unwrap();
            make_old(&[entry, entry.parent().unwrap()]);
        }

        let output = isolated_command(&root, &bin, NO_ENVS)
            .args(["--cache", "--yes"])
            .output()
            .unwrap();

        assert!(output.status.success(), "{output:?}");
        assert_eq!(!disposable.exists(), cleaned, "active: {active}");
        assert!(yarn.exists(), "active: {active}");
    }
}

#[test]
fn test_bun_owner_uses_authoritative_custom_root_and_dry_run_does_not_clear() {
    let root = temp_root();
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
    let bin = fake_tool(&root, "bun", &script);

    let dry_run = isolated_command(&root, &bin, NO_ENVS)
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
    let clean = isolated_command(&root, &bin, NO_ENVS)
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
}

#[test]
fn test_bun_invalid_discovery_warns_without_default_fallback() {
    let root = temp_root();
    let default_entry = root.join("home/.bun/install/cache/package");
    let log = root.join("bun.log");
    fs::create_dir_all(default_entry.parent().unwrap()).unwrap();
    fs::write(&default_entry, b"keep default").unwrap();
    let script = format!(
        "#!/bin/sh\nprintf '%s\\n' \"$*\" >> '{log}'\n[ \"$*\" = 'pm cache' ] || exit 8\nprintf 'relative/cache\\n'\n",
        log = log.display(),
    );
    let bin = fake_tool(&root, "bun", &script);

    let result = isolated_command(&root, &bin, NO_ENVS)
        .args(["--dev", "--deep", "--yes"])
        .output()
        .unwrap();
    assert!(result.status.success(), "{result:?}");
    let stdout = String::from_utf8_lossy(&result.stdout);
    assert!(stdout.contains("Skipped bun:"), "{stdout}");
    assert!(default_entry.exists(), "output fell back to the default");
    assert_eq!(fs::read_to_string(&log).unwrap(), "pm cache\n");
}

#[test]
fn test_bun_owner_failure_frees_nothing_and_never_deletes_directly() {
    let root = temp_root();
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
    let bin = fake_tool(&root, "bun", &script);

    let result = isolated_command(&root, &bin, NO_ENVS)
        .args(["--dev", "--deep", "--yes", "--json"])
        .output()
        .unwrap();
    assert_eq!(result.status.code(), Some(1), "{result:?}");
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
}

#[test]
fn test_corepack_custom_root_is_deep_only_dry_run_safe_and_scoped() {
    let root = temp_root();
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
        let output = logged_command(&root, &bin, "corepack")
            .env("COREPACK_HOME", &custom)
            .env("XDG_CACHE_HOME", root.join("xdg"))
            .args(args)
            .output()
            .unwrap();
        assert!(output.status.success(), "{output:?}");
        assert!(custom_entry.exists());
        assert!(!root.join("corepack.log").exists());
    }

    let output = logged_command(&root, &bin, "corepack")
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
}

#[test]
fn test_corepack_root_precedence_falls_back_to_xdg_then_home() {
    for (label, empty_xdg) in [("xdg", false), ("home_empty_values", true)] {
        let root = temp_root();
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
        let mut command = logged_command(&root, &bin, "corepack");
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
    }
}

#[test]
fn test_corepack_missing_or_failing_owner_preserves_cache_and_reports_zero() {
    for (label, owner_fails) in [("missing", false), ("failing", true)] {
        let root = temp_root();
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
        let output = logged_command(&root, &path, "corepack")
            .env("COREPACK_FAIL", "1")
            .args(["--dev", "--deep", "--yes", "--json"])
            .output()
            .unwrap();

        assert_eq!(
            output.status.code(),
            Some(i32::from(owner_fails)),
            "{label}: {output:?}"
        );
        let report: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
        assert_eq!(report["operations"]["dev"], 0, "{label}");
        assert!(entry.exists(), "{label}: cache was deleted directly");
    }
}

#[test]
fn test_corepack_invalid_roots_are_rejected_without_fallback() {
    for (label, configured) in [
        ("relative", PathBuf::from("relative/cache")),
        ("home", PathBuf::new()),
    ] {
        let root = temp_root();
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
        let output = logged_command(&root, &bin, "corepack")
            .env("COREPACK_HOME", configured)
            .args(["--dev", "--deep", "--yes"])
            .output()
            .unwrap();

        assert!(output.status.success(), "{label}: {output:?}");
        assert!(
            String::from_utf8_lossy(&output.stdout).contains("Skipped corepack:"),
            "{label}: {}",
            String::from_utf8_lossy(&output.stdout)
        );
        assert!(default_entry.exists(), "{label}: fell back to default");
        assert!(!root.join("corepack.log").exists(), "{label}: owner ran");
    }
}

#[test]
fn test_cache_keeps_default_and_relocated_dev_cache_data() {
    let root = temp_root();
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
        make_old(&[entry, entry.parent().unwrap()]);
    }
    let empty_path = root.join("empty-bin");
    fs::create_dir_all(&empty_path).unwrap();

    let output = logged_command(&root, &empty_path, "corepack")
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
}

#[test]
fn test_dev_json() {
    let root = dev_cache_fixture();
    for verbose in [false, true] {
        let mut command = isolated_command(&root, &root.join("bin"), NO_ENVS);
        command.args(["--dev", "--dry-run", "--json"]);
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
}

#[test]
fn test_dev_dry_run_scans_relocated_codex_marketplace_staging() {
    let root = temp_root();
    let home = root.join("home");
    let codex_home = root.join("relocated-codex");
    let candidate =
        codex_home.join(".tmp/marketplaces/.staging/marketplace-upgrade-abandoned/staged-package");
    fs::create_dir_all(&home).unwrap();
    fs::create_dir_all(candidate.parent().unwrap()).unwrap();
    fs::write(&candidate, b"staged package").unwrap();
    fs::File::open(candidate.parent().unwrap())
        .unwrap()
        .set_modified(std::time::SystemTime::now() - std::time::Duration::from_hours(25))
        .unwrap();

    let output = isolated_command(&root, &root.join("bin"), [("CODEX_HOME", &codex_home)])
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
}

#[test]
fn test_dev_quiet() {
    let root = dev_cache_fixture();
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
}

#[test]
fn test_unsafe_cache_json_is_single_document() {
    let root = temp_root();
    let home = root.join("home");
    let external_cache = root.join("external-cache");
    let sentinel = external_cache.join("sentinel");
    fs::create_dir_all(&home).unwrap();
    fs::create_dir_all(&external_cache).unwrap();
    fs::write(&sentinel, b"must not be scanned").unwrap();

    let output = isolated_command(
        &root,
        &root.join("bin"),
        [("XDG_CACHE_HOME", "external-cache")],
    )
    .current_dir(&root)
    .args(["--cache", "--dry-run", "--json"])
    .output()
    .unwrap();

    assert_eq!(
        output.status.code(),
        Some(1),
        "a refused cache root is a failed step. stderr was:\n{}",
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
}

/// The exit code and the message, wherever the error is printed.
fn assert_usage_error(args: &[&str], message: &str) {
    let output = oxiclean().args(args).output().unwrap();
    assert_eq!(output.status.code(), Some(2), "{output:?}");
    let text = [output.stdout, output.stderr].concat();
    assert!(
        String::from_utf8_lossy(&text).contains(message),
        "{args:?}: {text:?}"
    );
}

#[test]
fn test_skip_without_all_errors() {
    assert_usage_error(
        &["--cache", "--skip", "packages", "--dry-run"],
        "--skip packages only works together with --all or --full",
    );
    assert_usage_error(
        &["--all", "--skip", "docker", "--dry-run"],
        "--skip docker only works together with --full",
    );
}

#[test]
fn test_projects_output_modes_summarize_non_actions_and_explain_symlinks() {
    let root = temp_root();
    let project = cargo_project(&root, "app");
    fs::create_dir(project.join("target")).unwrap();
    let dotnet = marker_project(&root, "dotnet", "App.csproj");
    fs::create_dir(dotnet.join("bin")).unwrap();
    let linked = cargo_project(&root, "linked");
    let outside = temp_root();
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
                assert!(stdout.contains("app/target — kept"), "{stdout}");
                assert!(stdout.contains("dotnet/bin — excluded"), "{stdout}");
                assert!(
                    stdout.contains("linked/target — excluded: symlink"),
                    "{stdout}"
                );
            }
            _ => {
                assert!(!stdout.contains("app/target"), "{stdout}");
                assert!(!stdout.contains("dotnet/bin"), "{stdout}");
                assert!(!stdout.contains("linked/target"), "{stdout}");
                if mode.is_none() {
                    assert!(
                        stdout.contains(
                            "1 artifact newer than 7 days kept; 2 excluded by safety rules"
                        ),
                        "{stdout}"
                    );
                    assert!(stdout.contains("--verbose"), "{stdout}");
                } else {
                    assert!(!stdout.contains("excluded by safety rules"), "{stdout}");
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
}

#[test]
fn test_projects_prune_bundles_and_caches_but_keep_nested_and_hidden_projects() {
    let root = temp_root();
    let excluded = [
        "app/.cache/android/gradle/caches/transforms/library",
        "app/.vscode-test/Visual Studio Code.app/Contents/Resources/app",
        "app/ios/Pods/hermes-engine/destroot",
        "app/tmp/bun-cache/package@1.0.0",
        "app/.tmp-go/gomodcache/package",
    ];
    for path in excluded {
        let project = cargo_project(&root, path);
        old_artifact(&project, "target");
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
        old_artifact(&cargo_project(&root, path), "target");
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
}

#[test]
fn test_projects_git_warnings_are_not_printed_twice() {
    let root = temp_root();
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
            assert_eq!(stdout.matches("git check failed").count(), 2, "{stdout}");
            assert_eq!(stdout.matches("app/dist").count(), 1, "{stdout}");
            assert_eq!(stdout.matches("app/node_modules").count(), 1, "{stdout}");
        } else {
            assert!(
                stdout.contains("2 paths left in place: git check failed (app)"),
                "{stdout}"
            );
            assert_eq!(stdout.matches("git check failed").count(), 1, "{stdout}");
        }
    }
    assert!(project.join("dist").exists() && project.join("node_modules").exists());
}

#[test]
fn test_projects_dry_run_reports_nested_cargo_targets() {
    let root = temp_root();
    let outer = cargo_project(&root, "outer");
    let outer_target = old_artifact(&outer, "target");
    let nested = cargo_project(&outer, "nested");
    let nested_target = old_artifact(&nested, "target");

    let output = oxiclean()
        .args([
            "--projects-root",
            root.to_str().unwrap(),
            "--projects-min-age",
            "7",
            "--dry-run",
            "--verbose",
        ])
        .output()
        .unwrap();
    assert!(output.status.success());
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(stdout.contains("━━▶ Projects"));
    assert!(stdout.contains("outer/target"));
    assert!(stdout.contains("outer/nested/target"));
    assert!(stdout.contains("Would remove 2 artifacts"));
    assert!(outer_target.exists() && nested_target.exists());
}

#[test]
fn test_projects_recent_is_retained_and_quiet_hides_non_actions() {
    let root = temp_root();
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
}

#[test]
fn test_projects_json_report_contains_relative_candidates_and_status() {
    let root = temp_root();
    let project = cargo_project(&root, "app");
    old_artifact(&project, "target");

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
    assert!(
        json["projects"]["warnings"].as_array().unwrap().is_empty(),
        "{:?}",
        json["projects"]["warnings"].as_array().unwrap()
    );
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
}

#[test]
fn test_projects_new_families_filesystem_uncertainty_is_quiet_and_preserved() {
    if !permissions_enforced() {
        return;
    }

    let root = temp_root();
    let artifacts = new_family_artifacts(&root);
    let unreadable_descendants = artifacts
        .iter()
        .map(|artifact| {
            let descendant = artifact.join("unreadable");
            fs::create_dir(&descendant).unwrap();
            ModeGuard::set(&descendant, 0o000, 0o755)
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
    assert!(
        stdout.contains("3 paths left in place: unreadable (composer, gradle, terragrunt)"),
        "{stdout}"
    );
    assert!(!stdout.contains("OxiClean"));
    for artifact in &artifacts {
        assert!(artifact.exists(), "dry-run must preserve {artifact:?}");
    }

    drop(unreadable_descendants);
}

#[test]
fn test_projects_node_tracked_descendant_is_preserved() {
    let root = temp_root();
    let project = marker_project(&root, "app", "package.json");
    let node_modules = old_artifact(&project, "node_modules");
    fs::write(node_modules.join("tracked.js"), "tracked").unwrap();
    git(&root, &["init", "-q"]);
    git(&root, &["add", "app/node_modules/tracked.js"]);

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
}

/// Without `git` every candidate's tracked-files check fails, so each family's
/// artifact is skipped as `git_check_failed`, the scan is incomplete (exit 1),
/// and nothing is removed.
#[test]
fn test_projects_without_git_skip_every_artifact_family_and_exit_one() {
    let root = temp_root();
    let dotnet = marker_project(&root, "dotnet", "App.csproj");
    let mut artifacts = vec![
        old_dotnet_artifact(&dotnet, "bin", "App.dll"),
        old_dotnet_artifact(&dotnet, "obj", "project.assets.json"),
        old_artifact(
            &marker_project(&root, "python", "setup.cfg"),
            ".pytest_cache",
        ),
    ];
    artifacts.extend(new_family_artifacts(&root));
    let output = oxiclean()
        .env("PATH", "/definitely-no-project-tools")
        .arg("--projects-root")
        .arg(&root)
        .args(["--dry-run", "--json"])
        .output()
        .unwrap();

    assert_eq!(output.status.code(), Some(1));
    let json: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_json_report_shape(&json);
    assert_eq!(json["projects"]["status"], "incomplete");
    assert_eq!(json["operations"]["projects"], 0);
    assert_warning_shape(&json["projects"]["warnings"][0]);
    assert_eq!(
        json["projects"]["warnings"][0]["reason"],
        "git_check_failed"
    );
    let candidates = json["projects"]["candidates"].as_array().unwrap();
    assert_eq!(candidates.len(), artifacts.len(), "{candidates:?}");
    for artifact in &artifacts {
        let relative = artifact.strip_prefix(&root).unwrap().to_str().unwrap();
        let candidate = candidates
            .iter()
            .find(|candidate| candidate["path"] == relative)
            .unwrap_or_else(|| panic!("missing candidate {relative}"));
        assert_candidate_shape(candidate);
        assert_eq!(candidate["status"], "skipped", "{relative}");
        assert_eq!(candidate["reason"], "git_check_failed", "{relative}");
        assert!(candidate["age_days"].is_null(), "{relative}");
        assert!(artifact.exists(), "dry-run must preserve {relative}");
    }
}

#[test]
fn test_projects_root_that_does_not_exist_exits_two() {
    let root = temp_root();
    let missing = root.join("missing");
    let output = oxiclean()
        .arg("--projects-root")
        .arg(&missing)
        .arg("--dry-run")
        .output()
        .unwrap();
    assert_eq!(output.status.code(), Some(2));
    assert!(String::from_utf8_lossy(&output.stdout).contains("invalid projects root"));
}

#[test]
fn test_invalid_projects_roots_emit_full_json_report_without_running_other_operations() {
    let root = temp_root();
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
}

#[test]
fn test_projects_mixed_monorepo_ownership_order_and_aggregate_contract() {
    let root = temp_root();
    let mut removable = Vec::new();
    let mut record = |path: PathBuf| removable.push(path);

    let cargo = marker_project(&root, "a-cargo", "Cargo.toml");
    record(old_artifact(&cargo, "target"));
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
    record(old_artifact(&after, "target"));

    // Generated-shape evidence that belongs to another project stem fails the guard.
    let invalid = marker_project(&root, "i-invalid", "App.csproj");
    let guard_failures = [
        old_dotnet_artifact(&invalid, "bin", "Other.dll"),
        old_dotnet_artifact(&invalid, "obj", "App.fsproj.nuget.g.props"),
    ];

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
        "i-invalid/bin",
        "i-invalid/obj",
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
    assert!(
        json["projects"]["warnings"].as_array().unwrap().is_empty(),
        "{:?}",
        json["projects"]["warnings"].as_array().unwrap()
    );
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
        if ["f-meson/unowned/build", "i-invalid/bin", "i-invalid/obj"]
            .contains(&candidate["path"].as_str().unwrap())
        {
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
    assert!(meson_cxx.exists() && guard_failures.iter().all(|path| path.exists()));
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
        .args(["--projects-root", root.to_str().unwrap(), "--verbose"])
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
    assert!(meson_cxx.exists() && guard_failures.iter().all(|path| path.exists()));
    assert!(preserved.join("DerivedData").exists() && preserved.join("Pods").exists());
    assert!(whole_project.exists() && worktree.exists());
    for artifact in &unowned_artifacts {
        assert!(
            artifact.exists(),
            "normal run must preserve {}",
            artifact.display()
        );
    }
}

/// Every write to `/dev/full` fails, as one to a closed pipe or a full disk does.
fn stdout_that_fails() -> Stdio {
    Stdio::from(
        fs::OpenOptions::new()
            .write(true)
            .open("/dev/full")
            .unwrap(),
    )
}

#[test]
fn test_a_stdout_that_cannot_be_written_does_not_end_the_run() {
    let root = temp_root();
    let files = cache_and_trash_fixture(&root);
    let output = isolated_command(&root, &root.join("bin"), NO_ENVS)
        .args(["--cache", "--trash", "--yes"])
        .stdout(stdout_that_fails())
        .output()
        .unwrap();

    assert_eq!(output.status.code(), Some(0), "{output:?}");
    assert!(files.iter().all(|file| !file.exists()), "{output:?}");
}

#[test]
fn test_a_json_run_and_the_refusals_keep_their_exit_status_without_a_stdout() {
    let root = temp_root();
    for (args, status) in [
        (vec!["--cache", "--json", "--yes"], 0),
        (vec!["--doctor"], 0),
        (vec!["--doctor", "--json"], 0),
        (vec![], 1),
        (vec!["--update", "--json"], 2),
    ] {
        let output = isolated_command(&root, &root.join("bin"), NO_ENVS)
            .args(&args)
            .stdout(stdout_that_fails())
            .output()
            .unwrap();
        assert_eq!(output.status.code(), Some(status), "{args:?}: {output:?}");
    }
}

#[test]
fn test_a_refused_root_fails_even_a_dry_run_and_only_its_operation_is_blamed() {
    let root = temp_root();
    let home = root.join("home");
    let run = |args: &[&str]| {
        isolated_command(&root, &root.join("bin"), [("XDG_CACHE_HOME", &home)])
            .args(args)
            .output()
            .unwrap()
    };

    let output = run(&["--cache", "--trash", "--dry-run", "--json"]);
    assert_eq!(output.status.code(), Some(1), "{output:?}");
    let report: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(report["status"], "error", "{report}");
    let errors = report["errors"].as_array().unwrap();
    assert_eq!(errors.len(), 1, "{report}");
    assert_eq!(errors[0]["operation"], "cache", "{report}");

    let output = run(&["--trash", "--json"]);
    assert_eq!(output.status.code(), Some(0), "{output:?}");
    let report: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(report["status"], "ok", "{report}");
    assert_eq!(report["errors"], serde_json::json!([]), "{report}");

    let output = run(&["--json"]);
    assert_eq!(output.status.code(), Some(1), "{output:?}");
    let report: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(report["status"], "error", "{report}");
    assert_eq!(report["schema"], 1, "{report}");
}

/// A `uv` whose cache holds one unused file of 7 bytes and whose `cache clean`
/// runs `clean`.
fn fake_uv(root: &Path, clean: &str) -> (PathBuf, PathBuf) {
    let cache = root.join("home/.cache/uv");
    fs::create_dir_all(&cache).unwrap();
    fs::write(cache.join("entry"), b"fixture").unwrap();
    let bin = fake_tool(
        root,
        "uv",
        &format!(
            "#!/bin/sh\ncase \"$*\" in\n  'cache dir') printf '%s\\n' '{}' ;;\n  'cache clean') {clean} ;;\nesac\n",
            cache.display()
        ),
    );
    (bin, cache.join("entry"))
}

fn uv_clean(clean: &str, mode: &[&str]) -> std::process::Output {
    let root = temp_root();
    let (bin, _) = fake_uv(&root, clean);
    isolated_command(&root, &bin, NO_ENVS)
        .args(["--dev", "--deep", "--yes"])
        .args(mode)
        .output()
        .unwrap()
}

#[test]
fn test_a_failed_owner_command_is_named_explained_and_not_followed_by_freed() {
    // MSBuild-based tools report errors on stdout only.
    let clean = "echo 'disk on fire'; exit 2";
    let output = uv_clean(clean, &[]);
    assert_eq!(output.status.code(), Some(1), "{output:?}");
    let stdout = String::from_utf8_lossy(&output.stdout);
    for expected in [
        "Cleaning uv: uv cache clean",
        "uv: `uv cache clean` failed",
        "disk on fire",
    ] {
        assert!(stdout.contains(expected), "missing {expected}: {stdout}");
    }
    assert!(!stdout.contains("Freed"), "{stdout}");

    let output = uv_clean(clean, &["--json"]);
    assert_eq!(output.status.code(), Some(1), "{output:?}");
    let report: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(
        report["errors"],
        serde_json::json!([{"operation": "dev", "message": "uv: `uv cache clean` failed"}])
    );
}

#[test]
fn test_each_owner_cleaned_cache_gets_a_result_line() {
    // `$PATH` holds only the fake tools.
    let size = kb(1);
    for (clean, result, total) in [
        (
            "/bin/rm \"$HOME/.cache/uv/entry\"",
            format!("uv: {size}"),
            format!("Freed {size}"),
        ),
        (
            "echo chatter",
            "uv: nothing freed".to_string(),
            "Freed 0 B".to_string(),
        ),
    ] {
        let output = uv_clean(clean, &[]);
        assert_eq!(output.status.code(), Some(0), "{output:?}");
        let stdout = String::from_utf8_lossy(&output.stdout);
        assert!(stdout.contains(&result), "{stdout}");
        assert!(stdout.contains(&total), "{stdout}");
        assert!(!stdout.contains("chatter"), "{stdout}");
    }
}

#[test]
fn test_dotnet_first_run_setup_is_off_unless_the_caller_chose_otherwise() {
    let root = temp_root();
    let log = root.join("dotnet.log");
    let bin = fake_tool(
        &root,
        "dotnet",
        "#!/bin/sh\necho \"$DOTNET_NOLOGO $DOTNET_GENERATE_ASPNET_CERTIFICATE $DOTNET_CLI_TELEMETRY_OPTOUT\" >> \"$DOTNET_LOG\"\n",
    );

    let output = isolated_command(
        &root,
        &bin,
        [
            ("DOTNET_LOG", log.as_os_str()),
            ("DOTNET_CLI_TELEMETRY_OPTOUT", "0".as_ref()),
        ],
    )
    .args(["--dev", "--dry-run"])
    .output()
    .unwrap();

    assert!(output.status.success(), "{output:?}");
    let calls = fs::read_to_string(&log).unwrap();
    assert!(!calls.is_empty(), "nothing was run");
    assert!(calls.lines().all(|line| line == "1 false 0"), "{calls}");
}

#[test]
fn test_a_cache_that_cannot_be_removed_is_an_error_and_not_freed() {
    if !permissions_enforced() {
        return;
    }
    let root = temp_root();
    let cache = root.join("home/.cache");
    fs::create_dir_all(&cache).unwrap();
    fs::write(cache.join("data"), b"fixture").unwrap();
    make_old(&[&cache.join("data")]);
    // The directory being emptied keeps the mode its owner gave it.
    let _guard = ModeGuard::set(&cache, 0o500, 0o755);

    let output = isolated_command(&root, &root.join("bin"), NO_ENVS)
        .args(["--cache", "--yes"])
        .output()
        .unwrap();

    assert_eq!(output.status.code(), Some(1), "{output:?}");
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(
        stdout.contains("Could not remove 1 of 1 item(s)"),
        "{stdout}"
    );
    assert!(!stdout.contains("Freed 0 B"), "{stdout}");
}

#[test]
fn test_dev_keeps_deno_data_and_leaves_ccache_and_gems_to_deep() {
    let root = temp_root();
    let home = root.join("home");
    let deno = home.join(".cache/deno");
    let ccache = home.join(".cache/ccache");
    let gems = home.join(".gem");
    let log = root.join("tools.log");
    let downloaded = ["deps", "remote", "gen", "npm"].map(|dir| deno.join(dir).join("entry"));
    let stored = deno.join("location_data/kv.sqlite3");
    for file in downloaded.iter().chain([&stored, &ccache.join("object")]) {
        fs::create_dir_all(file.parent().unwrap()).unwrap();
        fs::write(file, b"fixture").unwrap();
    }
    fs::create_dir_all(&gems).unwrap();
    fake_tool(
        &root,
        "ccache",
        &format!(
            "#!/bin/sh\nif [ \"$1\" = --show-config ]; then echo '(default) cache_dir = {}'; else echo \"ccache $*\" >> \"$LOG\"; fi\n",
            ccache.display()
        ),
    );
    let bin = fake_tool(
        &root,
        "gem",
        &format!(
            "#!/bin/sh\nif [ \"$1\" = env ]; then echo '{}'; else echo \"gem $*\" >> \"$LOG\"; fi\n",
            gems.display()
        ),
    );
    let run = |args: &[&str]| {
        let output = isolated_command(&root, &bin, [("LOG", &log)])
            .args(args)
            .output()
            .unwrap();
        assert!(output.status.success(), "{output:?}");
    };

    run(&["--dev", "--yes"]);
    assert!(downloaded.iter().all(|file| !file.exists()));
    assert!(stored.exists());
    assert!(!log.exists(), "ccache or gem ran without --deep");

    run(&["--dev", "--deep", "--yes"]);
    assert!(stored.exists());
    assert_eq!(
        fs::read_to_string(&log).unwrap(),
        "ccache -C\ngem cleanup\n"
    );
}

#[test]
fn test_a_deno_dir_naming_the_home_directory_is_left_alone() {
    let root = temp_root();
    let home = root.join("home");
    let project = home.join("npm/notes");
    fs::create_dir_all(project.parent().unwrap()).unwrap();
    fs::write(&project, b"not a cache").unwrap();

    let output = isolated_command(&root, &root.join("bin"), [("DENO_DIR", &home)])
        .args(["--dev", "--yes"])
        .output()
        .unwrap();

    assert!(output.status.success(), "{output:?}");
    assert!(project.exists());
}

/// An old, unprotected entry in a cache that `XDG_CACHE_HOME` moved.
fn moved_cache(root: &Path) -> (PathBuf, PathBuf) {
    let cache = root.join("moved-cache");
    let entry = cache.join("stale");
    fs::create_dir_all(&cache).unwrap();
    fs::write(&entry, b"cached").unwrap();
    make_old(&[&entry]);
    (cache, entry)
}

fn run_cache(root: &Path, cache: &Path, args: &[&str], answer: &str) -> std::process::Output {
    let mut child = isolated_command(root, &root.join("bin"), [("XDG_CACHE_HOME", cache)])
        .arg("--cache")
        .args(args)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    child
        .stdin
        .take()
        .unwrap()
        .write_all(answer.as_bytes())
        .unwrap();
    child.wait_with_output().unwrap()
}

#[test]
fn test_a_moved_cache_is_cleaned_only_after_a_yes() {
    for (args, answer, cleaned, status) in [
        (&[][..], "", false, 0),
        (&[][..], "n\n", false, 0),
        (&[][..], "y\n", true, 0),
        (&["--yes"][..], "", true, 0),
        (&["--json"][..], "y\n", false, 1),
        (&["--json", "--yes"][..], "", true, 0),
        (&["--dry-run"][..], "", false, 0),
    ] {
        let root = temp_root();
        let (cache, entry) = moved_cache(&root);
        let output = run_cache(&root, &cache, args, answer);

        assert_eq!(output.status.code(), Some(status), "{args:?}: {output:?}");
        assert_eq!(!entry.exists(), cleaned, "{args:?} {answer:?}: {output:?}");
    }
}

#[test]
fn test_cache_refuses_settings_and_state_directories() {
    let root = temp_root();
    let config = root.join("home/.config");
    let state = root.join("state");
    for dir in [&config, &state] {
        fs::create_dir_all(dir).unwrap();
        let entry = dir.join("keep");
        fs::write(&entry, b"settings").unwrap();
        make_old(&[&entry]);

        let output = isolated_command(&root, &root.join("bin"), [("XDG_CACHE_HOME", dir)])
            .env("XDG_STATE_HOME", &state)
            .args(["--cache", "--yes"])
            .output()
            .unwrap();

        assert_eq!(output.status.code(), Some(1), "{output:?}");
        assert!(entry.exists(), "{} was emptied", dir.display());
    }
}

/// Runs `--cache` in a mount namespace of its own with `$HOME/outside` bind
/// mounted inside the cache. A bind mount is the same file system on both sides,
/// so only the list of mounts shows it.
#[test]
#[expect(clippy::print_stderr, reason = "says why a test was skipped")]
fn test_cache_keeps_what_is_mounted_inside_it() {
    let root = temp_root();
    let home = fs::canonicalize(&root).unwrap().join("home");
    let tree = home.join(".cache/tool");
    let mounted = tree.join("mnt");
    let outside = home.join("outside");
    fs::create_dir_all(&mounted).unwrap();
    fs::create_dir_all(&outside).unwrap();
    let in_namespace = |script: &str| {
        let mut command = Command::new("unshare");
        command
            .args(["-Urm", "/bin/sh", "-c", script, "sh"])
            .args([&outside, &mounted])
            .env_clear()
            .env("HOME", &home)
            .env("PATH", "/usr/bin:/bin");
        command
    };
    if !in_namespace("mount --bind \"$1\" \"$2\"")
        .status()
        .is_ok_and(|status| status.success())
    {
        eprintln!("skipped: this user cannot mount in a namespace of its own");
        return;
    }
    let own = tree.join("own");
    let theirs = outside.join("theirs");
    fs::write(&own, b"cached").unwrap();
    fs::write(&theirs, b"not a cache").unwrap();
    make_old(&[&own, &theirs, &mounted, &outside, &tree]);

    let output = in_namespace("mount --bind \"$1\" \"$2\" && PATH=\"$4\" exec \"$3\" --cache")
        .arg(env!("CARGO_BIN_EXE_oxiclean"))
        .arg(home.join("bin"))
        .output()
        .unwrap();

    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(output.status.success(), "{output:?}");
    assert!(
        stdout.contains("another file system is mounted there"),
        "{stdout}"
    );
    assert!(theirs.exists(), "what was mounted in the cache was emptied");
    assert!(!own.exists(), "{stdout}");
}

#[test]
fn test_cache_and_trash_are_emptied_of_read_only_trees_or_the_run_fails() {
    if !permissions_enforced() {
        return;
    }
    let root = temp_root();
    let home = root.join("home");
    let cache = home.join(".cache");
    let trash = home.join(".local/share/Trash/files");
    let run = || {
        isolated_command(&root, &root.join("bin"), NO_ENVS)
            .args(["--cache", "--trash", "--yes", "--json"])
            .output()
            .unwrap()
    };
    let read_only_tree = |parent: &Path| {
        let dir = parent.join("tree/vendor");
        fs::create_dir_all(&dir).unwrap();
        fs::write(dir.join("source"), b"source").unwrap();
        make_old(&[&dir.join("source"), &dir, &parent.join("tree")]);
        for dir in [&dir, &parent.join("tree")] {
            fs::set_permissions(dir, fs::Permissions::from_mode(0o555)).unwrap();
        }
    };

    read_only_tree(&cache);
    read_only_tree(&trash);
    let output = run();
    assert_eq!(output.status.code(), Some(0), "{output:?}");
    assert!(!cache.join("tree").exists() && !trash.join("tree").exists());

    read_only_tree(&cache);
    let locked = ModeGuard::set(&cache, 0o555, 0o755);
    let output = run();
    drop(locked);
    assert_eq!(output.status.code(), Some(1), "{output:?}");
    let report: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
    assert!(
        report["errors"][0]["message"]
            .as_str()
            .unwrap()
            .starts_with("Could not remove 1 of 1 item(s)"),
        "{report}"
    );
}

const MOZILLA: [&str; 2] = ["mozilla/firefox/cache2/entry", "mozilla/extensions/x"];
const CHROMIUM: &str = "chromium/Default/Cache/data_0";
const THUMBNAILS: &str = "thumbnails/large/a.png";
const MODEL: &str = "huggingface/hub/model.bin";

/// A HOME whose cache entries have long been idle, and a document.
fn home_with_cache() -> Root {
    let root = temp_root();
    for rel in MOZILLA.iter().chain(&[CHROMIUM, THUMBNAILS, MODEL]) {
        let file = root.join("home/.cache").join(rel);
        fs::create_dir_all(file.parent().unwrap()).unwrap();
        fs::write(&file, b"fixture").unwrap();
        let cache = root.join("home/.cache");
        let idle: Vec<&Path> = file.ancestors().take_while(|path| *path != cache).collect();
        make_old(&idle);
    }
    fs::create_dir_all(root.join("home/Documents")).unwrap();
    fs::write(root.join("home/Documents/thesis.txt"), b"fixture").unwrap();
    root
}

/// The fixture files that are still there, named as in the constants above.
fn remaining(root: &Path) -> Vec<&'static str> {
    MOZILLA
        .into_iter()
        .chain([CHROMIUM, THUMBNAILS, MODEL])
        .filter(|rel| root.join("home/.cache").join(rel).exists())
        .collect()
}

fn keep_run(root: &Path, args: &[&str], list: Option<&OsStr>) -> std::process::Output {
    isolated_command(
        root,
        &root.join("bin"),
        list.map(|list| ("OXICLEAN_KEEP", list)),
    )
    .args(args)
    .output()
    .unwrap()
}

fn said(output: &std::process::Output) -> String {
    String::from_utf8_lossy(&output.stdout).into_owned()
}

#[test]
fn test_keep_flag_and_variable_add_up_and_are_said() {
    let root = home_with_cache();
    let out = keep_run(
        &root,
        &["--cache", "--yes", "--keep", "mozilla"],
        Some(OsStr::new("chromium:huggingface:nowhere")),
    );
    assert!(out.status.success(), "{out:?}");
    assert_eq!(remaining(&root), [MOZILLA[0], MOZILLA[1], CHROMIUM, MODEL]);
    let said = said(&out);
    assert!(said.contains("Kept because of --keep: mozilla\n"), "{said}");
    // Neither what is spared anyway nor what is not there is put down to the list.
    assert!(
        said.contains("Kept because of OXICLEAN_KEEP: chromium\n"),
        "{said}"
    );
}

#[test]
fn test_keep_path_keeps_the_whole_entry_it_lies_in() {
    let root = home_with_cache();
    let full = root.join("home/.cache/chromium/Default");
    let list = format!("~/.cache/mozilla/firefox:{}", full.display());
    let out = keep_run(&root, &["--cache", "--yes"], Some(OsStr::new(&list)));
    assert!(out.status.success(), "{out:?}");
    assert_eq!(remaining(&root), [MOZILLA[0], MOZILLA[1], CHROMIUM, MODEL]);
}

#[test]
fn test_keeping_the_cache_directory_itself_cleans_nothing() {
    let root = home_with_cache();
    let out = keep_run(&root, &["--cache", "--yes", "--keep", "~/.cache/"], None);
    assert!(out.status.success(), "{out:?}");
    assert_eq!(remaining(&root).len(), 5);
    assert!(
        said(&out).contains("Nothing cleaned: --keep names the cache directory itself"),
        "{out:?}"
    );
}

#[test]
fn test_keep_entry_that_cannot_be_used_stops_the_run() {
    let root = home_with_cache();
    for (args, list, message) in [
        (
            &["--cache", "--yes", "--keep", "mozilla:../Documents"][..],
            None,
            "--keep: '../Documents' has .. in it",
        ),
        (
            &["--cache", "--yes"],
            Some(OsStr::new("mozilla:~bob/x")),
            "OXICLEAN_KEEP: '~bob/x' ",
        ),
        (
            &["--cache", "--yes"],
            Some(OsStr::from_bytes(b"mozilla:\xff")),
            "OXICLEAN_KEEP is not valid UTF-8",
        ),
        (
            &["--trash", "--yes", "--keep", "mozilla"],
            None,
            "--keep only works when the cache is cleaned",
        ),
    ] {
        let out = keep_run(&root, args, list);
        assert_eq!(out.status.code(), Some(2), "{out:?}");
        assert!(said(&out).contains(message), "{message}: {out:?}");
        assert_eq!(remaining(&root).len(), 5, "{args:?}");
    }

    let out = keep_run(&root, &["--cache", "--json", "--keep", "../x"], None);
    assert_eq!(out.status.code(), Some(2), "{out:?}");
    let doc: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(doc["status"], "error", "{doc}");
    let error = doc["error"].as_str().unwrap();
    assert!(error.starts_with("--keep: '../x' "), "{error}");
}

/// The operations of `--all` that look at the host system.
const SYSTEM_OPERATIONS: &str = "packages,orphans,aur,flatpak,snap,journal,coredumps,tmp";

fn skip_run(root: &Path, args: &[&str], list: &str) -> std::process::Output {
    isolated_command(root, &root.join("bin"), [("OXICLEAN_SKIP", list)])
        .args(args)
        .output()
        .unwrap()
}

#[test]
fn test_skip_variable_leaves_operations_out_of_all_and_says_so() {
    let root = temp_root();
    let [cache_file, trash_file] = cache_and_trash_fixture(&root);
    let list = format!("{SYSTEM_OPERATIONS},uv");
    let out = skip_run(&root, &["--all", "--yes", "--skip", "cache"], &list);
    assert!(out.status.success(), "{out:?}");
    assert!(cache_file.exists() && !trash_file.exists());
    let line = format!(
        "Skipping: {} (OXICLEAN_SKIP)\n",
        SYSTEM_OPERATIONS.replace(',', ", ")
    );
    assert!(said(&out).contains(&line), "{out:?}");

    let quiet = skip_run(&root, &["--all", "--dry-run", "--quiet"], &list);
    assert!(!said(&quiet).contains("Skipping:"), "{quiet:?}");
}

#[test]
fn test_leaving_everything_out_of_all_leaves_nothing_to_do() {
    let root = temp_root();
    let list = format!("{SYSTEM_OPERATIONS},cache,trash");
    let why = "everything that --all selects is left out by --skip or OXICLEAN_SKIP";
    let out = skip_run(&root, &["--all", "--dry-run"], &list);
    assert_eq!(out.status.code(), Some(1), "{out:?}");
    assert!(
        said(&out).contains(&format!("Nothing left to do: {why}.")),
        "{out:?}"
    );

    let out = skip_run(&root, &["--all", "--dry-run", "--json"], &list);
    assert_eq!(out.status.code(), Some(1), "{out:?}");
    let doc: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(doc["error"], format!("nothing left to do: {why}"));
}

#[test]
fn test_an_unknown_skip_name_stops_the_run() {
    let root = temp_root();
    let [cache_file, trash_file] = cache_and_trash_fixture(&root);
    let out = skip_run(&root, &["--all", "--dry-run", "--json"], "aur,pacakges");
    assert_eq!(out.status.code(), Some(2), "{out:?}");
    let doc: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
    let error = doc["error"].as_str().unwrap();
    assert!(
        error.starts_with("OXICLEAN_SKIP: unknown name 'pacakges'. "),
        "{error}"
    );
    assert!(cache_file.exists() && trash_file.exists());
}

#[test]
fn test_a_dev_tool_that_is_left_out_is_neither_started_nor_cleaned() {
    let root = temp_root();
    fake_tool(
        &root,
        "uv",
        "#!/bin/sh\necho \"$*\" >> \"$HOME/uv-calls\"\nprintf '%s\\n' \"$HOME/.cache/uv\"\n",
    );
    let uv = root.join("home/.cache/uv/entry");
    let cargo = root.join("home/.cargo/registry/cache/index/foo.crate");
    let yarn = root.join("home/.yarn/berry/cache/entry");
    for file in [&uv, &cargo, &yarn] {
        fs::create_dir_all(file.parent().unwrap()).unwrap();
        fs::write(file, b"fixture").unwrap();
    }

    let out = skip_run(
        &root,
        &["--dev", "--yes", "--deep", "--skip", "uv"],
        "cargo",
    );
    assert!(out.status.success(), "{out:?}");
    assert!(uv.exists() && cargo.exists(), "{out:?}");
    assert!(!yarn.exists(), "{out:?}");
    assert!(!root.join("home/uv-calls").exists(), "uv was started");
}

#[test]
fn test_cache_points_at_dev_only_when_that_would_clean_something() {
    const HINT: &str = "Some dev-tool caches skipped";
    let root = temp_root();
    let uv = root.join("home/.cache/uv/archive/a");
    fs::create_dir_all(uv.parent().unwrap()).unwrap();
    fs::write(&uv, b"fixture").unwrap();
    let all = format!("{SYSTEM_OPERATIONS},trash");

    for (args, list, hinted) in [
        // `--cache` alone does not read the variable.
        (&["--cache"][..], "uv", true),
        (&["--cache", "--dev"], "", false),
        (&["--all"], &*format!("{all},pip"), true),
        (&["--all"], &*format!("{all},uv"), false),
    ] {
        let out = skip_run(&root, &[args, &["--dry-run"]].concat(), list);
        assert!(out.status.success(), "{out:?}");
        assert_eq!(said(&out).contains(HINT), hinted, "{args:?} {list}");
    }
}

/// The value of the row `label` in the doctor's text.
fn doctor_row<'a>(said: &'a str, label: &str) -> Option<&'a str> {
    said.lines()
        .find_map(|line| line.strip_prefix(&format!("  {label:<15} ")))
}

/// A run of `--doctor` that succeeds, with the `bin` of the home on `PATH`.
fn doctor(root: &Path, args: &[&str], envs: &[(&str, &OsStr)]) -> String {
    let output = isolated_command(root, &root.join("home/bin"), envs.iter().copied())
        .arg("--doctor")
        .args(args)
        .output()
        .unwrap();
    assert!(output.status.success(), "{output:?}");
    said(&output)
}

#[test]
fn test_the_doctor_describes_the_machine_and_changes_and_starts_nothing() {
    let root = home_with_cache();
    let log = root.join("started");
    let script = format!("#!/bin/sh\necho \"$0 $*\" >> '{}'\n", log.display());
    for name in [
        "doas", "snap", "flatpak", "docker", "git", "npm", "yarn", "pnpm", "go",
    ] {
        write_executable(&root.join("home/bin").join(name), &script);
    }

    let out = doctor(&root, &[], &[]);
    for part in [
        "\nSystem\n",
        "\nRun\n",
        "\nTools\n",
        "\nPlaces\n",
        "\nEnvironment\n",
    ] {
        assert!(out.contains(part), "no {part:?} in\n{out}");
    }
    assert!(out.starts_with("OxiClean "), "{out}");
    assert_eq!(doctor_row(&out, "Home"), Some("usable"), "{out}");
    assert_eq!(doctor_row(&out, "Cache"), Some("ok: ~/.cache"), "{out}");
    assert_eq!(doctor_row(&out, "docker"), Some("~/bin/docker"), "{out}");
    let variables = if rustix::process::geteuid().is_root() {
        "nothing removed"
    } else {
        "as you have them"
    };
    assert_eq!(doctor_row(&out, "Variables"), Some(variables), "{out}");
    assert!(!out.contains(root.to_str().unwrap()), "{out}");

    // A tool of the person's own is never shown as where privileged commands
    // look: it is the system's, or it is marked as found through PATH only.
    for name in ["doas", "snap", "flatpak"] {
        let found = doctor_row(&out, name).unwrap();
        let marked =
            format!("~/bin/{name} (only on your PATH, which privileged commands do not search)");
        assert!(found.starts_with('/') || found == marked, "{name}: {found}");
    }
    assert!(!log.exists(), "{:?}", fs::read_to_string(&log));
    assert_eq!(remaining(&root).len(), 5);
}

#[test]
fn test_the_doctor_json_is_one_document() {
    let root = home_with_cache();
    let out = doctor(&root, &["--json"], &[]);
    assert_eq!(out.trim_end().lines().count(), 1, "{out}");
    assert!(!out.contains('\u{1b}'), "{out}");
    assert!(!out.contains(root.to_str().unwrap()), "{out}");

    let doc: serde_json::Value = serde_json::from_str(&out).unwrap();
    assert_eq!(doc["schema"], 1);
    assert_eq!(doc["status"], "ok");
    assert_eq!(doc["errors"], serde_json::json!([]));
    assert_eq!(doc["version"], env!("CARGO_PKG_VERSION"));
    assert!(doc["system"]["distro"].is_string(), "{out}");
    assert!(doc["run"]["privilege"].is_string(), "{out}");
    assert!(
        doc["tools"].as_array().is_some_and(|t| !t.is_empty()),
        "{out}"
    );
    assert_eq!(doc["places"]["home"], "usable", "{out}");
    assert_eq!(
        doc["places"]["cache"],
        serde_json::json!({"state": "ok", "detail": "~/.cache"})
    );
}

#[test]
fn test_the_doctor_is_a_mode_of_its_own() {
    let root = home_with_cache();
    for args in [
        &["--all"][..],
        &["--full"],
        &["--cache"],
        &["--dev"],
        &["--update"],
        &["--yes"],
        &["--dry-run"],
        &["--skip", "cache"],
        &["--keep", "mozilla"],
    ] {
        let output = isolated_command(&root, &root.join("bin"), NO_ENVS)
            .arg("--doctor")
            .args(args)
            .output()
            .unwrap();
        assert_eq!(output.status.code(), Some(2), "{args:?}: {output:?}");
        assert!(output.stdout.is_empty(), "{args:?}: {output:?}");
    }
    assert_eq!(remaining(&root).len(), 5);
}

#[test]
fn test_the_doctor_says_when_the_cache_is_refused_and_still_hides_the_home() {
    let root = home_with_cache();
    let home = root.join("home");
    let out = doctor(&root, &[], &[("XDG_CACHE_HOME", home.as_os_str())]);
    assert_eq!(
        doctor_row(&out, "Cache"),
        Some("refused: XDG_CACHE_HOME=~: your home directory, or one above it"),
        "{out}"
    );
    assert!(!out.contains(home.to_str().unwrap()), "{out}");
}

#[test]
fn test_the_doctor_hides_the_home_under_the_name_of_the_program_and_the_one_of_home() {
    // The program is found at its real path, and `$HOME` may lead there through
    // a link. Both are the home directory, and neither is written out.
    let root = temp_root();
    let home = fs::canonicalize(&*root).unwrap().join("home");
    let program = home.join("bin/oxiclean");
    fs::create_dir_all(program.parent().unwrap()).unwrap();
    // A child copies it: a file open for writing here can be inherited by a
    // child another test is starting, which then fails to run it.
    let copied = Command::new("cp")
        .arg(env!("CARGO_BIN_EXE_oxiclean"))
        .arg(&program)
        .status()
        .unwrap();
    assert!(copied.success());
    let linked = root.join("linked-home");
    std::os::unix::fs::symlink(&home, &linked).unwrap();

    for args in [&["--doctor"][..], &["--doctor", "--json"]] {
        let output = Command::new(&program)
            .env_clear()
            .env("HOME", &linked)
            .env("PATH", root.join("bin"))
            .args(args)
            .output()
            .unwrap();
        assert!(output.status.success(), "{output:?}");
        let out = said(&output);
        for spelling in [&home, &linked] {
            assert!(!out.contains(spelling.to_str().unwrap()), "{out}");
        }
        assert!(out.contains("~/bin/oxiclean"), "{out}");
    }
}

#[test]
fn test_the_doctor_names_the_variables_that_move_a_cache_and_not_what_they_hold() {
    let root = temp_root();
    let out = doctor(
        &root,
        &[],
        &[
            ("UV_CACHE_DIR", OsStr::new("/private/elsewhere")),
            ("PIP_CACHE_DIR", OsStr::new("/other/secret")),
            ("GOPATH", OsStr::new("")),
        ],
    );
    assert_eq!(
        doctor_row(&out, "Moved caches"),
        Some("set: PIP_CACHE_DIR, UV_CACHE_DIR"),
        "{out}"
    );
    for kept_back in ["private", "elsewhere", "secret"] {
        assert!(!out.contains(kept_back), "{kept_back} in\n{out}");
    }
}

#[test]
fn test_the_doctor_lists_the_keep_and_skip_lists_without_stopping_at_a_mistake() {
    let root = home_with_cache();
    let envs = [
        ("OXICLEAN_KEEP", OsStr::new("mozilla:../x")),
        ("OXICLEAN_SKIP", OsStr::new("uv,pacakges")),
    ];
    let out = doctor(&root, &[], &envs);
    for line in [
        "mozilla: kept",
        "uv: left out of --dev",
        "pacakges: not the name of an operation or of a --dev tool",
    ] {
        assert!(out.contains(line), "no {line:?} in\n{out}");
    }
    assert!(out.contains("  ../x: has .. in it"), "{out}");

    let doc: serde_json::Value = serde_json::from_str(&doctor(&root, &["--json"], &envs)).unwrap();
    assert_eq!(doc["places"]["keep"][0]["status"], "not_understood");
    assert_eq!(doc["places"]["keep"][1]["status"], "kept");
    assert_eq!(doc["places"]["skip"][0]["status"], "dev_tool");
    assert_eq!(doc["places"]["skip"][1]["status"], "not_understood");
}
