//! Locating a tool's cache directories. Every resolver goes through the same
//! chain: an environment variable, then the installed tool's own report, then
//! the tool's default location.

use std::ffi::OsStr;
use std::path::PathBuf;

use crate::{exec, roots};

/// Resolves the roots a tool's row covers; `None` means they cannot be known.
pub(super) type Paths = fn() -> Option<Vec<PathBuf>>;

/// A tool's own report of where its cache lives.
pub(super) struct Probe<'a> {
    pub(super) program: &'a str,
    pub(super) args: &'a [&'a str],
    pub(super) parse: fn(&str) -> Option<Vec<PathBuf>>,
}

impl<'a> Probe<'a> {
    /// A probe whose output is exactly one path.
    pub(super) fn single(program: &'a str, args: &'a [&'a str]) -> Self {
        Self {
            program,
            args,
            parse: |output| exec::parse_single_path(output).map(|path| vec![path]),
        }
    }
}

/// `env` when set, else what the installed tool reports, else `default`.
///
/// An installed tool whose probe fails yields `None` rather than the default:
/// its real location is unknown, and guessing could point a cleaner at the
/// wrong directory.
pub(super) fn locate(
    env: Option<&str>,
    probe: Option<Probe<'_>>,
    default: Option<PathBuf>,
) -> Option<Vec<PathBuf>> {
    if let Some(path) = env.and_then(roots::env_path) {
        return Some(vec![path]);
    }
    if let Some(probe) = probe.filter(|probe| exec::which(probe.program)) {
        return exec::capture_user(probe.program, probe.args, exec::PROBE_TIMEOUT)
            .and_then(|output| (probe.parse)(&output));
    }
    default.map(|path| vec![path])
}

/// `$var` when set, else `~/<default>`: a tool's home directory.
pub(super) fn tool_home(var: &str, default: &str) -> Option<PathBuf> {
    roots::env_path(var).or_else(|| roots::home_join(default))
}

/// An OS path-list variable such as `GOPATH`.
pub(super) fn env_path_list(var: &str) -> Option<Vec<PathBuf>> {
    std::env::var_os(var).and_then(|value| split_path_list(&value))
}

/// Parse a one-line OS path list, rejecting empty entries which would
/// otherwise imply the current working directory.
pub(super) fn parse_path_list(output: &str) -> Option<Vec<PathBuf>> {
    if output.lines().count() != 1 || output.trim().is_empty() {
        return None;
    }
    split_path_list(OsStr::new(output.trim()))
}

fn split_path_list(value: &OsStr) -> Option<Vec<PathBuf>> {
    let paths: Vec<PathBuf> = std::env::split_paths(value).collect();
    (!paths.is_empty() && paths.iter().all(|path| !path.as_os_str().is_empty())).then_some(paths)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_support::{isolated, write_executable};

    #[test]
    fn path_lists_reject_empty_entries_and_extra_lines() {
        assert_eq!(
            parse_path_list("/home/u/.gem/ruby:/opt/gems"),
            Some(vec![
                PathBuf::from("/home/u/.gem/ruby"),
                PathBuf::from("/opt/gems"),
            ])
        );
        assert_eq!(parse_path_list("/home/u/.gem/ruby:"), None);
        assert_eq!(parse_path_list("/home/u/.gem/ruby\n/opt/gems"), None);
        assert_eq!(parse_path_list(""), None);
    }

    #[test]
    fn locate_prefers_env_then_probe_then_default() {
        let Some(root) = isolated(
            concat!(
                module_path!(),
                "::locate_prefers_env_then_probe_then_default"
            ),
            "",
            |root| {
                write_executable(
                    &root.join("bin/present"),
                    "#!/bin/sh\nprintf '%s\\n' /probed\n",
                );
                write_executable(&root.join("bin/broken"), "#!/bin/sh\nexit 3\n");
                vec![
                    ("PATH", root.join("bin").into()),
                    ("FROM_ENV", "/from-env".into()),
                ]
            },
        ) else {
            return;
        };
        let _ = root;
        let default = Some(PathBuf::from("/default"));
        let present = || Some(Probe::single("present", &[]));
        let paths = |path: &str| Some(vec![PathBuf::from(path)]);

        assert_eq!(
            locate(Some("FROM_ENV"), present(), default.clone()),
            paths("/from-env")
        );
        assert_eq!(
            locate(Some("UNSET_VAR"), present(), default.clone()),
            paths("/probed")
        );
        assert_eq!(
            locate(None, Some(Probe::single("absent", &[])), default.clone()),
            paths("/default")
        );
        assert_eq!(locate(None, None, default.clone()), paths("/default"));
        assert_eq!(locate(None, None, None), None);
        // An installed tool that cannot answer must not fall back to a guess.
        assert_eq!(
            locate(None, Some(Probe::single("broken", &[])), default),
            None
        );
    }
}
