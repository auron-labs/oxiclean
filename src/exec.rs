//! Running external commands: trusted binaries for anything privileged,
//! user-PATH tools with a timeout for dev-tool probes, and privilege escalation.

use colored::Colorize;
use rustix::process::{kill_process_group, Pid, Signal};
use std::env;
use std::ffi::{OsStr, OsString};
use std::io::{self, Read, Write};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::MetadataExt;
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, ExitStatus, Output, Stdio};
use std::sync::mpsc::{self, TryRecvError};
use std::sync::OnceLock;
use std::time::{Duration, Instant};

use crate::output::{self, outln};
use crate::roots;

pub(crate) const PROBE_TIMEOUT: Duration = Duration::from_secs(2);
pub(crate) const OWNER_TIMEOUT: Duration = Duration::from_secs(120);

// ── Trusted binary resolution ──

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

/// NixOS keeps the setuid wrappers (`sudo`, `doas`) and the system's tools in
/// these and in no standard directory. Each is used only while root alone can
/// change it. The standard directories are not checked: Debian's
/// `/usr/local/bin` is group-writable and would be lost.
const NIXOS_WRAPPER_DIR: &str = "/run/wrappers/bin";
const NIXOS_SYSTEM_DIR: &str = "/run/current-system/sw/bin";

pub(crate) fn only_root_can_change(uid: u32, mode: u32) -> bool {
    uid == 0 && mode & 0o022 == 0
}

/// Links are followed, because `/run/current-system` is one: the directory they
/// lead to is what counts.
fn is_root_controlled(dir: &Path) -> bool {
    std::fs::metadata(dir).is_ok_and(|m| m.is_dir() && only_root_can_change(m.uid(), m.mode()))
}

/// The directories a privileged command may come from, in search order. The
/// wrappers lead, as in a NixOS `PATH`, so that the setuid `sudo` is found
/// before a plain copy of it.
fn trusted_dirs_with(checked: impl Fn(&Path) -> bool) -> Vec<&'static str> {
    let nixos = |dir: &'static str| checked(Path::new(dir)).then_some(dir);
    nixos(NIXOS_WRAPPER_DIR)
        .into_iter()
        .chain(TRUSTED_BIN_DIRS.iter().copied())
        .chain(nixos(NIXOS_SYSTEM_DIR))
        .collect()
}

fn trusted_dirs() -> Vec<&'static str> {
    trusted_dirs_with(is_root_controlled)
}

/// The `PATH` handed to every trusted child: [`trusted_dirs`] only.
///
/// [`resolve_trusted`] fixes which binary we launch; this fixes what that binary
/// finds when it shells out itself — pacman runs hooks, emerge runs ebuilds, apk
/// runs triggers, all inheriting our environment. Only `PATH` is replaced; the
/// rest is needed (`HOME`, `XDG_CACHE_HOME`, locale).
///
/// `LD_PRELOAD` and the like need no handling here: the loader ignores them
/// across a setuid boundary, and sudo and doas strip them. A run that is already
/// root has no such boundary, see [`restrict_environment_for_root`].
pub(crate) fn trusted_path() -> String {
    trusted_dirs().join(":")
}

/// Look `cmd` up in `search_path`. A name containing a separator is only
/// accepted when absolute, and empty or relative entries are ignored: either
/// would run whatever the working directory holds. Requires an executable
/// regular file.
fn find_executable(cmd: &OsStr, search_path: Option<&OsStr>) -> Option<PathBuf> {
    let bytes = cmd.as_bytes();
    if bytes.contains(&b'/') && bytes.first() != Some(&b'/') {
        return None;
    }
    let dirs = search_path
        .into_iter()
        .flat_map(env::split_paths)
        .filter(|dir| dir.is_absolute());
    ::which::which_in(cmd, Some(env::join_paths(dirs).ok()?), "/").ok()
}

/// Resolve `cmd` to an absolute path inside [`trusted_dirs`], ignoring
/// `$PATH`. Returns `None` when it isn't there, which callers treat as "not
/// available" — refusing beats running something unverified as root.
///
/// Handing a bare name to the privilege helper leaves the lookup to the helper.
/// `sudo` usually has `secure_path` to replace the caller's `$PATH`, but that is
/// admin-configurable and `doas` has no equivalent — so `doas pacman` would run a
/// `pacman` from `~/.local/bin` as root. `doas /usr/bin/pacman` cannot.
/// CWE-426; verified by exploit on Arch with `doas`.
///
/// An absolute `cmd` is accepted wherever it is (it comes from our own code,
/// never user input), provided it is an executable file.
pub(crate) fn resolve_trusted(cmd: &str) -> Option<String> {
    find_executable(OsStr::new(cmd), Some(OsStr::new(&trusted_path())))?
        .into_os_string()
        .into_string()
        .ok()
}

/// Availability check for a command we intend to run with privileges. Must agree
/// with what [`elevated`] accepts — gating on the looser [`which`] would pick a
/// branch (e.g. a planted `dnf`) that then refuses to execute.
pub(crate) fn which_trusted(cmd: &str) -> bool {
    resolve_trusted(cmd).is_some()
}

fn trusted_command(cmd: &str, args: &[&str], envs: &[(&str, &Path)]) -> Command {
    let mut command = Command::new(cmd);
    command
        .args(args)
        .envs(envs.iter().copied())
        .env("PATH", trusted_path());
    command
}

// ── Root's own environment ──

/// What [`restrict_environment_for_root`] took out of root's environment.
#[derive(Debug, Default)]
pub(crate) struct Restricted {
    pub(crate) path_entries: Vec<PathBuf>,
    pub(crate) variables: Vec<OsString>,
}

impl Restricted {
    /// What a run says about it.
    pub(crate) fn warnings(&self) -> Vec<String> {
        let mut warnings = Vec::new();
        if !self.path_entries.is_empty() {
            warnings.push(left_out_of_path_says(&self.path_entries));
        }
        if !self.variables.is_empty() {
            warnings.push(dropped_env_says(&self.variables));
        }
        warnings
    }
}

/// Restrict this process's environment when it is running as root, and return
/// what was taken out.
///
/// User-`PATH` tools run with the caller's rights, and `sudo` can keep the
/// caller's `PATH` and variables, so a root run would otherwise start tools, or
/// load code into them, from places an ordinary user can write. Children inherit
/// what is left.
///
/// Changes the process environment, so it must run before anything looks for or
/// starts a tool, and before there is a second thread.
pub(crate) fn restrict_environment_for_root() -> Restricted {
    let root = roots::effective_uid() == 0;
    let mut path_entries = Vec::new();
    if let Some(path) = env::var_os("PATH") {
        if let Some((kept, left_out)) = harden_path_with(root, &path, look_at_dir) {
            env::set_var("PATH", kept);
            path_entries = left_out;
        }
    }
    Restricted {
        path_entries,
        variables: drop_env_with(root, env::vars_os(), |name| env::remove_var(name)),
    }
}

/// What a directory is, as `(is a directory, owner, mode)`, following links.
pub(crate) fn look_at_dir(dir: &Path) -> io::Result<(bool, u32, u32)> {
    std::fs::metadata(dir).map(|m| (m.is_dir(), m.uid(), m.mode()))
}

