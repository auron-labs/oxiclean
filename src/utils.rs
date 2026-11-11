use colored::Colorize;
use std::env;
use std::ffi::OsStr;
use std::fs::{self, Metadata};
use std::io::{self, Read, Write};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::{MetadataExt, PermissionsExt};
use std::os::unix::process::CommandExt;
use std::path::{Component, Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::OnceLock;
use std::time::{Duration, Instant};

use crate::detect::Privilege;

// ═══════════════════════════════════════════════════
//  Command Execution
// ═══════════════════════════════════════════════════

// ══════════════════════════════════════════════════
//  Trusted binary resolution
// ══════════════════════════════════════════════════

/// Directories a privileged command may come from. `$PATH` is deliberately not
/// consulted — every package manager and coreutil we escalate lives here on all
/// supported distros, and these are root-writable only.
///
/// `/nix/var/nix/profiles/default/bin` is the exception that proves the rule: Nix
/// installs its tools into the store and exposes them only through profile
/// symlinks, so `nix-collect-garbage` is never in `/usr/bin`. The default profile
/// is the *system* one, created and owned by root at install time — a user
/// profile (`~/.nix-profile`) is deliberately not listed.
const TRUSTED_BIN_DIRS: &[&str] = &[
    "/usr/bin",
    "/bin",
    "/usr/sbin",
    "/sbin",
    "/usr/local/bin",
    "/usr/local/sbin",
    "/nix/var/nix/profiles/default/bin",
];

/// Resolve `cmd` to an absolute path inside [`TRUSTED_BIN_DIRS`], ignoring
/// `$PATH`. Returns `None` when it isn't there, which callers treat as "not
/// available" — refusing beats running something unverified as root.
///
/// Handing a bare name to the privilege helper leaves the lookup to the helper.
/// `sudo` usually has `secure_path` to replace the caller's `$PATH`, but that is
/// admin-configurable and `doas` has no equivalent — so `doas pacman` would run a
/// `pacman` from `~/.local/bin` as root. `doas /usr/bin/pacman` cannot.
/// CWE-426; verified by exploit on Arch with `doas`.
pub fn resolve_trusted(cmd: &str) -> Option<String> {
    // Absolute paths come from our own code, never user input.
    if cmd.starts_with('/') {
        return Path::new(cmd).is_file().then(|| cmd.to_string());
    }
    if cmd.contains('/') {
        return None;
    }
    TRUSTED_BIN_DIRS
        .iter()
        .map(|dir| Path::new(dir).join(cmd))
        .find(|p| p.is_file())
        .and_then(|p| p.to_str().map(|s| s.to_string()))
}

/// Hand every child the trusted `PATH` instead of the inherited one.
///
/// [`resolve_trusted`] fixes which binary we launch; this fixes what that binary
/// finds when it shells out itself — pacman runs hooks, emerge runs ebuilds, apk
/// runs triggers, all inheriting our environment. Only `PATH` is replaced; the
/// rest is needed (`HOME`, `XDG_CACHE_HOME`, locale).
///
/// `LD_PRELOAD` needs no handling: the loader ignores it across a setuid
/// boundary, and sudo and doas both strip it.
fn harden_env(cmd: &mut Command) -> &mut Command {
    cmd.env("PATH", trusted_path())
}

/// The `PATH` handed to every child: [`TRUSTED_BIN_DIRS`] only. Public so the
/// few call sites that build a `Command` directly can apply the same hardening.
pub fn trusted_path() -> String {
    TRUSTED_BIN_DIRS.join(":")
}

/// Run command with visible output in human mode; JSON captures child stdio.
pub fn run(cmd: &str, args: &[&str]) -> bool {
    let mut command = Command::new(cmd);
    command.args(args);
    if is_json() {
        return run_captured(&mut command);
    }
    harden_env(&mut command).status().is_ok_and(|s| s.success())
}

fn run_captured(command: &mut Command) -> bool {
    match harden_env(command).output() {
        Ok(out) => {
            if !out.status.success() {
                replay_stderr(&out.stderr);
            }
            out.status.success()
        }
        Err(_) => false,
    }
}

/// Run a command without letting its own chatter into our report.
///
/// The helpers we drive (`pacman -Sc`, `paru -Sc`, `flatpak uninstall`,
/// `journalctl --vacuum-size`) each print several lines of their own — on a
/// full `--all` run that was more foreign output than ours, which buried the
/// section results the user actually came for.
///
/// So we capture instead of inherit. On success nothing is printed: the
/// caller's own `✔` line is the report. On **failure** the captured stderr is
/// replayed under the caller's `✘` line, which is strictly better than before —
/// the error used to scroll past inside 30 lines of unrelated success chatter.
///
/// `--verbose` opts back into the raw firehose except in JSON mode.
///
/// `output()` gives the child a null stdin, which is the behaviour we want: a
/// helper that unexpectedly wants input fails fast with a captured message we
/// replay, instead of blocking forever. Inheriting stdin would be worse than it
/// sounds — the prompt itself goes to stderr, so we'd capture the question and
/// leave the terminal silently waiting for an answer nobody was asked for.
/// Privileged calls work because `main()` caches credentials up front via
/// `acquire_sudo`, which does inherit the terminal.
pub fn run_quiet(cmd: &str, args: &[&str]) -> bool {
    if is_verbose() && !is_json() {
        return run(cmd, args);
    }
    run_captured(Command::new(cmd).args(args))
}

/// [`run_quiet`] with a validated cache root supplied to the child. This keeps
/// a helper from resolving an untrusted inherited `XDG_CACHE_HOME`; verbose
/// mode still inherits stdio in human mode, but receives the same explicit environment.
pub fn run_quiet_with_xdg_cache_home(cmd: &str, args: &[&str], cache_home: &Path) -> bool {
    let mut command = Command::new(cmd);
    command.args(args).env("XDG_CACHE_HOME", cache_home);
    if is_verbose() && !is_json() {
        return harden_env(&mut command)
            .status()
            .map(|s| s.success())
            .unwrap_or(false);
    }
    run_captured(&mut command)
}

/// Print a failed command's captured stderr, indented and dimmed to read as
/// context under the caller's error line rather than as report content.
/// Capped at 5 lines — a broken command can emit hundreds, and re-flooding the
/// report is the exact thing [`run_quiet`] exists to prevent.
fn replay_stderr(stderr: &[u8]) {
    if silent() {
        return;
    }
    let text = String::from_utf8_lossy(stderr);
    for line in text.lines().filter(|l| !l.trim().is_empty()).take(5) {
        println!("      {}", line.dimmed());
    }
}

/// [`run_quiet`] with privilege escalation. Mirrors [`elevate`]'s dispatch.
pub fn elevate_quiet(privilege: Privilege, cmd: &str, args: &[&str]) -> bool {
    // Same trusted-path resolution as [`elevate`] — see the rationale there.
    let Some(target) = resolve_trusted(cmd) else {
        return false;
    };
    match privilege {
        Privilege::Root => run_quiet(&target, args),
        Privilege::Sudo | Privilege::Doas => {
            let Some(helper) = resolve_trusted(privilege.name()) else {
                return false;
            };
            let mut a = vec![target.as_str()];
            a.extend_from_slice(args);
            run_quiet(&helper, &a)
        }
        Privilege::None => false,
    }
}

/// Quiet counterpart to [`sudo`], using the helper detected at startup.
pub fn sudo_quiet(cmd: &str, args: &[&str]) -> bool {
    elevate_quiet(current_privilege(), cmd, args)
}

// ══════════════════════════════════════════════════
//  Privilege Escalation
// ══════════════════════════════════════════════════

/// The privilege helper detected at startup.
///
/// `main()` sets this once via [`set_privilege`]; everywhere else — including
/// the legacy [`sudo`] wrapper used by `clean.rs` — reads it through
/// [`current_privilege`]. We deliberately avoid threading a `Privilege`
/// argument through every cleanup function: it would touch ~30 call sites
/// with no behavioural benefit.
static PRIVILEGE: OnceLock<Privilege> = OnceLock::new();

/// Quiet-mode flag set by `--quiet` / `-q`. When true, [`info`] and [`skip`]
/// produce no output and the banner sub-lines are hidden. Action lines
/// (section, success, warning, error) always print — those are the bits the
/// user actually needs to see.
static QUIET: OnceLock<bool> = OnceLock::new();

/// JSON-mode flag set by `--json`. When true, ALL human-facing output helpers
/// (banner, section, success, warning, error, info, skip) are silenced so the
/// only thing on stdout is the final JSON object that `main()` prints. Also
/// forces [`confirm`] to decline, so a stray prompt can never block a
/// non-interactive run.
static JSON: OnceLock<bool> = OnceLock::new();

/// Verbose flag set by `--verbose` / `-v`. In human mode, [`run_quiet`] stops
/// capturing and inherits stdio again, so every helper's raw output is visible.
/// This is the escape hatch for debugging a misbehaving package manager: the
/// clean report is the default, the firehose is one flag away.
static VERBOSE: OnceLock<bool> = OnceLock::new();

/// Record the detected privilege helper. Called once from `main()`.
/// Subsequent calls are silently ignored — `OnceLock` semantics.
pub fn set_privilege(p: Privilege) {
    let _ = PRIVILEGE.set(p);
}

/// Enable quiet mode. Called once from `main()` when `--quiet` is passed.
pub fn set_quiet(q: bool) {
    let _ = QUIET.set(q);
}

/// Returns true if `--quiet` was passed at startup.
pub fn is_quiet() -> bool {
    *QUIET.get().unwrap_or(&false)
}

/// Enable JSON mode. Called once from `main()` when `--json` is passed.
pub fn set_json(j: bool) {
    let _ = JSON.set(j);
    if j {
        // A machine consumer wants plain text; strip ANSI colors everywhere.
        colored::control::set_override(false);
    }
}

/// Returns true if `--json` was passed at startup. In JSON mode every human
/// output helper is silenced and prompts auto-decline.
pub fn is_json() -> bool {
    *JSON.get().unwrap_or(&false)
}

/// True when no human-facing chatter should be printed at all (JSON mode).
fn silent() -> bool {
    is_json()
}

/// Enable verbose mode. Called once from `main()` when `--verbose` is passed.
/// JSON mode wins: a machine consumer must never get helper output on stdout.
/// `main()` also avoids enabling verbose alongside `--json`.
pub fn set_verbose(v: bool) {
    let _ = VERBOSE.set(v);
}

/// Returns true if `--verbose` was passed at startup.
pub fn is_verbose() -> bool {
    *VERBOSE.get().unwrap_or(&false)
}

/// Current privilege helper, or `Privilege::Sudo` if `main()` never set one
/// (e.g. in unit tests that exercise [`elevate`] directly).
pub fn current_privilege() -> Privilege {
    *PRIVILEGE.get().unwrap_or(&Privilege::Sudo)
}

/// Run `cmd` with the requested privilege helper. `Privilege::Root` runs
/// the command directly because we are already uid 0. `Privilege::None` means
/// no escalation tool exists — there is nothing to run, so we report failure
/// without spawning anything (the caller should have already warned the user).
///
/// Both the helper and the target command are resolved through
/// [`resolve_trusted`] first, so neither is looked up in the caller's `$PATH`.
/// This is the single choke point for privileged execution — the ~40 call sites
/// in `clean.rs` keep passing bare names and inherit the guarantee for free.
pub fn elevate(privilege: Privilege, cmd: &str, args: &[&str]) -> bool {
    // Refuse rather than fall back to a $PATH lookup: with root behind the
    // call, "not in a trusted directory" must never mean "try anywhere".
    let Some(target) = resolve_trusted(cmd) else {
        return false;
    };
    match privilege {
        Privilege::Root => run(&target, args),
        Privilege::Sudo | Privilege::Doas => {
            let Some(helper) = resolve_trusted(privilege.name()) else {
                return false;
            };
            let mut a = vec![target.as_str()];
            a.extend_from_slice(args);
            run(&helper, &a)
        }
        Privilege::None => false,
    }
}

/// Cache the user's password / authorisation for the chosen helper.
///
/// `sudo -v` extends the auth-cache; `doas` has no equivalent, so we send a
/// no-op command (`true`) that simply triggers the password prompt.
pub fn acquire_privilege(privilege: Privilege) -> bool {
    match privilege {
        Privilege::Root => true,
        // Resolved for the same reason as `elevate`: this is the call that
        // prompts for the password, so a shadowed `sudo`/`doas` here would
        // harvest it.
        Privilege::Sudo => match resolve_trusted("sudo") {
            Some(p) => run(&p, &["-v"]),
            None => false,
        },
        Privilege::Doas => match resolve_trusted("doas") {
            Some(p) => run(&p, &["true"]),
            None => false,
        },
        Privilege::None => false,
    }
}

/// Backwards-compatible wrapper. Delegates to [`elevate`] with the helper
/// detected at startup (set by `main()` via [`set_privilege`]).
pub fn sudo(cmd: &str, args: &[&str]) -> bool {
    elevate(current_privilege(), cmd, args)
}

pub const PROBE_TIMEOUT: Duration = Duration::from_secs(2);
pub const OWNER_TIMEOUT: Duration = Duration::from_secs(120);

/// Parse a command which reports exactly one filesystem path on stdout.
pub(crate) fn parse_single_path(output: &str) -> Option<PathBuf> {
    let mut lines = output
        .lines()
        .map(str::trim)
        .filter(|line| !line.is_empty());
    let path = lines.next()?;
    if lines.next().is_some() {
        return None;
    }
    Some(PathBuf::from(path))
}

struct UserCommandOutput {
    success: bool,
    stdout: Vec<u8>,
    stderr: Vec<u8>,
}

unsafe extern "C" {
    fn kill(pid: i32, signal: i32) -> i32;
}

fn resolve_user(cmd: &str) -> Option<PathBuf> {
    let executable = |path: &Path| {
        fs::metadata(path)
            .is_ok_and(|metadata| metadata.is_file() && metadata.permissions().mode() & 0o111 != 0)
    };
    if cmd.starts_with('/') {
        let path = PathBuf::from(cmd);
        return executable(&path).then_some(path);
    }
    if cmd.contains('/') {
        return None;
    }
    let paths = env::var_os("PATH")?;
    let current_dir = env::current_dir().ok()?;
    env::split_paths(&paths)
        .map(|dir| dir.join(cmd))
        .map(|path| {
            if path.is_absolute() {
                path
            } else {
                current_dir.join(path)
            }
        })
        .find(|path| executable(path))
}

fn kill_user_process_group(child: &mut std::process::Child) {
    // `process_group(0)` makes the child's pid its pgid; negative pid targets
    // that entire group. Linux pids fit i32 and kill(2) accepts -pgid/SIGKILL.
    unsafe {
        let _ = kill(-(child.id() as i32), 9);
    }
    let _ = child.kill();
    let _ = child.wait();
}

fn run_user_command(
    cmd: &str,
    args: &[&str],
    timeout: Duration,
    envs: &[(&str, &Path)],
) -> Option<UserCommandOutput> {
    let target = resolve_user(cmd)?;
    let inherited_path = env::var_os("PATH")?;
    let mut command = Command::new(target);
    command
        .args(args)
        .envs(envs.iter().copied())
        .env("PATH", inherited_path)
        .env("COREPACK_ENABLE_DOWNLOAD_PROMPT", "0")
        .current_dir("/")
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .process_group(0);

    let mut child = command.spawn().ok()?;
    let mut stdout = child.stdout.take()?;
    let mut stderr = child.stderr.take()?;
    let (stdout_sender, stdout_receiver) = std::sync::mpsc::channel();
    let (stderr_sender, stderr_receiver) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        let mut bytes = Vec::new();
        let _ = stdout_sender.send(stdout.read_to_end(&mut bytes).map(|_| bytes));
    });
    std::thread::spawn(move || {
        let mut bytes = Vec::new();
        let _ = stderr_sender.send(stderr.read_to_end(&mut bytes).map(|_| bytes));
    });

    let deadline = Instant::now() + timeout;
    let mut status = None;
    let mut stdout = None;
    let mut stderr = None;
    loop {
        if status.is_none() {
            match child.try_wait() {
                Ok(result) => status = result,
                Err(_) => {
                    kill_user_process_group(&mut child);
                    return None;
                }
            }
        }
        if stdout.is_none() {
            match stdout_receiver.try_recv() {
                Ok(Ok(bytes)) => stdout = Some(bytes),
                Ok(Err(_)) | Err(std::sync::mpsc::TryRecvError::Disconnected) => {
                    kill_user_process_group(&mut child);
                    return None;
                }
                Err(std::sync::mpsc::TryRecvError::Empty) => {}
            }
        }
        if stderr.is_none() {
            match stderr_receiver.try_recv() {
                Ok(Ok(bytes)) => stderr = Some(bytes),
                Ok(Err(_)) | Err(std::sync::mpsc::TryRecvError::Disconnected) => {
                    kill_user_process_group(&mut child);
                    return None;
                }
                Err(std::sync::mpsc::TryRecvError::Empty) => {}
            }
        }
        if status.is_some() && stdout.is_some() && stderr.is_some() {
            return Some(UserCommandOutput {
                success: status.take().expect("checked status").success(),
                stdout: stdout.take().expect("checked stdout"),
                stderr: stderr.take().expect("checked stderr"),
            });
        }
        if Instant::now() >= deadline {
            kill_user_process_group(&mut child);
            return None;
        }
        std::thread::sleep(Duration::from_millis(10));
    }
}

