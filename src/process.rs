//! "Is this program running right now" scans over `/proc`, scoped to the
//! invoking user's own processes.

use rustix::io::Errno;
use std::ffi::OsStr;
use std::fs;
use std::io;
use std::os::unix::ffi::OsStrExt;
use std::path::{Path, PathBuf};

use crate::roots::effective_uid;

/// Exact process attributes that make a cache unsafe to clean. `under` roots
/// match arguments, the working directory, and the executable path, and must
/// already have been validated by the caller.
pub(crate) struct ProcessMatcher<'a> {
    pub(crate) names: &'a [&'a str],
    pub(crate) argv: &'a [&'a str],
    pub(crate) under: &'a [PathBuf],
}

/// Check same-effective-uid processes without spawning `pgrep`.
pub(crate) fn process_running(matcher: &ProcessMatcher<'_>) -> Option<bool> {
    process_running_at(matcher, Path::new("/proc"))
}

fn process_running_at(matcher: &ProcessMatcher<'_>, proc_root: &Path) -> Option<bool> {
    let processes = fs::read_dir(proc_root).ok()?;
    let effective_uid = effective_uid();

    for process in processes {
        let process = match process {
            Ok(process) => process,
            Err(error) if process_disappeared(&error) => continue,
            Err(_) => return None,
        };
        if process
            .file_name()
            .as_bytes()
            .iter()
            .any(|byte| !byte.is_ascii_digit())
        {
            continue;
        }
        let process = process.path();
        let status = match fs::read_to_string(process.join("status")) {
            Ok(status) => status,
            Err(error) if process_disappeared(&error) => continue,
            Err(_) => return None,
        };
        let uid = uid_from_status(&status)?;
        if uid != effective_uid {
            continue;
        }

        let comm = match fs::read(process.join("comm")) {
            Ok(comm) => comm,
            Err(error) if process_disappeared(&error) => continue,
            Err(_) => return None,
        };
        let comm_matches = {
            let comm = comm.strip_suffix(b"\n").unwrap_or(&comm);
            matcher.names.iter().any(|name| {
                let name = name.as_bytes();
                comm == &name[..name.len().min(15)]
            })
        };
        if comm_matches {
            return Some(true);
        }

        let cmdline = match fs::read(process.join("cmdline")) {
            Ok(cmdline) => cmdline,
            Err(error) if process_disappeared(&error) => continue,
            Err(_) => return None,
        };
        let mut args: Vec<&[u8]> = cmdline.split(|byte| *byte == 0).collect();
        if args.last() == Some(&&b""[..]) {
            args.pop();
        }
        let basename_matches = args.iter().take(2).any(|arg| {
            Path::new(OsStr::from_bytes(arg))
                .file_name()
                .is_some_and(|basename| {
                    matcher
                        .names
                        .iter()
                        .any(|name| basename.as_bytes() == name.as_bytes())
                })
        });
        let argv_matches = args.iter().any(|arg| {
            matcher
                .argv
                .iter()
                .any(|expected| *arg == expected.as_bytes())
        });
        let token_under_root = args.iter().any(|arg| {
            let path = Path::new(OsStr::from_bytes(arg));
            matcher.under.iter().any(|root| path.starts_with(root))
        });
        if basename_matches || argv_matches || token_under_root {
            return Some(true);
        }
        if !matcher.under.is_empty() {
            // Same-uid processes that made themselves non-dumpable (systemd
            // --user, ssh-agent, sshd-session) refuse cwd/exe with EACCES. Their
            // argv was still matched above; failing closed on them would make
            // every path-scoped check report "in use" on a normal desktop.
            match fs::read_link(process.join("cwd")) {
                Ok(cwd) if matcher.under.iter().any(|root| cwd.starts_with(root)) => {
                    return Some(true)
                }
                Ok(_) => {}
                Err(error) if process_disappeared(&error) => continue,
                Err(error) if error.kind() == io::ErrorKind::PermissionDenied => {}
                Err(_) => return None,
            }
            match fs::read_link(process.join("exe")) {
                Ok(exe) if matcher.under.iter().any(|root| exe.starts_with(root)) => {
                    return Some(true)
                }
                Ok(_) => {}
                Err(error)
                    if process_disappeared(&error)
                        || error.kind() == io::ErrorKind::PermissionDenied => {}
                Err(_) => return None,
            }
        }
    }
    Some(false)
}

