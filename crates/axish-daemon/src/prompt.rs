//! Stateless prompt detection for interactive background jobs.
//!
//! Modeled on Desktop Commander MCP's `analyzeProcessState` / `findPrompt`
//! (`src/utils/process-detection.ts`): inspects the ANSI-cleaned incomplete
//! trailing line tracked by `LogIndex` (bytes between `committed_offset` and
//! `scanned_len`) to determine whether a live interactive shell or REPL is
//! parked waiting for user input.

use axish_core::axi::clean_output;

/// Maximum cleaned trailing-line byte length retained by `LogIndex` for prompt analysis.
pub(crate) const MAX_PROMPT_LINE_BYTES: usize = 512;

/// Maximum trimmed line length considered a prompt candidate.
const MAX_PROMPT_CANDIDATE_BYTES: usize = 256;

/// Result of analyzing an interactive job's trailing output line.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PromptAnalysis {
    pub waiting_for_input: bool,
    pub detected_prompt: Option<String>,
}

impl PromptAnalysis {
    pub const NOT_WAITING: Self = Self {
        waiting_for_input: false,
        detected_prompt: None,
    };
}

/// Analyzes raw trailing log bytes by stripping ANSI escapes and collapsing
/// carriage returns with `clean_output` before running prompt heuristics.
pub fn analyze_raw_tail(raw_tail: &[u8]) -> PromptAnalysis {
    if raw_tail.is_empty() {
        return PromptAnalysis::NOT_WAITING;
    }
    let cleaned = clean_output(raw_tail);
    let last_line = cleaned.rsplit('\n').next().unwrap_or("");
    analyze_trailing_line(last_line)
}

/// Analyzes an already ANSI-cleaned trailing line (without trailing newline).
pub fn analyze_trailing_line(cleaned_line: &str) -> PromptAnalysis {
    match find_prompt(cleaned_line) {
        Some(prompt) => PromptAnalysis {
            waiting_for_input: true,
            detected_prompt: Some(prompt),
        },
        None => PromptAnalysis::NOT_WAITING,
    }
}

/// Returns the detected prompt text if `cleaned_line` looks like an interactive
/// shell, REPL, database CLI, or confirmation prompt waiting for input.
pub fn find_prompt(cleaned_line: &str) -> Option<String> {
    let trimmed = cleaned_line.trim();
    if trimmed.is_empty() || trimmed.len() > MAX_PROMPT_CANDIDATE_BYTES {
        return None;
    }

    if is_python_prompt(trimmed)
        || is_node_prompt(trimmed)
        || is_powershell_prompt(trimmed)
        || is_cmd_prompt(trimmed)
        || is_mysql_prompt(trimmed)
        || is_postgres_prompt(trimmed)
        || is_redis_prompt(trimmed)
        || is_posix_shell_prompt(cleaned_line, trimmed)
        || is_confirmation_or_input_prompt(trimmed)
    {
        return Some(trimmed.to_string());
    }

    None
}

fn is_python_prompt(trimmed: &str) -> bool {
    if matches!(trimmed, ">>>" | "...") {
        return true;
    }
    // IPython: `In [1]:`, `In [42]:`
    if let Some(rest) = trimmed
        .strip_prefix("In [")
        .and_then(|s| s.strip_suffix("]:"))
    {
        return !rest.is_empty() && rest.bytes().all(|b| b.is_ascii_digit());
    }
    false
}

fn is_node_prompt(trimmed: &str) -> bool {
    trimmed == ">"
}

fn is_powershell_prompt(trimmed: &str) -> bool {
    if trimmed == "PS>" {
        return true;
    }
    let rest = trimmed
        .strip_prefix("PS ")
        .or_else(|| trimmed.strip_prefix("[DBG]: PS "));
    rest.is_some_and(|s| s.ends_with('>'))
}

fn is_cmd_prompt(trimmed: &str) -> bool {
    // Canonical cmd.exe prompt: `C:\Users\dev>`, `D:\>`, `C:\Program Files>`
    let bytes = trimmed.as_bytes();
    if bytes.len() < 4 {
        return false;
    }
    if !bytes[0].is_ascii_alphabetic() || bytes[1] != b':' || bytes[2] != b'\\' {
        return false;
    }
    if !trimmed.ends_with('>') {
        return false;
    }
    // Reject obvious command pipelines/redirections echoed on the same line.
    let inner = &trimmed[..trimmed.len() - 1];
    !inner.contains(['<', '|', ';', '&'])
}

fn is_mysql_prompt(trimmed: &str) -> bool {
    if matches!(trimmed, "mysql>" | "->" | "'>" | "\">" | "`>") {
        return true;
    }
    if trimmed.starts_with("MariaDB [") && trimmed.ends_with("]>") {
        return true;
    }
    if trimmed.starts_with("mysql ") && trimmed.ends_with('>') {
        return true;
    }
    false
}

