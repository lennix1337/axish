pub mod fs;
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
