//! The Python ecosystem: pip, uv, pipenv, poetry and conda.

use std::path::PathBuf;

use super::paths::{locate, Probe};
use super::{Kind, Owner, Tool};
use crate::roots;

const PIP: Owner = Owner {
    programs: &["pip", "pip3"],
    args: &["cache", "purge"],
    env: &[],
};

fn pip_cache() -> Option<Vec<PathBuf>> {
    let probe = PIP
        .program()
        .map(|program| Probe::single(program, &["cache", "dir"]));
    locate(Some("PIP_CACHE_DIR"), probe, roots::xdg_cache_join("pip"))
}

pub(super) static PIP_CACHE: Tool = Tool {
    name: "pip",
    skip_name: "pip",
    note: "re-download on next install",
    redownload: true,
    busy: None,
    kind: Kind::OwnerOrRemove(pip_cache, PIP),
};

pub(super) static UV: Tool = Tool {
    name: "uv",
    skip_name: "uv",
    note: "re-download on next install",
    redownload: true,
    busy: None,
    kind: Kind::OwnerOrRemove(
        || {
            locate(
                Some("UV_CACHE_DIR"),
                Some(Probe::single("uv", &["cache", "dir"])),
                roots::xdg_cache_join("uv"),
            )
        },
        Owner {
            programs: &["uv"],
            args: &["cache", "clean"],
            env: &[],
        },
    ),
};

pub(super) static PIPENV: Tool = Tool {
    name: "pipenv",
    skip_name: "pipenv",
    note: "safe",
    redownload: false,
    busy: None,
    kind: Kind::Remove(|| roots::xdg_cache_join("pipenv").map(|path| vec![path])),
};

/// Only `cache/`: the sibling `virtualenvs/` holds environments, not a cache.
pub(super) static POETRY: Tool = Tool {
    name: "poetry",
    skip_name: "poetry",
    note: "safe (virtualenvs preserved)",
    redownload: false,
    busy: None,
    kind: Kind::Remove(|| roots::xdg_cache_join("pypoetry/cache").map(|path| vec![path])),
};

/// Every package directory: `conda clean` can affect each one.
fn parse_conda_pkgs_dirs(json: &str) -> Option<Vec<PathBuf>> {
    let info = serde_json::from_str::<serde_json::Value>(json).ok()?;
    let dirs = info.get("pkgs_dirs")?.as_array()?;
    let paths: Option<Vec<PathBuf>> = dirs
        .iter()
        .map(|value| {
            value
                .as_str()
                .filter(|path| !path.is_empty())
                .map(PathBuf::from)
        })
        .collect();
    paths.filter(|paths| !paths.is_empty())
}

pub(super) static CONDA: Tool = Tool {
    name: "conda",
    skip_name: "conda",
    note: "safe",
    redownload: false,
    busy: None,
    kind: Kind::Owner(
        || {
            locate(
                None,
                Some(Probe {
                    program: "conda",
                    args: &["info", "--json"],
                    parse: parse_conda_pkgs_dirs,
                }),
                roots::home_join(".conda/pkgs"),
            )
        },
        Owner {
            programs: &["conda"],
            args: &["clean", "--all", "--yes"],
            env: &[],
        },
    ),
};

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn conda_keeps_every_package_directory_and_rejects_incomplete_reports() {
        let json = r#"{"pkgs_dirs": ["/home/u/.conda/pkgs", "/opt/conda/pkgs"], "envs_dirs": ["/home/u/.conda/envs"]}"#;
        assert_eq!(
            parse_conda_pkgs_dirs(json),
            Some(vec![
                PathBuf::from("/home/u/.conda/pkgs"),
                PathBuf::from("/opt/conda/pkgs"),
            ])
        );
        assert_eq!(parse_conda_pkgs_dirs(r#"{"pkgs_dirs": []}"#), None);
        assert_eq!(parse_conda_pkgs_dirs(r#"{"pkgs_dirs": [42]}"#), None);
        assert_eq!(parse_conda_pkgs_dirs(r#"{"envs_dirs": []}"#), None);
    }
}