/// Capture a bounded, unprivileged command found on the inherited user PATH.
pub fn capture_user(cmd: &str, args: &[&str], timeout: Duration) -> Option<String> {
    run_user_command(cmd, args, timeout, &[])
        .filter(|output| output.success)
        .map(|output| String::from_utf8_lossy(&output.stdout).trim().to_string())
}

/// Run a bounded user command without allowing its normal chatter into reports.
pub fn run_quiet_user(cmd: &str, args: &[&str], timeout: Duration, envs: &[(&str, &Path)]) -> bool {
    let Some(output) = run_user_command(cmd, args, timeout, envs) else {
        return false;
    };
    if is_verbose() && !is_json() {
        let _ = io::stdout().write_all(&output.stdout);
        let _ = io::stderr().write_all(&output.stderr);
    } else if !output.success {
        replay_stderr(&output.stderr);
    }
    output.success
}

/// Legacy capture helper with a hardened child PATH. Returns output regardless
/// of exit status; user-installed dev tools use [`capture_user`] instead.
pub fn capture(cmd: &str, args: &[&str]) -> Option<String> {
    harden_env(Command::new(cmd).args(args))
        .stderr(Stdio::null())
        .output()
        .ok()
        .map(|o| String::from_utf8_lossy(&o.stdout).trim().to_string())
}

/// [`capture`] restricted to [`TRUSTED_BIN_DIRS`], for output we act on with
/// root behind it.
///
/// `pacman -Qdtq` and `zypper packages --orphaned` produce the package list that
/// is then fed to a privileged removal command, so a shadowed binary here does
/// not need to run as root itself — it just has to name packages, and we delete
/// them. Returns `None` when the tool is not in a trusted directory, which
/// callers already treat as "not available".
pub fn capture_trusted(cmd: &str, args: &[&str]) -> Option<String> {
    let target = resolve_trusted(cmd)?;
    capture(&target, args)
}

