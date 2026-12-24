//! Shared POSIX heredoc delimiter parsing and body reading helpers.

/// Specification of a parsed POSIX heredoc operator (`<<E`, `<<'E'`, `<<-"E"`, `<<\E`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HeredocSpec {
    pub delimiter: String,
    pub quoted: bool,
    pub strip_tabs: bool,
}

/// Parses `<<'E'`, `<<-"E"`, `<<\E`, or `<<E`. Returns the heredoc specification and the byte
/// length of the operator.
pub fn parse_heredoc_delimiter(text: &str) -> Option<(HeredocSpec, usize)> {
    let after = text.strip_prefix("<<")?;
    let strip_tabs = after.starts_with('-');
    let word = after[usize::from(strip_tabs)..].trim_start_matches([' ', '\t']);
    let (open, close) = match word.chars().next()? {
        q @ ('\'' | '"') => (1, Some(q)),
        '\\' => (1, None),
        _ => (0, None),
    };
    let name = &word[open..];
    let len = match close {
        Some(quote) => name.find(quote)?,
        None => name
            .find(|c: char| !c.is_ascii_alphanumeric() && c != '_')
            .unwrap_or(name.len()),
    };
    if len == 0 || name[..len].contains(['\n', '\r']) {
        return None;
    }
    let end = text.len() - name.len() + len + usize::from(close.is_some());
    let ends_word = text[end..]
        .chars()
        .next()
        .is_none_or(|c| c.is_whitespace() || ";&|<>)".contains(c));
    ends_word.then(|| {
        let spec = HeredocSpec {
            delimiter: name[..len].to_string(),
            quoted: open == 1,
            strip_tabs,
        };
        (spec, end)
    })
}

/// Reads the body of a heredoc up to its terminating delimiter line.
///
/// Handles both LF and CRLF line endings and optional leading tab stripping (`<<-`).
/// Returns `None` if no matching delimiter line is found before the end of `text`.
pub fn read_heredoc_body<'a>(text: &'a str, spec: &HeredocSpec) -> Option<(String, &'a str)> {
    let mut body = String::new();
    let mut rest = text;
    while !rest.is_empty() {
        let (full, after) = rest.split_at(rest.find('\n').map_or(rest.len(), |at| at + 1));
        rest = after;
        let shown = if spec.strip_tabs {
            full.trim_start_matches('\t')
        } else {
            full
        };
        let line_text = shown.strip_suffix('\n').unwrap_or(shown);
        let line_text = line_text.strip_suffix('\r').unwrap_or(line_text);
        if line_text == spec.delimiter {
            return Some((body, rest));
        }
        body.push_str(shown);
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_delimiter_handles_quoted_unquoted_and_tab_stripped_forms() {
        let cases = [
            ("<<EOF", "EOF", false, false, 5),
            ("<< EOF\nbody", "EOF", false, false, 6),
            ("<<'EOF' > out", "EOF", true, false, 7),
            ("<<\"EOF\"; ls", "EOF", true, false, 7),
            ("<<\\EOF\r\nbody", "EOF", true, false, 6),
            ("<<-EOF", "EOF", false, true, 6),
            ("<<- \t'END_1') ", "END_1", true, true, 12),
            ("<<-\"E O F\"|cat", "E O F", true, true, 10),
            ("<<-\\EOF_2&", "EOF_2", true, true, 9),
        ];

        for (input, delimiter, quoted, strip_tabs, expected_len) in cases {
            assert_eq!(
                parse_heredoc_delimiter(input),
                Some((
                    HeredocSpec {
                        delimiter: delimiter.to_string(),
                        quoted,
                        strip_tabs,
                    },
                    expected_len,
                )),
                "input={input:?}"
            );
        }
    }

    #[test]
    fn parse_delimiter_rejects_invalid_and_multiline_delimiters() {
        for input in [
            "",
            "<EOF",
            "EOF",
            "<<",
            "<< ",
            "<<''",
            "<<\"\"",
            "<<'EOF",
            "<<\"EOF",
            "<<'E\nF'",
            "<<'E\rF'",
            "<<\"E\r\nF\"",
            "<<'EOF'extra",
            "<<EOF-bar",
        ] {
            assert_eq!(parse_heredoc_delimiter(input), None, "input={input:?}");
        }
    }

    #[test]
    fn read_body_handles_lf_eof_and_unterminated_heredocs() {
        let spec = HeredocSpec {
            delimiter: "EOF".to_string(),
            quoted: true,
            strip_tabs: false,
        };

        assert_eq!(
            read_heredoc_body("line1\nline2\nEOF\nafter\n", &spec),
            Some(("line1\nline2\n".to_string(), "after\n"))
        );
        assert_eq!(
            read_heredoc_body("line1\nEOF", &spec),
            Some(("line1\n".to_string(), ""))
        );
        assert_eq!(
            read_heredoc_body("EOF\nnext", &spec),
            Some((String::new(), "next"))
        );
        assert_eq!(read_heredoc_body("line1\n\tEOF\n", &spec), None);
        assert_eq!(read_heredoc_body("line1\nno terminator", &spec), None);
    }

    #[test]
    fn read_body_strips_leading_tabs_when_enabled() {
        let spec = HeredocSpec {
            delimiter: "EOF".to_string(),
            quoted: false,
            strip_tabs: true,
        };

        assert_eq!(
            read_heredoc_body("\t\tline1\n\t  indented\n\tEOF\nrest", &spec),
            Some(("line1\n  indented\n".to_string(), "rest"))
        );
    }

    #[test]
    fn read_body_handles_crlf_line_endings_and_delimiters() {
        let spec = HeredocSpec {
            delimiter: "EOF".to_string(),
            quoted: true,
            strip_tabs: false,
        };

        assert_eq!(
            read_heredoc_body("line1\r\nline2\r\nEOF\r\nafter\r\n", &spec),
            Some(("line1\r\nline2\r\n".to_string(), "after\r\n"))
        );
        assert_eq!(
            read_heredoc_body("line1\r\nEOF\r", &spec),
            Some(("line1\r\n".to_string(), ""))
        );

        let tabbed = HeredocSpec {
            delimiter: "EOF".to_string(),
            quoted: true,
            strip_tabs: true,
        };
        assert_eq!(
            read_heredoc_body("\tline1\r\n\t\tEOF\r\nnext", &tabbed),
            Some(("line1\r\n".to_string(), "next"))
        );
    }
}
