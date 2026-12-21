use std::io;
use std::path::Path;

use axish_builtins::LineMatcher;
use axish_core::axi::read_log_range;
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
        let numbered = read_log_range(log_dir, run_id, start, end).map_err(ReadLogError::Io)?;
        let mut out = String::new();
        let mut hits = 0usize;
        for line in numbered.lines() {
            let content = line.split_once(": ").map_or(line, |(_, c)| c);
            if matcher.is_match(content) {
                hits += 1;
                if hits <= MAX_PATTERN_MATCHES {
                    out.push_str(line);
                    out.push('\n');
                }
            }
        }
        if hits == 0 {
            out = "(no matches)".to_string();
        } else if hits > MAX_PATTERN_MATCHES {
            let range_hint = match caller {
                CallerInterface::Cli => "--lines",
                CallerInterface::Mcp => "start_line",
            };
            out.push_str(&format!(
                "[AXI: {hits} matches, first {MAX_PATTERN_MATCHES} shown; narrow the pattern or use {range_hint}]\n"
            ));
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
}
