//! Output mode (quiet / JSON / verbose) and the status lines every operation prints.

use colored::Colorize;
use std::borrow::Cow;
use std::fmt;
use std::io::{self, Write};
use std::sync::{Mutex, MutexGuard, OnceLock, PoisonError};

/// Writes to stdout, dropping what cannot be written: `println!` panics on a
/// closed pipe or a full disk, which would end the run before it cleaned.
pub(crate) fn write_stdout(args: fmt::Arguments<'_>) {
    let _ = io::stdout().lock().write_fmt(args);
}

/// `print!` through [`write_stdout`].
macro_rules! out {
    ($($arg:tt)*) => {
        $crate::output::write_stdout(format_args!($($arg)*))
    };
}

/// `println!` through [`write_stdout`].
macro_rules! outln {
    () => {
        $crate::output::write_stdout(format_args!("\n"))
    };
    ($($arg:tt)*) => {
        $crate::output::write_stdout(format_args!("{}\n", format_args!($($arg)*)))
    };
}

pub(crate) use {out, outln};

/// Control characters (ESC and the C1 range among them), bidirectional
/// overrides and isolates, line and paragraph separators and the byte-order
/// mark: what makes a terminal act, or show text as something it is not.
pub(crate) fn is_terminal_hazard(c: char) -> bool {
    c.is_control()
        || matches!(
            c,
            '\u{061C}'
                | '\u{200E}'
                | '\u{200F}'
                | '\u{2028}'..='\u{202E}'
                | '\u{2066}'..='\u{2069}'
                | '\u{FEFF}'
        )
}

/// Text made safe to print: each [`is_terminal_hazard`] is shown as the escape
/// that names it. File names and tool output can hold any of them, so every
/// helper that prints a message passes it through here. SGR colour sequences
/// pass, as our own messages carry them.
pub(crate) fn shown(text: &str) -> Cow<'_, str> {
    if !text.chars().any(is_terminal_hazard) {
        return Cow::Borrowed(text);
    }
    let mut out = String::with_capacity(text.len() + 16);
    let mut rest = text;
    while let Some(c) = rest.chars().next() {
        if let Some(len) = color_sequence_len(rest) {
            out.push_str(&rest[..len]);
            rest = &rest[len..];
            continue;
        }
        if is_terminal_hazard(c) {
            out.extend(c.escape_default());
        } else {
            out.push(c);
        }
        rest = &rest[c.len_utf8()..];
    }
    Cow::Owned(out)
}

/// The length of an SGR sequence at the start of `s`: ESC `[`, at most 64 digits
/// and semicolons, `m`.
fn color_sequence_len(s: &str) -> Option<usize> {
    let params = s.strip_prefix("\u{1b}[")?;
    let n = params
        .bytes()
        .take_while(|b| b.is_ascii_digit() || *b == b';')
        .count();
    (n <= 64 && params.as_bytes().get(n) == Some(&b'm')).then_some(2 + n + 1)
}

#[derive(Clone, Copy, Default)]
struct Mode {
    quiet: bool,
    json: bool,
    verbose: bool,
}

static MODE: OnceLock<Mode> = OnceLock::new();

/// Fix the output mode for the whole run. The first call wins.
///
/// JSON owns stdout completely, so it overrides `verbose`: a machine consumer
/// parsing one JSON object cannot also receive a helper's raw output.
pub(crate) fn init(quiet: bool, json: bool, verbose: bool) {
    if json {
        colored::control::set_override(false);
    }
    let _ = MODE.set(Mode {
        quiet,
        json,
        verbose: verbose && !json,
    });
}

fn mode() -> Mode {
    MODE.get().copied().unwrap_or_default()
}

/// `--quiet`: hides info/skip/detail lines and the banner; action results still print.
pub(crate) fn is_quiet() -> bool {
    mode().quiet
}

/// `--json`: no human output at all, and prompts decline.
pub(crate) fn is_json() -> bool {
    mode().json
}

/// `--verbose` in human mode: helpers inherit stdio instead of being captured.
pub(crate) fn is_verbose() -> bool {
    mode().verbose
}

/// Ask for yes/no confirmation. JSON mode has no interactive terminal, so it
/// declines instead of blocking on stdin; callers that must proceed
/// non-interactively pass `--yes`, which short-circuits before reaching here.
pub(crate) fn confirm(msg: &str) -> bool {
    if is_json() {
        return false;
    }
    out!("  {} {} ", "?".cyan().bold(), shown(msg));
    io::stdout().flush().ok();
    let mut input = String::new();
    io::stdin().read_line(&mut input).ok();
    matches!(input.trim().to_lowercase().as_str(), "y" | "yes")
}