/// The `PATH` root keeps and the entries to name as left out, or `None` when
/// there is nothing to change.
///
/// Entries that could not hold a tool (relative, missing, not a directory) go
/// silently; one that others can change, or that cannot be looked at, is named.
/// With nothing left the trusted directories are used, because an empty `PATH`
/// means the current directory.
fn harden_path_with(
    root: bool,
    path: &OsStr,
    look: impl Fn(&Path) -> io::Result<(bool, u32, u32)>,
) -> Option<(OsString, Vec<PathBuf>)> {
    if !root {
        return None;
    }
    let mut kept: Vec<PathBuf> = Vec::new();
    let mut left_out = Vec::new();
    for entry in env::split_paths(path) {
        if !entry.is_absolute() {
            continue;
        }
        match look(&entry) {
            Ok((true, uid, mode)) if only_root_can_change(uid, mode) => kept.push(entry),
            Ok((true, ..)) => left_out.push(entry),
            Err(why) if why.kind() != io::ErrorKind::NotFound => left_out.push(entry),
            Ok((false, ..)) | Err(_) => {}
        }
    }
    if kept.is_empty() {
        kept = trusted_dirs().into_iter().map(PathBuf::from).collect();
    }
    let new = env::join_paths(&kept).ok()?;
    (new != path).then_some((new, left_out))
}

/// Variables that make a program load code, or read settings, from a place the
/// caller chose: what sudo removes from an environment it keeps, and what the C
/// library ignores in a setuid program. A trailing `*` stands for any ending.
/// `TMPDIR` is left out because root sets it for good reasons.
const UNSAFE_ENV_FOR_ROOT: &[&str] = &[
    // Dynamic loader and C library.
    "LD_*",
    "GCONV_PATH",
    "GETCONF_DIR",
    "HOSTALIASES",
    "LOCALDOMAIN",
    "LOCPATH",
    "MALLOC_TRACE",
    "NIS_PATH",
    "NLSPATH",
    "PATH_LOCALE",
    "RESOLV_HOST_CONF",
    "RES_OPTIONS",
    "TZDIR",
    // Shells.
    "BASH_ENV",
    "BASHOPTS",
    "CDPATH",
    "ENV",
    "FPATH",
    "GLOBIGNORE",
    "IFS",
    "NULLCMD",
    "PS4",
    "READNULLCMD",
    "SHELLOPTS",
    "TMPPREFIX",
    "ZDOTDIR",
    // Interpreters.
    "JAVA_TOOL_OPTIONS",
    "PERL5DB",
    "PERL5LIB",
    "PERL5OPT",
    "PERLIO_DEBUG",
    "PERLLIB",
    "PYTHONHOME",
    "PYTHONINSPECT",
    "PYTHONPATH",
    "PYTHONUSERBASE",
    "RUBYLIB",
    "RUBYOPT",
    // Terminal databases.
    "TERMCAP",
    "TERMINFO",
    "TERMINFO_DIRS",
    "TERMPATH",
    // Kerberos.
    "KRB5_CONFIG*",
    "KRB5_KTNAME",
];

/// Listed by name, or a value beginning `()`, which is how bash exports a
/// function to the programs it starts.
fn is_unsafe_env_for_root(name: &OsStr, value: &OsStr) -> bool {
    let name = name.as_bytes();
    value.as_bytes().starts_with(b"()")
        || UNSAFE_ENV_FOR_ROOT
            .iter()
            .any(|entry| match entry.strip_suffix('*') {
                Some(prefix) => name.starts_with(prefix.as_bytes()),
                None => name == entry.as_bytes(),
            })
}

/// Call `remove` for each of `vars` that root must not pass on, and return those
/// names, sorted and each once. Only root's environment is touched.
fn drop_env_with(
    root: bool,
    vars: impl IntoIterator<Item = (OsString, OsString)>,
    mut remove: impl FnMut(&OsStr),
) -> Vec<OsString> {
    if !root {
        return Vec::new();
    }
    let mut names: Vec<OsString> = vars
        .into_iter()
        // `remove_var` panics on an empty name or one containing `=`.
        .filter(|(name, _)| !name.is_empty() && !name.as_bytes().contains(&b'='))
        .filter(|(name, value)| is_unsafe_env_for_root(name, value))
        .map(|(name, _)| name)
        .collect();
    names.sort();
    names.dedup();
    for name in &names {
        remove(name);
    }
    names
}

fn left_out_of_path_says(entries: &[PathBuf]) -> String {
    let named: Vec<String> = entries.iter().map(|e| e.display().to_string()).collect();
    format!(
        "Root does not run tools from PATH entries that others can change, so these are left out: {}",
        named.join(", ")
    )
}

/// Only a few names are listed: a hostile environment can hold any number.
fn dropped_env_says(names: &[OsString]) -> String {
    const NAMED: usize = 8;
    let named: Vec<_> = names
        .iter()
        .take(NAMED)
        .map(|name| name.to_string_lossy())
        .collect();
    let more = names.len().saturating_sub(NAMED);
    let rest = if more > 0 {
        format!(" and {more} more")
    } else {
        String::new()
    };
    format!(
        "Root does not pass on environment variables that can make a tool load code \
         from somewhere the caller chose, so these are removed for this run: {}{rest}",
        named.join(", ")
    )
}

// ── Trusted execution ──

/// Run a trusted command with visible output in human mode; JSON captures it.
#[must_use]
pub(crate) fn run(cmd: &str, args: &[&str]) -> bool {
    finish(trusted_command(cmd, args, &[]), !output::is_json())
}

/// Run a trusted command without letting its own chatter into our report.
///
/// The helpers we drive (`pacman -Sc`, `paru -Sc`, `flatpak uninstall`,
/// `journalctl --vacuum-size`) each print several lines of their own, which
/// would bury the section results on a full `--all` run.
///
/// So we capture instead of inherit. On success nothing is printed: the
/// caller's own `✔` line is the report. On **failure** the captured stderr is
/// replayed under the caller's `✘` line. `--verbose` opts back into the raw
/// firehose except in JSON mode.
///
/// `output()` gives the child a null stdin, which is the behaviour we want: a
/// helper that unexpectedly wants input fails fast with a captured message we
/// replay, instead of blocking forever. Inheriting stdin would be worse than it
/// sounds — the prompt itself goes to stderr, so we'd capture the question and
/// leave the terminal silently waiting for an answer nobody was asked for.
/// Privileged calls work because `main()` caches credentials up front via
/// [`acquire_privilege`], which does inherit the terminal.
///
/// `envs` are added to the child's environment (e.g. a validated
/// `XDG_CACHE_HOME`), on top of the trusted `PATH`.
#[must_use]
pub(crate) fn run_quiet(cmd: &str, args: &[&str], envs: &[(&str, &Path)]) -> bool {
    finish(trusted_command(cmd, args, envs), output::is_verbose())
}

