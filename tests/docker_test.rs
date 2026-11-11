use std::fs;
use std::io::Write;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

static NEXT_TEMP: AtomicU64 = AtomicU64::new(0);

fn temp_root(label: &str) -> PathBuf {
    let id = NEXT_TEMP.fetch_add(1, Ordering::Relaxed);
    let stamp = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let root = std::env::temp_dir().join(format!("oxiclean_docker_{label}_{stamp}_{id}"));
    fs::create_dir_all(&root).unwrap();
    root
}

fn fake_docker(root: &Path) -> PathBuf {
    let bin = root.join("bin");
    fs::create_dir_all(&bin).unwrap();
    let docker = bin.join("docker");
    fs::write(
        &docker,
        r#"#!/bin/sh
printf '%s\n' "$*" >> "$DOCKER_LOG"
case "$*" in
  "context show")
    [ "${FAKE_DOCKER_FAIL:-}" = probe ] && exit 7
    printf '%s\n' "${FAKE_DOCKER_CONTEXT:-local}"
    ;;
  "context inspect "*) printf '%s\n' "${FAKE_DOCKER_HOST:-unix:///var/run/docker.sock}" ;;
  *" system df --format "*)
    [ "${FAKE_DOCKER_FAIL:-}" = preview ] && exit 8
    printf 'Images\t1.2GB (50%%)\nBuild Cache\t512.5kB\n'
    ;;
  *" system prune -f"|*" system prune -a -f") printf 'Total reclaimed space: 1.2GB\n' ;;
  *" volume prune -a -f") printf 'Total reclaimed space: 512.5kB\n' ;;
  *) exit 9 ;;
esac
"#,
    )
    .unwrap();
    fs::set_permissions(&docker, fs::Permissions::from_mode(0o755)).unwrap();
    bin
}

fn docker_command(root: &Path, path: &Path) -> Command {
    let mut command = Command::new(env!("CARGO_BIN_EXE_oxiclean"));
    command
        .env_clear()
        .env("HOME", root.join("home"))
        .env("PATH", path)
        .env("DOCKER_LOG", root.join("docker.log"));
    command
}

fn log_lines(root: &Path) -> Vec<String> {
    fs::read_to_string(root.join("docker.log"))
        .unwrap_or_default()
        .lines()
        .map(str::to_string)
        .collect()
}

#[test]
fn docker_dry_run_only_resolves_and_previews_and_json_is_single_object() {
    let root = temp_root("dry_run");
    let bin = fake_docker(&root);
    let output = docker_command(&root, &bin)
        .args(["--docker", "--dry-run", "--json"])
        .output()
        .unwrap();

    assert!(output.status.success(), "{output:?}");
    assert!(output.stderr.is_empty(), "{output:?}");
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert_eq!(stdout.trim().lines().count(), 1, "{stdout}");
    let report: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(report["operations"], serde_json::json!({"docker": 0}));
    assert_eq!(
        log_lines(&root),
        [
            "context show",
            "context inspect local --format {{.Endpoints.docker.Host}}",
            "--context local system df --format {{.Type}}\t{{.Reclaimable}}",
        ]
    );
    fs::remove_dir_all(root).unwrap();
}

#[test]
fn docker_runs_only_the_two_pinned_prunes_and_accounts_local_bytes() {
    let root = temp_root("local_prune");
    let bin = fake_docker(&root);
    let output = docker_command(&root, &bin)
        .args(["--docker", "--yes", "--json"])
        .output()
        .unwrap();

    assert!(output.status.success(), "{output:?}");
    let report: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(report["operations"]["docker"], 1_200_512_500_u64);
    assert_eq!(report["total_freed_bytes"], 1_200_512_500_u64);
    let log = log_lines(&root);
    assert_eq!(
        &log[3..],
        [
            "--context local system prune -f",
            "--context local volume prune -a -f",
        ]
    );
    assert_eq!(log.len(), 5, "unexpected Docker invocation: {log:?}");
    fs::remove_dir_all(root).unwrap();
}

#[test]
fn deep_docker_prunes_every_unused_image() {
    let root = temp_root("deep_prune");
    let bin = fake_docker(&root);
    let output = docker_command(&root, &bin)
        .args(["--docker", "--deep", "--yes", "--json"])
        .output()
        .unwrap();

    assert!(output.status.success(), "{output:?}");
    let log = log_lines(&root);
    assert_eq!(
        &log[3..],
        [
            "--context local system prune -a -f",
            "--context local volume prune -a -f",
        ]
    );
    fs::remove_dir_all(root).unwrap();
}

