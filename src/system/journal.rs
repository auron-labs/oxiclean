use std::path::Path;

use colored::Colorize;

use super::BINARY_SIZE;
use crate::cli::RunOptions;
use crate::{exec, output, removal};

/// How much journal we keep, in MiB: both the `--vacuum-size` value and the
/// threshold below which the vacuum is skipped.
const JOURNAL_LIMIT_MIB: u64 = 50;

pub(crate) fn journal(opts: RunOptions) -> u64 {
    output::section("Journal");

    if !exec::which_trusted("journalctl") {
        output::skip("journalctl not found — skipped");
        return 0;
    }

    let limit = format!("{JOURNAL_LIMIT_MIB}M");
    let raw_usage = exec::capture_trusted("journalctl", &["--disk-usage"]);
    let usage_bytes = raw_usage.as_deref().and_then(parse_journal_usage);
    let usage_label = usage_bytes.map(output::format_size);

    // `--vacuum-size` bounds the *archived* journals, and `--disk-usage`
    // reports archived + active. So a total already under the limit guarantees
    // the archived part is too, and the vacuum provably has nothing to do.
    if let (Some(bytes), Some(label)) = (usage_bytes, &usage_label) {
        if bytes <= JOURNAL_LIMIT_MIB << 20 {
            output::success(&format!(
                "Already under {limit} ({label}) — nothing to vacuum"
            ));
            return 0;
        }
    }

    if opts.dry_run {
        match &usage_label {
            Some(label) => output::info(&format!(
                "[DRY RUN] Would vacuum journal to {limit} (currently {label})"
            )),
            None => output::info(&format!("[DRY RUN] Would vacuum journal to {limit}")),
        }
        return 0;
    }

    let journal_dir = Path::new("/var/log/journal");
    let size_before = removal::dir_size(journal_dir);

    if !exec::elevated_quiet("journalctl", &[&format!("--vacuum-size={limit}")]) {
        output::error("Journal vacuum failed");
        return 0;
    }

    let freed = size_before.saturating_sub(removal::dir_size(journal_dir));

    // `/var/log/journal` is root-owned and typically unreadable to us, so
    // `dir_size` returns 0 and the difference is 0 even when the vacuum did
    // remove data. Report the measurement only when we actually have one.
    if freed > 0 {
        output::success(&format!(
            "Vacuumed to {limit} — freed {}",
            output::format_size(freed).green()
        ));
    } else {
        match &usage_label {
            Some(label) => output::success(&format!("Vacuumed to {limit} (was {label})")),
            None => output::success(&format!("Vacuumed to {limit}")),
        }
    }
    freed
}

/// Pull the byte count out of `journalctl --disk-usage`, which answers with a
/// whole sentence ("Archived and active journals take up 48.1M in the file
/// system.").
///
/// Scans for the first token that parses as a size rather than matching the
/// sentence, because systemd translates its output: the words change, the
/// number does not. `None` when nothing parses; the caller then vacuums
/// unconditionally.
fn parse_journal_usage(text: &str) -> Option<u64> {
    text.split_whitespace()
        .map(|token| token.trim_end_matches(['.', ',']))
        .find_map(|token| BINARY_SIZE.parse_size(token).ok())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_parse_journal_usage_real_output() {
        let text = "Archived and active journals take up 48.1M in the file system.";
        assert_eq!(parse_journal_usage(text), Some(50_436_506));
    }

    #[test]
    fn test_parse_journal_usage_units_and_punctuation() {
        assert_eq!(parse_journal_usage("takes up 512B here"), Some(512));
        assert_eq!(parse_journal_usage("takes up 2K here"), Some(2 * 1024));
        assert_eq!(
            parse_journal_usage("takes up 1.5G here"),
            Some(1_610_612_736)
        );
        assert_eq!(parse_journal_usage("up to 4M."), Some(4 * 1024 * 1024));
    }

    #[test]
    fn test_parse_journal_usage_unparseable_is_none() {
        assert_eq!(parse_journal_usage(""), None);
        assert_eq!(parse_journal_usage("no numbers at all here"), None);
        assert_eq!(parse_journal_usage("12Q of something"), None);
    }
}
