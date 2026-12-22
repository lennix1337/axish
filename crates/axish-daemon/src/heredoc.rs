//! Turns heredocs into pipelines, which the parser of the evaluator knows:
//! `python - <<'E' > out` becomes `__axish_heredoc 0 | python -  > out`.

/// Name of the command that prints a heredoc body.
pub const HEREDOC: &str = "__axish_heredoc";

/// A command line without its heredocs, and their bodies.
pub struct Extracted {
    pub line: String,
    pub bodies: Vec<String>,
}

struct Pending {
    /// Where the command that reads the body starts in the output.
    start: usize,
    delimiter: String,
    quoted: bool,
    strip_tabs: bool,
}

/// Returns `None` when there is no heredoc, or when only bash can expand it.
pub fn extract(command: &str) -> Option<Extracted> {
    if !command.contains("<<") {
        return None;
    }
    let mut line = String::with_capacity(command.len());
    let mut bodies = Vec::new();
    let mut pending: Vec<Pending> = Vec::new();
    let mut start = 0;
    let mut piped = false;
    let mut rest = command;
    while let Some(c) = rest.chars().next() {
        let mut taken = c.len_utf8();
        let mut separator = false;
        match c {
            '\\' => taken += rest[1..].chars().next().map_or(0, char::len_utf8),
            '\'' => taken += rest[1..].find('\'')? + 1,
            '"' => taken = double_quoted(rest)?,
            '#' if line.is_empty() || line.ends_with([' ', '\t', '\n', ';', '(', '&', '|']) => {
                taken = rest.find('\n').unwrap_or(rest.len());
            }
            '<' if rest.starts_with("<<<") => return None,
            '<' if rest.starts_with("<<") => {
                // A second stdin for the same command: bash uses the last one.
                if piped || pending.last().is_some_and(|p| p.start == start) {
                    return None;
                }
                let (found, len) = delimiter(rest, start)?;
                pending.push(found);
                rest = &rest[len..];
                continue;
            }
            '\n' if !pending.is_empty() => {
                rest = &rest[1..];
                for doc in &pending {
                    let (body, after) = read_body(rest, doc)?;
                    bodies.push(body);
                    rest = after;
                }
                // From the last to the first, so that the earlier positions stay valid.
                let first = bodies.len() - pending.len();
                for (at, doc) in pending.iter().enumerate().rev() {
                    let number = first + at;
                    line.insert_str(doc.start, &format!(" {HEREDOC} {number} | "));
                }
                pending.clear();
                line.push('\n');
                (start, piped) = (line.len(), false);
                continue;
            }
            '&' => separator = !line.ends_with(['>', '<']) && !rest.starts_with("&>"),
            ';' | '|' | '(' | ')' | '\n' => separator = !line.ends_with('>'),
            _ => {}
        }
        line.push_str(&rest[..taken]);
        rest = &rest[taken..];
        if separator {
            piped = c == '|' && !line.ends_with("||") && !rest.starts_with('|')
                || c == '&' && line.ends_with("|&");
            start = line.len();
        }
    }
    (pending.is_empty() && !bodies.is_empty()).then_some(Extracted { line, bodies })
}

/// Length of a double-quoted string. `None` when it is open or runs a command, which can have a
/// heredoc of its own.
fn double_quoted(text: &str) -> Option<usize> {
    let mut chars = text.char_indices().skip(1).peekable();
    while let Some((at, c)) = chars.next() {
        match c {
            '\\' => {
                chars.next();
            }
            '"' => return Some(at + 1),
            '`' => return None,
            '$' if matches!(chars.peek(), Some((_, '('))) => return None,
            _ => {}
        }
    }
    None
}

/// Reads `<<'E'`, `<<-"E"`, `<<\E` or `<<E`. Returns the heredoc and the length of the operator.
fn delimiter(text: &str, start: usize) -> Option<(Pending, usize)> {
    let after = &text[2..];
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
    if len == 0 || name[..len].contains('\n') {
        return None;
    }
    let end = text.len() - name.len() + len + usize::from(close.is_some());
    let ends_word = text[end..]
        .chars()
        .next()
        .is_none_or(|c| c.is_whitespace() || ";&|<>)".contains(c));
    ends_word.then(|| {
        let pending = Pending {
            start,
            delimiter: name[..len].to_string(),
            quoted: open == 1,
            strip_tabs,
        };
        (pending, end)
    })
}

fn read_body<'a>(text: &'a str, doc: &Pending) -> Option<(String, &'a str)> {
    let mut body = String::new();
    let mut rest = text;
    while !rest.is_empty() {
        let (full, after) = rest.split_at(rest.find('\n').map_or(rest.len(), |at| at + 1));
        rest = after;
        let shown = if doc.strip_tabs {
            full.trim_start_matches('\t')
        } else {
            full
        };
        if shown.trim_end_matches('\n') == doc.delimiter {
            let plain = doc.quoted || !body.contains(['$', '`', '\\']);
            return plain.then_some((body, rest));
        }
        body.push_str(shown);
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    fn lines(command: &str) -> Option<(String, Vec<String>)> {
        extract(command).map(|e| (e.line, e.bodies))
    }

    #[test]
    fn heredocs_become_pipelines() {
        for (command, line, bodies) in [
            (
                "cat <<'E'\na $x\nE",
                " __axish_heredoc 0 | cat \n",
                &["a $x\n"][..],
            ),
            (
                "cd x && python - <<'E' 2>&1 | head -3\np('<<A')\nE\necho k",
                "cd x && __axish_heredoc 0 |  python -  2>&1 | head -3\necho k",
                &["p('<<A')\n"],
            ),
            (
                "cat > f <<-E; ls\n\ta\n\tE\n",
                " __axish_heredoc 0 | cat > f ; ls\n",
                &["a\n"],
            ),
            (
                "cat <<A && cat <<\"B\"\n1\nA\n`2`\nB\n",
                " __axish_heredoc 0 | cat  && __axish_heredoc 1 |  cat \n",
                &["1\n", "`2`\n"],
            ),
            (
                "cmd 2>&1 <<'E'\nE\n",
                " __axish_heredoc 0 | cmd 2>&1 \n",
                &[""],
            ),
            (
                "# it's\ncat <<'E'\nE\n",
                "# it's\n __axish_heredoc 0 | cat \n",
                &[""],
            ),
        ] {
            let bodies = bodies.iter().map(|b| b.to_string()).collect();
            assert_eq!(
                lines(command),
                Some((line.to_string(), bodies)),
                "{command:?}"
            );
        }
    }

    #[test]
    fn heredocs_that_only_bash_expands_stay() {
        for command in [
            "echo hi",
            "cat <<E\n$HOME\nE\n",
            "cat <<<word",
            "cat <<'E'\nno end",
            "echo a | cat <<'E'\nx\nE\n",
            "cat <<'A' <<'B'\nA\nB\n",
            "git commit -m \"$(cat <<'E'\nx\nE\n)\"",
            "echo $((1<<2))",
            "echo 'a << b'",
        ] {
            assert_eq!(lines(command), None, "{command:?}");
        }
    }
}