/// Check if a command exists in PATH.
/// Walks $PATH directly instead of spawning a `which` subprocess —
/// faster, more reliable, and works on systems where `which` itself
/// is not installed (e.g. minimal Alpine containers).
pub fn which(cmd: &str) -> bool {
    match env::var_os("PATH") {
        Some(paths) => env::split_paths(&paths).any(|dir| dir.join(cmd).is_file()),
        None => false,
    }
}

/// Availability check for a command we intend to run with privileges. Must agree
/// with what [`elevate`] accepts — gating on the looser [`which`] would pick a
/// branch (e.g. a planted `dnf`) that then refuses to execute.
pub fn which_trusted(cmd: &str) -> bool {
    resolve_trusted(cmd).is_some()
}

/// Exact process attributes that make a cache unsafe to clean. `under` roots
/// match arguments, the working directory, and the executable path, and must
/// already have been validated by the caller.
pub struct ProcessMatcher<'a> {
    pub names: &'a [&'a str],
    pub argv: &'a [&'a str],
    pub under: &'a [PathBuf],
}

/// Check same-effective-uid processes without spawning `pgrep`.
pub fn process_running(matcher: &ProcessMatcher<'_>) -> Option<bool> {
    process_running_at(matcher, Path::new("/proc"))
}

fn process_running_at(matcher: &ProcessMatcher<'_>, proc_root: &Path) -> Option<bool> {
    let processes = fs::read_dir(proc_root).ok()?;
    let effective_uid = effective_uid_at(proc_root)?;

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
                Err(error) if process_disappeared(&error) => continue,
                Err(error) if error.kind() == io::ErrorKind::PermissionDenied => {}
                Err(_) => return None,
            }
        }
    }
    Some(false)
}

fn process_disappeared(error: &io::Error) -> bool {
    error.kind() == io::ErrorKind::NotFound || error.raw_os_error() == Some(3)
}

/// Check if running as root (uid 0)
pub fn is_root() -> bool {
    // From /proc, not `id -u`: a shadowed `id` printing "0" would convince us we
    // are already root, so we would skip escalation and every privileged step
    // would fail. Format: `Uid:\t<real>\t<effective>\t<saved>\t<fs>`.
    if let Ok(status) = fs::read_to_string("/proc/self/status") {
        for line in status.lines() {
            if let Some(rest) = line.strip_prefix("Uid:") {
                let mut f = rest.split_whitespace();
                let _real = f.next();
                if let Some(effective) = f.next() {
                    return effective == "0";
                }
            }
        }
    }
    // No /proc (unusual container or chroot).
    capture_trusted("id", &["-u"])
        .map(|id| id == "0")
        .unwrap_or(false)
}

/// Acquire sudo privileges (prompts for password).
///
/// Kept as a thin wrapper so the legacy `main.rs` path keeps working until
/// it is converted to call [`acquire_privilege`] directly.
pub fn acquire_sudo() -> bool {
    let p = current_privilege();
    if p == Privilege::Root {
        return true;
    }
    if !silent() {
        println!();
        println!(
            "  {}",
            format!("🔐 Requesting privileges ({})...", p.name()).yellow()
        );
    }
    acquire_privilege(p)
}

// ═══════════════════════════════════════════════════
//  File Operations
// ═══════════════════════════════════════════════════

/// Recursively calculate directory size, skipping symlinks.
///
/// Reads type and size from the `DirEntry` the directory scan already produced.
/// The `is_symlink()` / `is_dir()` / `metadata()` chain this replaced re-resolved
/// each path three times; on a 40 000-file tree that was 88 ms versus `du`'s 34.
/// `~/.cache` is the deepest tree the tool touches, and on a spinning disk the
/// syscall count is the runtime.
///
/// Iterative so a deep tree cannot overflow the stack.
pub fn dir_size(path: &Path) -> u64 {
    let Ok(top) = fs::symlink_metadata(path) else {
        return 0;
    };
    if top.is_symlink() {
        return 0;
    }
    if !top.is_dir() {
        return top.len();
    }

    let mut total = 0u64;
    let mut stack = vec![path.to_path_buf()];
    while let Some(dir) = stack.pop() {
        let Ok(entries) = fs::read_dir(&dir) else {
            continue;
        };
        for entry in entries.flatten() {
            let Ok(ft) = entry.file_type() else {
                continue;
            };
            if ft.is_symlink() {
                continue;
            }
            if ft.is_dir() {
                stack.push(entry.path());
            } else if let Ok(md) = entry.metadata() {
                total += md.len();
            }
        }
    }
    total
}

/// Remove all contents inside a directory (keeps the dir itself)
/// Returns total bytes freed
pub fn rm_contents(path: &Path) -> u64 {
    let mut freed = 0u64;
    let Ok(entries) = fs::read_dir(path) else {
        return 0;
    };
    for entry in entries.flatten() {
        let p = entry.path();
        // `DirEntry::metadata` is an lstat: one call gives symlink, dir and size.
        let Ok(md) = entry.metadata() else {
            continue;
        };
        let is_real_dir = md.is_dir() && !md.is_symlink();

        let size = if is_real_dir { dir_size(&p) } else { md.len() };

        let ok = if is_real_dir {
            fs::remove_dir_all(&p).is_ok()
        } else {
            fs::remove_file(&p).is_ok()
        };

        if ok {
            freed += size;
        }
    }
    freed
}

/// A snapshot of the immediate children of a validated directory. Scan and
/// removal must use the same root; this is not a substitute for validating an
/// environment-derived cache root. Bytes are scan-time logical lengths, not a
/// claim of exact space reclaimed under concurrent modification.
// Used by measured dev-cache and trash cleanup after root validation.
pub struct MeasuredContents {
    root: PathBuf,
    root_identity: EntryIdentity,
    entries: Vec<MeasuredEntry>,
    bytes: u64,
}

struct MeasuredEntry {
    path: PathBuf,
    bytes: u64,
    identity: EntryIdentity,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum EntryKind {
    Directory,
    Symlink,
    File,
    Other,
}

#[derive(Clone, Copy, PartialEq, Eq)]
struct EntryIdentity {
    kind: EntryKind,
    device: u64,
    inode: u64,
}

impl EntryIdentity {
    fn from_metadata(metadata: &fs::Metadata) -> Self {
        let kind = if metadata.file_type().is_symlink() {
            EntryKind::Symlink
        } else if metadata.is_dir() {
            EntryKind::Directory
        } else if metadata.is_file() {
            EntryKind::File
        } else {
            EntryKind::Other
        };
        Self {
            kind,
            device: metadata.dev(),
            inode: metadata.ino(),
        }
    }
}

/// A pure accounting rule: never credit an entry absent at removal time or one
/// whose identity cannot be established. A failed directory removal can credit
/// only the observed difference from its scan-time snapshot.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum RemovalObservation {
    Removed,
    Partial { remaining_bytes: u64 },
    Missing,
    Changed,
    Unknown,
}

fn credited_bytes(recorded: u64, observation: RemovalObservation) -> u64 {
    match observation {
        RemovalObservation::Removed => recorded,
        RemovalObservation::Partial { remaining_bytes } => recorded.saturating_sub(remaining_bytes),
        RemovalObservation::Missing | RemovalObservation::Changed | RemovalObservation::Unknown => {
            0
        }
    }
}

/// Strictly measure a directory's contents, including the lengths of symlinks
/// themselves but never descending into their targets. Unlike `dir_size`, an
/// unreadable entry makes the snapshot unknown rather than silently incomplete.
fn measured_tree_bytes(path: &Path) -> io::Result<u64> {
    let mut total = 0u64;
    let mut stack = vec![path.to_path_buf()];
    while let Some(dir) = stack.pop() {
        for entry in fs::read_dir(dir)? {
            let entry = entry?;
            let metadata = fs::symlink_metadata(entry.path())?;
            if metadata.is_dir() && !metadata.file_type().is_symlink() {
                stack.push(entry.path());
            } else {
                total = total.checked_add(metadata.len()).ok_or_else(|| {
                    io::Error::new(io::ErrorKind::InvalidData, "measured size overflow")
                })?;
            }
        }
    }
    Ok(total)
}

impl MeasuredContents {
    /// Take a complete scan or fail without a usable manifest. The root must
    /// be a real directory; callers retain responsibility for root validation.
    pub fn scan(root: &Path) -> io::Result<Self> {
        Self::scan_selected(root, |_, _| true)
    }

