use std::fs;
use std::io::{self, Read};
use std::path::Path;
use std::process::ExitCode;

use serde_json::{json, Value};

use crate::cli::HookCmd;

pub fn handle_hook_cmd(cmd: HookCmd) -> ExitCode {
    match cmd {
        HookCmd::Claude => {}
        HookCmd::Uninstall => {
            let Some(home) = std::env::var_os("USERPROFILE") else {
                eprintln!("[AXI: hook_error] USERPROFILE not set");
                return ExitCode::from(1);
            };
            let settings = Path::new(&home).join(".claude").join("settings.json");
            return match uninstall_claude_hook(&settings) {
                Ok(msg) => {
                    println!("{msg}");
                    ExitCode::SUCCESS
                }
                Err(e) => {
                    eprintln!("[AXI: hook_error] {e}");
                    ExitCode::from(1)
                }
            };
        }
    }

    let mut buf = String::new();
    if io::stdin().read_to_string(&mut buf).is_err() {
        println!("{{}}");
        return ExitCode::SUCCESS;
    }

    let Ok(exe) = std::env::current_exe() else {
        println!("{{}}");
        return ExitCode::SUCCESS;
    };

    println!("{}", rewrite_claude_pretool_json(&buf, &exe));
    ExitCode::SUCCESS
}

/// Rewrites a Claude Code `PreToolUse` `Bash` payload to route through `axish -c`.
/// Returns `"{}"` for pass-through when the command is not safe or not eligible.
pub fn rewrite_claude_pretool_json(input: &str, axish_exe: &Path) -> String {
    let Ok(msg) = serde_json::from_str::<Value>(input) else {
        return "{}".to_string();
    };
    if msg.get("tool_name").and_then(Value::as_str) != Some("Bash") {
        return "{}".to_string();
    }
    let Some(tool_input) = msg.get("tool_input").and_then(Value::as_object) else {
        return "{}".to_string();
    };
    if tool_input
        .get("run_in_background")
        .and_then(Value::as_bool)
        .unwrap_or(false)
    {
        return "{}".to_string();
    }
    let Some(command) = tool_input.get("command").and_then(Value::as_str) else {
        return "{}".to_string();
    };
    if should_passthrough_bash(command) {
        return "{}".to_string();
    }

    let exe_posix = axish_exe.to_string_lossy().replace('\\', "/");
    let escaped_cmd = command.replace('\'', "'\\''");
    let wrapped = format!("\"{exe_posix}\" -c '{escaped_cmd}'");

    let mut updated = tool_input.clone();
    updated.insert("command".to_string(), Value::String(wrapped));

    json!({
        "hookSpecificOutput": {
            "hookEventName": "PreToolUse",
            "updatedInput": Value::Object(updated)
        }
    })
    .to_string()
}

fn should_passthrough_bash(command: &str) -> bool {
    let trimmed = command.trim();
    if trimmed.is_empty() {
        return true;
    }
    let lower = trimmed.to_ascii_lowercase();
    if lower.starts_with("axish ")
        || lower.starts_with("axish.exe ")
        || lower.contains("axish.exe\"")
        || lower.contains("axish.exe'")
        || lower.contains("/axish.exe")
        || lower.contains("\\axish.exe")
    {
        return true;
    }
    // Route only commands that gain from axish (in-process rg/coreutils, warm Python) and
    // keep in Git Bash what axish cannot run like bash: globs, arithmetic, special parameters
    // other than `$?`, /tmp, and `cd` (the Bash tool keeps its own cwd between calls).
    if !all_segments_routable(trimmed) || uses_git_bash_only_syntax(trimmed) {
        return true;
    }
    trimmed.contains("<<")
        || trimmed.contains("[[")
        || lower.starts_with("for ")
        || lower.starts_with("while ")
        || lower.starts_with("until ")
        || lower.starts_with("function ")
        || lower.contains("; do ")
        || lower.contains("; do\n")
}

/// Programs that run in-process or in the warm Python pool, where axish saves a spawn.
const ROUTABLE_PROGRAMS: &[&str] = &[
    "rg", "cat", "head", "tail", "ls", "wc", "fd", "echo", "python", "python3", "py",
];

