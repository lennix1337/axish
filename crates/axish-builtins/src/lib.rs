pub mod fs;
pub mod proc;
pub mod pwsh;
pub mod rg;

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
    try_run_builtin_with_protected(cmd, args, cwd, env, stdin, &[])
}

pub fn try_run_builtin_with_protected(
    cmd: &str,
    args: &[String],
    cwd: &Path,
    env: &BTreeMap<String, String>,
    stdin: &[u8],
    protected_pids: &[u32],
) -> BuiltinOutcome {
    let lower = cmd.to_ascii_lowercase();
    let stem = Path::new(&lower)
        .file_stem()
        .and_then(|s| s.to_str())
        .unwrap_or(&lower);

    match stem {
        "rg" => rg::run_rg(args, cwd),
        "ps" => proc::run_ps(args),
        "kill" => proc::run_kill(args, protected_pids),
        "cat" | "head" | "tail" | "wc" | "ls" | "dir" | "fd" | "pwd" | "which" | "where"
        | "stat" | "mkdir" | "rm" | "cp" | "mv" | "touch" | "echo" | "true" | "false" | "env" => {
            fs::run_fs_builtin(stem, args, cwd, env, stdin)
        }
        _ => BuiltinOutcome::Fallback,
    }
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
