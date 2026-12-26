use std::fmt::Write as _;
use std::io;
use std::ops::ControlFlow;
use std::path::Path;

use axish_builtins::LineMatcher;
use axish_core::axi::{
    clip_line_to_bytes, format_log_pattern_hint, format_log_range_hint, read_log_range_capped,
    visit_log_range_while, DEFAULT_LOG_PAGE_LINES, DEFAULT_LOG_READ_MAX_BYTES,
};
use axish_core::ipc::CallerInterface;

/// Most matching lines returned for a `pattern` query across both CLI and MCP.
pub const MAX_PATTERN_MATCHES: usize = 200;

#[derive(Debug)]
pub enum ReadLogError {
    InvalidPattern(String),
    Io(io::Error),
}

/// Reads a spill log by line range, optionally filtering matching lines with `LineMatcher`,
/// enforcing the default byte cap (`DEFAULT_LOG_READ_MAX_BYTES`).
pub fn read_log_filtered(
    log_dir: &Path,
    run_id: &str,
    start: usize,
    end: Option<usize>,
    pattern: Option<&str>,
    ignore_case: bool,
    caller: CallerInterface,
) -> Result<String, ReadLogError> {
    read_log_filtered_with_cap(
        log_dir,
        run_id,
        start,
        end,
        pattern,
        ignore_case,
        caller,
        DEFAULT_LOG_READ_MAX_BYTES,
    )
}

/// Reads a spill log by line range with an explicit `max_bytes` cap, stopping once the cap is
/// reached and appending a continuation hint when truncated.
#[allow(clippy::too_many_arguments)]
pub fn read_log_filtered_with_cap(
    log_dir: &Path,
    run_id: &str,
    start: usize,
    end: Option<usize>,
    pattern: Option<&str>,
    ignore_case: bool,
    caller: CallerInterface,
    max_bytes: usize,
) -> Result<String, ReadLogError> {
    if let Some(pattern) = pattern {
        let matcher =
            LineMatcher::new(pattern, ignore_case).map_err(ReadLogError::InvalidPattern)?;
        let end = end.unwrap_or(usize::MAX);
        let mut out = String::new();
        let mut hits = 0usize;
        let mut capped_next_line: Option<usize> = None;
        let mut clipped_line_no: Option<usize> = None;

        visit_log_range_while(log_dir, run_id, start, end, |line_no, line| {
            if matcher.is_match(line) {
                hits += 1;
                if hits <= MAX_PATTERN_MATCHES {
                    let prefix = format!("{line_no}: ");
                    let needed = prefix.len() + line.len() + 1;
                    if out.len().saturating_add(needed) <= max_bytes {
                        out.push_str(&prefix);
                        out.push_str(line);
                        out.push('\n');
                    } else if out.is_empty() {
                        let avail = max_bytes.saturating_sub(prefix.len() + 1);
                        let clipped = clip_line_to_bytes(line, avail);
                        out.push_str(&prefix);
                        out.push_str(&clipped);
                        out.push('\n');
                        clipped_line_no = Some(line_no);
                        capped_next_line = Some(line_no.saturating_add(1));
                        return ControlFlow::Break(());
                    } else {
                        capped_next_line = Some(line_no);
                        return ControlFlow::Break(());
                    }
                }
            }
            ControlFlow::Continue(())
        })
        .map_err(ReadLogError::Io)?;

        if hits == 0 {
            return Ok("(no matches)".to_string());
        }
        if let Some(next_line) = capped_next_line {
            let pattern_hint = format_log_pattern_hint(run_id, caller);
            if next_line <= end {
                let next_end = end.min(next_line.saturating_add(DEFAULT_LOG_PAGE_LINES - 1));
                let next_hint = format_log_range_hint(run_id, next_line, next_end, caller);
                let _ = writeln!(
                    out,
                    "[AXI: log read capped at {max_bytes} bytes -> continue: {next_hint} or {pattern_hint}]"
                );
            } else if let Some(clipped_no) = clipped_line_no {
                let _ = writeln!(
                    out,
                    "[AXI: log read capped at {max_bytes} bytes (line {clipped_no} clipped) -> narrow with {pattern_hint}]"
                );
            }
            return Ok(out);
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

    let first_line = start.max(1);
    let end = end.unwrap_or_else(|| first_line.saturating_add(DEFAULT_LOG_PAGE_LINES - 1));
    read_log_range_capped(log_dir, run_id, start, end, max_bytes, caller).map_err(ReadLogError::Io)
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

    #[test]
    fn read_log_filtered_enforces_byte_cap_and_emits_continuation_hints() {
        let dir = std::env::temp_dir().join(format!("axish-logcap-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();

        let mut content = String::new();
        for i in 1..=10 {
            content.push_str(&format!("error-{i}: {}\n", "x".repeat(200)));
        }
        fs::write(dir.join("big.log"), &content).unwrap();

        // Range read capped at 500 bytes stops after 2 lines and points to line 3.
        let range_res = read_log_filtered_with_cap(
            &dir,
            "big",
            1,
            Some(10),
            None,
            false,
            CallerInterface::Cli,
            500,
        )
        .unwrap();
        assert!(range_res.contains("1: error-1:"), "{range_res}");
        assert!(range_res.contains("2: error-2:"), "{range_res}");
        assert!(!range_res.contains("3: error-3:"), "{range_res}");
        assert!(
            range_res.contains("axish log big --lines 3..10"),
            "{range_res}"
        );
        assert!(
            range_res.contains("axish log big --pattern <regex>"),
            "{range_res}"
        );

        // Pattern read capped at 500 bytes stops early and emits MCP continuation hint.
        let pat_res = read_log_filtered_with_cap(
            &dir,
            "big",
            1,
            None,
            Some("^error-"),
            false,
            CallerInterface::Mcp,
            500,
        )
        .unwrap();
        assert!(pat_res.contains("1: error-1:"), "{pat_res}");
        assert!(pat_res.contains("2: error-2:"), "{pat_res}");
        assert!(!pat_res.contains("3: error-3:"), "{pat_res}");
        assert!(
            pat_res.contains("read_log(run_id=\"big\", start_line=3, end_line=202)"),
            "{pat_res}"
        );
        assert!(
            pat_res.contains("read_log(run_id=\"big\", pattern=\"<regex>\")"),
            "{pat_res}"
        );

        let _ = fs::remove_dir_all(&dir);
    }
}