pub(crate) fn banner() {
    if is_quiet() || is_json() {
        return;
    }
    outln!();
    outln!(
        "    {} {}  {}",
        "⚡ Oxi".cyan().bold(),
        "Clean".white().bold(),
        concat!("v", env!("CARGO_PKG_VERSION")).dimmed()
    );
    outln!(
        "    {}",
        "Fast Cross-Distribution Linux System Cleaner".white()
    );
    outln!(
        "    {}",
        "──────────────────────────────────────────────"
            .cyan()
            .dimmed()
    );
    outln!();
}

// Section, success, warning and error lines are action results: only JSON mode
// silences them.

pub(crate) fn section(title: &str) {
    if is_json() {
        return;
    }
    outln!();
    outln!("  {} {}", "━━▶".cyan().bold(), shown(title).white().bold());
}

pub(crate) fn success(msg: &str) {
    if is_json() {
        return;
    }
    outln!("    {} {}", "✔".green().bold(), shown(msg));
}

pub(crate) fn warning(msg: &str) {
    if is_json() {
        return;
    }
    outln!("    {} {}", "⚠".yellow().bold(), shown(msg));
}

/// Messages kept for the report; the count stays exact beyond them.
const KEPT_FAILURES: usize = 100;

#[derive(Default)]
struct Failures {
    count: usize,
    messages: Vec<String>,
}

impl Failures {
    fn record(&mut self, message: &str) {
        self.count += 1;
        if self.messages.len() < KEPT_FAILURES {
            self.messages.push(message.to_string());
        }
    }

    fn since(&self, mark: usize) -> Vec<String> {
        self.messages.iter().skip(mark).cloned().collect()
    }
}

static FAILURES: Mutex<Failures> = Mutex::new(Failures {
    count: 0,
    messages: Vec::new(),
});

fn failures() -> MutexGuard<'static, Failures> {
    FAILURES.lock().unwrap_or_else(PoisonError::into_inner)
}

/// How many failures [`error`] has recorded so far.
pub(crate) fn failure_count() -> usize {
    failures().count
}

/// The failures recorded after `mark`, an earlier [`failure_count`].
pub(crate) fn failures_since(mark: usize) -> Vec<String> {
    failures().since(mark)
}

/// Report a step that did not do what it was asked. This makes the run exit
/// with a failure, so use [`warning`] for anything less. The message is
/// recorded for the `--json` report even though nothing prints in that mode.
pub(crate) fn error(msg: &str) {
    failures().record(msg);
    if is_json() {
        return;
    }
    outln!("    {} {}", "✘".red().bold(), shown(msg));
}

/// Close a cleanup with what it freed. Freeing nothing after a failure since
/// `mark` (an earlier [`failure_count`]) is not a success, so nothing is said.
pub(crate) fn freed(bytes: u64, mark: usize) {
    if bytes > 0 || failure_count() == mark {
        success(&format!("Freed {}", format_size(bytes).green()));
    }
}

// Info, skip and detail lines are chatter: quiet mode hides them too.

pub(crate) fn info(msg: &str) {
    if is_quiet() || is_json() {
        return;
    }
    outln!("    {} {}", "ℹ".blue(), shown(msg));
}

pub(crate) fn skip(msg: &str) {
    if is_quiet() || is_json() {
        return;
    }
    outln!("    {} {}", "⊘".dimmed(), shown(msg).dimmed());
}

/// Indented row beneath an action result.
pub(crate) fn detail(msg: &str) {
    if is_quiet() || is_json() {
        return;
    }
    outln!("      {}", shown(msg));
}