/// Run `command` to completion, either inheriting stdio or capturing it and
/// replaying what a failure printed.
fn finish(mut command: Command, inherit_stdio: bool) -> bool {
    if inherit_stdio {
        return command.status().is_ok_and(|s| s.success());
    }
    match command.output() {
        Ok(out) => {
            if !out.status.success() {
                replay_stderr(&out.stderr);
            }
            out.status.success()
        }
        Err(_) => false,
    }
}

/// [`replay_stderr`], falling back to stdout: some tools report errors there.
fn replay_failure(stdout: &[u8], stderr: &[u8]) {
    let blank = stderr.trim_ascii().is_empty();
    replay_stderr(if blank { stdout } else { stderr });
}

/// Print a failed command's captured stderr, indented and dimmed to read as
/// context under the caller's error line rather than as report content.
/// Capped at 5 lines — a broken command can emit hundreds, and re-flooding the
/// report is the exact thing [`run_quiet`] exists to prevent.
fn replay_stderr(stderr: &[u8]) {
    if output::is_json() {
        return;
    }
    let text = String::from_utf8_lossy(stderr);
    for line in text.lines().filter(|l| !l.trim().is_empty()).take(5) {
        outln!("      {}", output::shown(line).dimmed());
    }
}

/// Exit status of a trusted command, with its output discarded. A command that
/// is not in a trusted directory yields `NotFound`, like one that is not
/// installed.
pub(crate) fn status_trusted<S: AsRef<OsStr>>(cmd: &str, args: &[S]) -> io::Result<ExitStatus> {
    let target = resolve_trusted(cmd).ok_or_else(|| io::Error::from(io::ErrorKind::NotFound))?;
    Command::new(target)
        .args(args)
        .env("PATH", trusted_path())
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
}

/// Stdout of a trusted command that exited successfully, trimmed. `None` when
/// the tool is not in a trusted directory or fails, which callers already
/// treat as "not available".
pub(crate) fn capture_trusted(cmd: &str, args: &[&str]) -> Option<String> {
    let target = resolve_trusted(cmd)?;
    let out = trusted_command(&target, args, &[])
        .stderr(Stdio::null())
        .output()
        .ok()?;
    out.status
        .success()
        .then(|| String::from_utf8_lossy(&out.stdout).trim().to_string())
}

/// What a listing command came to. A tool that cannot look prints nothing, the
/// same as one that found nothing.
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum Listing {
    Found(String),
    Nothing,
    /// It could not be run or it failed; what it said has been shown.
    Failed,
}

/// How a tool exits when it has nothing to list.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum WhenEmpty {
    Exit0,
    /// Status 1 with no output, as `pacman -Qdtq` does. It fails with status 1
    /// too, but then prints an `error:` line.
    Exit1,
}

fn classify_listing(code: Option<i32>, stdout: &str, stderr: &str, empty: WhenEmpty) -> Listing {
    let stdout = stdout.trim();
    let failed = || stderr.lines().any(|line| line.starts_with("error:"));
    match code {
        Some(0) if stdout.is_empty() => Listing::Nothing,
        Some(0) => Listing::Found(stdout.to_string()),
        Some(1) if empty == WhenEmpty::Exit1 && stdout.is_empty() && !failed() => Listing::Nothing,
        _ => Listing::Failed,
    }
}

/// [`capture_trusted`] for a listing, telling an empty one from a failed one.
///
/// Package lists that are fed to a privileged removal come through here: a
/// shadowed binary would not need to run as root itself, only to name packages.
pub(crate) fn list_trusted(cmd: &str, args: &[&str], empty: WhenEmpty) -> Listing {
    let Some(target) = resolve_trusted(cmd) else {
        note(&format!("{cmd} is not in a directory trusted for root"));
        return Listing::Failed;
    };
    let out = match trusted_command(&target, args, &[]).output() {
        Ok(out) => out,
        Err(error) => {
            note(&format!("{cmd} could not be started: {error}"));
            return Listing::Failed;
        }
    };
    let listing = classify_listing(
        out.status.code(),
        &String::from_utf8_lossy(&out.stdout),
        &String::from_utf8_lossy(&out.stderr),
        empty,
    );
    if listing == Listing::Failed {
        replay_failure(&out.stdout, &out.stderr);
    }
    listing
}

/// A dimmed line of explanation, indented like a replayed failure.
fn note(msg: &str) {
    if !output::is_json() {
        outln!("      {}", output::shown(msg).dimmed());
    }
}

// ── Privilege ──

/// Available privilege-escalation helpers. `Root` means we are already uid 0
/// and no escalation is needed. `None` means the system has *no* escalation
/// tool at all (no sudo, no doas, and we aren't root) — callers must surface a
/// clear "install sudo or doas" message rather than trying and failing.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Privilege {
    Doas,
    Sudo,
    Root,
    None,
}

impl Privilege {
    /// Binary name used to invoke this helper. `Root` and `None` return an
    /// empty string — `Root` runs the command directly with no wrapper, and
    /// `None` has no wrapper to run at all.
    pub(crate) fn name(self) -> &'static str {
        match self {
            Self::Doas => "doas",
            Self::Sudo => "sudo",
            Self::Root | Self::None => "",
        }
    }
}

/// Pick the best available privilege-escalation method.
/// Order: already-root → doas → sudo → none.
/// `doas` is preferred over `sudo` because on minimal systems (Alpine, Void)
/// it is often the only one installed. `None` is returned when the system has
/// no escalation tool — we deliberately do NOT std::process::exit here so that
/// --dry-run and user-only operations (cache, trash, dev) still work without
/// privileges; the caller decides how to handle the missing helper.
pub(crate) fn find_privilege() -> Privilege {
    if roots::effective_uid() == 0 {
        return Privilege::Root;
    }
    // Trusted lookup, matching what `elevated` will actually execute. Detecting
    // a `doas` from the user's `$PATH` that `elevated` then refuses to run would
    // report "privileges available" and fail on every privileged step; worse, it
    // is exactly the binary an attacker would plant to harvest a password.
    if which_trusted("doas") {
        return Privilege::Doas;
    }
    if which_trusted("sudo") {
        return Privilege::Sudo;
    }
    Privilege::None
}

/// The helper detected at startup, shared so cleanup operations need not
/// thread it through every call.
static PRIVILEGE: OnceLock<Privilege> = OnceLock::new();

/// Record the detected helper. The first call wins.
pub(crate) fn set_privilege(privilege: Privilege) {
    let _ = PRIVILEGE.set(privilege);
}

/// The recorded helper; with none recorded, escalation is unavailable rather
/// than silently assumed to be sudo.
pub(crate) fn privilege() -> Privilege {
    PRIVILEGE.get().copied().unwrap_or(Privilege::None)
}

/// Run `cmd` through the recorded privilege helper with visible output
/// (see [`run`]).
#[must_use]
pub(crate) fn elevated(cmd: &str, args: &[&str]) -> bool {
    elevate_with(privilege(), cmd, args, false)
}

/// Like [`elevated`], but captured per [`run_quiet`].
#[must_use]
pub(crate) fn elevated_quiet(cmd: &str, args: &[&str]) -> bool {
    elevate_with(privilege(), cmd, args, true)
}

