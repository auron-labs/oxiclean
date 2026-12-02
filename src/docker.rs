use std::env;

use crate::cli::RunOptions;
use crate::{exec, output};

struct DockerTarget {
    context: Option<String>,
    host: String,
    remote_explicitly_selected: bool,
}

impl DockerTarget {
    fn is_remote(&self) -> bool {
        !self.host.starts_with("unix://")
    }

    /// Runs `docker <action>` pinned to the resolved context (or host), so a
    /// later change to the environment cannot redirect it to another daemon.
    fn docker(&self, action: &[&str]) -> Option<String> {
        let mut args = Vec::with_capacity(action.len() + 2);
        match &self.context {
            Some(context) => args.extend(["--context", context.as_str()]),
            None => args.extend(["--host", self.host.as_str()]),
        }
        args.extend_from_slice(action);
        docker(&args)
    }
}

fn docker(args: &[&str]) -> Option<String> {
    exec::capture_user("docker", args, exec::OWNER_TIMEOUT)
}

pub(crate) fn run(opts: RunOptions) -> u64 {
    let RunOptions {
        dry_run, deep, yes, ..
    } = opts;
    output::section("Docker");
    if !exec::which("docker") {
        output::info("Docker is not installed — skipped");
        return 0;
    }

    let Some(target) = resolve_target() else {
        output::skip("Could not resolve the Docker target — skipped");
        return 0;
    };
    let context = target.context.as_deref().unwrap_or("DOCKER_HOST");
    output::info(&format!("Target: {context} ({})", target.host));

    if target.is_remote() && !target.remote_explicitly_selected {
        output::skip("Remote Docker target was not explicitly selected — skipped");
        return 0;
    }

    let Some(preview) = target
        .docker(&["system", "df", "--format", "{{.Type}}\t{{.Reclaimable}}"])
        .and_then(|output| parse_preview(&output))
    else {
        output::skip("Could not read Docker disk usage — skipped");
        return 0;
    };
    output::detail(&format!("Images reclaimable: {}", preview.0));
    output::detail(&format!("Build cache reclaimable: {}", preview.1));

    // `until` filters by creation time and would also hold back the
    // containers, networks and build cache that `system prune` already clears,
    // so the age-limited image prune runs separately and only without --deep.
    let mut prunes: Vec<&[&str]> = vec![if deep {
        &["system", "prune", "-a", "-f"]
    } else {
        &["system", "prune", "-f"]
    }];
    if !deep {
        prunes.push(&["image", "prune", "-a", "-f", "--filter", "until=720h"]);
    }
    prunes.push(&["volume", "prune", "-a", "-f"]);
    let commands: Vec<String> = prunes
        .iter()
        .map(|args| format!("docker {}", args.join(" ")))
        .collect();
    output::detail(&format!("Will run {}", commands.join(", then ")));
    let images = if deep {
        "all images not used by a container"
    } else {
        "dangling images and unused images created more than 30 days ago"
    };
    output::warning(&format!("Removes stopped containers, unused networks, {images}, build cache, and all unused volumes including named volumes and their data"));
    if dry_run {
        return 0;
    }
    if !yes
        && !output::confirm(&format!(
            "Permanently remove stopped containers and unused Docker data, including named volumes, on {context} ({})? [y/N]:",
            target.host
        ))
    {
        output::skip("Docker cleanup declined");
        return 0;
    }

    let outputs: Vec<_> = prunes.iter().map(|args| target.docker(args)).collect();
    if outputs.iter().any(Option::is_none) {
        output::warning("A Docker prune command failed or timed out");
    }
    let reclaimed = outputs
        .iter()
        .flatten()
        .map(|output| parse_reclaimed_bytes(output))
        .sum();
    output::success(&format!(
        "Docker reported {} reclaimed",
        output::format_size(reclaimed)
    ));

    // Space freed on a remote daemon is not space freed on this machine.
    if target.is_remote() {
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

    let context = docker(&["context", "show"])?;
    if context.is_empty() || context.chars().any(char::is_whitespace) {
        return None;
    }
    let host = docker(&[
        "context",
        "inspect",
        &context,
        "--format",
        "{{.Endpoints.docker.Host}}",
    ])?;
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
        .filter_map(|size| parse_size::parse_size(size.trim()).ok())
        .sum()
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
        assert_eq!(
            parse_reclaimed_bytes("Total reclaimed space: 2.5TB"),
            2_500_000_000_000
        );
    }

    #[test]
    fn reclaimed_space_parser_ignores_unrecognised_output() {
        assert_eq!(parse_reclaimed_bytes("Total reclaimed space: unknown"), 0);
        assert_eq!(parse_reclaimed_bytes("Reclaimed: 1GB"), 0);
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
