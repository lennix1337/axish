/// Translates trivial single-cmdlet PowerShell invocations into POSIX-equivalent builtin
/// command lines when safe, avoiding a 500ms+ pwsh/.NET cold start.
pub fn translate_trivial_pwsh(cmd_line: &str) -> Option<String> {
    let trimmed = cmd_line.trim();
    if trimmed.is_empty()
        || trimmed.contains('|')
        || trimmed.contains(';')
        || trimmed.contains('$')
        || trimmed.contains('{')
        || trimmed.contains('}')
    {
        return None;
    }

    let tokens = split_simple_words(trimmed)?;
    if tokens.is_empty() {
        return None;
    }
    let cmd = tokens[0].to_ascii_lowercase();
    let rest = &tokens[1..];

    match cmd.as_str() {
        "get-location" | "gl" => {
            if rest.is_empty() {
                Some("pwd".to_string())
            } else {
                None
            }
        }
        "get-childitem" | "gci" => {
            if rest.iter().any(|a| a.starts_with('-')) {
                None
            } else if rest.is_empty() {
                Some("ls".to_string())
            } else {
                Some(format!("ls {}", quote_args(rest)))
            }
        }
        "get-content" | "gc" => {
            if rest.iter().any(|a| a.starts_with('-')) || rest.is_empty() {
                None
            } else {
                Some(format!("cat {}", quote_args(rest)))
            }
        }
        "write-output" => Some(format!("echo {}", quote_args(rest))),
        "select-string" | "sls" => {
            if rest.iter().any(|a| a.starts_with('-')) || rest.is_empty() {
                None
            } else {
                Some(format!("rg -n {}", quote_args(rest)))
            }
        }
        _ => None,
    }
}

fn split_simple_words(s: &str) -> Option<Vec<String>> {
    let mut out = Vec::new();
    let mut cur = String::new();
    let mut quote: Option<char> = None;
    for ch in s.chars() {
        match quote {
            Some(q) if ch == q => quote = None,
            Some(_) => cur.push(ch),
            None if ch == '"' || ch == '\'' => quote = Some(ch),
            None if ch.is_whitespace() => {
                if !cur.is_empty() {
                    out.push(std::mem::take(&mut cur));
                }
            }
            None => cur.push(ch),
        }
    }
    if quote.is_some() {
        return None;
    }
    if !cur.is_empty() {
        out.push(cur);
    }
    Some(out)
}

fn quote_args(args: &[String]) -> String {
    args.iter()
        .map(|a| format!("\"{}\"", a.replace('"', "\\\"")))
        .collect::<Vec<_>>()
        .join(" ")
}