/// [`elevated_quiet`] for a command that only takes "yes" at a prompt: `input`
/// is written to its stdin. True when it exited 0 and got all of `input`.
#[must_use]
pub(crate) fn elevated_quiet_with_input(cmd: &str, args: &[&str], input: &[u8]) -> bool {
    elevate_with_input(privilege(), cmd, args, input)
}

/// The command that runs `cmd` with root rights, or why there is none. `Root`
/// runs it directly because we are already uid 0.
///
/// Both the helper and the target command are resolved through `resolve`
/// ([`resolve_trusted`]), so neither is looked up in the caller's `$PATH`.
/// Callers keep passing bare names and inherit the guarantee. There is no
/// fallback: with root behind the call, "not in a trusted directory" must never
/// mean "try anywhere".
fn elevated_command(
    privilege: Privilege,
    cmd: &str,
    args: &[&str],
    resolve: impl Fn(&str) -> Option<String>,
) -> Result<Command, String> {
    if privilege == Privilege::None {
        return Err("not run: not root, and neither sudo nor doas was found".to_string());
    }
    let trusted = |name: &str| {
        resolve(name).ok_or_else(|| {
            format!(
                "not run: {name} is not in a directory trusted for root ({})",
                trusted_dirs().join(", ")
            )
        })
    };
    let target = trusted(cmd)?;
    if privilege == Privilege::Root {
        return Ok(trusted_command(&target, args, &[]));
    }
    let mut command = trusted_command(&trusted(privilege.name())?, &[&target], &[]);
    command.args(args);
    Ok(command)
}

/// A read-only question put with root rights, for one that the exit status alone
/// does not answer. `None` means the command was not started, and why is shown.
pub(crate) fn elevated_output(privilege: Privilege, cmd: &str, args: &[&str]) -> Option<Output> {
    let started =
        elevated_command(privilege, cmd, args, resolve_trusted).and_then(|mut command| {
            command
                .output()
                .map_err(|error| format!("not run: {cmd} could not be started: {error}"))
        });
    match started {
        Ok(out) => Some(out),
        Err(reason) => {
            note(&reason);
            None
        }
    }
}

/// The single choke point for privileged execution (see [`elevated_command`]).
fn elevate_with(privilege: Privilege, cmd: &str, args: &[&str], quiet: bool) -> bool {
    match elevated_command(privilege, cmd, args, resolve_trusted) {
        Ok(command) => {
            let inherit_stdio = if quiet {
                output::is_verbose()
            } else {
                !output::is_json()
            };
            finish(command, inherit_stdio)
        }
        Err(reason) => {
            note(&reason);
            false
        }
    }
}

fn elevate_with_input(privilege: Privilege, cmd: &str, args: &[&str], input: &[u8]) -> bool {
    let mut command = match elevated_command(privilege, cmd, args, resolve_trusted) {
        Ok(command) => command,
        Err(reason) => {
            note(&reason);
            return false;
        }
    };
    command.stdin(Stdio::piped());
    if !output::is_verbose() {
        command.stdout(Stdio::piped()).stderr(Stdio::piped());
    }
    let Ok(mut child) = command.spawn() else {
        return false;
    };
    // Written from a thread: the command may fill its output pipes before it
    // reads, which would deadlock a writer that nobody is draining them for.
    let writer = child.stdin.take().map(|mut stdin| {
        let input = input.to_vec();
        std::thread::spawn(move || stdin.write_all(&input).is_ok())
    });
    let Ok(out) = child.wait_with_output() else {
        return false;
    };
    let delivered = writer.is_some_and(|writer| writer.join().unwrap_or(false));
    if !out.status.success() {
        replay_failure(&out.stdout, &out.stderr);
    }
    delivered && out.status.success()
}

/// Cache the user's password / authorisation for `privilege`.
///
/// `sudo -v` extends the auth-cache; `doas` has no equivalent, so we send a
/// no-op command (`true`) that simply triggers the password prompt. Resolved
/// through [`resolve_trusted`] because this is the call that prompts for the
/// password, so a shadowed `sudo`/`doas` here would harvest it.
pub(crate) fn acquire_privilege(privilege: Privilege) -> bool {
    let probe_args: &[&str] = match privilege {
        Privilege::Root => return true,
        Privilege::Sudo => &["-v"],
        Privilege::Doas => &["true"],
        Privilege::None => return false,
    };
    resolve_trusted(privilege.name()).is_some_and(|helper| run(&helper, probe_args))
}

// ── User-PATH tools ──

/// Find `cmd` on the inherited `$PATH` (or as an absolute path).
pub(crate) fn resolve_user(cmd: impl AsRef<OsStr>) -> Option<PathBuf> {
    find_executable(cmd.as_ref(), env::var_os("PATH").as_deref())
}

/// Whether `cmd` is runnable from the user's `$PATH`; agrees with what
/// [`capture_user`] and [`run_quiet_user`] will execute.
pub(crate) fn which(cmd: &str) -> bool {
    resolve_user(cmd).is_some()
}

/// Whether `cmd` is a mise shim that no active tool version backs. mise keeps
/// a shim for every command any installed version provides, so the shim alone
/// does not mean the tool is installed: running it only prints an error.
pub(crate) fn is_inactive_mise_shim(cmd: &str) -> bool {
    let Some(target) = resolve_user(cmd).and_then(|path| path.canonicalize().ok()) else {
        return false;
    };
    if target.file_name() != Some(OsStr::new("mise")) {
        return false;
    }
    target
        .to_str()
        .and_then(|mise| run_user_command(mise, &["which", cmd], PROBE_TIMEOUT, &[]))
        .is_some_and(|output| !output.success)
}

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

pub(crate) struct UserCommandOutput {
    pub(crate) success: bool,
    /// `None` when the child was terminated by a signal.
    pub(crate) code: Option<i32>,
    pub(crate) stdout: Vec<u8>,
    pub(crate) stderr: Vec<u8>,
}

/// Kill the child's whole process group and reap it. Requires the child to
/// have been spawned with `process_group(0)`, which makes its pid its pgid.
fn kill_user_process_group(child: &mut Child) {
    let _ = kill_process_group(Pid::from_child(child), Signal::KILL);
    let _ = child.kill();
    let _ = child.wait();
}

fn spawn_reader(mut pipe: impl Read + Send + 'static) -> mpsc::Receiver<io::Result<Vec<u8>>> {
    let (sender, receiver) = mpsc::channel();
    std::thread::spawn(move || {
        let mut bytes = Vec::new();
        let _ = sender.send(pipe.read_to_end(&mut bytes).map(|_| bytes));
    });
    receiver
}

/// Keeps a cleanup run from triggering the .NET SDK's first-command setup:
/// the banner, telemetry, a development certificate, a `PATH` edit and a
/// workload check, each with its own switch.
const DOTNET_DEFAULTS: [(&str, &str); 6] = [
    ("DOTNET_NOLOGO", "1"),
    ("DOTNET_CLI_TELEMETRY_OPTOUT", "1"),
    ("DOTNET_GENERATE_ASPNET_CERTIFICATE", "false"),
    ("DOTNET_ADD_GLOBAL_TOOLS_TO_PATH", "false"),
    ("DOTNET_SKIP_WORKLOAD_INTEGRITY_CHECK", "1"),
    // Read by older SDKs only.
    ("DOTNET_SKIP_FIRST_TIME_EXPERIENCE", "1"),
];

