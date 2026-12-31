#![expect(
    clippy::unwrap_used,
    reason = "a test reports a broken expectation by panicking"
)]

#[expect(dead_code)] // each test crate uses a subset
mod common;

use common::*;
use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

fn fake_docker(root: &Path) -> PathBuf {
    fake_tool(
        root,
        "docker",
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
  *" system prune -f"|*" system prune -a -f")
    [ "${FAKE_DOCKER_FAIL:-}" = prune ] && exit 6
    printf 'Total reclaimed space: 1.2GB\n'
    ;;
  *" image prune -a -f --filter until=720h") printf 'Total reclaimed space: 300MB\n' ;;
  *" volume prune -a -f") printf 'Total reclaimed space: 512.5kB\n' ;;
  *) exit 9 ;;
esac
"#,
    )
}

fn docker_command(root: &Path, path: &Path) -> Command {
    isolated_command(root, path, [("DOCKER_LOG", root.join("docker.log"))])
}

fn log_lines(root: &Path) -> Vec<String> {
    fs::read_to_string(root.join("docker.log"))
        .unwrap_or_default()
        .lines()
        .map(str::to_string)
        .collect()
}

/// The destructive invocations; context-resolution and preview probes are
/// not part of what these tests pin.
fn prune_lines(root: &Path) -> Vec<String> {
    log_lines(root)
        .into_iter()
        .filter(|line| line.contains(" prune "))
        .collect()
}

#[test]
fn docker_dry_run_only_resolves_and_previews_and_json_is_single_object() {
    let root = temp_root();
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
    assert!(prune_lines(&root).is_empty(), "{:?}", log_lines(&root));
    assert!(
        log_lines(&root)
            .iter()
            .any(|line| line.contains(" system df ")),
        "the preview was not requested"
    );
}

#[test]
fn docker_runs_only_the_pinned_prunes_and_accounts_local_bytes() {
    let root = temp_root();
    let bin = fake_docker(&root);
    let output = docker_command(&root, &bin)
        .args(["--docker", "--yes", "--json"])
        .output()
        .unwrap();

    assert!(output.status.success(), "{output:?}");
    let report: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(report["operations"]["docker"], 1_500_512_500_u64);
    assert_eq!(report["total_freed_bytes"], 1_500_512_500_u64);
    assert_eq!(
        prune_lines(&root),
        [
            "--context local system prune -f",
            "--context local image prune -a -f --filter until=720h",
            "--context local volume prune -a -f",
        ]
    );
}

#[test]
fn deep_docker_prunes_every_unused_image() {
    let root = temp_root();
    let bin = fake_docker(&root);
    let output = docker_command(&root, &bin)
        .args(["--docker", "--deep", "--yes", "--json"])
        .output()
        .unwrap();

    assert!(output.status.success(), "{output:?}");
    assert_eq!(
        prune_lines(&root),
        [
            "--context local system prune -a -f",
            "--context local volume prune -a -f",
        ]
    );
}

#[test]
fn implicit_remote_is_skipped_but_explicit_context_runs_without_local_credit() {
    for (label, explicit) in [("implicit", false), ("explicit", true)] {
        let root = temp_root();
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
        if explicit {
            assert_eq!(
                prune_lines(&root),
                [
                    "--context remote system prune -f",
                    "--context remote image prune -a -f --filter until=720h",
                    "--context remote volume prune -a -f",
                ],
                "{label}"
            );
        } else {
            assert!(prune_lines(&root).is_empty(), "{label}");
        }
    }
}

#[test]
fn docker_host_overrides_context_and_pins_every_targeted_command() {
    let root = temp_root();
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
            "--host tcp://host.example:2376 image prune -a -f --filter until=720h",
            "--host tcp://host.example:2376 volume prune -a -f",
        ]
    );
}

#[test]
fn missing_docker_and_failed_probe_or_preview_are_safe_no_ops() {
    let missing_root = temp_root();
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

    for failure in ["probe", "preview"] {
        let root = temp_root();
        let bin = fake_docker(&root);
        let output = docker_command(&root, &bin)
            .env("FAKE_DOCKER_FAIL", failure)
            .args(["--docker", "--yes", "--json"])
            .output()
            .unwrap();
        assert!(output.status.success(), "{failure}: {output:?}");
        let report: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
        assert_eq!(report["operations"]["docker"], 0, "{failure}");
        assert!(prune_lines(&root).is_empty(), "{failure}");
    }
}

#[test]
fn declined_docker_cleanup_never_prunes() {
    let root = temp_root();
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
    assert!(prune_lines(&root).is_empty());
}

#[test]
fn docker_json_without_yes_never_prunes() {
    let root = temp_root();
    let bin = fake_docker(&root);
    let output = docker_command(&root, &bin)
        .args(["--docker", "--json"])
        .output()
        .unwrap();
    assert!(output.status.success());
    let report: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(report["operations"]["docker"], 0);
    assert!(prune_lines(&root).is_empty());
}

#[test]
fn a_failed_prune_fails_the_run_and_is_filed_under_docker() {
    let root = temp_root();
    let bin = fake_docker(&root);
    let cache_entry = root.join("home/.cache/app/data");
    fs::create_dir_all(cache_entry.parent().unwrap()).unwrap();
    fs::write(&cache_entry, b"fixture").unwrap();
    make_old(&[&cache_entry, cache_entry.parent().unwrap()]);
    let run = |args: &[&str]| {
        docker_command(&root, &bin)
            .env("FAKE_DOCKER_FAIL", "prune")
            .args(args)
            .output()
            .unwrap()
    };

    let output = run(&["--cache", "--docker", "--yes", "--json"]);
    assert_eq!(output.status.code(), Some(1), "{output:?}");
    let report: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(report["status"], "error", "{report}");
    assert_eq!(report["schema"], 1, "{report}");
    assert_eq!(
        report["errors"],
        serde_json::json!([{
            "operation": "docker",
            "message": "A Docker prune command failed or timed out",
        }])
    );
    assert_eq!(report["operations"]["cache"], block(), "{report}");

    let output = run(&["--docker", "--yes"]);
    assert_eq!(output.status.code(), Some(1), "{output:?}");
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(
        stdout.contains("1 error — see the lines marked"),
        "{stdout}"
    );
}