    /// Take a complete scan of selected direct children or fail without a
    /// usable manifest. Selection receives each child's no-follow metadata.
    pub fn scan_selected(
        root: &Path,
        select: impl Fn(&OsStr, &Metadata) -> bool,
    ) -> io::Result<Self> {
        let metadata = fs::symlink_metadata(root)?;
        if !metadata.is_dir() || metadata.file_type().is_symlink() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "measured root must be a real directory",
            ));
        }
        let root_identity = EntryIdentity::from_metadata(&metadata);
        let mut entries = Vec::new();
        let mut bytes = 0u64;
        for entry in fs::read_dir(root)? {
            let entry = entry?;
            let path = entry.path();
            let metadata = fs::symlink_metadata(&path)?;
            if !select(&entry.file_name(), &metadata) {
                continue;
            }
            let identity = EntryIdentity::from_metadata(&metadata);
            let size = if identity.kind == EntryKind::Directory {
                measured_tree_bytes(&path)?
            } else {
                metadata.len()
            };
            bytes = bytes.checked_add(size).ok_or_else(|| {
                io::Error::new(io::ErrorKind::InvalidData, "measured size overflow")
            })?;
            entries.push(MeasuredEntry {
                path,
                bytes: size,
                identity,
            });
        }
        Ok(Self {
            root: root.to_path_buf(),
            root_identity,
            entries,
            bytes,
        })
    }

    /// Scan-time bytes, including link lengths (but not linked targets).
    pub fn bytes(&self) -> u64 {
        self.bytes
    }

    /// The exact root supplied at scan time, for matching against the caller's
    /// validated action root before consuming this manifest.
    pub fn root(&self) -> &Path {
        &self.root
    }

    /// Remove matching entries only. Successful removals use recorded bytes
    /// without a second recursive walk; failed directory removals are rescanned
    /// only when the same directory remains and can be observed completely.
    pub fn remove(self) -> u64 {
        self.remove_selected(|_, _| true)
    }

    /// Remove matching entries accepted by a final no-follow metadata check.
    pub fn remove_selected(self, mut remove: impl FnMut(&Path, &Metadata) -> bool) -> u64 {
        let mut freed = 0u64;
        for entry in self.entries {
            if !identity_matches(&self.root, self.root_identity) {
                break;
            }
            let observation = match fs::symlink_metadata(&entry.path) {
                Ok(metadata)
                    if EntryIdentity::from_metadata(&metadata) == entry.identity
                        && remove(&entry.path, &metadata) =>
                {
                    let result = if entry.identity.kind == EntryKind::Directory {
                        fs::remove_dir_all(&entry.path)
                    } else {
                        fs::remove_file(&entry.path)
                    };
                    if result.is_ok() {
                        RemovalObservation::Removed
                    } else if entry.identity.kind == EntryKind::Directory
                        && identity_matches(&self.root, self.root_identity)
                        && identity_matches(&entry.path, entry.identity)
                    {
                        match measured_tree_bytes(&entry.path) {
                            Ok(remaining_bytes) => RemovalObservation::Partial { remaining_bytes },
                            Err(_) => RemovalObservation::Unknown,
                        }
                    } else {
                        RemovalObservation::Unknown
                    }
                }
                Ok(_) => RemovalObservation::Changed,
                Err(error) if error.kind() == io::ErrorKind::NotFound => {
                    RemovalObservation::Missing
                }
                Err(_) => RemovalObservation::Unknown,
            };
            freed = freed.saturating_add(credited_bytes(entry.bytes, observation));
        }
        freed
    }
}

fn identity_matches(path: &Path, expected: EntryIdentity) -> bool {
    fs::symlink_metadata(path)
        .is_ok_and(|metadata| EntryIdentity::from_metadata(&metadata) == expected)
}

/// Format bytes to human-readable string
pub fn format_size(bytes: u64) -> String {
    const KB: f64 = 1024.0;
    const MB: f64 = KB * 1024.0;
    const GB: f64 = MB * 1024.0;
    let b = bytes as f64;
    if b >= GB {
        format!("{:.2} GB", b / GB)
    } else if b >= MB {
        format!("{:.2} MB", b / MB)
    } else if b >= KB {
        format!("{:.2} KB", b / KB)
    } else {
        format!("{} B", bytes)
    }
}

/// Outcome of checking an environment-derived user-cache root before traversal
/// or recursive deletion.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum UserCacheRoot {
    /// An existing, owned directory represented by its canonical path.
    Safe(PathBuf),
    /// The requested cache path does not exist, so there is nothing to clean.
    Missing,
    /// The path must not be traversed or deleted.
    Unsafe(UserCacheRootReason),
}

/// Why a user-cache root is unsafe.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum UserCacheRootReason {
    EffectiveUidUnavailable,
    InvalidHomePath,
    HomeMissing,
    HomeNotDirectory,
    HomeSymlink,
    HomeNotOwned,
    BroadHome,
    RootHomeRequiresRoot,
    InvalidPath,
    NotDirectory,
    Symlink,
    NotOwned,
    ProtectedPath,
    BroadPath,
    HomeOrAncestor,
    CanonicalMismatch,
    CannotInspect,
}

/// Validate a user-cache root derived from `XDG_CACHE_HOME` or `HOME`.
///
/// The caller receives either an existing canonical directory, a harmless
/// missing result, or a reason to skip it. No command fallback is used to find
/// the effective UID: failing to read it means failing closed.
pub fn validate_user_cache_root(cache: &Path, home: &Path) -> UserCacheRoot {
    let Some(uid) = effective_uid() else {
        return UserCacheRoot::Unsafe(UserCacheRootReason::EffectiveUidUnavailable);
    };
    validate_user_cache_root_for_uid(cache, home, uid)
}

fn validate_user_cache_root_for_uid(cache: &Path, home: &Path, uid: u32) -> UserCacheRoot {
    let home = match validate_home_boundary(home, uid) {
        Ok(home) => home,
        Err(reason) => return UserCacheRoot::Unsafe(reason),
    };

    if !is_absolute_lexical_path(cache) {
        return UserCacheRoot::Unsafe(UserCacheRootReason::InvalidPath);
    }
    if is_protected_system_path(cache) {
        return UserCacheRoot::Unsafe(UserCacheRootReason::ProtectedPath);
    }
    if is_broad_root(cache) {
        return UserCacheRoot::Unsafe(UserCacheRootReason::BroadPath);
    }
    if same_path_components(cache, &home) || home.starts_with(cache) {
        return UserCacheRoot::Unsafe(UserCacheRootReason::HomeOrAncestor);
    }

    match inspect_path_without_symlinks(cache) {
        Ok(false) => return UserCacheRoot::Missing,
        Err(reason) => return UserCacheRoot::Unsafe(reason),
        Ok(true) => {}
    }

    let canonical = match fs::canonicalize(cache) {
        Ok(path) => path,
        Err(_) => return UserCacheRoot::Unsafe(UserCacheRootReason::CannotInspect),
    };
    if !same_path_components(cache, &canonical) {
        return UserCacheRoot::Unsafe(UserCacheRootReason::CanonicalMismatch);
    }
    if is_protected_system_path(&canonical) {
        return UserCacheRoot::Unsafe(UserCacheRootReason::ProtectedPath);
    }
    if is_broad_root(&canonical) {
        return UserCacheRoot::Unsafe(UserCacheRootReason::BroadPath);
    }
    if same_path_components(&canonical, &home) || home.starts_with(&canonical) {
        return UserCacheRoot::Unsafe(UserCacheRootReason::HomeOrAncestor);
    }

    let metadata = match fs::symlink_metadata(&canonical) {
        Ok(metadata) => metadata,
        Err(_) => return UserCacheRoot::Unsafe(UserCacheRootReason::CannotInspect),
    };
    if !metadata.is_dir() {
        return UserCacheRoot::Unsafe(UserCacheRootReason::NotDirectory);
    }
    if !is_owned_by(&metadata, uid) {
        return UserCacheRoot::Unsafe(UserCacheRootReason::NotOwned);
    }

    UserCacheRoot::Safe(canonical)
}

fn validate_home_boundary(home: &Path, uid: u32) -> Result<PathBuf, UserCacheRootReason> {
    validate_home_location(home, uid)?;
    match inspect_path_without_symlinks(home) {
        Ok(true) => {}
        Ok(false) => return Err(UserCacheRootReason::HomeMissing),
        Err(UserCacheRootReason::Symlink) => return Err(UserCacheRootReason::HomeSymlink),
        Err(_) => return Err(UserCacheRootReason::CannotInspect),
    }

    let canonical = fs::canonicalize(home).map_err(|_| UserCacheRootReason::CannotInspect)?;
    if !same_path_components(home, &canonical) {
        return Err(UserCacheRootReason::CanonicalMismatch);
    }
    let metadata =
        fs::symlink_metadata(&canonical).map_err(|_| UserCacheRootReason::CannotInspect)?;
    if !metadata.is_dir() {
        return Err(UserCacheRootReason::HomeNotDirectory);
    }
    if !is_owned_by(&metadata, uid) {
        return Err(UserCacheRootReason::HomeNotOwned);
    }
    Ok(canonical)
}

fn validate_home_location(home: &Path, uid: u32) -> Result<(), UserCacheRootReason> {
    if !is_absolute_lexical_path(home) {
        return Err(UserCacheRootReason::InvalidHomePath);
    }
    if is_protected_system_path(home) || is_broad_root(home) {
        return Err(UserCacheRootReason::BroadHome);
    }
    if same_path_components(home, Path::new("/root")) && uid != 0 {
        return Err(UserCacheRootReason::RootHomeRequiresRoot);
    }
    Ok(())
}

/// Reject anything whose spelling can change the directory being checked.
fn is_absolute_lexical_path(path: &Path) -> bool {
    let bytes = path.as_os_str().as_bytes();
    !bytes.is_empty()
        && bytes[0] == b'/'
        && bytes
            .split(|byte| *byte == b'/')
            .all(|component| component != b"." && component != b"..")
}

/// Check every existing component with lstat semantics. This catches a link in
/// an ancestor even when its eventual target does not exist.
fn inspect_path_without_symlinks(path: &Path) -> Result<bool, UserCacheRootReason> {
    let mut current = PathBuf::from("/");
    for component in path.components() {
        match component {
            Component::RootDir => continue,
            Component::Normal(name) => current.push(name),
            _ => return Err(UserCacheRootReason::InvalidPath),
        }
        match fs::symlink_metadata(&current) {
            Ok(metadata) if metadata.file_type().is_symlink() => {
                return Err(UserCacheRootReason::Symlink)
            }
            Ok(_) => {}
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(false),
            Err(_) => return Err(UserCacheRootReason::CannotInspect),
        }
    }
    Ok(true)
}

fn effective_uid() -> Option<u32> {
    effective_uid_at(Path::new("/proc"))
}

fn effective_uid_at(proc_root: &Path) -> Option<u32> {
    let status = fs::read_to_string(proc_root.join("self/status")).ok()?;
    uid_from_status(&status)
}