/// Run a user-PATH tool to completion within `timeout`, capturing both pipes.
///
/// The child gets the inherited `$PATH`, `/` as its working directory and a
/// null stdin, plus `envs` on top. It runs in its own process group so a
/// timeout can kill helpers it spawned: a grandchild holding the pipe open
/// would otherwise block the readers past the deadline. Any failure to start,
/// read or finish in time yields `None`.
pub(crate) fn run_user_command<S: AsRef<OsStr>>(
    cmd: &str,
    args: &[S],
    timeout: Duration,
    envs: &[(&str, &Path)],
) -> Option<UserCommandOutput> {
    let target = resolve_user(cmd)?;
    let mut command = Command::new(target);
    if Path::new(cmd).file_name() == Some(OsStr::new("dotnet")) {
        let unset = |(key, _): &(&str, &str)| env::var_os(key).is_none();
        command.envs(DOTNET_DEFAULTS.into_iter().filter(unset));
    }
    command
        .args(args)
        .envs(envs.iter().copied())
        .current_dir("/")
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .process_group(0);
    // `envs` cannot override the `PATH` the command was resolved against.
    match env::var_os("PATH") {
        Some(path) => command.env("PATH", path),
        None => command.env_remove("PATH"),
    };

    let mut child = command.spawn().ok()?;
    let stdout_receiver = spawn_reader(child.stdout.take()?);
    let stderr_receiver = spawn_reader(child.stderr.take()?);

    let deadline = Instant::now() + timeout;
    let mut status = None;
    let mut stdout = None;
    let mut stderr = None;
    loop {
        if status.is_none() {
            let Ok(result) = child.try_wait() else {
                kill_user_process_group(&mut child);
                return None;
            };
            status = result;
        }
        for (slot, receiver) in [
            (&mut stdout, &stdout_receiver),
            (&mut stderr, &stderr_receiver),
        ] {
            if slot.is_none() {
                match receiver.try_recv() {
                    Ok(Ok(bytes)) => *slot = Some(bytes),
                    Ok(Err(_)) | Err(TryRecvError::Disconnected) => {
                        kill_user_process_group(&mut child);
                        return None;
                    }
                    Err(TryRecvError::Empty) => {}
                }
            }
        }
        if let (Some(status), Some(stdout), Some(stderr)) = (&status, &mut stdout, &mut stderr) {
            return Some(UserCommandOutput {
                success: status.success(),
                code: status.code(),
                stdout: std::mem::take(stdout),
                stderr: std::mem::take(stderr),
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
pub(crate) fn capture_user(cmd: &str, args: &[&str], timeout: Duration) -> Option<String> {
    capture_user_env(cmd, args, timeout, &[])
}

/// [`capture_user`] with extra environment variables for the child.
pub(crate) fn capture_user_env(
    cmd: &str,
    args: &[&str],
    timeout: Duration,
    envs: &[(&str, &Path)],
) -> Option<String> {
    run_user_command(cmd, args, timeout, envs)
        .filter(|output| output.success)
        .map(|output| String::from_utf8_lossy(&output.stdout).trim().to_string())
}

/// [`run`] for the caller's own tool, found on their `PATH`. No time limit, for
/// work that can take minutes.
#[must_use]
pub(crate) fn run_user(cmd: &str, args: &[&str]) -> bool {
    let Some(target) = resolve_user(cmd) else {
        note(&format!("{cmd} was not found in your PATH"));
        return false;
    };
    let mut command = Command::new(target);
    command.args(args);
    finish(command, !output::is_json())
}

/// Stdout of [`run_user`]'s kind of command when it succeeded, trimmed.
pub(crate) fn capture_user_unbounded(cmd: &str, args: &[&str]) -> Option<String> {
    let Some(target) = resolve_user(cmd) else {
        note(&format!("{cmd} was not found in your PATH"));
        return None;
    };
    let out = Command::new(target)
        .args(args)
        .stdin(Stdio::null())
        .output()
        .ok()?;
    if !out.status.success() {
        replay_failure(&out.stdout, &out.stderr);
        return None;
    }
    Some(String::from_utf8_lossy(&out.stdout).trim().to_string())
}

/// All of a captured stream, for `--verbose`. Tabs are widened rather than
/// spelled out, to keep the tool's columns readable.
fn replay_verbose(mut stream: impl Write, bytes: &[u8]) {
    for line in String::from_utf8_lossy(bytes).lines() {
        let line = line.replace('\t', "    ");
        let _ = writeln!(stream, "{}", output::shown(&line));
    }
}

/// Run a bounded user command without allowing its normal chatter into reports.
pub(crate) fn run_quiet_user(
    cmd: &str,
    args: &[&str],
    timeout: Duration,
    envs: &[(&str, &Path)],
) -> bool {
    let Some(output) = run_user_command(cmd, args, timeout, envs) else {
        return false;
    };
    if output::is_verbose() {
        replay_verbose(io::stdout(), &output.stdout);
        replay_verbose(io::stderr(), &output.stderr);
    } else if !output.success {
        replay_failure(&output.stdout, &output.stderr);
    }
    output.success
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_support::{isolated, isolated_output, write_executable, Isolated};
    use std::fs;

    /// Installs the fake user tool in `dir` and returns its path.
    fn install_fake_tool(dir: &Path) -> PathBuf {
        let tool = dir.join("oxiclean-fake-user-tool");
        write_executable(
            &tool,
            r#"#!/bin/sh
case "$1" in
  env) printf '%s\n%s\n' "$PATH" "$PWD" ;;
  injected) printf '%s' "$CUSTOM_PATH" > "$OUTPUT_FILE" ;;
  pinned) printf '%s\n' "$PATH" > "$OUTPUT_FILE" ;;
  large) i=0; while [ "$i" -lt 20000 ]; do printf '0123456789abcdef'; i=$((i + 1)); done ;;
  timeout) sleep 5 & echo "$$ $!" > "$PID_FILE"; wait ;;
  holdpipe) sleep 5 & ;;
  fail) printf 'invalid probe output'; exit 7 ;;
esac
"#,
        );
        tool
    }

    // ── CWE-426: untrusted search path ──

    #[test]
    fn test_resolve_trusted_ignores_path_entirely() {
        // The exploit this guards: a `pacman` planted in ~/.local/bin ran as root
        // because we handed the bare name to `doas`, which searches the caller's
        // $PATH. An executable outside the trusted directories must never resolve, even
        // when $PATH points straight at it.
        let Some(dir) = isolated(
            concat!(
                module_path!(),
                "::test_resolve_trusted_ignores_path_entirely"
            ),
            "path",
            |dir| {
                install_fake_tool(dir);
                vec![("PATH", dir.into())]
            },
        ) else {
            return;
        };
        let resolved = resolve_trusted("oxiclean-fake-user-tool");
        let found_by_user = resolve_user("oxiclean-fake-user-tool");
        assert_eq!(resolved, None);
        assert_eq!(
            found_by_user,
            Some(dir.join("oxiclean-fake-user-tool")),
            "the fixture must be on the user PATH"
        );
    }

    #[test]
    fn test_resolve_trusted_finds_real_system_binaries() {
        let sh = resolve_trusted("sh").expect("sh must resolve");
        assert!(sh.starts_with('/'), "must be an absolute path, got {sh}");
        assert!(
            trusted_dirs().iter().any(|d| sh.starts_with(d)),
            "{sh} resolved outside the trusted set"
        );
    }

    #[test]
    fn test_only_a_directory_root_alone_can_change_is_trusted() {
        // The mode a stat reports carries the file type too.
        for mode in [0o755, 0o555, 0o700, 0o040_755] {
            assert!(only_root_can_change(0, mode), "{mode:o}");
        }
        for mode in [0o775, 0o757, 0o777, 0o041_777] {
            assert!(!only_root_can_change(0, mode), "{mode:o}");
        }
        assert!(!only_root_can_change(1000, 0o755));
        assert!(!only_root_can_change(1000, 0o555));
    }

    #[test]
    fn test_a_directory_is_judged_by_where_its_links_lead() {
        let dir = tempfile::tempdir().unwrap();
        let link = dir.path().join("link-to-usr-bin");
        std::os::unix::fs::symlink("/usr/bin", &link).unwrap();

        assert!(is_root_controlled(&link));
        assert!(!is_root_controlled(&link.join("env")), "not a directory");
        assert!(!is_root_controlled(&dir.path().join("missing")));
        if roots::effective_uid() != 0 {
            assert!(!is_root_controlled(dir.path()));
        }
    }

    #[test]
    fn test_the_nixos_directories_are_trusted_only_when_checked() {
        assert_eq!(trusted_dirs_with(|_| false), TRUSTED_BIN_DIRS);

        let wrappers = trusted_dirs_with(|d| d == Path::new(NIXOS_WRAPPER_DIR));
        assert_eq!(wrappers[0], NIXOS_WRAPPER_DIR);
        assert_eq!(&wrappers[1..], TRUSTED_BIN_DIRS);

        let system = trusted_dirs_with(|d| d == Path::new(NIXOS_SYSTEM_DIR));
        assert_eq!(system.last(), Some(&NIXOS_SYSTEM_DIR));
        assert_eq!(&system[..system.len() - 1], TRUSTED_BIN_DIRS);
    }

    #[test]
    fn test_resolve_trusted_rejects_paths_and_missing() {
        // A name with a separator is not a bare command; refuse rather than guess.
        assert_eq!(resolve_trusted("../../bin/sh"), None);
        assert_eq!(resolve_trusted("subdir/tool"), None);
        assert_eq!(resolve_trusted("oxiclean_no_such_binary_xyz"), None);
        assert_eq!(resolve_trusted("/nonexistent/oxiclean_xyz"), None);
    }

    #[test]
    fn test_executable_lookup_requires_an_executable_regular_file() {
        let dir = tempfile::tempdir().unwrap();
        let plain = dir.path().join("plain");
        fs::write(&plain, "data").unwrap();
        fs::create_dir(dir.path().join("subdir")).unwrap();
        let tool = dir.path().join("tool");
        write_executable(&tool, "#!/bin/sh\n");
        let search = dir.path().as_os_str();

        let find = |name: &str| find_executable(OsStr::new(name), Some(search));
        assert_eq!(find("tool"), Some(tool.clone()));
        assert_eq!(find("plain"), None, "no exec bit");
        assert_eq!(find("subdir"), None, "a directory is not a command");
        assert_eq!(find("missing"), None);
        assert_eq!(find(tool.to_str().unwrap()), Some(tool));
        assert_eq!(find(plain.to_str().unwrap()), None);
        assert_eq!(find("sub/tool"), None, "relative paths are not commands");

        let mut relative = PathBuf::new();
        for _ in env::current_dir().unwrap().components().skip(1) {
            relative.push("..");
        }
        relative.push(dir.path().strip_prefix("/").unwrap());
        assert!(relative.join("tool").is_file());
        let ignored = env::join_paths([PathBuf::new(), relative]).unwrap();
        assert_eq!(find_executable(OsStr::new("tool"), Some(&ignored)), None);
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
    fn test_parse_single_path_accepts_exactly_one_path() {
        let cases: [(&str, Option<&str>); 5] = [
            ("/home/u/.cache/tool\n", Some("/home/u/.cache/tool")),
            ("\n  /opt/cache  \n\n", Some("/opt/cache")),
            ("", None),
            ("  \n\n", None),
            ("/one\n/two\n", None),
        ];
        for (output, expected) in cases {
            assert_eq!(
                parse_single_path(output),
                expected.map(PathBuf::from),
                "{output:?}"
            );
        }
    }

    #[test]
    fn test_user_commands_use_path_environment_root_cwd_and_timeout() {
        let Some(dir) = isolated(
            concat!(
                module_path!(),
                "::test_user_commands_use_path_environment_root_cwd_and_timeout"
            ),
            "user",
            |dir| {
                install_fake_tool(dir);
                let path = env::join_paths([dir, Path::new("/usr/bin"), Path::new("/bin")]);
                vec![("PATH", path.unwrap())]
            },
        ) else {
            return;
        };
        let dir = dir.as_path();
        let inherited_path = env::var("PATH").unwrap();

        let environment =
            capture_user("oxiclean-fake-user-tool", &["env"], Duration::from_secs(1)).unwrap();
        assert_eq!(
            environment.lines().collect::<Vec<_>>(),
            [inherited_path.as_str(), "/"]
        );

        let output_file = dir.join("injected");
        assert!(run_quiet_user(
            "oxiclean-fake-user-tool",
            &["injected"],
            Duration::from_secs(1),
            &[("CUSTOM_PATH", dir), ("OUTPUT_FILE", output_file.as_path())],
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
                ("OUTPUT_FILE", output_file.as_path())
            ],
        ));
        assert_eq!(
            fs::read_to_string(&output_file).unwrap(),
            format!("{inherited_path}\n")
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
        assert!(started.elapsed() < Duration::from_secs(4));
        let pids = fs::read_to_string(&pid_file).unwrap();
        let mut pids = pids.split_whitespace();
        let child_pid = pids.next().unwrap();
        assert!(
            !Path::new("/proc").join(child_pid).exists(),
            "timed-out child was not reaped"
        );
        // The orphaned helper lingers as a zombie until init reaps it.
        let grandchild_pid = pids.next().unwrap();
        let helper_alive = || {
            fs::read_to_string(Path::new("/proc").join(grandchild_pid).join("stat"))
                .is_ok_and(|stat| !stat.rsplit(") ").next().unwrap_or("").starts_with('Z'))
        };
        let wait_until = Instant::now() + Duration::from_secs(2);
        while helper_alive() && Instant::now() < wait_until {
            std::thread::sleep(Duration::from_millis(10));
        }
        assert!(
            !helper_alive(),
            "the process group's helpers must be killed with the child"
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
        assert!(started.elapsed() < Duration::from_secs(4));
    }

    #[test]
    fn test_json_run_captures_child_stdout() {
        // Fresh processes isolate the OnceLock output mode and let us observe a
        // real child's inherited stdout, not just the wrapper's return value.
        for case in ["human", "json"] {
            let setup = |_: &Path| vec![("PATH", "/usr/bin:/bin".into())];
            let stdout = match isolated_output(
                concat!(module_path!(), "::test_json_run_captures_child_stdout"),
                case,
                setup,
            ) {
                Isolated::Parent(stdout) => stdout,
                Isolated::Skipped => continue,
                Isolated::Child(_) => {
                    // Verbose is requested in both modes; JSON must still win.
                    output::init(false, case == "json", true);
                    let marker = ["-c", "printf oxiclean-child-stdout-marker"];
                    assert!(run("sh", &marker));
                    assert!(run_quiet(
                        "sh",
                        &marker,
                        &[Path::new("/tmp")].map(|p| ("XDG_CACHE_HOME", p))
                    ));
                    assert!(elevate_with(Privilege::Root, "sh", &marker, false));
                    assert!(elevate_with(Privilege::Root, "sh", &marker, true));
                    return;
                }
            };
            assert_eq!(
                stdout.contains("oxiclean-child-stdout-marker"),
                case == "human",
                "{stdout}"
            );
        }
    }

    #[test]
    fn test_trusted_quiet_runs_pass_extra_environment() {
        let dir = tempfile::tempdir().unwrap();
        let out = dir.path().join("out");
        assert!(run_quiet(
            "sh",
            &[
                "-c",
                "printf %s \"$XDG_CACHE_HOME\" > \"$1\"",
                "sh",
                out.to_str().unwrap()
            ],
            &[("XDG_CACHE_HOME", dir.path())],
        ));
        assert_eq!(
            fs::read_to_string(out).unwrap(),
            dir.path().to_str().unwrap()
        );
    }

    #[test]
    fn test_status_trusted_reports_exit_codes_and_unavailable_tools() {
        assert!(status_trusted("true", &[] as &[&str]).unwrap().success());
        assert_eq!(
            status_trusted("false", &[] as &[&str]).unwrap().code(),
            Some(1)
        );
        assert_eq!(
            status_trusted("oxiclean_no_such_binary_xyz", &[] as &[&str])
                .unwrap_err()
                .kind(),
            io::ErrorKind::NotFound
        );
    }

    #[test]
    fn test_capture_trusted_requires_success() {
        assert_eq!(
            capture_trusted("echo", &["hello"]),
            Some("hello".to_string())
        );
        assert_eq!(capture_trusted("false", &[]), None);
        assert_eq!(capture_trusted("nonexistent_cmd_xyz", &[]), None);
        // Output from a failing command must not be mistaken for a result.
        assert_eq!(capture_trusted("sh", &["-c", "echo partial; exit 1"]), None);
    }

    // ── Root's environment ──

    #[expect(
        clippy::unnecessary_wraps,
        reason = "the signature is fixed by the function pointer it is used as"
    )]
    fn found(is_dir: bool, uid: u32, mode: u32) -> io::Result<(bool, u32, u32)> {
        Ok((is_dir, uid, mode))
    }

    #[test]
    fn test_root_keeps_only_the_path_entries_that_root_alone_can_change() {
        let look = |dir: &Path| match dir.to_str().unwrap() {
            "/usr/bin" | "/usr/local/bin" => found(true, 0, 0o755),
            "/home/u/.local/bin" => found(true, 1000, 0o755),
            "/opt/shared/bin" => found(true, 0, 0o775),
            "/opt/open/bin" => found(true, 0, 0o777),
            "/srv/tool" => found(false, 0, 0o755),
            "/gone/bin" => Err(io::ErrorKind::NotFound.into()),
            "/locked/bin" => Err(io::ErrorKind::PermissionDenied.into()),
            other => panic!("{other} is not an absolute entry, and was looked at"),
        };
        let path = OsStr::new(
            "/home/u/.local/bin:/usr/local/bin:/opt/shared/bin:/usr/bin:/opt/open/bin:\
             /srv/tool:/gone/bin:/locked/bin:.::relative/bin",
        );
        let (new, left_out) = harden_path_with(true, path, look).unwrap();
        assert_eq!(new, "/usr/local/bin:/usr/bin");
        assert_eq!(
            left_out,
            [
                "/home/u/.local/bin",
                "/opt/shared/bin",
                "/opt/open/bin",
                "/locked/bin"
            ]
            .map(PathBuf::from)
        );
    }

    #[test]
    fn test_a_users_path_is_not_touched_and_a_safe_one_is_not_rewritten() {
        let never =
            |_: &Path| -> io::Result<(bool, u32, u32)> { panic!("a user's PATH was looked at") };
        let path = OsStr::new("/home/u/.local/bin:/usr/bin");
        assert_eq!(harden_path_with(false, path, never), None);

        let roots = |_: &Path| found(true, 0, 0o755);
        let safe = OsStr::new("/usr/local/bin:/usr/bin:/bin");
        assert_eq!(harden_path_with(true, safe, roots), None);
    }

    #[test]
    fn test_root_with_nothing_left_gets_the_trusted_directories() {
        let theirs = |_: &Path| found(true, 1000, 0o755);
        let path = OsStr::new("/home/u/bin:/home/u/.local/bin");
        let (new, left_out) = harden_path_with(true, path, theirs).unwrap();
        assert_eq!(new, OsString::from(trusted_path()));
        assert_eq!(left_out.len(), 2);

        // An empty PATH is the current directory to whatever searches it.
        let never = |_: &Path| -> io::Result<(bool, u32, u32)> {
            panic!("an entry that is not absolute was looked at")
        };
        let (new, left_out) = harden_path_with(true, OsStr::new(""), never).unwrap();
        assert_eq!(new, OsString::from(trusted_path()));
        assert!(left_out.is_empty(), "{left_out:?}");
    }

    /// What root takes out of this environment; what is removed has to be what
    /// is reported.
    fn dropped_for_root(pairs: &[(&str, &str)]) -> Vec<OsString> {
        let vars = pairs
            .iter()
            .map(|(name, value)| (OsString::from(name), OsString::from(value)));
        let mut removed = Vec::new();
        let names = drop_env_with(true, vars, |name| removed.push(name.to_owned()));
        assert_eq!(removed, names);
        names
    }

    #[test]
    fn test_root_does_not_pass_on_what_loads_code() {
        let vars = [
            ("RUBYOPT", "-rx"),
            ("HOME", "/root"),
            ("LD_PRELOAD", "/a.so"),
            ("LD_PRELOAD", "/b.so"),
            ("LD_", ""),
            ("BASH_ENV", "/x"),
            ("KRB5_CONFIG_FILE", "/x"),
            ("PYTHONPATH", "/x"),
        ];
        assert_eq!(
            dropped_for_root(&vars),
            [
                "BASH_ENV",
                "KRB5_CONFIG_FILE",
                "LD_",
                "LD_PRELOAD",
                "PYTHONPATH",
                "RUBYOPT"
            ]
        );
    }

    #[test]
    fn test_root_keeps_the_rest_and_a_name_is_matched_as_it_is_written() {
        let kept = [
            ("HOME", "/root"),
            ("PATH", "/usr/bin"),
            ("TMPDIR", "/var/tmp"),
            ("XDG_CACHE_HOME", "/root/.cache"),
            ("LD", "x"),
            ("LDFLAGS", "-L/x"),
            ("XLD_PRELOAD", "x"),
            ("PYTHONPATHS", "x"),
            ("pythonpath", "x"),
            ("KRB5_CONF", "x"),
            ("ENVIRONMENT", "x"),
        ];
        assert!(
            dropped_for_root(&kept).is_empty(),
            "{:?}",
            dropped_for_root(&kept)
        );
    }

    #[test]
    fn test_root_does_not_pass_on_a_shell_function_whatever_it_is_called() {
        let vars = [
            ("BASH_FUNC_ls%%", "() { evil; }"),
            ("ls", "() { evil; }"),
            ("ALMOST", "(x) { evil; }"),
            ("SPACED", " () { x; }"),
        ];
        assert_eq!(dropped_for_root(&vars), ["BASH_FUNC_ls%%", "ls"]);
    }

    #[test]
    fn test_nothing_is_removed_from_anyone_elses_environment() {
        let vars = [("LD_PRELOAD".into(), "/home/u/evil.so".into())];
        let names = drop_env_with(false, vars, |name| panic!("{name:?} was removed"));
        assert!(names.is_empty(), "{names:?}");
    }

    #[test]
    fn test_a_name_that_cannot_be_removed_is_not_tried() {
        // `remove_var` panics on these.
        let vars = [
            ("=ODD", "() { :; }"),
            ("", "() { :; }"),
            ("LD_PRELOAD=", "x"),
        ];
        assert!(
            dropped_for_root(&vars).is_empty(),
            "{:?}",
            dropped_for_root(&vars)
        );
    }

    #[test]
    fn test_what_was_left_out_is_named_and_a_long_list_of_variables_is_counted() {
        let said = left_out_of_path_says(&["/home/u/.local/bin".into(), "/opt/x".into()]);
        assert!(
            said.ends_with("so these are left out: /home/u/.local/bin, /opt/x"),
            "{said}"
        );

        let many: Vec<OsString> = (1..=12).map(|n| format!("LD_{n:02}").into()).collect();
        assert!(dropped_env_says(&many[..2]).ends_with("for this run: LD_01, LD_02"));
        assert!(dropped_env_says(&many[..8]).ends_with("LD_07, LD_08"));
        assert!(dropped_env_says(&many[..9]).ends_with("LD_08 and 1 more"));
        assert!(dropped_env_says(&many).ends_with("LD_08 and 4 more"));
    }

    // ── Privilege escalation ──

    #[test]
    fn test_elevate_root_runs_directly() {
        // `true` succeeds only if no `sudo `/`doas ` wrapper was prepended.
        assert!(elevate_with(Privilege::Root, "true", &[], false));
        assert!(elevate_with(Privilege::Root, "true", &[], true));
    }

    #[test]
    fn test_elevate_root_propagates_failure() {
        assert!(!elevate_with(Privilege::Root, "false", &[], false));
        assert!(!elevate_with(Privilege::Root, "false", &[], true));
    }

    #[test]
    fn test_elevated_output_keeps_status_and_streams_and_runs_nothing_it_may_not() {
        let script = "printf 0; printf no >&2; exit 1";
        let out = elevated_output(Privilege::Root, "sh", &["-c", script]).unwrap();
        assert_eq!(out.status.code(), Some(1));
        assert_eq!((out.stdout, out.stderr), (b"0".to_vec(), b"no".to_vec()));

        assert!(elevated_output(Privilege::None, "sh", &["-c", script]).is_none());
        assert!(elevated_output(Privilege::Root, "./sh", &["-c", script]).is_none());
    }

    #[test]
    fn test_elevate_none_never_spawns_even_for_trusted_binary() {
        // Privilege::None means no helper exists. Even a perfectly trusted
        // command must not run — there is nothing to escalate with.
        assert!(!elevate_with(
            Privilege::None,
            "sh",
            &["-c", "exit 0"],
            false
        ));
        assert!(!elevate_with(
            Privilege::None,
            "sh",
            &["-c", "exit 0"],
            true
        ));
        assert!(!acquire_privilege(Privilege::None));
    }

    #[test]
    fn test_input_reaches_each_prompt_of_an_elevated_command() {
        let script = "read first && read second && [ \"$first$second\" = yn ]";
        assert!(elevate_with_input(
            Privilege::Root,
            "sh",
            &["-c", script],
            b"y\nn\n"
        ));
        assert!(!elevate_with_input(
            Privilege::Root,
            "sh",
            &["-c", script],
            b"y\ny\n"
        ));
    }

    #[test]
    fn test_a_command_that_is_not_started_says_why() {
        let reason = |privilege, found: &[&str]| {
            elevated_command(privilege, "pacman", &[], |name| {
                found.contains(&name).then(|| format!("/usr/bin/{name}"))
            })
            .err()
            .unwrap_or_default()
        };
        assert!(reason(Privilege::None, &["pacman"]).contains("neither sudo nor doas"));
        assert!(reason(Privilege::Sudo, &["sudo"]).starts_with("not run: pacman is not in"));
        assert!(reason(Privilege::Doas, &["pacman"]).starts_with("not run: doas is not in"));
        assert_eq!(reason(Privilege::Sudo, &["pacman", "sudo"]), "");
    }

    #[test]
    fn test_a_failed_listing_is_not_an_empty_one() {
        use Listing::{Failed, Found, Nothing};
        use WhenEmpty::{Exit0, Exit1};
        let warning = "warning: database file for 'core' does not exist";
        let error = "error: failed to initialize alpm library";
        for (code, stdout, stderr, empty, expected) in [
            (Some(0), "a\nb\n", "", Exit0, Found("a\nb".to_string())),
            (Some(0), "\n", "", Exit0, Nothing),
            (Some(1), "", "", Exit0, Failed),
            (Some(1), "", "", Exit1, Nothing),
            (Some(1), "", warning, Exit1, Nothing),
            (Some(1), "", error, Exit1, Failed),
            (Some(1), "a", "", Exit1, Failed),
            (None, "", "", Exit1, Failed),
        ] {
            assert_eq!(
                classify_listing(code, stdout, stderr, empty),
                expected,
                "{code:?} {stdout:?} {stderr:?}"
            );
        }
    }

    #[test]
    fn test_elevate_refuses_untrusted_command() {
        // With no helper needed (Root), a command outside the trusted set must
        // still be refused rather than resolved through $PATH.
        assert!(!elevate_with(
            Privilege::Root,
            "oxiclean_no_such_binary_xyz",
            &[],
            false
        ));
    }

    #[test]
    fn test_elevated_without_a_recorded_helper_refuses() {
        // Nothing in the unit-test process records a privilege, so the shared
        // entry points must not fall back to assuming sudo.
        assert!(!elevated("true", &[]));
        assert!(!elevated_quiet("true", &[]));
    }
}