/// Splits on unquoted `&&`, `||`, `|`, `;` and newlines; true when every segment starts with
/// a routable program. Assignments (`X=1 cmd`), `cd` and anything else stay in Git Bash.
fn all_segments_routable(command: &str) -> bool {
    let mut segments = Vec::new();
    let mut current = String::new();
    let mut quote: Option<char> = None;
    let chars: Vec<char> = command.chars().collect();
    for (i, &c) in chars.iter().enumerate() {
        // `2>&1` and `&>` are redirections, not separators.
        let is_redirect_amp =
            c == '&' && (i > 0 && chars[i - 1] == '>' || chars.get(i + 1) == Some(&'>'));
        match quote {
            Some(q) if c == q => quote = None,
            Some(_) => {}
            None if c == '\'' || c == '"' => quote = Some(c),
            None if (c == '&' && !is_redirect_amp) || c == '|' || c == ';' || c == '\n' => {
                segments.push(std::mem::take(&mut current));
                continue;
            }
            None => {}
        }
        current.push(c);
    }
    segments.push(current);
    segments
        .iter()
        .map(|s| s.trim())
        .filter(|s| !s.is_empty())
        .all(|s| {
            let program = s.split_whitespace().next().unwrap_or_default();
            ROUTABLE_PROGRAMS.contains(&program)
        })
}

/// True for constructs that deno_task_shell on Windows runs differently from Git Bash.
fn uses_git_bash_only_syntax(command: &str) -> bool {
    // axish converts `$?`, `/dev/null` and whole-word `/c/...` paths; the rest stays in Git Bash.
    const SPECIAL: &[&str] = &["$$", "$!", "$#", "$@", "$*", "$((", "/dev/", "/tmp/"];
    let without_null = command.replace("/dev/null", "");
    if SPECIAL.iter().any(|t| without_null.contains(t)) || has_embedded_msys_path(command) {
        return true;
    }
    // axish expands `*`, `?` and `[..]`, but its `**` recurses while bash (no globstar)
    // reads it as `*`: keep unquoted `**` in Git Bash.
    let mut quote: Option<char> = None;
    let mut prev_star = false;
    for c in command.chars() {
        match quote {
            Some(q) if c == q => quote = None,
            Some(_) => {}
            None if c == '\'' || c == '"' => quote = Some(c),
            None if c == '*' && prev_star => return true,
            None => {}
        }
        prev_star = quote.is_none() && c == '*';
    }
    false
}

/// Detects MSYS drive paths inside a word (`--out=/c/x`): Git Bash converts them, but axish
/// converts only words that start with the drive path.
fn has_embedded_msys_path(command: &str) -> bool {
    let b = command.as_bytes();
    (1..b.len()).any(|i| {
        b[i - 1] == b'='
            && b[i] == b'/'
            && b.get(i + 1).is_some_and(u8::is_ascii_alphabetic)
            && b.get(i + 2)
                .is_none_or(|&n| n == b'/' || n.is_ascii_whitespace() || n == b'"' || n == b'\'')
    })
}

/// Idempotently registers `axish hook claude` in Claude Code's `settings.json` (`PreToolUse`).
pub fn install_claude_hook(axish_exe: &Path, settings_path: &Path) -> Result<String, String> {
    install_claude_hook_with_dry_run(axish_exe, settings_path, false)
}

/// Registers `axish hook claude` in `settings.json`, or previews the change when `dry_run` is true.
pub fn install_claude_hook_with_dry_run(
    axish_exe: &Path,
    settings_path: &Path,
    dry_run: bool,
) -> Result<String, String> {
    let mut root = read_settings(settings_path)?;

    let hook_cmd = format!(
        "\"{}\" hook claude",
        axish_exe.to_string_lossy().replace('\\', "/")
    );

    let root_obj = root
        .as_object_mut()
        .ok_or_else(|| format!("{} is not a JSON object", settings_path.display()))?;
    let hooks_obj = root_obj
        .entry("hooks")
        .or_insert_with(|| json!({}))
        .as_object_mut()
        .ok_or_else(|| "hooks field is not an object".to_string())?;
    let pre_tool = hooks_obj
        .entry("PreToolUse")
        .or_insert_with(|| json!([]))
        .as_array_mut()
        .ok_or_else(|| "hooks.PreToolUse is not an array".to_string())?;

    let mut updated_existing = false;
    for entry in pre_tool.iter_mut() {
        let Some(hooks_arr) = entry.get_mut("hooks").and_then(Value::as_array_mut) else {
            continue;
        };
        for h in hooks_arr.iter_mut() {
            if is_axish_hook(h) {
                if let Some(obj) = h.as_object_mut() {
                    obj.insert("command".to_string(), Value::String(hook_cmd.clone()));
                    obj.insert("timeout".to_string(), json!(5));
                }
                updated_existing = true;
            }
        }
    }

    if !updated_existing {
        pre_tool.push(json!({
            "matcher": "Bash",
            "hooks": [{
                "type": "command",
                "command": hook_cmd,
                "timeout": 5
            }]
        }));
    }

    if dry_run {
        return Ok(format!(
            "[dry-run] Claude Code PreToolUse hook would be {} in {}",
            if updated_existing {
                "updated"
            } else {
                "installed"
            },
            settings_path.display()
        ));
    }

    write_settings(settings_path, &root)?;

    Ok(format!(
        "Claude Code PreToolUse hook {} in {}",
        if updated_existing {
            "updated"
        } else {
            "installed"
        },
        settings_path.display()
    ))
}