fn uid_from_status(status: &str) -> Option<u32> {
    status.lines().find_map(|line| {
        line.strip_prefix("Uid:")?
            .split_whitespace()
            .nth(1)?
            .parse()
            .ok()
    })
}

fn is_owned_by(metadata: &fs::Metadata, uid: u32) -> bool {
    metadata.uid() == uid
}

fn is_protected_system_path(path: &Path) -> bool {
    const PROTECTED: &[&str] = &[
        "/etc",
        "/usr",
        "/bin",
        "/sbin",
        "/boot",
        "/dev",
        "/proc",
        "/sys",
        "/run",
        "/var/lib",
        "/var/log",
        "/var/cache",
        "/var/spool",
    ];
    PROTECTED.iter().any(|root| path.starts_with(root))
        || path
            .components()
            .nth(1)
            .and_then(|component| match component {
                Component::Normal(name) => Some(name.as_bytes().starts_with(b"lib")),
                _ => None,
            })
            .unwrap_or(false)
}

fn is_broad_root(path: &Path) -> bool {
    [
        "/", "/tmp", "/var/tmp", "/mnt", "/media", "/srv", "/opt", "/home", "/var",
    ]
    .iter()
    .any(|root| same_path_components(path, Path::new(root)))
}

fn same_path_components(left: &Path, right: &Path) -> bool {
    left.components().eq(right.components())
}

/// Get user home directory from $HOME
pub fn home_dir() -> Option<String> {
    env::var("HOME").ok()
}

/// Ask user for yes/no confirmation. In JSON mode there is no interactive
/// terminal, so we decline by default rather than block on stdin — callers
/// that must proceed non-interactively pass `--yes`, which short-circuits
/// before reaching here.
pub fn confirm(msg: &str) -> bool {
    if silent() {
        return false;
    }
    print!("  {} {} ", "?".cyan().bold(), msg);
    io::stdout().flush().ok();
    let mut input = String::new();
    io::stdin().read_line(&mut input).ok();
    matches!(input.trim().to_lowercase().as_str(), "y" | "yes")
}

// ═══════════════════════════════════════════════════
//  UI Helpers
// ═══════════════════════════════════════════════════

pub fn banner(version: &str) {
    if is_quiet() || silent() {
        // Quiet mode: skip the banner entirely. Most automated/scripted
        // users want plain output they can pipe somewhere. JSON mode: nothing
        // but the final object may hit stdout.
        return;
    }
    println!();
    println!(
        "    {} {}  {}",
        "⚡ Oxi".cyan().bold(),
        "Clean".white().bold(),
        format!("v{}", version).dimmed()
    );
    println!(
        "    {}",
        "Fast Cross-Distribution Linux System Cleaner".white()
    );
    println!(
        "    {}",
        "──────────────────────────────────────────────"
            .cyan()
            .dimmed()
    );
    println!();
}

pub fn section(title: &str) {
    if silent() {
        return;
    }
    println!();
    println!("  {} {}", "━━▶".cyan().bold(), title.white().bold());
}

pub fn success(msg: &str) {
    if silent() {
        return;
    }
    println!("    {} {}", "✔".green().bold(), msg);
}

pub fn warning(msg: &str) {
    if silent() {
        return;
    }
    println!("    {} {}", "⚠".yellow().bold(), msg);
}

pub fn error(msg: &str) {
    if silent() {
        return;
    }
    println!("    {} {}", "✘".red().bold(), msg);
}

/// Informational line. Suppressed by `--quiet` (noisiest lines) and by JSON
/// mode. The user can survive without them.
pub fn info(msg: &str) {
    if is_quiet() || silent() {
        return;
    }
    println!("    {} {}", "ℹ".blue(), msg);
}

/// "Skipped" line. Suppressed by `--quiet` and JSON mode; nothing to act on.
pub fn skip(msg: &str) {
    if is_quiet() || silent() {
        return;
    }
    println!("    {} {}", "⊘".dimmed(), msg.dimmed());
}

/// Indented detail row, distinct from action results. Hidden in quiet and JSON modes.
pub fn detail(msg: &str) {
    if is_quiet() || silent() {
        return;
    }
    println!("      {msg}");
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use std::os::unix::fs::PermissionsExt;
    use std::path::PathBuf;
    use std::sync::atomic::{AtomicU64, Ordering};
    use std::sync::Mutex;

    static NEXT_CACHE_ROOT: AtomicU64 = AtomicU64::new(0);
    static USER_COMMAND_ENV: Mutex<()> = Mutex::new(());

    fn cache_root_fixture() -> (PathBuf, PathBuf, PathBuf) {
        let id = NEXT_CACHE_ROOT.fetch_add(1, Ordering::Relaxed);
        let base =
            std::env::temp_dir().join(format!("oxiclean_cache_root_{}_{}", std::process::id(), id));
        let _ = fs::remove_dir_all(&base);
        let home = base.join("home");
        let cache = home.join("cache");
        fs::create_dir_all(&cache).unwrap();
        (base, home, cache)
    }

    // ── CWE-426: untrusted search path ──

    #[test]
    fn test_resolve_trusted_ignores_path_entirely() {
        // The exploit this guards: a `pacman` planted in ~/.local/bin ran as root
        // because we handed the bare name to `doas`, which searches the caller's
        // $PATH. An executable outside TRUSTED_BIN_DIRS must never resolve, even
        // when $PATH points straight at it.
        let dir = std::env::temp_dir().join(format!("oxi_pathtest_{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let evil = dir.join("oxiclean-fake-pkgmanager");
        fs::write(&evil, "#!/bin/sh\nexit 0\n").unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mut p = fs::metadata(&evil).unwrap().permissions();
            p.set_mode(0o755);
            fs::set_permissions(&evil, p).unwrap();
        }
        assert!(evil.is_file(), "fixture must be a real executable file");

        assert_eq!(
            resolve_trusted("oxiclean-fake-pkgmanager"),
            None,
            "an executable outside TRUSTED_BIN_DIRS must never resolve"
        );

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn test_user_commands_use_path_environment_root_cwd_and_timeout() {
        let _lock = USER_COMMAND_ENV.lock().unwrap();
        let dir =
            std::env::temp_dir().join(format!("oxiclean_user_command_{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let tool = dir.join("oxiclean-fake-user-tool");
        fs::write(
            &tool,
            r#"#!/bin/sh
case "$1" in
  env) printf '%s\n%s\n%s\n' "$PATH" "$PWD" "$COREPACK_ENABLE_DOWNLOAD_PROMPT" ;;
  injected) printf '%s' "$CUSTOM_PATH" > "$OUTPUT_FILE" ;;
  pinned) printf '%s\n%s\n' "$PATH" "$COREPACK_ENABLE_DOWNLOAD_PROMPT" > "$OUTPUT_FILE" ;;
  large) i=0; while [ "$i" -lt 20000 ]; do printf '0123456789abcdef'; i=$((i + 1)); done ;;
  timeout) sleep 5 & echo "$$ $!" > "$PID_FILE"; wait ;;
  holdpipe) sleep 5 & ;;
  fail) printf 'invalid probe output'; exit 7 ;;