fn is_postgres_prompt(trimmed: &str) -> bool {
    // `postgres=#`, `postgres-#`, `mydb=>`, `mydb(5432)=#`
    let prefix = trimmed
        .strip_suffix("=#")
        .or_else(|| trimmed.strip_suffix("-#"))
        .or_else(|| trimmed.strip_suffix("=>"));
    let Some(prefix) = prefix else {
        return false;
    };
    if prefix.is_empty() {
        return false;
    }
    // Reject expressions containing whitespace (e.g. JS `(x) =>` or Rust match arms).
    prefix.bytes().all(|b| {
        b.is_ascii_alphanumeric()
            || matches!(
                b,
                b'_' | b'-' | b'.' | b'(' | b')' | b':' | b'/' | b'@' | b'*' | b'~' | b'!' | b'^'
            )
    })
}

fn is_redis_prompt(trimmed: &str) -> bool {
    // `127.0.0.1:6379>`, `localhost:6379>`, `127.0.0.1:6379[2]>`
    let Some(without_gt) = trimmed.strip_suffix('>') else {
        return false;
    };
    if without_gt.contains(char::is_whitespace) {
        return false;
    }
    let Some((host, port_part)) = without_gt.rsplit_once(':') else {
        return false;
    };
    if host.is_empty() || port_part.is_empty() {
        return false;
    }
    let port = if let Some(bracket_idx) = port_part.find('[') {
        let Some(db_part) = port_part[bracket_idx + 1..].strip_suffix(']') else {
            return false;
        };
        if db_part.is_empty() || !db_part.bytes().all(|b| b.is_ascii_digit()) {
            return false;
        }
        &port_part[..bracket_idx]
    } else {
        port_part
    };
    !port.is_empty() && port.bytes().all(|b| b.is_ascii_digit())
}

fn is_posix_shell_prompt(raw_cleaned: &str, trimmed: &str) -> bool {
    if matches!(trimmed, "$" | "#" | "%") {
        return true;
    }

    let Some(last) = trimmed.chars().last() else {
        return false;
    };
    if !matches!(last, '$' | '#' | '%') {
        return false;
    }

    let prefix = &trimmed[..trimmed.len() - last.len_utf8()];
    let prev_char = prefix.chars().last();

    // Reject repeated delimiter runs like `$$`, `###`, `%%`.
    if prev_char == Some(last) {
        return false;
    }

    if last == '%' {
        // Avoid progress indicators such as `Downloading 50%` or `100%`.
        if prev_char.is_some_and(|c| c.is_ascii_digit()) {
            return false;
        }
        let has_trailing_space = raw_cleaned.ends_with("% ") || raw_cleaned.ends_with("%\t");
        let preceded_by_space = prev_char.is_some_and(char::is_whitespace);
        return has_trailing_space
            || preceded_by_space
            || prefix.contains('@')
            || prefix.contains(['~', '/']);
    }

    // For `$` and `#`:
    // Avoid currency or numeric suffixes like `100$` unless clearly a shell prompt (`bash-5.2$`, `user@host:~$`).
    let is_named_shell = prefix.starts_with("bash-")
        || prefix.starts_with("sh-")
        || prefix.starts_with("zsh-")
        || prefix.starts_with("ash-")
        || prefix.starts_with("dash-");
    let has_trailing_space =
        raw_cleaned.ends_with(&format!("{last} ")) || raw_cleaned.ends_with(&format!("{last}\t"));

    if prev_char.is_some_and(|c| c.is_ascii_digit()) && !is_named_shell && !prefix.contains('@') {
        return false;
    }

    if has_trailing_space {
        return true;
    }

    is_named_shell
        || prefix.contains('@')
        || matches!(prev_char, Some('~' | '/' | ']' | ')' | ':'))
        || prev_char.is_some_and(char::is_whitespace)
}