/// Removes every `axish hook claude` entry and the containers it leaves empty.
pub fn uninstall_claude_hook(settings_path: &Path) -> Result<String, String> {
    uninstall_claude_hook_with_dry_run(settings_path, false)
}

/// Removes `axish hook claude` entries, or previews the change when `dry_run` is true.
pub fn uninstall_claude_hook_with_dry_run(
    settings_path: &Path,
    dry_run: bool,
) -> Result<String, String> {
    let prefix = if dry_run { "[dry-run] " } else { "" };
    if !settings_path.exists() {
        return Ok(format!(
            "{prefix}No hook to remove: {} not found",
            settings_path.display()
        ));
    }
    let mut root = read_settings(settings_path)?;
    let mut removed = 0;
    if let Some(hooks_obj) = root.get_mut("hooks").and_then(Value::as_object_mut) {
        if let Some(pre_tool) = hooks_obj
            .get_mut("PreToolUse")
            .and_then(Value::as_array_mut)
        {
            for entry in pre_tool.iter_mut() {
                if let Some(arr) = entry.get_mut("hooks").and_then(Value::as_array_mut) {
                    let before = arr.len();
                    arr.retain(|h| !is_axish_hook(h));
                    removed += before - arr.len();
                }
            }
            pre_tool.retain(|e| {
                e.get("hooks")
                    .and_then(Value::as_array)
                    .is_none_or(|a| !a.is_empty())
            });
            if pre_tool.is_empty() {
                hooks_obj.remove("PreToolUse");
            }
        }
        if hooks_obj.is_empty() {
            root.as_object_mut().map(|o| o.remove("hooks"));
        }
    }
    if removed == 0 {
        return Ok(format!(
            "{prefix}No axish hook in {}",
            settings_path.display()
        ));
    }
    if dry_run {
        return Ok(format!(
            "[dry-run] Claude Code PreToolUse hook would be removed from {}",
            settings_path.display()
        ));
    }
    write_settings(settings_path, &root)?;
    Ok(format!(
        "Claude Code PreToolUse hook removed from {}",
        settings_path.display()
    ))
}

fn is_axish_hook(hook: &Value) -> bool {
    hook.get("command")
        .and_then(Value::as_str)
        .is_some_and(|c| c.contains("hook claude") && c.to_ascii_lowercase().contains("axish"))
}

fn read_settings(settings_path: &Path) -> Result<Value, String> {
    if !settings_path.exists() {
        return Ok(json!({}));
    }
    let raw = fs::read_to_string(settings_path)
        .map_err(|e| format!("read {}: {e}", settings_path.display()))?;
    let root: Value = serde_json::from_str(&raw)
        .map_err(|e| format!("parse {}: {e}", settings_path.display()))?;
    if !root.is_object() {
        return Err(format!("{} is not a JSON object", settings_path.display()));
    }
    Ok(root)
}

