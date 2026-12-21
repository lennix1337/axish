use std::fmt::Write as _;
use std::io;
use std::path::Path;

use axish_builtins::LineMatcher;
use axish_core::axi::{read_log_range, visit_log_range};
use axish_core::ipc::CallerInterface;

/// Most matching lines returned for a `pattern` query across both CLI and MCP.
pub const MAX_PATTERN_MATCHES: usize = 200;

#[derive(Debug)]
pub enum ReadLogError {
    InvalidPattern(String),
    Io(io::Error),
}

/// Reads a spill log by line range, optionally filtering matching lines with `LineMatcher`.
pub fn read_log_filtered(
    log_dir: &Path,
    run_id: &str,
    start: usize,
    end: Option<usize>,
    pattern: Option<&str>,
    ignore_case: bool,
    caller: CallerInterface,
) -> Result<String, ReadLogError> {
    if let Some(pattern) = pattern {
        let matcher =
            LineMatcher::new(pattern, ignore_case).map_err(ReadLogError::InvalidPattern)?;
        let end = end.unwrap_or(usize::MAX);
        let mut out = String::new();
        let mut hits = 0usize;
        visit_log_range(log_dir, run_id, start, end, |line_no, line| {
            if matcher.is_match(line) {
                hits += 1;
                if hits <= MAX_PATTERN_MATCHES {
                    let _ = writeln!(out, "{line_no}: {line}");
                }
            }
        })
        .map_err(ReadLogError::Io)?;
        if hits == 0 {
            return Ok("(no matches)".to_string());
        }
        if hits > MAX_PATTERN_MATCHES {
            let range_hint = match caller {
                CallerInterface::Cli => "--lines",
                CallerInterface::Mcp => "start_line",
            };
            let _ = writeln!(
                out,
                "[AXI: {hits} matches, first {MAX_PATTERN_MATCHES} shown; narrow the pattern or use {range_hint}]"
            );
        }
        return Ok(out);
    }

    let end = end.unwrap_or_else(|| start.saturating_add(199));
    read_log_range(log_dir, run_id, start, end).map_err(ReadLogError::Io)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    #[test]
    fn pattern_filter_matches_case_sensitivity_range_and_cap() {
        let dir = std::env::temp_dir().join(format!("axish-logfilter-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();

        let mut content = String::new();
        for i in 1..=250 {
            if i == 5 {
                content.push_str("Error: mixed case\n");
            } else {
                content.push_str(&format!("error: item {i}\n"));
            }
        }
        fs::write(dir.join("run1.log"), &content).unwrap();

        // Case-sensitive skips line 5 ("Error:")
        let sensitive = read_log_filtered(
            &dir,
            "run1",
            1,
            Some(10),
            Some("^error:"),
            false,
            CallerInterface::Cli,
        )
        .unwrap();
        assert!(!sensitive.contains("5: Error: mixed case"));
        assert!(sensitive.contains("4: error: item 4"));
        assert!(sensitive.contains("6: error: item 6"));

        // Case-insensitive includes line 5
        let insensitive = read_log_filtered(
            &dir,
            "run1",
            1,
            Some(10),
            Some("^error:"),
            true,
            CallerInterface::Cli,
        )
        .unwrap();
        assert!(insensitive.contains("5: Error: mixed case"));

        // Match cap truncation uses caller-appropriate range hint
        let cli_capped = read_log_filtered(
            &dir,
            "run1",
            1,
            None,
            Some("error"),
            true,
            CallerInterface::Cli,
        )
        .unwrap();
        assert!(cli_capped
            .contains("[AXI: 250 matches, first 200 shown; narrow the pattern or use --lines]"));

        let mcp_capped = read_log_filtered(
            &dir,
            "run1",
            1,
            None,
            Some("error"),
            true,
            CallerInterface::Mcp,
        )
        .unwrap();
        assert!(mcp_capped
            .contains("[AXI: 250 matches, first 200 shown; narrow the pattern or use start_line]"));

        // No matches
        let none = read_log_filtered(
            &dir,
            "run1",
            1,
            None,
            Some("NO_SUCH_TOKEN"),
            false,
            CallerInterface::Cli,
        )
        .unwrap();
        assert_eq!(none, "(no matches)");

        // Invalid regex
        let err = read_log_filtered(
            &dir,
            "run1",
            1,
            None,
            Some("[unclosed"),
            false,
            CallerInterface::Cli,
        )
        .unwrap_err();
        assert!(matches!(err, ReadLogError::InvalidPattern(_)));

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn filtered_read_handles_edge_cases_line_endings_and_errors() {
        let dir = std::env::temp_dir().join(format!("axish-logedge-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();

        // Invalid pattern is validated before file I/O (even for missing file or invalid run_id)
        let err = read_log_filtered(
            &dir,
            "../bad",
            1,
            None,
            Some("[unclosed"),
            false,
            CallerInterface::Cli,
        )
        .unwrap_err();
        assert!(matches!(err, ReadLogError::InvalidPattern(_)));

        // Missing file returns Io(NotFound) even when end < start
        let err = read_log_filtered(
            &dir,
            "missing",
            5,
            Some(2),
            Some("error"),
            false,
            CallerInterface::Cli,
        )
        .unwrap_err();
        assert!(matches!(err, ReadLogError::Io(e) if e.kind() == io::ErrorKind::NotFound));

        // Invalid run_id returns Io(InvalidInput)
        let err = read_log_filtered(
            &dir,
            "../secret",
            1,
            None,
            Some("error"),
            false,
            CallerInterface::Cli,
        )
        .unwrap_err();
        assert!(matches!(err, ReadLogError::Io(e) if e.kind() == io::ErrorKind::InvalidInput));

        // CRLF endings and final line without trailing newline
        fs::write(
            dir.join("crlf.log"),
            "alpha: one\r\nbeta: two\r\ngamma: three",
        )
        .unwrap();

        // start == 0 behaves like line 1
        let from_zero = read_log_filtered(
            &dir,
            "crlf",
            0,
            Some(2),
            Some("^(alpha|beta):"),
            false,
            CallerInterface::Cli,
        )
        .unwrap();
        assert_eq!(from_zero, "1: alpha: one\n2: beta: two\n");

        // Final line without trailing newline matches end-of-line anchor `$`
        let tail = read_log_filtered(
            &dir,
            "crlf",
            1,
            None,
            Some("three$"),
            false,
            CallerInterface::Mcp,
        )
        .unwrap();
        assert_eq!(tail, "3: gamma: three\n");

        // end < start on existing file yields "(no matches)" for pattern queries
        let inverted = read_log_filtered(
            &dir,
            "crlf",
            3,
            Some(1),
            Some("alpha"),
            false,
            CallerInterface::Cli,
        )
        .unwrap();
        assert_eq!(inverted, "(no matches)");

        // end < start without pattern yields empty string
        let inverted_plain =
            read_log_filtered(&dir, "crlf", 3, Some(1), None, false, CallerInterface::Cli).unwrap();
        assert_eq!(inverted_plain, "");

        let _ = fs::remove_dir_all(&dir);
    }
}
