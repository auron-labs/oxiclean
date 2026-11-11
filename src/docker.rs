use std::env;

use crate::utils;

struct DockerTarget {
    context: Option<String>,
    host: String,
    remote_explicitly_selected: bool,
}

pub fn run(dry_run: bool, yes: bool, deep: bool) -> u64 {
    utils::section("Docker");
    if !utils::which("docker") {
        utils::info("Docker is not installed — skipped");
        return 0;
    }

    let Some(target) = resolve_target() else {
        utils::skip("Could not resolve the Docker target — skipped");
        return 0;
    };
    let context = target.context.as_deref().unwrap_or("DOCKER_HOST");
    utils::info(&format!("Target: {context} ({})", target.host));

    let remote = !target.host.starts_with("unix://");
    if remote && !target.remote_explicitly_selected {
        utils::skip("Remote Docker target was not explicitly selected — skipped");
        return 0;
    }

    let preview_args = docker_args(
        target.context.as_deref(),
        &target.host,
        &["system", "df", "--format", "{{.Type}}\t{{.Reclaimable}}"],
    );
    let Some(preview) = utils::capture_user("docker", &preview_args, utils::OWNER_TIMEOUT)
        .and_then(|output| parse_preview(&output))
    else {
        utils::skip("Could not read Docker disk usage — skipped");
        return 0;
    };
    utils::detail(&format!("Images reclaimable: {}", preview.0));
    utils::detail(&format!("Build cache reclaimable: {}", preview.1));

    // Without --deep only dangling images go; --deep also removes tagged images
    // no container uses, which have to be pulled or rebuilt again.
    let system_prune: &[&str] = if deep {
        &["system", "prune", "-a", "-f"]
    } else {
        &["system", "prune", "-f"]
    };
    utils::detail(&format!(
        "Will run docker {}, then docker volume prune -a -f",
        system_prune.join(" ")
    ));
    let images = if deep {
        "all images not used by a container"
    } else {
        "dangling images"
    };
    utils::warning(&format!("Removes stopped containers, unused networks, {images}, build cache, and all unused volumes including named volumes and their data"));
    if dry_run {
        return 0;
    }
    if !yes
        && !utils::confirm(&format!(
            "Permanently remove stopped containers and unused Docker data, including named volumes, on {context} ({})? [y/N]:",
            target.host
        ))
    {
        utils::skip("Docker cleanup declined");
        return 0;
    }

    let system_args = docker_args(target.context.as_deref(), &target.host, system_prune);
    let volume_args = docker_args(
        target.context.as_deref(),
        &target.host,
        &["volume", "prune", "-a", "-f"],
    );
    let outputs = [
        utils::capture_user("docker", &system_args, utils::OWNER_TIMEOUT),
        utils::capture_user("docker", &volume_args, utils::OWNER_TIMEOUT),
    ];
    if outputs.iter().any(Option::is_none) {
        utils::warning("A Docker prune command failed or timed out");
    }
    let reclaimed = outputs
        .iter()
        .flatten()
        .map(|output| parse_reclaimed_bytes(output))
        .sum();
    utils::success(&format!(
        "Docker reported {} reclaimed",
        utils::format_size(reclaimed)
    ));

    if remote {
        0
    } else {
        reclaimed
    }
}

fn resolve_target() -> Option<DockerTarget> {
    if let Some(host) = env::var_os("DOCKER_HOST") {
        let host = host.into_string().ok()?.trim().to_string();
        if !valid_host(&host) {
            return None;
        }
        return Some(DockerTarget {
            context: None,
            host,
            remote_explicitly_selected: true,
        });
    }

    let context = utils::capture_user("docker", &["context", "show"], utils::OWNER_TIMEOUT)?;
    if context.is_empty() || context.chars().any(char::is_whitespace) {
        return None;
    }
    let host = utils::capture_user(
        "docker",
        &[
            "context",
            "inspect",
            &context,
            "--format",
            "{{.Endpoints.docker.Host}}",
        ],
        utils::OWNER_TIMEOUT,
    )?;
    if !valid_host(&host) {
        return None;
    }
    let remote_explicitly_selected = env::var_os("DOCKER_CONTEXT")
        .and_then(|value| value.into_string().ok())
        .is_some_and(|value| !value.trim().is_empty());
    Some(DockerTarget {
        context: Some(context),
        host,
        remote_explicitly_selected,
    })
}

