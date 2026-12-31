//! Output mode (quiet / JSON / verbose) and the status lines every operation prints.

use colored::Colorize;
use std::fmt;
use std::io::{self, Write};
use std::sync::OnceLock;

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
    out!("  {} {} ", "?".cyan().bold(), msg);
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
    outln!("  {} {}", "━━▶".cyan().bold(), title.white().bold());
}

pub(crate) fn success(msg: &str) {
    if is_json() {
        return;
    }
    outln!("    {} {}", "✔".green().bold(), msg);
}

pub(crate) fn warning(msg: &str) {
    if is_json() {
        return;
    }
    outln!("    {} {}", "⚠".yellow().bold(), msg);
}

pub(crate) fn error(msg: &str) {
    if is_json() {
        return;
    }
    outln!("    {} {}", "✘".red().bold(), msg);
}

// Info, skip and detail lines are chatter: quiet mode hides them too.

pub(crate) fn info(msg: &str) {
    if is_quiet() || is_json() {
        return;
    }
    outln!("    {} {}", "ℹ".blue(), msg);
}

pub(crate) fn skip(msg: &str) {
    if is_quiet() || is_json() {
        return;
    }
    outln!("    {} {}", "⊘".dimmed(), msg.dimmed());
}

/// Indented row beneath an action result.
pub(crate) fn detail(msg: &str) {
    if is_quiet() || is_json() {
        return;
    }
    outln!("      {msg}");
}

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
        format!("{} B", bytes)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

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