fn is_confirmation_or_input_prompt(trimmed: &str) -> bool {
    let lower = trimmed.to_ascii_lowercase();

    // Standard yes/no confirmation suffixes, with optional trailing `?` or `:`.
    let norm = lower.trim_end_matches(['?', ':', ' ']);
    const CONFIRM_SUFFIXES: &[&str] = &[
        "[y/n]", "(y/n)", "[yes/no]", "(yes/no)", "[y/n/a]", "[y/n/q]", "(y/n/a)", "(y/n/q)",
    ];
    if CONFIRM_SUFFIXES.iter().any(|s| norm.ends_with(s)) {
        return true;
    }

    // Question prompts asking for confirmation.
    const QUESTION_SUFFIXES: &[&str] = &[
        "continue?",
        "proceed?",
        "overwrite?",
        "confirm?",
        "are you sure?",
    ];
    if QUESTION_SUFFIXES.iter().any(|s| lower.ends_with(s)) {
        return true;
    }

    // Password / passphrase / PIN prompts.
    if lower.ends_with(':') {
        let before_colon = lower[..lower.len() - 1].trim();
        if before_colon.ends_with("password")
            || before_colon.ends_with("passphrase")
            || before_colon.contains("password for ")
            || before_colon == "pin"
            || before_colon.ends_with(" pin")
        {
            return true;
        }
    }

    // Pause prompts.
    lower.contains("press any key to continue") || lower.contains("press enter to continue")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn detects_python_and_node_prompts() {
        for sample in [">>> ", ">>>", "... ", "...", "In [1]: ", "> ", ">"] {
            let res = analyze_trailing_line(sample);
            assert!(res.waiting_for_input, "expected prompt for {sample:?}");
            assert_eq!(res.detected_prompt.as_deref(), Some(sample.trim()));
        }
    }

    #[test]
    fn detects_powershell_and_cmd_prompts() {
        for sample in [
            "PS C:\\Users\\dev> ",
            "PS /home/user> ",
            "PS>",
            "[DBG]: PS C:\\work>> ",
            "C:\\Users\\dev>",
            "D:\\work\\project> ",
            "C:\\>",
        ] {
            let res = analyze_trailing_line(sample);
            assert!(res.waiting_for_input, "expected prompt for {sample:?}");
            assert_eq!(res.detected_prompt.as_deref(), Some(sample.trim()));
        }
    }

    #[test]
    fn detects_bash_and_zsh_prompts() {
        for sample in [
            "$ ",
            "# ",
            "% ",
            "user@host:~/project$ ",
            "user@host:~/project$",
            "root@host:/var/log# ",
            "bash-5.2$ ",
            "(venv) user@host:~/app$ ",
            "MINGW64 ~/work (main) $ ",
            "~/project % ",
            "macbook% ",
        ] {
            let res = analyze_trailing_line(sample);
            assert!(res.waiting_for_input, "expected prompt for {sample:?}");
            assert_eq!(res.detected_prompt.as_deref(), Some(sample.trim()));
        }
    }

    #[test]
    fn detects_database_and_redis_prompts() {
        for sample in [
            "mysql> ",
            "MariaDB [(none)]> ",
            "MariaDB [appdb]> ",
            "    -> ",
            "postgres=# ",
            "postgres-# ",
            "mydb=> ",
            "127.0.0.1:6379> ",
            "localhost:6379> ",
            "127.0.0.1:6379[2]> ",
        ] {
            let res = analyze_trailing_line(sample);
            assert!(res.waiting_for_input, "expected prompt for {sample:?}");
            assert_eq!(res.detected_prompt.as_deref(), Some(sample.trim()));
        }
    }

    #[test]
    fn detects_confirmation_and_password_prompts() {
        for sample in [
            "Do you want to continue? [Y/n] ",
            "Overwrite file? [y/N]",
            "Proceed? (y/n) ",
            "Continue? (yes/no): ",
            "Are you sure?",
            "Password: ",
            "[sudo] password for alice: ",
            "Enter passphrase: ",
            "Press any key to continue...",
            "Press Enter to continue",
        ] {
            let res = analyze_trailing_line(sample);
            assert!(res.waiting_for_input, "expected prompt for {sample:?}");
            assert_eq!(res.detected_prompt.as_deref(), Some(sample.trim()));
        }
    }

    #[test]
    fn strips_ansi_and_carriage_returns_in_raw_tail() {
        let colored_py = b"\x1b[32m>>> \x1b[0m";
        let res = analyze_raw_tail(colored_py);
        assert!(res.waiting_for_input);
        assert_eq!(res.detected_prompt.as_deref(), Some(">>>"));

        let conpty_ps = b"\x1b[?25l\rPS C:\\Users\\dev> \x1b[?25h";
        let res = analyze_raw_tail(conpty_ps);
        assert!(res.waiting_for_input);
        assert_eq!(res.detected_prompt.as_deref(), Some("PS C:\\Users\\dev>"));
    }

    #[test]
    fn rejects_non_prompt_output_lines() {
        for sample in [
            "",
            "   ",
            "Server listening on http://localhost:3000",
            "Downloading 50%",
            "Progress: 100%",
            "###",
            "$$",
            "Total: 100$",
            "const add = (a, b) =>",
            "<div class=\"app\">",
            "echo $PATH",
            "compiling crate axish-daemon v0.5.0",
            "C:\\foo\\bar | more >",
        ] {
            let res = analyze_trailing_line(sample);
            assert!(
                !res.waiting_for_input,
                "unexpected prompt match for {sample:?}: {:?}",
                res.detected_prompt
            );
        }
    }
}