fn valid_host(host: &str) -> bool {
    host.split_once("://")
        .is_some_and(|(scheme, address)| !scheme.is_empty() && !address.is_empty())
        && !host.chars().any(char::is_whitespace)
}

fn docker_args<'a>(context: Option<&'a str>, host: &'a str, action: &[&'a str]) -> Vec<&'a str> {
    let mut args = Vec::with_capacity(action.len() + 2);
    if let Some(context) = context {
        args.extend(["--context", context]);
    } else {
        args.extend(["--host", host]);
    }
    args.extend_from_slice(action);
    args
}

fn parse_preview(output: &str) -> Option<(String, String)> {
    let mut images = None;
    let mut build_cache = None;
    for line in output.lines() {
        let (kind, reclaimable) = line.split_once('\t')?;
        if reclaimable.trim().is_empty() {
            return None;
        }
        match kind.trim() {
            "Images" => images = Some(reclaimable.trim().to_string()),
            "Build Cache" => build_cache = Some(reclaimable.trim().to_string()),
            _ => {}
        }
    }
    Some((images?, build_cache?))
}

fn parse_reclaimed_bytes(output: &str) -> u64 {
    output
        .lines()
        .filter_map(|line| line.trim().strip_prefix("Total reclaimed space:"))
        .filter_map(parse_decimal_size)
        .sum()
}

fn parse_decimal_size(value: &str) -> Option<u64> {
    let value = value.trim();
    let (number, multiplier) = [
        ("GB", 1_000_000_000_u64),
        ("MB", 1_000_000_u64),
        ("kB", 1_000_u64),
        ("B", 1_u64),
    ]
    .into_iter()
    .find_map(|(unit, multiplier)| value.strip_suffix(unit).map(|n| (n, multiplier)))?;
    let number = number.trim().parse::<f64>().ok()?;
    (number.is_finite() && number >= 0.0).then(|| (number * multiplier as f64).round() as u64)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reclaimed_space_parser_handles_docker_decimal_units() {
        assert_eq!(parse_reclaimed_bytes("Total reclaimed space: 0B"), 0);
        assert_eq!(
            parse_reclaimed_bytes("Total reclaimed space: 1.2GB"),
            1_200_000_000
        );
        assert_eq!(
            parse_reclaimed_bytes("Total reclaimed space: 512.5kB"),
            512_500
        );
    }

    #[test]
    fn reclaimed_space_parser_ignores_unrecognised_output() {
        assert_eq!(parse_reclaimed_bytes("Total reclaimed space: unknown"), 0);
        assert_eq!(parse_reclaimed_bytes("Reclaimed: 1GB"), 0);
    }

    #[test]
    fn resolved_context_or_host_is_pinned() {
        assert_eq!(
            docker_args(
                Some("work"),
                "unix:///ignored.sock",
                &["system", "prune", "-f"]
            ),
            ["--context", "work", "system", "prune", "-f"]
        );
        assert_eq!(
            docker_args(
                None,
                "tcp://docker.example:2376",
                &["volume", "prune", "-a", "-f"]
            ),
            [
                "--host",
                "tcp://docker.example:2376",
                "volume",
                "prune",
                "-a",
                "-f"
            ]
        );
    }

    #[test]
    fn malformed_or_incomplete_preview_is_rejected() {
        assert!(parse_preview("").is_none());
        assert!(parse_preview("Images 1GB\nBuild Cache\t2GB").is_none());
        assert!(parse_preview("Images\t1GB").is_none());
        assert_eq!(
            parse_preview("Images\t1.2GB (50%)\nBuild Cache\t512kB").unwrap(),
            ("1.2GB (50%)".to_string(), "512kB".to_string())
        );
    }

    #[test]
    fn malformed_hosts_are_rejected() {
        assert!(valid_host("unix:///var/run/docker.sock"));
        assert!(valid_host("tcp://docker.example:2376"));
        assert!(!valid_host(""));
        assert!(!valid_host("docker.example:2376"));
        assert!(!valid_host("tcp://"));
        assert!(!valid_host("tcp://docker host:2376"));
    }
}