#[expect(clippy::cast_precision_loss, reason = "a rounded size for display")]
pub(crate) fn format_size(bytes: u64) -> String {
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
        format!("{bytes} B")
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_support::{isolated_output, Isolated};

    #[test]
    fn test_ordinary_text_is_shown_as_it_is() {
        for text in ["/home/me/.cache/pip (3 items)", "héllo — ✔ مرحبا 日本語"] {
            assert!(matches!(shown(text), Cow::Borrowed(_)), "{text:?}");
        }
    }

    #[test]
    fn test_what_a_terminal_would_act_on_is_spelled_out_instead() {
        for (hostile, expected) in [
            ("a\u{1b}[2Jb", r"a\u{1b}[2Jb"),
            ("x\u{1b}]0;pwned\u{7}y", r"x\u{1b}]0;pwned\u{7}y"),
            ("x\u{9b}2Jy", r"x\u{9b}2Jy"),
            ("n\n✔ Freed 9 GB", r"n\n✔ Freed 9 GB"),
            ("a\r\t\u{7f}\0", r"a\r\t\u{7f}\u{0}"),
            ("gnp.\u{202e}exe", r"gnp.\u{202e}exe"),
            ("\u{feff}a\u{2067}b\u{2028}", r"\u{feff}a\u{2067}b\u{2028}"),
        ] {
            assert_eq!(shown(hostile), expected, "{hostile:?}");
        }
    }

    #[test]
    fn test_colors_pass_and_nothing_that_only_looks_like_them_does() {
        for ours in [
            "\u{1b}[1;32mbold green\u{1b}[0m",
            "\u{1b}[m",
            "\u{1b}[38;2;10;20;30m",
        ] {
            assert_eq!(shown(ours), ours);
        }
        for (hostile, expected) in [
            ("\u{1b}[?25l", r"\u{1b}[?25l"),
            ("\u{1b}[31", r"\u{1b}[31"),
            ("\u{1b}[3 1m", r"\u{1b}[3 1m"),
            ("\u{1b}[38:2m", r"\u{1b}[38:2m"),
        ] {
            assert_eq!(shown(hostile), expected, "{hostile:?}");
        }
        let long = format!("\u{1b}[{}m", "1;".repeat(40));
        assert!(shown(&long).starts_with(r"\u{1b}["), "{long:?}");
        assert_eq!(
            shown("\u{1b}[31mred\u{1b}[2J\u{1b}[0m"),
            "\u{1b}[31mred\\u{1b}[2J\u{1b}[0m"
        );
    }

    #[test]
    fn test_every_helper_that_prints_a_message_shows_hostile_text() {
        const TAGS: [&str; 10] = [
            "section", "success", "warning", "error", "info", "skip", "detail", "confirm",
            "failure", "verbose",
        ];
        let hostile = |tag: &str| format!("TAG-{tag} A\u{1b}[2JB\u{7}C\n✔ Freed 99 GB");
        match isolated_output(
            concat!(
                module_path!(),
                "::test_every_helper_that_prints_a_message_shows_hostile_text"
            ),
            "print",
            |_| vec![("PATH", "/usr/bin:/bin".into())],
        ) {
            Isolated::Parent(stdout) => {
                assert!(!stdout.contains(['\u{1b}', '\u{7}']), "{stdout:?}");
                assert!(
                    !stdout.lines().any(|l| l.starts_with("✔ Freed 99 GB")),
                    "{stdout}"
                );
                for tag in TAGS {
                    let marker = format!("TAG-{tag} ");
                    assert!(
                        stdout
                            .lines()
                            .any(|l| l.contains(&marker) && l.contains(r"\u{1b}[2J")),
                        "{tag}: {stdout}"
                    );
                }
            }
            Isolated::Child(_) => {
                init(false, false, true);
                colored::control::set_override(false);
                section(&hostile("section"));
                success(&hostile("success"));
                warning(&hostile("warning"));
                error(&hostile("error"));
                info(&hostile("info"));
                skip(&hostile("skip"));
                detail(&hostile("detail"));
                // The child has no stdin, so the answer is no.
                assert!(!confirm(&hostile("confirm")));
                outln!();
                // A tool's complaint, replayed after a failure and as `--verbose` output.
                let complain = |tag: &str| format!("printf 'TAG-{tag} \\033[2J\\007\\n'; exit 1");
                let timeout = std::time::Duration::from_secs(5);
                assert!(
                    crate::exec::capture_user_unbounded("sh", &["-c", &complain("failure")])
                        .is_none()
                );
                assert!(!crate::exec::run_quiet_user(
                    "sh",
                    &["-c", &complain("verbose")],
                    timeout,
                    &[]
                ));
            }
            Isolated::Skipped => {}
        }
    }

    #[test]
    fn test_failures_since_a_mark_are_only_the_later_ones() {
        let mut failures = Failures::default();
        failures.record("before");
        let mark = failures.count;
        failures.record("first");
        failures.record("second");
        assert_eq!(failures.since(mark), ["first", "second"]);
        assert!(
            failures.since(failures.count).is_empty(),
            "{:?}",
            failures.since(failures.count)
        );
    }

    #[test]
    fn test_failures_beyond_the_cap_are_counted_but_not_kept() {
        let mut failures = Failures::default();
        for n in 0..KEPT_FAILURES + 25 {
            failures.record(&format!("failure {n}"));
        }
        assert_eq!(failures.count, KEPT_FAILURES + 25);
        assert_eq!(failures.since(0).len(), KEPT_FAILURES);
        assert!(
            failures.since(KEPT_FAILURES + 5).is_empty(),
            "{:?}",
            failures.since(KEPT_FAILURES + 5)
        );
    }

    #[test]
    fn test_format_size_picks_the_largest_unit_that_fits() {
        for (bytes, expected) in [
            (0, "0 B"),
            (512, "512 B"),
            (1023, "1023 B"),
            (1024, "1.00 KB"),
            (1536, "1.50 KB"),
            (1_048_575, "1024.00 KB"),
            (1_048_576, "1.00 MB"),
            (1_073_741_823, "1024.00 MB"),
            (1_073_741_824, "1.00 GB"),
        ] {
            assert_eq!(format_size(bytes), expected, "{bytes}");
        }
    }
}
