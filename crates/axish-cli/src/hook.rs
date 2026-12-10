use std::fs;
use std::io::{self, Read};
use std::path::Path;
use std::process::ExitCode;

use serde_json::{json, Value};

pub fn handle_hook_cmd(args: &[String]) -> ExitCode {
    if args.first().map(String::as_str) != Some("claude") {
        eprintln!("[AXI: usage] axish hook claude");
        return ExitCode::from(2);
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
    // Keep Git Bash for bash-only syntax not handled by deno_task_shell (loops, heredocs, [[ ]]).
    trimmed.contains("<<")
        || trimmed.contains("[[")
        || lower.starts_with("for ")
        || lower.starts_with("while ")
        || lower.starts_with("until ")
        || lower.starts_with("function ")
        || lower.contains("; do ")
        || lower.contains("; do\n")
}

/// Idempotently registers `axish hook claude` in Claude Code's `settings.json` (`PreToolUse`).
pub fn install_claude_hook(axish_exe: &Path, settings_path: &Path) -> Result<String, String> {
    let mut root = if settings_path.exists() {
        let raw = fs::read_to_string(settings_path)
            .map_err(|e| format!("read {}: {e}", settings_path.display()))?;
        serde_json::from_str::<Value>(&raw)
            .map_err(|e| format!("parse {}: {e}", settings_path.display()))?
    } else {
        json!({})
    };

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
            let is_axish = h.get("command").and_then(Value::as_str).is_some_and(|c| {
                c.contains("hook claude") && c.to_ascii_lowercase().contains("axish")
            });
            if is_axish {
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

    if let Some(parent) = settings_path.parent() {
        fs::create_dir_all(parent).map_err(|e| format!("create {}: {e}", parent.display()))?;
    }
    let tmp = settings_path.with_extension("json.tmp");
    let pretty =
        serde_json::to_string_pretty(&root).map_err(|e| format!("serialize settings: {e}"))?;
    fs::write(&tmp, format!("{pretty}\n")).map_err(|e| format!("write {}: {e}", tmp.display()))?;
    fs::rename(&tmp, settings_path)
        .map_err(|e| format!("replace {}: {e}", settings_path.display()))?;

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