#[test]
fn implicit_remote_is_skipped_but_explicit_context_runs_without_local_credit() {
    for (label, explicit, expected_len) in [("implicit", false, 2), ("explicit", true, 5)] {
        let root = temp_root(label);
        let bin = fake_docker(&root);
        let mut command = docker_command(&root, &bin);
        command
            .env("FAKE_DOCKER_CONTEXT", "remote")
            .env("FAKE_DOCKER_HOST", "tcp://docker.example:2376")
            .args(["--docker", "--yes", "--json"]);
        if explicit {
            command.env("DOCKER_CONTEXT", "remote");
        }
        let output = command.output().unwrap();

        assert!(output.status.success(), "{label}: {output:?}");
        let report: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
        assert_eq!(report["operations"]["docker"], 0, "{label}");
        let log = log_lines(&root);
        assert_eq!(log.len(), expected_len, "{label}");
        if explicit {
            assert_eq!(
                &log[2..],
                [
                    "--context remote system df --format {{.Type}}\t{{.Reclaimable}}",
                    "--context remote system prune -f",
                    "--context remote volume prune -a -f",
                ]
            );
        }
        fs::remove_dir_all(root).unwrap();
    }
}

#[test]
fn docker_host_overrides_context_and_pins_every_targeted_command() {
    let root = temp_root("host_precedence");
    let bin = fake_docker(&root);
    let output = docker_command(&root, &bin)
        .env("DOCKER_CONTEXT", "ignored-context")
        .env("DOCKER_HOST", "tcp://host.example:2376")
        .args(["--docker", "--yes", "--json"])
        .output()
        .unwrap();

    assert!(output.status.success(), "{output:?}");
    let report: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(report["operations"]["docker"], 0);
    assert_eq!(
        log_lines(&root),
        [
            "--host tcp://host.example:2376 system df --format {{.Type}}\t{{.Reclaimable}}",
            "--host tcp://host.example:2376 system prune -f",
            "--host tcp://host.example:2376 volume prune -a -f",
        ]
    );
    fs::remove_dir_all(root).unwrap();
}

#[test]
fn missing_docker_and_failed_probe_or_preview_are_safe_no_ops() {
    let missing_root = temp_root("missing");
    let empty_bin = missing_root.join("empty-bin");
    fs::create_dir_all(&empty_bin).unwrap();
    let output = docker_command(&missing_root, &empty_bin)
        .args(["--docker", "--yes", "--json"])
        .output()
        .unwrap();
    assert!(output.status.success(), "{output:?}");
    let report: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(report["operations"]["docker"], 0);
    assert!(!missing_root.join("docker.log").exists());
    fs::remove_dir_all(missing_root).unwrap();

    for (failure, expected_calls) in [("probe", 1), ("preview", 3)] {
        let root = temp_root(failure);
        let bin = fake_docker(&root);
        let output = docker_command(&root, &bin)
            .env("FAKE_DOCKER_FAIL", failure)
            .args(["--docker", "--yes", "--json"])
            .output()
            .unwrap();
        assert!(output.status.success(), "{failure}: {output:?}");
        let report: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
        assert_eq!(report["operations"]["docker"], 0, "{failure}");
        assert_eq!(log_lines(&root).len(), expected_calls, "{failure}");
        fs::remove_dir_all(root).unwrap();
    }
}

#[test]
fn declined_docker_cleanup_never_prunes() {
    let root = temp_root("decline");
    let bin = fake_docker(&root);
    let mut child = docker_command(&root, &bin)
        .arg("--docker")
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .spawn()
        .unwrap();
    child.stdin.take().unwrap().write_all(b"n\n").unwrap();
    let status = child.wait().unwrap();

    assert!(status.success());
    assert_eq!(log_lines(&root).len(), 3);
    fs::remove_dir_all(root).unwrap();
}

#[test]
fn docker_json_without_yes_never_prunes() {
    let root = temp_root("json_declined");
    let bin = fake_docker(&root);
    let output = docker_command(&root, &bin)
        .args(["--docker", "--json"])
        .output()
        .unwrap();
    assert!(output.status.success());
    let report: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(report["operations"]["docker"], 0);
    assert_eq!(log_lines(&root).len(), 3);
    fs::remove_dir_all(root).unwrap();
}