/// Writes through a temp file and rename so a crash never leaves a truncated settings.json.
fn write_settings(settings_path: &Path, root: &Value) -> Result<(), String> {
    if let Some(parent) = settings_path.parent() {
        fs::create_dir_all(parent).map_err(|e| format!("create {}: {e}", parent.display()))?;
    }
    let tmp = settings_path.with_extension("json.tmp");
    let pretty =
        serde_json::to_string_pretty(root).map_err(|e| format!("serialize settings: {e}"))?;
    fs::write(&tmp, format!("{pretty}\n")).map_err(|e| format!("write {}: {e}", tmp.display()))?;
    fs::rename(&tmp, settings_path).map_err(|e| format!("replace {}: {e}", settings_path.display()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rewrites_bash_command_preserving_other_fields() {
        let exe = Path::new(r"C:\Users\u\AppData\Local\axish\bin\axish.exe");
        let input = json!({
            "tool_name": "Bash",
            "tool_input": {
                "command": "echo 'hi' && rg -n fn src",
                "description": "search fn",
                "timeout": 5000
            }
        })
        .to_string();
        let out: Value = serde_json::from_str(&rewrite_claude_pretool_json(&input, exe)).unwrap();
        let updated = &out["hookSpecificOutput"]["updatedInput"];
        assert_eq!(updated["description"], "search fn");
        assert_eq!(updated["timeout"], 5000);
        assert_eq!(
            updated["command"],
            "\"C:/Users/u/AppData/Local/axish/bin/axish.exe\" -c 'echo '\\''hi'\\'' && rg -n fn src'"
        );
    }

    #[test]
    fn passes_through_background_non_bash_and_bash_loops() {
        let exe = Path::new(r"C:\axish.exe");
        let bg = json!({"tool_name":"Bash","tool_input":{"command":"npm run dev","run_in_background":true}}).to_string();
        let read = json!({"tool_name":"Read","tool_input":{"file_path":"a.txt"}}).to_string();
        let loop_cmd =
            json!({"tool_name":"Bash","tool_input":{"command":"for i in 1 2; do echo $i; done"}})
                .to_string();
        let already =
            json!({"tool_name":"Bash","tool_input":{"command":"\"C:/axish.exe\" -c 'echo ok'"}})
                .to_string();
        for case in [bg, read, loop_cmd, already] {
            assert_eq!(rewrite_claude_pretool_json(&case, exe), "{}");
        }
    }

    #[test]
    fn routes_only_simple_commands_of_routable_programs() {
        let exe = Path::new(r"C:\axish.exe");
        let routed = [
            "ls *.md && rg -n 'a**' src",
            "rg -n 'a.*b' src",
            "cat README.md | head -n 5",
            "python -c 'print(1)' 2>&1 | tail -n 1",
            "ls src && wc -l Cargo.toml",
            "ls nofile 2>/dev/null; echo \"st=$?\"",
            "cat /c/Users/me/a.txt",
        ];
        for cmd in routed {
            let input = json!({"tool_name":"Bash","tool_input":{"command":cmd}}).to_string();
            assert_ne!(
                rewrite_claude_pretool_json(&input, exe),
                "{}",
                "should route: {cmd}"
            );
        }
        let kept = [
            "git status",
            "cd src && ls",
            "X=1 echo $X",
            "rg -n x \"/tmp/out\"",
            "python a.py --out=/c/x",
            "cat < /dev/stdin",
            "false; echo $?",
            "ls src/**/x.rs",
            "echo $((1 + 2))",
            "rg x src | npm run build",
        ];
        for cmd in kept {
            let input = json!({"tool_name":"Bash","tool_input":{"command":cmd}}).to_string();
            assert_eq!(
                rewrite_claude_pretool_json(&input, exe),
                "{}",
                "should keep: {cmd}"
            );
        }
    }

    #[test]
    fn embedded_msys_path_detection_ignores_windows_and_leading_paths() {
        assert!(has_embedded_msys_path("python a.py --out=/c/x"));
        assert!(!has_embedded_msys_path("cat /c/Users/a"));
        assert!(!has_embedded_msys_path("cat --file=C:/a/b"));
        assert!(!has_embedded_msys_path("rg -n foo src/a/b"));
    }

    #[test]
    fn install_keeps_key_order_and_uninstall_restores_settings() {
        let dir = std::env::temp_dir().join(format!("axish-hook-order-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let settings = dir.join("settings.json");
        let original = r#"{"zeta":1,"hooks":{"Stop":[{"hooks":[{"type":"command","command":"x"}]}]},"alpha":2}"#;
        fs::write(&settings, original).unwrap();

        let exe = Path::new(r"C:\axish\bin\axish.exe");
        install_claude_hook(exe, &settings).unwrap();
        let installed = fs::read_to_string(&settings).unwrap();
        assert!(installed.find("zeta").unwrap() < installed.find("alpha").unwrap());

        uninstall_claude_hook(&settings).unwrap();
        let after: Value = serde_json::from_str(&fs::read_to_string(&settings).unwrap()).unwrap();
        let _ = fs::remove_dir_all(&dir);
        assert_eq!(after, serde_json::from_str::<Value>(original).unwrap());
        assert!(after["hooks"].get("PreToolUse").is_none());
    }

    #[test]
    fn install_claude_hook_is_idempotent_and_preserves_existing_hooks() {
        let dir = std::env::temp_dir().join(format!("axish-hook-test-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let settings = dir.join("settings.json");
        fs::write(
            &settings,
            r#"{"hooks":{"PreToolUse":[{"matcher":"*","hooks":[{"type":"command","command":"other.cmd"}]}]}}"#,
        )
        .unwrap();

        let exe = Path::new(r"C:\axish\bin\axish.exe");
        install_claude_hook(exe, &settings).unwrap();
        install_claude_hook(exe, &settings).unwrap();

        let parsed: Value = serde_json::from_str(&fs::read_to_string(&settings).unwrap()).unwrap();
        let _ = fs::remove_dir_all(&dir);
        let arr = parsed["hooks"]["PreToolUse"].as_array().unwrap();
        assert_eq!(arr.len(), 2);
        assert_eq!(arr[0]["hooks"][0]["command"], "other.cmd");
        assert_eq!(arr[1]["matcher"], "Bash");
        assert_eq!(
            arr[1]["hooks"][0]["command"],
            "\"C:/axish/bin/axish.exe\" hook claude"
        );
    }
}
