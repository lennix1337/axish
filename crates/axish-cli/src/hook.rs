//! The retired Claude Code `PreToolUse` hook.
//!
//! It rewrote simple `Bash` calls to `axish -c`. Claude Code now runs read-only commands inside
//! its own process on Windows, so the rewrite only added a process per call, a permission review,
//! and lost the "file already read" credit. `axish hook claude` stays as a no-op for settings that
//! still name it, and `axish install` removes the entry.

use std::fs;
use std::path::Path;
use std::process::ExitCode;

use serde_json::{json, Value};

use crate::cli::HookCmd;

pub fn handle_hook_cmd(cmd: HookCmd) -> ExitCode {
    match cmd {
        HookCmd::Claude => {
            println!("{{}}");
            ExitCode::SUCCESS
        }
        HookCmd::Uninstall => {
            let Some(home) = std::env::var_os("USERPROFILE") else {
                eprintln!("[AXI: hook_error] USERPROFILE not set");
                return ExitCode::from(1);
            };
            let settings = Path::new(&home).join(".claude").join("settings.json");
            match uninstall_claude_hook(&settings) {
                Ok(msg) => {
                    println!("{msg}");
                    ExitCode::SUCCESS
                }
                Err(e) => {
                    eprintln!("[AXI: hook_error] {e}");
                    ExitCode::from(1)
                }
            }
        }
    }
}

/// True when `settings.json` still runs the retired hook. An unreadable file counts as "no": the
/// caller must not fail an install because of settings that axish does not own.
pub fn has_claude_hook(settings_path: &Path) -> bool {
    read_settings(settings_path).is_ok_and(|root| {
        root["hooks"]["PreToolUse"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(|entry| entry["hooks"].as_array())
            .flatten()
            .any(is_axish_hook)
    })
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
    fn uninstall_removes_only_the_axish_hook_and_keeps_key_order() {
        let dir = std::env::temp_dir().join(format!("axish-hook-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let settings = dir.join("settings.json");
        fs::write(
            &settings,
            r#"{"zeta":1,"hooks":{"PreToolUse":[{"matcher":"*","hooks":[{"type":"command","command":"other.cmd"}]},{"matcher":"Bash","hooks":[{"type":"command","command":"\"C:/axish/bin/axish.exe\" hook claude","timeout":5}]}]},"alpha":2}"#,
        )
        .unwrap();
        assert!(has_claude_hook(&settings));

        uninstall_claude_hook(&settings).unwrap();
        let raw = fs::read_to_string(&settings).unwrap();
        assert!(!has_claude_hook(&settings));
        let _ = fs::remove_dir_all(&dir);
        assert!(raw.find("zeta").unwrap() < raw.find("alpha").unwrap());
        let after: Value = serde_json::from_str(&raw).unwrap();
        let entries = after["hooks"]["PreToolUse"].as_array().unwrap();
        assert_eq!(entries.len(), 1);
        assert_eq!(entries[0]["hooks"][0]["command"], "other.cmd");
    }
}