fn process_disappeared(error: &io::Error) -> bool {
    error.kind() == io::ErrorKind::NotFound
        || error.raw_os_error() == Some(Errno::SRCH.raw_os_error())
}

/// `Uid:\t<real>\t<effective>\t<saved>\t<fs>`; the effective uid decides
/// whether the process belongs to us.
fn uid_from_status(status: &str) -> Option<u32> {
    status.lines().find_map(|line| {
        line.strip_prefix("Uid:")?
            .split_whitespace()
            .nth(1)?
            .parse()
            .ok()
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_process_running_matches_current_comm() {
        let comm = fs::read_to_string("/proc/self/comm").unwrap();
        let comm = comm.trim_end();
        assert_eq!(
            process_running(&ProcessMatcher {
                names: &[comm],
                argv: &[],
                under: &[],
            }),
            Some(true)
        );
    }

    #[test]
    fn test_process_running_matches_exact_process_attributes_and_uid() {
        let base = tempfile::tempdir().unwrap();
        let proc_root = base.path().join("proc");
        let uid = effective_uid();

        let process = proc_root.join("100");
        fs::create_dir_all(&process).unwrap();
        fs::write(
            process.join("status"),
            format!("Uid:\t{uid}\t{uid}\t{uid}\t{uid}\n"),
        )
        .unwrap();
        fs::write(process.join("comm"), b"worker\n").unwrap();
        fs::write(
            process.join("cmdline"),
            b"/usr/bin/node\0/tools/pnpm.cjs\0GradleDaemon\0/cache/root/tool\0",
        )
        .unwrap();
        std::os::unix::fs::symlink("/workspace/project", process.join("cwd")).unwrap();

        let foreign = proc_root.join("200");
        fs::create_dir_all(&foreign).unwrap();
        let foreign_uid = if uid == u32::MAX { uid - 1 } else { uid + 1 };
        fs::write(
            foreign.join("status"),
            format!("Uid:\t{foreign_uid}\t{foreign_uid}\t{foreign_uid}\t{foreign_uid}\n"),
        )
        .unwrap();
        fs::write(foreign.join("comm"), b"foreign\n").unwrap();

        let matches = |names: &[&str], argv: &[&str], under: &[PathBuf]| {
            process_running_at(&ProcessMatcher { names, argv, under }, &proc_root)
        };
        assert_eq!(matches(&["node"], &[], &[]), Some(true));
        assert_eq!(matches(&["pnpm.cjs"], &[], &[]), Some(true));
        assert_eq!(matches(&["pnpm"], &[], &[]), Some(false));
        assert_eq!(matches(&[], &["GradleDaemon"], &[]), Some(true));
        assert_eq!(matches(&[], &["Gradle"], &[]), Some(false));
        assert_eq!(
            matches(&[], &[], &[PathBuf::from("/cache/root")]),
            Some(true)
        );
        assert_eq!(
            matches(&[], &[], &[PathBuf::from("/workspace")]),
            Some(true)
        );
        assert_eq!(matches(&["foreign"], &[], &[]), Some(false));
    }

    #[test]
    fn test_process_running_matches_executable_under_root_without_following_target() {
        let base = tempfile::tempdir().unwrap();
        let root = base.path().join("cache");
        fs::create_dir_all(&root).unwrap();
        let proc_root = base.path().join("proc");
        let uid = effective_uid();
        let status = format!("Uid:\t{uid}\t{uid}\t{uid}\t{uid}\n");

        let process = proc_root.join("100");
        fs::create_dir_all(&process).unwrap();
        fs::write(process.join("status"), &status).unwrap();
        fs::write(process.join("comm"), b"worker\n").unwrap();
        fs::write(process.join("cmdline"), b"").unwrap();
        std::os::unix::fs::symlink(base.path().join("outside"), process.join("cwd")).unwrap();
        let executable = root.join("release/bin/daemon");
        std::os::unix::fs::symlink(&executable, process.join("exe")).unwrap();

        let matcher = |under: &[PathBuf]| {
            process_running_at(
                &ProcessMatcher {
                    names: &[],
                    argv: &[],
                    under,
                },
                &proc_root,
            )
        };
        assert!(
            !executable.exists(),
            "the executable target must stay unresolved"
        );
        assert_eq!(matcher(std::slice::from_ref(&root)), Some(true));
        assert_eq!(matcher(&[base.path().join("other")]), Some(false));
        fs::remove_file(process.join("exe")).unwrap();
        assert_eq!(matcher(std::slice::from_ref(&root)), Some(false));
    }

    #[test]
    fn test_process_running_returns_none_when_proc_cannot_be_listed() {
        let base = tempfile::tempdir().unwrap();
        let missing = base.path().join("missing");
        let not_a_directory = base.path().join("not-a-directory");
        fs::write(&not_a_directory, b"not proc").unwrap();
        let matcher = ProcessMatcher {
            names: &["anything"],
            argv: &[],
            under: &[],
        };
        assert_eq!(process_running_at(&matcher, &missing), None);
        assert_eq!(process_running_at(&matcher, &not_a_directory), None);
    }

    #[test]
    fn test_process_running_fails_closed_on_persistent_process_io_errors() {
        for broken_leaf in ["status", "comm", "cmdline", "cwd", "exe"] {
            let base = tempfile::tempdir().unwrap();
            let proc_root = base.path().join("proc");
            let process = proc_root.join("100");
            let uid = effective_uid();
            fs::create_dir_all(&process).unwrap();
            let status = format!("Uid:\t{uid}\t{uid}\t{uid}\t{uid}\n");
            fs::write(process.join("status"), &status).unwrap();
            fs::write(process.join("comm"), b"worker\n").unwrap();
            fs::write(process.join("cmdline"), b"").unwrap();
            std::os::unix::fs::symlink("/workspace", process.join("cwd")).unwrap();
            std::os::unix::fs::symlink("/usr/bin/worker", process.join("exe")).unwrap();

            let broken = process.join(broken_leaf);
            fs::remove_file(&broken).unwrap();
            if broken_leaf == "cwd" {
                fs::write(&broken, b"not a symlink").unwrap();
            } else {
                fs::create_dir(&broken).unwrap();
            }
            assert_eq!(
                process_running_at(
                    &ProcessMatcher {
                        names: &["nomatch"],
                        argv: &[],
                        under: &[PathBuf::from("/cache")],
                    },
                    &proc_root,
                ),
                None,
                "{broken_leaf} I/O failure must fail closed"
            );
        }

        let base = tempfile::tempdir().unwrap();
        let proc_root = base.path().join("proc");
        fs::create_dir_all(&proc_root).unwrap();
        fs::write(proc_root.join("100"), b"not a process directory").unwrap();
        assert_eq!(
            process_running_at(
                &ProcessMatcher {
                    names: &["nomatch"],
                    argv: &[],
                    under: &[],
                },
                &proc_root,
            ),
            None
        );
    }

    #[test]
    fn test_process_running_ignores_disappeared_processes_and_zombie_cwd() {
        let base = tempfile::tempdir().unwrap();
        let proc_root = base.path().join("proc");
        let uid = effective_uid();
        fs::create_dir_all(&proc_root).unwrap();
        std::os::unix::fs::symlink(base.path().join("exited"), proc_root.join("100")).unwrap();

        let zombie = proc_root.join("200");
        fs::create_dir(&zombie).unwrap();
        fs::write(
            zombie.join("status"),
            format!("Uid:\t{uid}\t{uid}\t{uid}\t{uid}\n"),
        )
        .unwrap();
        fs::write(zombie.join("comm"), b"zombie\n").unwrap();
        fs::write(zombie.join("cmdline"), b"").unwrap();

        assert_eq!(
            process_running_at(
                &ProcessMatcher {
                    names: &["nomatch"],
                    argv: &[],
                    under: &[PathBuf::from("/cache")],
                },
                &proc_root,
            ),
            Some(false)
        );
    }
}
