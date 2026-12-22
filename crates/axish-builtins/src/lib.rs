pub mod fs;
pub mod pwsh;
pub mod rg;
pub mod text;

use std::collections::BTreeMap;
use std::path::Path;

#[derive(Debug, Clone)]
pub enum BuiltinOutcome {
    Handled {
        exit_code: i32,
        stdout: Vec<u8>,
        stderr: Vec<u8>,
        route: &'static str,
    },
    Fallback,
}

pub fn try_run_builtin(
    cmd: &str,
    args: &[String],
    cwd: &Path,
    env: &BTreeMap<String, String>,
    stdin: &[u8],
) -> BuiltinOutcome {
    let lower = cmd.to_ascii_lowercase();
    let stem = Path::new(&lower)
        .file_stem()
        .and_then(|s| s.to_str())
        .unwrap_or(&lower);

    match stem {
        "rg" => rg::run_rg(args, cwd),
        "cat" | "head" | "tail" | "wc" | "ls" | "dir" | "fd" | "pwd" | "which" | "where"
        | "stat" | "mkdir" | "rm" | "cp" | "mv" | "touch" | "echo" | "true" | "false" | "env" => {
            fs::run_fs_builtin(stem, args, cwd, env, stdin)
        }
        _ => BuiltinOutcome::Fallback,
    }
}

/// Converts Git Bash (MSYS) paths to Windows paths, as Git Bash does for the arguments of
/// Windows programs: `/dev/null` becomes `NUL`, `/c/Users` becomes `C:/Users`, and `/tmp` becomes
/// the temporary folder of the user.
pub fn msys_to_windows(word: &str) -> String {
    if word == "/dev/null" {
        return "NUL".to_string();
    }
    if let Some(rest) = word.strip_prefix("/tmp") {
        if rest.is_empty() || rest.starts_with('/') {
            let temp = std::env::temp_dir().to_string_lossy().replace('\\', "/");
            return format!("{}{rest}", temp.trim_end_matches('/'));
        }
    }
    let b = word.as_bytes();
    if b.len() >= 2 && b[0] == b'/' && b[1].is_ascii_alphabetic() && (b.len() == 2 || b[2] == b'/')
    {
        let drive = (b[1] as char).to_ascii_uppercase();
        return format!("{drive}:{}", if b.len() == 2 { "/" } else { &word[2..] });
    }
    word.to_string()
}

/// Regex line filter shared by `read_log` and background-job readiness checks.
pub struct LineMatcher(grep_regex::RegexMatcher);

impl LineMatcher {
    pub fn new(pattern: &str, ignore_case: bool) -> Result<Self, String> {
        grep_regex::RegexMatcherBuilder::new()
            .case_insensitive(ignore_case)
            .build(pattern)
            .map(Self)
            .map_err(|e| e.to_string())
    }

    pub fn is_match(&self, line: &str) -> bool {
        use grep_matcher::Matcher;
        self.0.is_match(line.as_bytes()).unwrap_or(false)
    }
}