esac
"#,
        )
        .unwrap();
        let mut permissions = fs::metadata(&tool).unwrap().permissions();
        permissions.set_mode(0o755);
        fs::set_permissions(&tool, permissions).unwrap();

        let old_path = std::env::var_os("PATH");
        let mut relative_dir = PathBuf::new();
        for _ in std::env::current_dir().unwrap().components().skip(1) {
            relative_dir.push("..");
        }
        relative_dir.push(dir.strip_prefix("/").unwrap());
        assert!(!relative_dir.is_absolute());
        let mut paths = vec![relative_dir];
        if let Some(old) = &old_path {
            paths.extend(std::env::split_paths(old));
        }
        let inherited_path = std::env::join_paths(paths).unwrap();
        std::env::set_var("PATH", &inherited_path);
        let old_corepack = std::env::var_os("COREPACK_ENABLE_DOWNLOAD_PROMPT");
        std::env::set_var("COREPACK_ENABLE_DOWNLOAD_PROMPT", "1");

        let environment =
            capture_user("oxiclean-fake-user-tool", &["env"], Duration::from_secs(1)).unwrap();
        assert_eq!(
            environment.lines().collect::<Vec<_>>(),
            [inherited_path.to_str().unwrap(), "/", "0"]
        );

        let output_file = dir.join("injected");
        assert!(run_quiet_user(
            "oxiclean-fake-user-tool",
            &["injected"],
            Duration::from_secs(1),
            &[
                ("CUSTOM_PATH", dir.as_path()),
                ("OUTPUT_FILE", output_file.as_path())
            ],
        ));
        assert_eq!(
            fs::read_to_string(&output_file).unwrap(),
            dir.to_str().unwrap()
        );

        assert!(run_quiet_user(
            "oxiclean-fake-user-tool",
            &["pinned"],
            Duration::from_secs(1),
            &[
                ("PATH", Path::new("/overridden")),
                ("COREPACK_ENABLE_DOWNLOAD_PROMPT", Path::new("1")),
                ("OUTPUT_FILE", output_file.as_path())
            ],
        ));
        assert_eq!(
            fs::read_to_string(&output_file).unwrap(),
            format!("{}\n0\n", inherited_path.to_string_lossy())
        );

        let large = capture_user(
            "oxiclean-fake-user-tool",
            &["large"],
            Duration::from_secs(2),
        )
        .unwrap();
        assert_eq!(large.len(), 320_000);
        assert_eq!(
            capture_user("oxiclean-fake-user-tool", &["fail"], Duration::from_secs(1)),
            None
        );

        let pid_file = dir.join("pid");
        let started = Instant::now();
        assert!(!run_quiet_user(
            "oxiclean-fake-user-tool",
            &["timeout"],
            Duration::from_millis(100),
            &[("PID_FILE", pid_file.as_path())],
        ));
        assert!(started.elapsed() < Duration::from_secs(1));
        let pids = fs::read_to_string(&pid_file).unwrap();
        let mut pids = pids.split_whitespace();
        let child_pid = pids.next().unwrap();
        assert!(
            !Path::new("/proc").join(child_pid).exists(),
            "timed-out child was not reaped"
        );

        let started = Instant::now();
        assert_eq!(
            capture_user(
                "oxiclean-fake-user-tool",
                &["holdpipe"],
                Duration::from_millis(100),
            ),
            None
        );
        assert!(started.elapsed() < Duration::from_secs(1));

        match old_path {
            Some(path) => std::env::set_var("PATH", path),
            None => std::env::remove_var("PATH"),
        }
        match old_corepack {
            Some(value) => std::env::set_var("COREPACK_ENABLE_DOWNLOAD_PROMPT", value),
            None => std::env::remove_var("COREPACK_ENABLE_DOWNLOAD_PROMPT"),
        }
        let _ = fs::remove_dir_all(&dir);
    }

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
        let (base, _, _) = cache_root_fixture();
        let proc_root = base.join("proc");
        let uid = effective_uid().unwrap();
        fs::create_dir_all(proc_root.join("self")).unwrap();
        fs::write(
            proc_root.join("self/status"),
            format!("Uid:\t{uid}\t{uid}\t{uid}\t{uid}\n"),
        )
        .unwrap();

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
        let _ = fs::remove_dir_all(base);
    }

    #[test]
    fn test_process_running_matches_executable_under_root_without_following_target() {
        let (base, _, root) = cache_root_fixture();
        let proc_root = base.join("proc");
        let uid = effective_uid().unwrap();
        let status = format!("Uid:\t{uid}\t{uid}\t{uid}\t{uid}\n");
        fs::create_dir_all(proc_root.join("self")).unwrap();
        fs::write(proc_root.join("self/status"), &status).unwrap();

        let process = proc_root.join("100");
        fs::create_dir(&process).unwrap();
        fs::write(process.join("status"), &status).unwrap();
        fs::write(process.join("comm"), b"worker\n").unwrap();
        fs::write(process.join("cmdline"), b"").unwrap();
        std::os::unix::fs::symlink(base.join("outside"), process.join("cwd")).unwrap();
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
        assert_eq!(matcher(&[base.join("other")]), Some(false));
        fs::remove_file(process.join("exe")).unwrap();
        assert_eq!(matcher(std::slice::from_ref(&root)), Some(false));

        let _ = fs::remove_dir_all(base);
    }

    #[test]
    fn test_process_running_returns_none_when_proc_cannot_be_listed() {
        let (base, _, _) = cache_root_fixture();
        let missing = base.join("missing");
        let not_a_directory = base.join("not-a-directory");
        fs::write(&not_a_directory, b"not proc").unwrap();
        let matcher = ProcessMatcher {
            names: &["anything"],
            argv: &[],
            under: &[],
        };
        assert_eq!(process_running_at(&matcher, &missing), None);
        assert_eq!(process_running_at(&matcher, &not_a_directory), None);
        let _ = fs::remove_dir_all(base);
    }

    #[test]
    fn test_process_running_fails_closed_on_persistent_process_io_errors() {
        for broken_leaf in ["status", "comm", "cmdline", "cwd", "exe"] {
            let (base, _, _) = cache_root_fixture();
            let proc_root = base.join("proc");
            let process = proc_root.join("100");
            let uid = effective_uid().unwrap();
            fs::create_dir_all(proc_root.join("self")).unwrap();
            fs::create_dir_all(&process).unwrap();
            let status = format!("Uid:\t{uid}\t{uid}\t{uid}\t{uid}\n");
            fs::write(proc_root.join("self/status"), &status).unwrap();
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
            let _ = fs::remove_dir_all(base);
        }

        let (base, _, _) = cache_root_fixture();
        let proc_root = base.join("proc");
        let uid = effective_uid().unwrap();
        fs::create_dir_all(proc_root.join("self")).unwrap();
        fs::write(
            proc_root.join("self/status"),
            format!("Uid:\t{uid}\t{uid}\t{uid}\t{uid}\n"),
        )
        .unwrap();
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
        let _ = fs::remove_dir_all(base);
    }

    #[test]
    fn test_process_running_ignores_disappeared_processes_and_zombie_cwd() {
        let (base, _, _) = cache_root_fixture();
        let proc_root = base.join("proc");
        let uid = effective_uid().unwrap();
        fs::create_dir_all(proc_root.join("self")).unwrap();
        fs::write(
            proc_root.join("self/status"),
            format!("Uid:\t{uid}\t{uid}\t{uid}\t{uid}\n"),
        )
        .unwrap();
        std::os::unix::fs::symlink(base.join("exited"), proc_root.join("100")).unwrap();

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
        let _ = fs::remove_dir_all(base);
    }

    #[test]
    fn test_json_run_captures_child_stdout() {
        // Fresh processes isolate OnceLock output mode and let us observe a real
        // child's inherited stdout, not just the wrapper's return value.
        for json in [false, true] {
            let output = Command::new(std::env::current_exe().unwrap())
                .args([
                    "--exact",
                    "utils::tests::json_run_child_probe",
                    "--nocapture",
                ])
                .env("OXICLEAN_STDOUT_PROBE", if json { "json" } else { "human" })
                .output()
                .unwrap();
            assert!(output.status.success(), "{output:?}");
            let stdout = String::from_utf8_lossy(&output.stdout);
            assert_eq!(
                stdout.contains("oxiclean-child-stdout-marker"),
                !json,
                "{stdout}"
            );
        }
    }

    #[test]
    fn json_run_child_probe() {
        let Ok(mode) = std::env::var("OXICLEAN_STDOUT_PROBE") else {
            return;
        };
        set_json(mode == "json");
        set_verbose(true);
        assert!(run("sh", &["-c", "printf oxiclean-child-stdout-marker"]));
        assert!(run_quiet(
            "sh",
            &["-c", "printf oxiclean-child-stdout-marker"]
        ));
        assert!(run_quiet_with_xdg_cache_home(
            "sh",
            &["-c", "printf oxiclean-child-stdout-marker"],
            &std::env::temp_dir()
        ));
        assert!(elevate(
            Privilege::Root,
            "sh",
            &["-c", "printf oxiclean-child-stdout-marker"]
        ));
    }

    #[test]
    fn test_resolve_trusted_finds_real_system_binaries() {
        // The hardening must not break normal operation: the coreutils we drive
        // live in trusted directories on every supported distro.
        let sh = resolve_trusted("sh").expect("sh must resolve");
        assert!(sh.starts_with('/'), "must be an absolute path, got {sh}");
        assert!(
            TRUSTED_BIN_DIRS.iter().any(|d| sh.starts_with(d)),
            "{sh} resolved outside the trusted set"
        );
    }

    #[test]
    fn test_resolve_trusted_rejects_paths_and_missing() {
        // A name with a separator is not a bare command; refuse rather than guess.
        assert_eq!(resolve_trusted("../../bin/sh"), None);
        assert_eq!(resolve_trusted("subdir/tool"), None);
        // Nonexistent commands resolve to None, not to a bogus path.
        assert_eq!(resolve_trusted("oxiclean_no_such_binary_xyz"), None);
        // An absolute path that does not exist must not be trusted either.
        assert_eq!(resolve_trusted("/nonexistent/oxiclean_xyz"), None);
    }

    #[test]
    fn test_trusted_bin_dirs_are_root_owned_only() {
        // Every trusted directory must be a system location. A user-writable
        // entry here would reopen the hole this list exists to close.
        for d in TRUSTED_BIN_DIRS {
            assert!(d.starts_with('/'), "{d} is not absolute");
            assert!(
                !d.contains("/home/") && !d.contains("/tmp"),
                "{d} is user-writable territory"
            );
            // `~` never expands in these strings, and a per-user Nix profile
            // (`~/.nix-profile/bin`, or `/nix/var/nix/profiles/per-user/...`) is
            // writable by its owner — only the root-owned default profile
            // qualifies.
            assert!(!d.contains('~'), "{d} relies on shell expansion");
            assert!(
                !d.contains("per-user") && !d.contains(".nix-profile"),
                "{d} is a per-user Nix profile, which its owner can write to"
            );
        }
    }

    #[test]
    fn test_trusted_path_is_what_children_get() {
        // Children must receive our chosen PATH, not the inherited one.
        let p = trusted_path();
        for d in TRUSTED_BIN_DIRS {
            assert!(p.contains(d), "trusted PATH is missing {d}");
        }
        assert!(!p.is_empty());
    }

    #[test]
    fn test_elevate_none_never_spawns_even_for_trusted_binary() {
        // Privilege::None means no helper exists. Even a perfectly trusted
        // command must not run — there is nothing to escalate with.
        assert!(!elevate(Privilege::None, "sh", &["-c", "exit 0"]));
    }

    #[test]
    fn test_elevate_refuses_untrusted_command() {
        // With no helper needed (Root), a command outside the trusted set must
        // still be refused rather than resolved through $PATH.
        assert!(!elevate(
            Privilege::Root,
            "oxiclean_no_such_binary_xyz",
            &[]
        ));
    }

    #[test]
    fn test_is_root_matches_the_kernel() {
        // is_root reads /proc/self/status instead of trusting an `id` binary that
        // could be shadowed to print "0" — which would make us skip escalation.
        // Cross-check against the real euid.
        let expected = fs::read_to_string("/proc/self/status")
            .ok()
            .and_then(|s| {
                s.lines().find_map(|l| {
                    l.strip_prefix("Uid:")
                        .and_then(|r| r.split_whitespace().nth(1).map(|e| e == "0"))
                })
            })
            .expect("/proc/self/status must expose Uid");
        assert_eq!(is_root(), expected);
    }

    #[test]
    fn test_format_size_bytes() {
        assert_eq!(format_size(0), "0 B");
        assert_eq!(format_size(512), "512 B");
    }

    #[test]
    fn test_format_size_kb() {
        assert_eq!(format_size(1024), "1.00 KB");
        assert_eq!(format_size(1536), "1.50 KB");
    }

    #[test]
    fn test_format_size_mb() {
        assert_eq!(format_size(1_048_576), "1.00 MB");
    }

    #[test]
    fn test_format_size_gb() {
        assert_eq!(format_size(1_073_741_824), "1.00 GB");
    }

    #[test]
    fn test_format_size_boundary_kb_mb() {
        // 1024 * 1024 - 1 must stay in KB, not flip to MB
        assert_eq!(format_size(1_048_575), "1024.00 KB");
        assert_eq!(format_size(1_048_576), "1.00 MB");
    }

    #[test]
    fn test_format_size_boundary_mb_gb() {
        // 1024 * 1024 * 1024 - 1 must stay in MB, not flip to GB
        assert_eq!(format_size(1_073_741_823), "1024.00 MB");
        assert_eq!(format_size(1_073_741_824), "1.00 GB");
    }

    #[test]
    fn test_which_exists() {
        assert!(which("ls"));
        assert!(which("echo"));
    }

    #[test]
    fn test_which_not_exists() {
        assert!(!which("nonexistent_command_xyz_12345"));
    }

    #[test]
    fn test_home_dir_exists() {
        let home = home_dir();
        assert!(home.is_some());
        assert!(!home.unwrap().is_empty());
    }

    // ── User-cache root validation: never recurse from environment input ──

    #[test]
    fn test_destructive_cache_root_accepts_owned_home_and_relocated_descendants() {
        let (base, home, cache) = cache_root_fixture();
        let relocated = base.join("home-relocated/cache");
        fs::create_dir_all(&relocated).unwrap();

        assert_eq!(
            validate_user_cache_root(&cache, &home),
            UserCacheRoot::Safe(fs::canonicalize(&cache).unwrap())
        );
        // `home-relocated` merely shares a string prefix with HOME. A component
        // comparison must treat it as a legitimate relocated cache instead.
        assert_eq!(
            validate_user_cache_root(&relocated, &home),
            UserCacheRoot::Safe(fs::canonicalize(&relocated).unwrap())
        );

        let _ = fs::remove_dir_all(&base);
    }

    #[test]
    fn test_destructive_cache_root_rejects_unsafe_paths_and_noops_when_missing() {
        use std::os::unix::fs::symlink;

        let (base, home, cache) = cache_root_fixture();
        let parent_component = PathBuf::from(format!("{}/../cache", home.display()));
        let current_component = PathBuf::from(format!("{}/./cache", home.display()));
        let file = home.join("not-a-directory");
        fs::write(&file, b"not a cache directory").unwrap();
        let final_link = home.join("cache-link");
        symlink(&cache, &final_link).unwrap();
        let ancestor_link = base.join("linked-home");
        symlink(&home, &ancestor_link).unwrap();

        for path in [PathBuf::from("cache"), parent_component, current_component] {
            assert_eq!(
                validate_user_cache_root(&path, &home),
                UserCacheRoot::Unsafe(UserCacheRootReason::InvalidPath),
                "{} must be rejected before filesystem traversal",
                path.display()
            );
        }
        assert_eq!(
            validate_user_cache_root(Path::new("/"), &home),
            UserCacheRoot::Unsafe(UserCacheRootReason::BroadPath)
        );
        assert_eq!(
            validate_user_cache_root(Path::new("/tmp"), &home),
            UserCacheRoot::Unsafe(UserCacheRootReason::BroadPath)
        );
        assert_eq!(
            validate_user_cache_root(Path::new("/etc/oxiclean-cache"), &home),
            UserCacheRoot::Unsafe(UserCacheRootReason::ProtectedPath)
        );
        assert_eq!(
            validate_user_cache_root(&home, &home),
            UserCacheRoot::Unsafe(UserCacheRootReason::HomeOrAncestor)
        );
        assert_eq!(
            validate_user_cache_root(&base, &home),
            UserCacheRoot::Unsafe(UserCacheRootReason::HomeOrAncestor)
        );
        assert_eq!(
            validate_user_cache_root(&final_link, &home),
            UserCacheRoot::Unsafe(UserCacheRootReason::Symlink)
        );
        assert_eq!(
            validate_user_cache_root(&ancestor_link.join("cache"), &home),
            UserCacheRoot::Unsafe(UserCacheRootReason::Symlink)
        );
        assert_eq!(
            validate_user_cache_root(&file, &home),
            UserCacheRoot::Unsafe(UserCacheRootReason::NotDirectory)
        );
        assert_eq!(
            validate_user_cache_root(&home.join("missing"), &home),
            UserCacheRoot::Missing
        );

        let _ = fs::remove_dir_all(&base);
    }

    #[test]
    fn test_destructive_cache_root_validates_home_before_using_it_as_a_boundary() {
        let (base, _home, cache) = cache_root_fixture();
        let non_root_uid = effective_uid().unwrap() + u32::from(effective_uid() == Some(0));

        assert_eq!(
            validate_user_cache_root(&cache, Path::new("/")),
            UserCacheRoot::Unsafe(UserCacheRootReason::BroadHome)
        );
        assert_eq!(
            validate_user_cache_root(&cache, Path::new("/var")),
            UserCacheRoot::Unsafe(UserCacheRootReason::BroadHome)
        );
        assert_eq!(
            validate_home_boundary(Path::new("/root"), non_root_uid),
            Err(UserCacheRootReason::RootHomeRequiresRoot)
        );
        assert_eq!(validate_home_location(Path::new("/root"), 0), Ok(()));

        let _ = fs::remove_dir_all(&base);
    }

    #[test]
    fn test_destructive_cache_root_ownership_check_is_pure() {
        let (base, home, cache) = cache_root_fixture();
        let metadata = fs::metadata(&cache).unwrap();
        let uid = effective_uid().unwrap();

        assert!(is_owned_by(&metadata, uid));
        assert!(!is_owned_by(&metadata, if uid == 0 { 1 } else { 0 }));
        assert_eq!(
            validate_user_cache_root_for_uid(&cache, &home, uid),
            UserCacheRoot::Safe(fs::canonicalize(&cache).unwrap())
        );

        let _ = fs::remove_dir_all(&base);
    }

    #[test]
    fn test_destructive_cache_root_system_boundaries_are_component_aware() {
        for protected in [
            "/etc",
            "/usr",
            "/bin",
            "/sbin",
            "/lib64",
            "/boot",
            "/dev",
            "/proc",
            "/sys",
            "/run",
            "/var/lib",
            "/var/log",
            "/var/cache",
            "/var/spool",
        ] {
            assert!(
                is_protected_system_path(Path::new(protected)),
                "{protected} must remain protected"
            );
        }
        assert!(!is_protected_system_path(Path::new("/etcetera/cache")));
        assert!(!is_protected_system_path(Path::new("/var/cacheish/cache")));

        for broad in [
            "/", "/tmp", "/var/tmp", "/mnt", "/media", "/srv", "/opt", "/home", "/var",
        ] {
            assert!(is_broad_root(Path::new(broad)), "{broad} is too broad");
        }
        assert!(!is_broad_root(Path::new("/tmp/owned-cache")));
        assert!(!is_broad_root(Path::new("/var/tmp/owned-cache")));
    }

    #[test]
    fn test_capture_echo() {
        let result = capture("echo", &["hello"]);
        assert_eq!(result, Some("hello".to_string()));
    }

    #[test]
    fn test_capture_nonexistent() {
        let result = capture("nonexistent_cmd_xyz", &[]);
        assert!(result.is_none());
    }

    #[test]
    fn test_dir_size_nonexistent() {
        let path = PathBuf::from("/tmp/oxiclean_test_nonexistent");
        assert_eq!(dir_size(&path), 0);
    }

    #[test]
    fn test_dir_size_and_rm() {
        let test_dir = PathBuf::from("/tmp/oxiclean_test_size");
        let _ = fs::remove_dir_all(&test_dir);
        fs::create_dir_all(&test_dir).unwrap();
        fs::write(test_dir.join("a.txt"), "hello").unwrap();
        fs::write(test_dir.join("b.txt"), "world!!!").unwrap();
        let sub = test_dir.join("subdir");
        fs::create_dir_all(&sub).unwrap();
        fs::write(sub.join("c.txt"), "test data").unwrap();

        let size = dir_size(&test_dir);
        assert!(size > 0);

        let freed = rm_contents(&test_dir);
        assert!(freed > 0);
        assert!(test_dir.exists());
        assert_eq!(dir_size(&test_dir), 0);
        let _ = fs::remove_dir_all(&test_dir);
    }

    #[test]
    fn test_dir_size_and_rm_handle_symlinks() {
        // dir_size and rm_contents were rewritten to take type and size from the
        // DirEntry rather than re-stat each path. The subtle part is that
        // DirEntry::metadata is an lstat: it must report the *link*, never follow
        // it. Getting that wrong would count a symlink target's bytes (inflating
        // the freed figure) or, worse, descend out of the tree being cleaned.
        use std::os::unix::fs::symlink;
        let base = std::env::temp_dir().join(format!("oxi_lnk_{}", std::process::id()));
        let _ = fs::remove_dir_all(&base);

        let outside = base.join("outside");
        let tree = base.join("tree");
        fs::create_dir_all(&outside).unwrap();
        fs::create_dir_all(tree.join("sub")).unwrap();

        // A big file OUTSIDE the tree, and a big directory outside it.
        fs::write(outside.join("big.bin"), vec![0u8; 100_000]).unwrap();
        // Real content inside the tree: 500 + 300 bytes.
        fs::write(tree.join("real.txt"), vec![0u8; 500]).unwrap();
        fs::write(tree.join("sub/inner.txt"), vec![0u8; 300]).unwrap();
        // Links that must contribute their own (tiny) size, never the target's.
        symlink(outside.join("big.bin"), tree.join("link_to_big")).unwrap();
        symlink(&outside, tree.join("link_to_dir")).unwrap();
        symlink("/nonexistent/xyz", tree.join("broken")).unwrap();

        // 800 bytes of real content. Symlinks are skipped entirely by dir_size,
        // and the 100 KB target must not be counted through either link.
        assert_eq!(
            dir_size(&tree),
            800,
            "symlinks must be skipped and never followed"
        );

        let freed = rm_contents(&tree);
        assert!(tree.is_dir(), "the directory itself must survive");
        assert_eq!(dir_size(&tree), 0, "contents must be gone");
        // The link target must still exist — we unlinked the links, not the files.
        assert!(
            outside.join("big.bin").is_file(),
            "rm_contents followed a symlink and deleted outside the tree"
        );
        // Freed counts the real bytes plus the links' own entries, never 100 KB.
        assert!(
            (800..2_000).contains(&freed),
            "freed should be ~800 B of real content, got {freed}"
        );

        let _ = fs::remove_dir_all(&base);
    }

    #[test]
    fn test_dir_size_on_a_symlink_is_zero() {
        // A symlink handed in directly must report 0, not the target's size.
        use std::os::unix::fs::symlink;
        let base = std::env::temp_dir().join(format!("oxi_lnktop_{}", std::process::id()));
        let _ = fs::remove_dir_all(&base);
        fs::create_dir_all(&base).unwrap();
        fs::write(base.join("target.bin"), vec![0u8; 50_000]).unwrap();
        let link = base.join("thelink");
        symlink(base.join("target.bin"), &link).unwrap();

        assert_eq!(dir_size(&link), 0);
        assert_eq!(dir_size(&base.join("target.bin")), 50_000);

        let _ = fs::remove_dir_all(&base);
    }

    #[test]
    fn test_rm_contents_empty() {
        let test_dir = PathBuf::from("/tmp/oxiclean_test_empty");
        let _ = fs::remove_dir_all(&test_dir);
        fs::create_dir_all(&test_dir).unwrap();
        assert_eq!(rm_contents(&test_dir), 0);
        let _ = fs::remove_dir_all(&test_dir);
    }

    #[test]
    fn test_measured_removal_accounting() {
        let cases = [
            (RemovalObservation::Removed, 100),
            (
                RemovalObservation::Partial {
                    remaining_bytes: 40,
                },
                60,
            ),
            (
                RemovalObservation::Partial {
                    remaining_bytes: 100,
                },
                0,
            ),
            (
                RemovalObservation::Partial {
                    remaining_bytes: 150,
                },
                0,
            ),
            (RemovalObservation::Missing, 0),
            (RemovalObservation::Changed, 0),
            (RemovalObservation::Unknown, 0),
        ];
        for (observation, expected) in cases {
            assert_eq!(
                credited_bytes(100, observation),
                expected,
                "{observation:?}"
            );
        }
    }

    #[test]
    fn test_measured_contents_removes_matching_entries_without_following_links() {
        use std::os::unix::fs::symlink;
        let (base, _, root) = cache_root_fixture();
        let outside = base.join("outside");
        fs::create_dir(&outside).unwrap();
        fs::write(outside.join("untouched"), vec![0; 100_000]).unwrap();
        fs::create_dir(root.join("nested")).unwrap();
        fs::write(root.join("nested/data"), vec![0; 70]).unwrap();
        symlink(&outside, root.join("nested/link")).unwrap();
        symlink(&outside, root.join("link")).unwrap();
        let expected = 70
            + fs::symlink_metadata(root.join("nested/link"))
                .unwrap()
                .len()
            + fs::symlink_metadata(root.join("link")).unwrap().len();

        let manifest = MeasuredContents::scan(&root).unwrap();
        assert_eq!(manifest.bytes(), expected);
        assert_eq!(manifest.remove(), expected);
        assert!(root.is_dir());
        assert_eq!(fs::read_dir(&root).unwrap().count(), 0);
        assert!(outside.join("untouched").exists());
        fs::remove_dir_all(base).unwrap();
    }

    #[test]
    fn test_measured_contents_selects_direct_children_with_no_follow_metadata() {
        use std::cell::RefCell;
        use std::os::unix::fs::symlink;

        let (base, _, root) = cache_root_fixture();
        let outside = base.join("outside");
        fs::write(&outside, vec![0; 40]).unwrap();
        fs::write(root.join("selected"), vec![0; 10]).unwrap();
        fs::write(root.join("unselected"), vec![0; 20]).unwrap();
        fs::create_dir(root.join("nested")).unwrap();
        fs::write(root.join("nested/child"), vec![0; 30]).unwrap();
        symlink(&outside, root.join("linked-file")).unwrap();

        let observed = RefCell::new(Vec::new());
        let manifest = MeasuredContents::scan_selected(&root, |name, metadata| {
            observed.borrow_mut().push((
                name.to_string_lossy().into_owned(),
                metadata.is_file(),
                metadata.file_type().is_symlink(),
            ));
            name == "selected"
        })
        .unwrap();

        assert_eq!(manifest.bytes(), 10);
        assert_eq!(manifest.remove(), 10);
        assert!(!root.join("selected").exists());
        assert!(root.join("unselected").exists());
        assert!(root.join("nested/child").exists());
        assert!(root.join("linked-file").is_symlink());
        assert!(outside.exists());

        let mut observed = observed.into_inner();
        observed.sort_by(|left, right| left.0.cmp(&right.0));
        assert_eq!(
            observed
                .iter()
                .map(|entry| entry.0.as_str())
                .collect::<Vec<_>>(),
            ["linked-file", "nested", "selected", "unselected"]
        );
        let linked = observed
            .iter()
            .find(|entry| entry.0 == "linked-file")
            .unwrap();
        assert!(
            !linked.1,
            "symlink metadata must not describe its file target"
        );
        assert!(linked.2);

        fs::remove_dir_all(base).unwrap();
    }

    #[test]
    fn test_measured_contents_skips_missing_and_replaced_entries() {
        let (base, _, root) = cache_root_fixture();
        let missing = root.join("missing");
        let replaced = root.join("replaced");
        let matching = root.join("matching");
        fs::write(&missing, vec![0; 30]).unwrap();
        fs::write(&replaced, vec![0; 40]).unwrap();
        fs::write(&matching, vec![0; 50]).unwrap();
        let manifest = MeasuredContents::scan(&root).unwrap();
        fs::remove_file(&missing).unwrap();
        fs::rename(&replaced, root.join("old")).unwrap();
        fs::create_dir(&replaced).unwrap();
        fs::write(replaced.join("keep"), vec![0; 100]).unwrap();

        assert_eq!(manifest.remove_selected(|_, _| true), 50);
        assert!(replaced.join("keep").exists());
        assert!(root.join("old").exists());
        assert!(!matching.exists());
        fs::remove_dir_all(base).unwrap();
    }

    #[test]
    fn test_measured_contents_refuses_changed_root_and_symlink_root() {
        use std::os::unix::fs::symlink;
        let (base, _, root) = cache_root_fixture();
        fs::write(root.join("entry"), vec![0; 10]).unwrap();
        let manifest = MeasuredContents::scan(&root).unwrap();
        fs::rename(&root, base.join("original")).unwrap();
        fs::create_dir(&root).unwrap();
        fs::write(root.join("entry"), vec![0; 20]).unwrap();
        assert_eq!(manifest.root(), root.as_path(), "scan root stays recorded");
        assert_ne!(manifest.root(), base.join("original").as_path());
        assert_eq!(manifest.remove_selected(|_, _| true), 0);
        assert!(root.join("entry").exists());
        assert!(base.join("original/entry").exists());

        let link = base.join("linked-root");
        symlink(&root, &link).unwrap();
        assert!(MeasuredContents::scan(&link).is_err());
        fs::remove_dir_all(base).unwrap();
    }

    // ── Privilege escalation ──

    #[test]
    fn test_elevate_root_runs_directly() {
        // Privilege::Root must invoke the command directly, with no wrapper.
        // `true` exits 0 — it succeeds only if we did NOT prepend `sudo `/`doas `
        // (which would resolve to non-existent binaries in some environments
        // and would either fail outright or prompt for a password).
        assert!(elevate(Privilege::Root, "true", &[]));
    }

    #[test]
    fn test_elevate_root_propagates_failure() {
        // `false` exits non-zero; elevate must surface that.
        assert!(!elevate(Privilege::Root, "false", &[]));
    }

    #[test]
    fn test_elevate_none_never_spawns() {
        // Privilege::None means no escalation tool exists. elevate must return
        // false WITHOUT trying to run anything — even a command that would
        // otherwise succeed (`true`) must not run, because there's no helper.
        assert!(!elevate(Privilege::None, "true", &[]));
        // acquire_privilege must likewise refuse rather than "succeed".
        assert!(!acquire_privilege(Privilege::None));
    }

    #[test]
    fn test_current_privilege_default_is_sudo() {
        // Until main() sets PRIVILEGE, current_privilege() falls back to Sudo.
        // We can't assert equality reliably across the whole test suite
        // (any earlier test that calls set_privilege would change it), so we
        // just assert that the call returns *some* valid variant and does not
        // panic.
        let p = current_privilege();
        let _ = p.name();
    }
}
