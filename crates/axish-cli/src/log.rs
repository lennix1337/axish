use std::fmt::Write as _;
use std::io;
use std::ops::ControlFlow;
use std::path::Path;

use axish_builtins::LineMatcher;
use axish_core::axi::{
    clip_line_to_bytes, format_log_filtered_hint, format_log_pattern_hint,
    read_log_range_capped_detailed, visit_log_range_while, DEFAULT_LOG_PAGE_LINES,
    DEFAULT_LOG_READ_MAX_BYTES,
};
use axish_core::ipc::CallerInterface;

/// Most matching lines returned for a `pattern` query across both CLI and MCP.
pub const MAX_PATTERN_MATCHES: usize = 200;

#[derive(Debug)]
pub enum ReadLogError {
    InvalidPattern(String),
    Io(io::Error),
}

/// Typed result returned by `read_log_filtered` / `read_log_filtered_with_cap`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReadLogResult {
    pub text: String,
    pub run_id: String,
    pub start_line: usize,
    pub end_line: Option<usize>,
    pub truncated: bool,
    pub next_line: Option<usize>,
    pub lines_returned: usize,
    pub match_count: Option<usize>,
    pub shown_matches: Option<usize>,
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
) -> Result<ReadLogResult, ReadLogError> {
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
) -> Result<ReadLogResult, ReadLogError> {
    let first_line = start.max(1);
    if let Some(pattern) = pattern {
        let matcher =
            LineMatcher::new(pattern, ignore_case).map_err(ReadLogError::InvalidPattern)?;
        let requested_end = end;
        let scan_end = requested_end.unwrap_or(usize::MAX);
        let mut out = String::new();
        let mut hits = 0usize;
        let mut shown_matches = 0usize;
        let mut last_shown_line = 0usize;
        let mut capped_next_line: Option<usize> = None;
        let mut clipped_line_no: Option<usize> = None;

        visit_log_range_while(log_dir, run_id, start, scan_end, |line_no, line| {
            if matcher.is_match(line) {
                hits += 1;
                if hits <= MAX_PATTERN_MATCHES {
                    let prefix = format!("{line_no}: ");
                    let needed = prefix.len() + line.len() + 1;
                    if out.len().saturating_add(needed) <= max_bytes {
                        out.push_str(&prefix);
                        out.push_str(line);
                        out.push('\n');
                        shown_matches += 1;
                        last_shown_line = line_no;
                    } else if out.is_empty() {
                        let avail = max_bytes.saturating_sub(prefix.len() + 1);
                        let clipped = clip_line_to_bytes(line, avail);
                        out.push_str(&prefix);
                        out.push_str(&clipped);
                        out.push('\n');
                        shown_matches += 1;
                        last_shown_line = line_no;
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
            return Ok(ReadLogResult {
                text: "(no matches)".to_string(),
                run_id: run_id.to_string(),
                start_line: first_line,
                end_line: requested_end,
                truncated: false,
                next_line: None,
                lines_returned: 0,
                match_count: Some(0),
                shown_matches: Some(0),
            });
        }
        if let Some(next_line) = capped_next_line {
            let pattern_hint = format_log_pattern_hint(run_id, caller);
            let clip_note = clipped_line_no
                .map(|n| format!(" (line {n} clipped)"))
                .unwrap_or_default();
            let mut next_line_out = None;
            if next_line <= scan_end {
                next_line_out = Some(next_line);
                let next_hint = format_log_filtered_hint(
                    run_id,
                    next_line,
                    requested_end,
                    pattern,
                    ignore_case,
                    caller,
                );
                let _ = writeln!(
                    out,
                    "[AXI: log read capped at {max_bytes} bytes{clip_note} -> continue: {next_hint} or {pattern_hint}]"
                );
            } else if !clip_note.is_empty() {
                let _ = writeln!(
                    out,
                    "[AXI: log read capped at {max_bytes} bytes{clip_note} -> narrow with {pattern_hint}]"
                );
            }
            return Ok(ReadLogResult {
                text: out,
                run_id: run_id.to_string(),
                start_line: first_line,
                end_line: requested_end,
                truncated: true,
                next_line: next_line_out,
                lines_returned: shown_matches,
                match_count: Some(hits),
                shown_matches: Some(shown_matches),
            });
        }
        let mut truncated = false;
        let mut next_line_out = None;
        if hits > MAX_PATTERN_MATCHES {
            truncated = true;
            let next_line = last_shown_line.saturating_add(1);
            next_line_out = Some(next_line);
            let next_hint = format_log_filtered_hint(
                run_id,
                next_line,
                requested_end,
                pattern,
                ignore_case,
                caller,
            );
            let _ = writeln!(
                out,
                "[AXI: {hits} matches, first {MAX_PATTERN_MATCHES} shown -> continue: {next_hint} or narrow the pattern]"
            );
        }
        return Ok(ReadLogResult {
            text: out,
            run_id: run_id.to_string(),
            start_line: first_line,
            end_line: requested_end,
            truncated,
            next_line: next_line_out,
            lines_returned: shown_matches,
            match_count: Some(hits),
            shown_matches: Some(shown_matches),
        });
    }

    let end = end.unwrap_or_else(|| first_line.saturating_add(DEFAULT_LOG_PAGE_LINES - 1));
    let ranged = read_log_range_capped_detailed(log_dir, run_id, start, end, max_bytes, caller)
        .map_err(ReadLogError::Io)?;
    Ok(ReadLogResult {
        text: ranged.text,
        run_id: run_id.to_string(),
        start_line: ranged.start_line,
        end_line: Some(ranged.end_line),
        truncated: ranged.truncated,
        next_line: ranged.next_line,
        lines_returned: ranged.lines_returned,
        match_count: None,
        shown_matches: None,
    })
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
        assert!(!sensitive.text.contains("5: Error: mixed case"));
        assert!(sensitive.text.contains("4: error: item 4"));
        assert!(sensitive.text.contains("6: error: item 6"));
        assert_eq!(sensitive.run_id, "run1");
        assert_eq!(sensitive.start_line, 1);
        assert_eq!(sensitive.end_line, Some(10));
        assert!(!sensitive.truncated);
        assert_eq!(sensitive.next_line, None);
        assert_eq!(sensitive.match_count, Some(9));
        assert_eq!(sensitive.shown_matches, Some(9));
        assert_eq!(sensitive.lines_returned, 9);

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
        assert!(insensitive.text.contains("5: Error: mixed case"));
        assert_eq!(insensitive.match_count, Some(10));
        assert_eq!(insensitive.shown_matches, Some(10));

        // Match cap truncation emits pattern-preserving continuation hint at last_shown_line + 1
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
        assert!(
            cli_capped.text.contains(
                "[AXI: 250 matches, first 200 shown -> continue: axish log run1 --lines 201.. --pattern \"error\" -i or narrow the pattern]"
            ),
            "{}",
            cli_capped.text
        );
        assert!(cli_capped.truncated);
        assert_eq!(cli_capped.next_line, Some(201));
        assert_eq!(cli_capped.match_count, Some(250));
        assert_eq!(cli_capped.shown_matches, Some(200));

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
        assert!(
            mcp_capped.text.contains(
                "[AXI: 250 matches, first 200 shown -> continue: read_log(run_id=\"run1\", start_line=201, pattern=\"error\", ignore_case=true) or narrow the pattern]"
            ),
            "{}",
            mcp_capped.text
        );
        assert!(mcp_capped.truncated);
        assert_eq!(mcp_capped.next_line, Some(201));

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
        assert_eq!(none.text, "(no matches)");
        assert!(!none.truncated);
        assert_eq!(none.match_count, Some(0));
        assert_eq!(none.shown_matches, Some(0));
        assert_eq!(none.lines_returned, 0);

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
        assert_eq!(from_zero.text, "1: alpha: one\n2: beta: two\n");
        assert_eq!(from_zero.start_line, 1);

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
        assert_eq!(tail.text, "3: gamma: three\n");
        assert_eq!(tail.match_count, Some(1));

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
        assert_eq!(inverted.text, "(no matches)");
        assert_eq!(inverted.match_count, Some(0));

        // end < start without pattern yields empty string
        let inverted_plain =
            read_log_filtered(&dir, "crlf", 3, Some(1), None, false, CallerInterface::Cli).unwrap();
        assert_eq!(inverted_plain.text, "");
        assert_eq!(inverted_plain.lines_returned, 0);
        assert!(!inverted_plain.truncated);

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
        assert!(range_res.text.contains("1: error-1:"), "{}", range_res.text);
        assert!(range_res.text.contains("2: error-2:"), "{}", range_res.text);
        assert!(
            !range_res.text.contains("3: error-3:"),
            "{}",
            range_res.text
        );
        assert!(
            range_res.text.contains("axish log big --lines 3..10"),
            "{}",
            range_res.text
        );
        assert!(
            range_res.text.contains("axish log big --pattern <regex>"),
            "{}",
            range_res.text
        );
        assert!(range_res.truncated);
        assert_eq!(range_res.next_line, Some(3));
        assert_eq!(range_res.lines_returned, 2);
        assert_eq!(range_res.match_count, None);

        // Pattern read capped at 500 bytes stops early and emits pattern-preserving MCP continuation hint.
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
        assert!(pat_res.text.contains("1: error-1:"), "{}", pat_res.text);
        assert!(pat_res.text.contains("2: error-2:"), "{}", pat_res.text);
        assert!(!pat_res.text.contains("3: error-3:"), "{}", pat_res.text);
        assert!(
            pat_res
                .text
                .contains("read_log(run_id=\"big\", start_line=3, pattern=\"^error-\")"),
            "{}",
            pat_res.text
        );
        assert!(
            !pat_res.text.contains("end_line="),
            "open-ended filtered read should not cap end_line: {}",
            pat_res.text
        );
        assert!(
            pat_res
                .text
                .contains("read_log(run_id=\"big\", pattern=\"<regex>\")"),
            "{}",
            pat_res.text
        );
        assert!(pat_res.truncated);
        assert_eq!(pat_res.next_line, Some(3));
        assert_eq!(pat_res.shown_matches, Some(2));

        // Explicit upper bound and ignore_case are preserved without truncating to next_line + 199.
        let bounded_cli = read_log_filtered_with_cap(
            &dir,
            "big",
            1,
            Some(500),
            Some("^error-"),
            true,
            CallerInterface::Cli,
            500,
        )
        .unwrap();
        assert!(
            bounded_cli
                .text
                .contains("axish log big --lines 3..500 --pattern \"^error-\" -i"),
            "{}",
            bounded_cli.text
        );

        let bounded_mcp = read_log_filtered_with_cap(
            &dir,
            "big",
            1,
            Some(500),
            Some("^error-"),
            true,
            CallerInterface::Mcp,
            500,
        )
        .unwrap();
        assert!(
            bounded_mcp.text.contains(
                "read_log(run_id=\"big\", start_line=3, end_line=500, pattern=\"^error-\", ignore_case=true)"
            ),
            "{}",
            bounded_mcp.text
        );

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn filtered_match_cap_tracks_sparse_last_shown_line_and_explicit_end() {
        let dir = std::env::temp_dir().join(format!("axish-logsparse-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();

        // Only even lines match: 200th match is at line 400, 201st at line 402.
        let mut content = String::new();
        for i in 1..=420 {
            if i % 2 == 0 {
                content.push_str(&format!("ERR \"item\" {i}\n"));
            } else {
                content.push_str(&format!("info {i}\n"));
            }
        }
        fs::write(dir.join("sparse.log"), &content).unwrap();

        let cli_open = read_log_filtered(
            &dir,
            "sparse",
            1,
            None,
            Some("ERR \"item\""),
            false,
            CallerInterface::Cli,
        )
        .unwrap();
        assert!(
            cli_open.text.contains("400: ERR \"item\" 400\n"),
            "{}",
            cli_open.text
        );
        assert!(
            !cli_open.text.contains("402: ERR \"item\" 402"),
            "{}",
            cli_open.text
        );
        assert!(
            cli_open.text.contains(
                "[AXI: 210 matches, first 200 shown -> continue: axish log sparse --lines 401.. --pattern \"ERR \\\"item\\\"\" or narrow the pattern]"
            ),
            "{}",
            cli_open.text
        );
        assert!(cli_open.truncated);
        assert_eq!(cli_open.next_line, Some(401));
        assert_eq!(cli_open.match_count, Some(210));
        assert_eq!(cli_open.shown_matches, Some(200));

        let mcp_bounded = read_log_filtered(
            &dir,
            "sparse",
            1,
            Some(410),
            Some("err \"item\""),
            true,
            CallerInterface::Mcp,
        )
        .unwrap();
        assert!(
            mcp_bounded.text.contains(
                "[AXI: 205 matches, first 200 shown -> continue: read_log(run_id=\"sparse\", start_line=401, end_line=410, pattern=\"err \\\"item\\\"\", ignore_case=true) or narrow the pattern]"
            ),
            "{}",
            mcp_bounded.text
        );
        assert!(mcp_bounded.truncated);
        assert_eq!(mcp_bounded.next_line, Some(401));
        assert_eq!(mcp_bounded.match_count, Some(205));
        assert_eq!(mcp_bounded.shown_matches, Some(200));

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn filtered_read_reports_clipped_oversized_line_with_remaining_lines() {
        let dir = std::env::temp_dir().join(format!("axish-logclip-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();

        let content = format!("err: {}\nerr: second\n", "z".repeat(1000));
        fs::write(dir.join("clip.log"), &content).unwrap();

        // Open-ended filtered read clips line 1 and emits both clip notice and continuation hint.
        let cli_res = read_log_filtered_with_cap(
            &dir,
            "clip",
            1,
            None,
            Some("^err:"),
            true,
            CallerInterface::Cli,
            200,
        )
        .unwrap();
        assert!(
            cli_res.text.contains("(line 1 clipped)"),
            "{}",
            cli_res.text
        );
        assert!(
            cli_res
                .text
                .contains("axish log clip --lines 2.. --pattern \"^err:\" -i"),
            "{}",
            cli_res.text
        );
        assert!(cli_res.truncated);
        assert_eq!(cli_res.next_line, Some(2));

        // Bounded filtered read with remaining lines emits clip notice and preserves end_line.
        let mcp_res = read_log_filtered_with_cap(
            &dir,
            "clip",
            1,
            Some(10),
            Some("^err:"),
            false,
            CallerInterface::Mcp,
            200,
        )
        .unwrap();
        assert!(
            mcp_res.text.contains("(line 1 clipped)"),
            "{}",
            mcp_res.text
        );
        assert!(
            mcp_res.text.contains(
                "read_log(run_id=\"clip\", start_line=2, end_line=10, pattern=\"^err:\")"
            ),
            "{}",
            mcp_res.text
        );
        assert!(mcp_res.truncated);
        assert_eq!(mcp_res.next_line, Some(2));

        // Bounded filtered read where clipped line is the last line in range emits clip notice without continue.
        let last_line_res = read_log_filtered_with_cap(
            &dir,
            "clip",
            1,
            Some(1),
            Some("^err:"),
            false,
            CallerInterface::Cli,
            200,
        )
        .unwrap();
        assert!(
            last_line_res.text.contains("(line 1 clipped)"),
            "{}",
            last_line_res.text
        );
        assert!(
            last_line_res
                .text
                .contains("narrow with axish log clip --pattern <regex>"),
            "{}",
            last_line_res.text
        );
        assert!(last_line_res.truncated);
        assert_eq!(last_line_res.next_line, None);

        let _ = fs::remove_dir_all(&dir);
    }
}
