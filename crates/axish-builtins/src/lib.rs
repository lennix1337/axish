pub mod find;
mod folders;
pub mod fs;
mod ordered_pool;
pub mod pwsh;
pub mod rg;
pub mod text;
mod tree_index;
pub mod walk_cache;

use std::collections::BTreeMap;
use std::io::{self, Cursor, Read, Write};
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

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StreamBuiltinOutcome {
    Handled { exit_code: i32, route: &'static str },
    Fallback,
}

/// Returns `true` when an I/O error indicates the downstream pipe reader has closed.
pub fn is_broken_pipe(err: &io::Error) -> bool {
    axish_win32::os_pipe::is_broken_pipe(err)
}

/// Writes `buf` to `w`, returning `Ok(false)` on a broken pipe (clean early stop) and
/// `Ok(true)` otherwise.
pub(crate) fn write_all_checked(w: &mut dyn Write, buf: &[u8]) -> bool {
    if buf.is_empty() {
        return true;
    }
    match w.write_all(buf) {
        Ok(()) => true,
        Err(e) if is_broken_pipe(&e) => false,
        Err(_) => false,
    }
}

#[allow(clippy::too_many_arguments)]
pub fn try_run_builtin_stream(
    cmd: &str,
    args: &[String],
    cwd: &Path,
    env: &BTreeMap<String, String>,
    stdin: Option<&mut dyn Read>,
    stdout: &mut dyn Write,
    stderr: &mut dyn Write,
    stop: &(dyn Fn() -> bool + Sync),
) -> StreamBuiltinOutcome {
    let name = command_name(cmd);
    match name.as_str() {
        // A configuration file changes the flags of rg, so only rg.exe reads it.
        "rg" if env
            .keys()
            .any(|k| k.eq_ignore_ascii_case("RIPGREP_CONFIG_PATH")) =>
        {
            StreamBuiltinOutcome::Fallback
        }
        "rg" => rg::run_rg_stream(args, cwd, stdin, stdout, stderr, stop),
        "cat" | "head" | "tail" | "wc" | "ls" | "dir" | "fd" | "pwd" | "which" | "where"
        | "stat" | "mkdir" | "rm" | "cp" | "mv" | "touch" | "echo" | "true" | "false" | "env" => {
            fs::run_fs_builtin_stream(&name, args, cwd, env, stdin, stdout, stderr, stop)
        }
        _ => StreamBuiltinOutcome::Fallback,
    }
}

pub fn try_run_builtin(
    cmd: &str,
    args: &[String],
    cwd: &Path,
    env: &BTreeMap<String, String>,
    stdin: Option<&[u8]>,
) -> BuiltinOutcome {
    let mut cursor = stdin.map(Cursor::new);
    let mut out = Vec::new();
    let mut err = Vec::new();
    let never_stop = || false;
    match try_run_builtin_stream(
        cmd,
        args,
        cwd,
        env,
        cursor.as_mut().map(|c| c as &mut dyn Read),
        &mut out,
        &mut err,
        &never_stop,
    ) {
        StreamBuiltinOutcome::Handled { exit_code, route } => BuiltinOutcome::Handled {
            exit_code,
            stdout: out,
            stderr: err,
            route,
        },
        StreamBuiltinOutcome::Fallback => BuiltinOutcome::Fallback,
    }
}

/// `/usr/bin/Grep.exe` -> `grep`. A path outside the Unix folders is a program of its own
/// (`./env.sh`, `venv/Scripts/python.exe`) and keeps its full name.
pub fn command_name(cmd: &str) -> String {
    let lower = cmd.to_ascii_lowercase();
    let base = ["/usr/bin/", "/bin/"]
        .iter()
        .find_map(|dir| lower.strip_prefix(dir))
        .unwrap_or(&lower);
    base.strip_suffix(".exe").unwrap_or(base).to_string()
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
