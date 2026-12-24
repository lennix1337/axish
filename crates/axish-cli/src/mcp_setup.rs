use std::fs;
use std::path::{Path, PathBuf};

use serde_json::{json, Map, Value};
use toml_edit::{Array, DocumentMut, Item, Table};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum McpClient {
    Claude,
    Codex,
    Gemini,
    Antigravity,
}

impl McpClient {
    pub const ALL: [McpClient; 4] = [
        McpClient::Claude,
        McpClient::Codex,
        McpClient::Gemini,
        McpClient::Antigravity,
    ];

    pub fn from_name(raw: &str) -> Option<Self> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "claude" => Some(Self::Claude),
            "codex" => Some(Self::Codex),
            "gemini" => Some(Self::Gemini),
            "antigravity" => Some(Self::Antigravity),
            _ => None,
        }
    }

    pub fn id(self) -> &'static str {
        match self {
            Self::Claude => "claude",
            Self::Codex => "codex",
            Self::Gemini => "gemini",
            Self::Antigravity => "antigravity",
        }
    }

    pub fn display_name(self) -> &'static str {
        match self {
            Self::Claude => "Claude Code",
            Self::Codex => "Codex CLI",
            Self::Gemini => "Gemini CLI",
            Self::Antigravity => "Antigravity CLI",
        }
    }

    pub fn config_path(self, home: &Path) -> PathBuf {
        match self {
            Self::Claude => home.join(".claude.json"),
            Self::Codex => home.join(".codex").join("config.toml"),
            Self::Gemini => home.join(".gemini").join("settings.json"),
            Self::Antigravity => home.join(".gemini").join("config").join("mcp_config.json"),
        }
    }

    pub fn is_detected(self, home: &Path) -> bool {
        match self {
            Self::Claude => home.join(".claude.json").exists() || home.join(".claude").is_dir(),
            Self::Codex => {
                home.join(".codex").join("config.toml").exists() || home.join(".codex").is_dir()
            }
            Self::Gemini => {
                let gemini_dir = home.join(".gemini");
                gemini_dir.join("settings.json").exists()
                    || is_gemini_dir_with_cli_presence(&gemini_dir)
            }
            Self::Antigravity => {
                let cfg_dir = home.join(".gemini").join("config");
                cfg_dir.join("mcp_config.json").exists() || cfg_dir.is_dir()
            }
        }
    }

    fn includes_stdio_type(self) -> bool {
        matches!(self, Self::Claude)
    }
}

/// Returns true when `~/.gemini` exists and is not solely an Antigravity `config/` wrapper dir.
fn is_gemini_dir_with_cli_presence(dir: &Path) -> bool {
    if !dir.is_dir() {
        return false;
    }
    let Ok(entries) = fs::read_dir(dir) else {
        return true;
    };
    let mut saw_any = false;
    for entry in entries.flatten() {
        saw_any = true;
        if !entry.file_name().eq_ignore_ascii_case("config") {
            return true;
        }
    }
    !saw_any
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum McpTarget {
    Auto,
    All,
    Clients(Vec<McpClient>),
}

impl McpTarget {
    pub fn parse_clients(raw: &str) -> Result<Self, String> {
        let trimmed = raw.trim();
        if trimmed.is_empty() {
            return Err(
                "empty client list for '--mcp=' (expected claude, codex, gemini, antigravity, or all)"
                    .to_string(),
            );
        }

        let mut clients = Vec::new();
        let mut saw_all = false;
        for part in trimmed.split(',') {
            let token = part.trim();
            if token.is_empty() {
                return Err(format!(
                    "empty client name in '--mcp={raw}' (expected claude, codex, gemini, antigravity, or all)"
                ));
            }
            if token.eq_ignore_ascii_case("all") {
                saw_all = true;
                continue;
            }
            let Some(client) = McpClient::from_name(token) else {
                return Err(format!(
                    "unknown MCP client '{token}' (expected claude, codex, gemini, antigravity, or all)"
                ));
            };
            if !clients.contains(&client) {
                clients.push(client);
            }
        }

        if saw_all {
            Ok(Self::All)
        } else {
            Ok(Self::Clients(clients))
        }
    }

    pub fn resolve_for_install(&self, home: &Path) -> Vec<McpClient> {
        match self {
            Self::Auto => McpClient::ALL
                .iter()
                .copied()
                .filter(|c| c.is_detected(home))
                .collect(),
            Self::All => McpClient::ALL.to_vec(),
            Self::Clients(list) => list.clone(),
        }
    }

    pub fn resolve_for_uninstall(&self) -> Vec<McpClient> {
        match self {
            Self::Auto | Self::All => McpClient::ALL.to_vec(),
            Self::Clients(list) => list.clone(),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum PatchAction {
    Installed,
    Updated,
    Unchanged,
}

impl PatchAction {
    fn past_tense(self) -> &'static str {
        match self {
            Self::Installed => "installed",
            Self::Updated => "updated",
            Self::Unchanged => "already up to date",
        }
    }

    fn dry_run_verb(self) -> &'static str {
        match self {
            Self::Installed => "would add",
            Self::Updated => "would update",
            Self::Unchanged => "already up to date",
        }
    }
}

/// Structured outcome for batch MCP client install/uninstall operations.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct McpBatchOutcome {
    pub messages: Vec<String>,
    pub errors: Vec<String>,
}

#[cfg(test)]
impl McpBatchOutcome {
    pub fn has_errors(&self) -> bool {
        !self.errors.is_empty()
    }
}

/// Registers `axish --mcp` for all targeted MCP clients under `home`.
///
/// Continues through every targeted client even when one config fails to parse or write,
/// returning all completed messages alongside any per-client errors.
pub fn install_mcp_clients(
    home: &Path,
    bin_path: &Path,
    target: &McpTarget,
    dry_run: bool,
) -> McpBatchOutcome {
    let clients = target.resolve_for_install(home);
    if clients.is_empty() {
        return McpBatchOutcome {
            messages: vec![format!(
                "MCP: no supported client directories detected under {} (use --mcp=claude,codex,gemini,antigravity or --mcp=all)",
                home.display()
            )],
            errors: Vec::new(),
        };
    }

    let mut outcome = McpBatchOutcome {
        messages: Vec::with_capacity(clients.len()),
        errors: Vec::new(),
    };
    for client in clients {
        let path = client.config_path(home);
        let res = match client {
            McpClient::Claude | McpClient::Gemini | McpClient::Antigravity => {
                patch_json_install(&path, bin_path, client.includes_stdio_type(), dry_run)
            }
            McpClient::Codex => patch_toml_install(&path, bin_path, dry_run),
        };
        match res {
            Ok(action) => {
                if dry_run {
                    let preview = format_entry_preview(client, bin_path);
                    outcome.messages.push(format!(
                        "[dry-run] MCP ({} / {}): {} axish in {} -> {preview}",
                        client.display_name(),
                        client.id(),
                        action.dry_run_verb(),
                        path.display()
                    ));
                } else {
                    outcome.messages.push(format!(
                        "MCP ({} / {}): {} in {}",
                        client.display_name(),
                        client.id(),
                        action.past_tense(),
                        path.display()
                    ));
                }
            }
            Err(e) => {
                let prefix = if dry_run { "[dry-run] " } else { "" };
                outcome.errors.push(format!(
                    "{prefix}MCP ({} / {}): {e}",
                    client.display_name(),
                    client.id()
                ));
            }
        }
    }
    outcome
}

/// Removes `axish` MCP entries for targeted clients under `home`.
///
/// Continues through every targeted client even when one config fails to parse or write,
/// returning all completed messages alongside any per-client errors.
pub fn uninstall_mcp_clients(home: &Path, target: &McpTarget, dry_run: bool) -> McpBatchOutcome {
    let clients = target.resolve_for_uninstall();
    let mut outcome = McpBatchOutcome {
        messages: Vec::with_capacity(clients.len()),
        errors: Vec::new(),
    };
    for client in clients {
        let path = client.config_path(home);
        if !path.exists() {
            let prefix = if dry_run { "[dry-run] " } else { "" };
            outcome.messages.push(format!(
                "{prefix}MCP ({} / {}): config not found ({})",
                client.display_name(),
                client.id(),
                path.display()
            ));
            continue;
        }
        let res = match client {
            McpClient::Claude | McpClient::Gemini | McpClient::Antigravity => {
                patch_json_uninstall(&path, dry_run)
            }
            McpClient::Codex => patch_toml_uninstall(&path, dry_run),
        };
        match res {
            Ok(removed) => {
                if !removed {
                    let prefix = if dry_run { "[dry-run] " } else { "" };
                    outcome.messages.push(format!(
                        "{prefix}MCP ({} / {}): no axish entry in {}",
                        client.display_name(),
                        client.id(),
                        path.display()
                    ));
                } else if dry_run {
                    outcome.messages.push(format!(
                        "[dry-run] MCP ({} / {}): would remove axish from {}",
                        client.display_name(),
                        client.id(),
                        path.display()
                    ));
                } else {
                    outcome.messages.push(format!(
                        "MCP ({} / {}): removed axish from {}",
                        client.display_name(),
                        client.id(),
                        path.display()
                    ));
                }
            }
            Err(e) => {
                let prefix = if dry_run { "[dry-run] " } else { "" };
                outcome.errors.push(format!(
                    "{prefix}MCP ({} / {}): {e}",
                    client.display_name(),
                    client.id()
                ));
            }
        }
    }
    outcome
}

fn format_entry_preview(client: McpClient, bin_path: &Path) -> String {
    let cmd = bin_path.to_string_lossy();
    match client {
        McpClient::Claude => format!(
            "mcpServers.axish = {{\"type\": \"stdio\", \"command\": {cmd:?}, \"args\": [\"--mcp\"]}}"
        ),
        McpClient::Gemini | McpClient::Antigravity => {
            format!("mcpServers.axish = {{\"command\": {cmd:?}, \"args\": [\"--mcp\"]}}")
        }
        McpClient::Codex => {
            format!("[mcp_servers.axish] command = {cmd:?}, args = [\"--mcp\"]")
        }
    }
}

fn read_json_object(path: &Path) -> Result<Value, String> {
    if !path.exists() {
        return Ok(json!({}));
    }
    let raw = fs::read_to_string(path).map_err(|e| format!("read {}: {e}", path.display()))?;
    let root: Value =
        serde_json::from_str(&raw).map_err(|e| format!("parse {}: {e}", path.display()))?;
    if !root.is_object() {
        return Err(format!("{} is not a JSON object", path.display()));
    }
    Ok(root)
}

fn patch_json_install(
    path: &Path,
    bin_path: &Path,
    include_stdio_type: bool,
    dry_run: bool,
) -> Result<PatchAction, String> {
    let mut root = read_json_object(path)?;
    let bin_str = bin_path.to_string_lossy().into_owned();

    let root_obj = root
        .as_object_mut()
        .ok_or_else(|| format!("{} is not a JSON object", path.display()))?;
    let servers = root_obj
        .entry("mcpServers")
        .or_insert_with(|| Value::Object(Map::new()))
        .as_object_mut()
        .ok_or_else(|| format!("{}: 'mcpServers' is not a JSON object", path.display()))?;

    let desired_args = json!(["--mcp"]);
    let action = match servers.get_mut("axish") {
        Some(existing) => {
            let obj = existing.as_object_mut().ok_or_else(|| {
                format!(
                    "{}: 'mcpServers.axish' is not a JSON object",
                    path.display()
                )
            })?;
            let mut changed = false;
            if include_stdio_type && obj.get("type").and_then(Value::as_str) != Some("stdio") {
                obj.insert("type".to_string(), Value::String("stdio".to_string()));
                changed = true;
            }
            if obj.get("command").and_then(Value::as_str) != Some(bin_str.as_str()) {
                obj.insert("command".to_string(), Value::String(bin_str));
                changed = true;
            }
            if obj.get("args") != Some(&desired_args) {
                obj.insert("args".to_string(), desired_args);
                changed = true;
            }
            if changed {
                PatchAction::Updated
            } else {
                PatchAction::Unchanged
            }
        }
        None => {
            let mut entry = Map::new();
            if include_stdio_type {
                entry.insert("type".to_string(), Value::String("stdio".to_string()));
            }
            entry.insert("command".to_string(), Value::String(bin_str));
            entry.insert("args".to_string(), desired_args);
            servers.insert("axish".to_string(), Value::Object(entry));
            PatchAction::Installed
        }
    };

    if !dry_run && (action != PatchAction::Unchanged || !path.exists()) {
        let pretty = serde_json::to_string_pretty(&root)
            .map_err(|e| format!("serialize {}: {e}", path.display()))?;
        write_atomic(path, &format!("{pretty}\n"))?;
    }
    Ok(action)
}

fn patch_json_uninstall(path: &Path, dry_run: bool) -> Result<bool, String> {
    let mut root = read_json_object(path)?;
    let root_obj = root
        .as_object_mut()
        .ok_or_else(|| format!("{} is not a JSON object", path.display()))?;

    let Some(servers_val) = root_obj.get_mut("mcpServers") else {
        return Ok(false);
    };
    let servers = servers_val
        .as_object_mut()
        .ok_or_else(|| format!("{}: 'mcpServers' is not a JSON object", path.display()))?;

    if servers.remove("axish").is_none() {
        return Ok(false);
    }
    if servers.is_empty() {
        root_obj.remove("mcpServers");
    }

    if !dry_run {
        let pretty = serde_json::to_string_pretty(&root)
            .map_err(|e| format!("serialize {}: {e}", path.display()))?;
        write_atomic(path, &format!("{pretty}\n"))?;
    }
    Ok(true)
}

fn read_toml_doc(path: &Path) -> Result<DocumentMut, String> {
    if !path.exists() {
        return Ok(DocumentMut::new());
    }
    let raw = fs::read_to_string(path).map_err(|e| format!("read {}: {e}", path.display()))?;
    raw.parse::<DocumentMut>()
        .map_err(|e| format!("parse {}: {e}", path.display()))
}

fn patch_toml_install(path: &Path, bin_path: &Path, dry_run: bool) -> Result<PatchAction, String> {
    let mut doc = read_toml_doc(path)?;
    let bin_str = bin_path.to_string_lossy().into_owned();

    if !doc.contains_key("mcp_servers") {
        let mut servers = Table::new();
        servers.set_implicit(true);
        doc["mcp_servers"] = Item::Table(servers);
    }

    let servers = doc["mcp_servers"]
        .as_table_like_mut()
        .ok_or_else(|| format!("{}: 'mcp_servers' is not a TOML table", path.display()))?;

    let action = if let Some(existing) = servers.get_mut("axish") {
        let axish_tbl = existing.as_table_like_mut().ok_or_else(|| {
            format!(
                "{}: 'mcp_servers.axish' is not a TOML table",
                path.display()
            )
        })?;
        let same_cmd = axish_tbl.get("command").and_then(Item::as_str) == Some(bin_str.as_str());
        let same_args = axish_tbl
            .get("args")
            .and_then(Item::as_array)
            .is_some_and(|arr| {
                arr.len() == 1 && arr.get(0).and_then(|v| v.as_str()) == Some("--mcp")
            });
        if same_cmd && same_args {
            PatchAction::Unchanged
        } else {
            axish_tbl.insert("command", toml_edit::value(bin_str));
            let mut args = Array::new();
            args.push("--mcp");
            axish_tbl.insert("args", toml_edit::value(args));
            PatchAction::Updated
        }
    } else {
        let mut axish_tbl = Table::new();
        axish_tbl.insert("command", toml_edit::value(bin_str));
        let mut args = Array::new();
        args.push("--mcp");
        axish_tbl.insert("args", toml_edit::value(args));
        servers.insert("axish", Item::Table(axish_tbl));
        PatchAction::Installed
    };

    if !dry_run && (action != PatchAction::Unchanged || !path.exists()) {
        let mut out = doc.to_string();
        if !out.ends_with('\n') {
            out.push('\n');
        }
        write_atomic(path, &out)?;
    }
    Ok(action)
}

fn patch_toml_uninstall(path: &Path, dry_run: bool) -> Result<bool, String> {
    let mut doc = read_toml_doc(path)?;
    let Some(servers_item) = doc.get_mut("mcp_servers") else {
        return Ok(false);
    };
    let servers = servers_item
        .as_table_like_mut()
        .ok_or_else(|| format!("{}: 'mcp_servers' is not a TOML table", path.display()))?;

    if servers.remove("axish").is_none() {
        return Ok(false);
    }
    let now_empty = servers.is_empty();
    if now_empty {
        doc.remove("mcp_servers");
    }

    if !dry_run {
        let mut out = doc.to_string();
        if !out.is_empty() && !out.ends_with('\n') {
            out.push('\n');
        }
        write_atomic(path, &out)?;
    }
    Ok(true)
}

/// Writes atomically via a sibling temp file and rename so crashes never truncate user configs.
fn write_atomic(path: &Path, content: &str) -> Result<(), String> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).map_err(|e| format!("create {}: {e}", parent.display()))?;
    }
    let file_name = path
        .file_name()
        .ok_or_else(|| format!("invalid target path {}", path.display()))?;
    let mut tmp_name = file_name.to_os_string();
    tmp_name.push(format!(".tmp.{}", std::process::id()));
    let tmp = path.with_file_name(tmp_name);
    fs::write(&tmp, content).map_err(|e| format!("write {}: {e}", tmp.display()))?;
    if let Err(e) = fs::rename(&tmp, path) {
        let _ = fs::remove_file(&tmp);
        return Err(format!("replace {}: {e}", path.display()));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicU32, Ordering};

    fn temp_home(tag: &str) -> PathBuf {
        static SEQ: AtomicU32 = AtomicU32::new(0);
        let n = SEQ.fetch_add(1, Ordering::Relaxed);
        let dir = std::env::temp_dir().join(format!("axish-mcp-{tag}-{}-{n}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn parse_mcp_clients_handles_valid_and_invalid_inputs() {
        assert_eq!(McpTarget::parse_clients("all"), Ok(McpTarget::All));
        assert_eq!(McpTarget::parse_clients("ALL"), Ok(McpTarget::All));
        assert_eq!(
            McpTarget::parse_clients("claude, codex, claude"),
            Ok(McpTarget::Clients(vec![
                McpClient::Claude,
                McpClient::Codex
            ]))
        );
        assert_eq!(
            McpTarget::parse_clients("gemini,antigravity"),
            Ok(McpTarget::Clients(vec![
                McpClient::Gemini,
                McpClient::Antigravity
            ]))
        );
        for bad in ["", "   ", "claude,", ",codex", "unknown", "claude,bogus"] {
            assert!(
                McpTarget::parse_clients(bad).is_err(),
                "expected error for '{bad}'"
            );
        }
    }

    #[test]
    fn install_all_four_clients_is_idempotent_and_updates_on_path_change() {
        let home = temp_home("all4");
        let bin1 = Path::new(r"C:\Users\dev\AppData\Local\axish\bin\axish.exe");
        let bin2 = Path::new(r"D:\tools\axish\axish.exe");

        let out1 = install_mcp_clients(&home, bin1, &McpTarget::All, false);
        assert!(!out1.has_errors(), "unexpected errors: {:?}", out1.errors);
        assert_eq!(out1.messages.len(), 4);
        assert!(out1.messages.iter().all(|m| m.contains("installed")));

        // Verify Claude JSON includes type = stdio
        let claude: Value = serde_json::from_str(
            &fs::read_to_string(McpClient::Claude.config_path(&home)).unwrap(),
        )
        .unwrap();
        assert_eq!(claude["mcpServers"]["axish"]["type"], "stdio");
        assert_eq!(
            claude["mcpServers"]["axish"]["command"],
            r"C:\Users\dev\AppData\Local\axish\bin\axish.exe"
        );
        assert_eq!(claude["mcpServers"]["axish"]["args"], json!(["--mcp"]));

        // Verify Gemini & Antigravity JSON
        for client in [McpClient::Gemini, McpClient::Antigravity] {
            let parsed: Value =
                serde_json::from_str(&fs::read_to_string(client.config_path(&home)).unwrap())
                    .unwrap();
            assert!(parsed["mcpServers"]["axish"].get("type").is_none());
            assert_eq!(
                parsed["mcpServers"]["axish"]["command"],
                r"C:\Users\dev\AppData\Local\axish\bin\axish.exe"
            );
            assert_eq!(parsed["mcpServers"]["axish"]["args"], json!(["--mcp"]));
        }

        // Verify Codex TOML
        let codex_raw = fs::read_to_string(McpClient::Codex.config_path(&home)).unwrap();
        assert!(codex_raw.contains("[mcp_servers.axish]"));
        let codex_doc: DocumentMut = codex_raw.parse().unwrap();
        assert_eq!(
            codex_doc["mcp_servers"]["axish"]["command"].as_str(),
            Some(r"C:\Users\dev\AppData\Local\axish\bin\axish.exe")
        );

        // Second run with same path is idempotent
        let out2 = install_mcp_clients(&home, bin1, &McpTarget::All, false);
        assert!(!out2.has_errors(), "unexpected errors: {:?}", out2.errors);
        assert!(out2
            .messages
            .iter()
            .all(|m| m.contains("already up to date")));

        // Re-running with new path updates in place
        let out3 = install_mcp_clients(&home, bin2, &McpTarget::All, false);
        assert!(!out3.has_errors(), "unexpected errors: {:?}", out3.errors);
        assert!(out3.messages.iter().all(|m| m.contains("updated")));

        let claude_after: Value = serde_json::from_str(
            &fs::read_to_string(McpClient::Claude.config_path(&home)).unwrap(),
        )
        .unwrap();
        assert_eq!(
            claude_after["mcpServers"]["axish"]["command"],
            r"D:\tools\axish\axish.exe"
        );

        let _ = fs::remove_dir_all(&home);
    }

    #[test]
    fn preserves_json_key_order_toml_comments_and_sibling_servers() {
        let home = temp_home("preserve");
        let bin = Path::new(r"C:\Users\dev\AppData\Local\axish\bin\axish.exe");

        // Claude JSON with custom key order and sibling MCP server
        let claude_path = McpClient::Claude.config_path(&home);
        fs::write(
            &claude_path,
            r#"{
  "zeta": true,
  "mcpServers": {
    "other": {
      "command": "other.exe",
      "args": []
    }
  },
  "alpha": 42
}
"#,
        )
        .unwrap();

        // Codex TOML with comments and sibling server
        let codex_path = McpClient::Codex.config_path(&home);
        fs::create_dir_all(codex_path.parent().unwrap()).unwrap();
        let original_toml = "\
# Top-level user comment
model = \"gpt-5\"

# Keep this sibling server comment
[mcp_servers.filesystem]
command = \"npx\"
args = [\"-y\", \"@modelcontextprotocol/server-filesystem\"]
";
        fs::write(&codex_path, original_toml).unwrap();

        let out = install_mcp_clients(
            &home,
            bin,
            &McpTarget::Clients(vec![McpClient::Claude, McpClient::Codex]),
            false,
        );
        assert!(!out.has_errors(), "unexpected errors: {:?}", out.errors);

        let claude_after = fs::read_to_string(&claude_path).unwrap();
        assert!(claude_after.find("\"zeta\"").unwrap() < claude_after.find("\"alpha\"").unwrap());
        let claude_val: Value = serde_json::from_str(&claude_after).unwrap();
        assert_eq!(claude_val["mcpServers"]["other"]["command"], "other.exe");
        assert_eq!(claude_val["mcpServers"]["axish"]["type"], "stdio");

        let codex_after = fs::read_to_string(&codex_path).unwrap();
        assert!(codex_after.contains("# Top-level user comment"));
        assert!(codex_after.contains("# Keep this sibling server comment"));
        assert!(codex_after.contains("[mcp_servers.filesystem]"));
        assert!(codex_after.contains("[mcp_servers.axish]"));

        // Uninstall removes only axish and preserves siblings & comments
        let uout = uninstall_mcp_clients(&home, &McpTarget::All, false);
        assert!(!uout.has_errors(), "unexpected errors: {:?}", uout.errors);

        let claude_uninstalled: Value =
            serde_json::from_str(&fs::read_to_string(&claude_path).unwrap()).unwrap();
        assert!(claude_uninstalled["mcpServers"].get("axish").is_none());
        assert_eq!(
            claude_uninstalled["mcpServers"]["other"]["command"],
            "other.exe"
        );

        let codex_uninstalled = fs::read_to_string(&codex_path).unwrap();
        assert!(codex_uninstalled.contains("# Top-level user comment"));
        assert!(codex_uninstalled.contains("# Keep this sibling server comment"));
        assert!(codex_uninstalled.contains("[mcp_servers.filesystem]"));
        assert!(!codex_uninstalled.contains("axish"));

        let _ = fs::remove_dir_all(&home);
    }

    #[test]
    fn uninstall_cleans_up_empty_containers_only_when_empty() {
        let home = temp_home("cleanup");
        let bin = Path::new(r"C:\Users\dev\AppData\Local\axish\bin\axish.exe");

        let iout = install_mcp_clients(&home, bin, &McpTarget::All, false);
        assert!(!iout.has_errors(), "unexpected errors: {:?}", iout.errors);
        let uout = uninstall_mcp_clients(&home, &McpTarget::All, false);
        assert!(!uout.has_errors(), "unexpected errors: {:?}", uout.errors);

        for client in [McpClient::Claude, McpClient::Gemini, McpClient::Antigravity] {
            let parsed: Value =
                serde_json::from_str(&fs::read_to_string(client.config_path(&home)).unwrap())
                    .unwrap();
            assert!(
                parsed.get("mcpServers").is_none(),
                "expected empty mcpServers removed for {:?}",
                client
            );
        }

        let codex_raw = fs::read_to_string(McpClient::Codex.config_path(&home)).unwrap();
        assert!(!codex_raw.contains("mcp_servers"));

        let _ = fs::remove_dir_all(&home);
    }

    #[test]
    fn auto_detection_distinguishes_clients_including_gemini_and_antigravity() {
        let home = temp_home("detect");
        assert!(McpTarget::Auto.resolve_for_install(&home).is_empty());

        // Only ~/.gemini/config -> Antigravity only
        fs::create_dir_all(home.join(".gemini").join("config")).unwrap();
        assert_eq!(
            McpTarget::Auto.resolve_for_install(&home),
            vec![McpClient::Antigravity]
        );

        // Adding ~/.gemini/settings.json -> both Gemini and Antigravity
        fs::write(home.join(".gemini").join("settings.json"), "{}\n").unwrap();
        assert_eq!(
            McpTarget::Auto.resolve_for_install(&home),
            vec![McpClient::Gemini, McpClient::Antigravity]
        );

        // Adding ~/.claude and ~/.codex -> all four
        fs::create_dir_all(home.join(".claude")).unwrap();
        fs::create_dir_all(home.join(".codex")).unwrap();
        assert_eq!(
            McpTarget::Auto.resolve_for_install(&home),
            McpClient::ALL.to_vec()
        );

        let _ = fs::remove_dir_all(&home);
    }

    #[test]
    fn dry_run_makes_zero_filesystem_modifications() {
        let home = temp_home("dryrun");
        let bin = Path::new(r"C:\Users\dev\AppData\Local\axish\bin\axish.exe");

        let out = install_mcp_clients(&home, bin, &McpTarget::All, true);
        assert!(!out.has_errors(), "unexpected errors: {:?}", out.errors);
        assert_eq!(out.messages.len(), 4);
        assert!(out.messages.iter().all(|m| m.starts_with("[dry-run]")));
        for client in McpClient::ALL {
            assert!(
                !client.config_path(&home).exists(),
                "dry-run created {:?}",
                client.config_path(&home)
            );
        }

        // Now install for real, then dry-run uninstall and verify files are untouched
        let real_out = install_mcp_clients(&home, bin, &McpTarget::All, false);
        assert!(!real_out.has_errors());
        let before: Vec<String> = McpClient::ALL
            .iter()
            .map(|c| fs::read_to_string(c.config_path(&home)).unwrap())
            .collect();

        let uout = uninstall_mcp_clients(&home, &McpTarget::All, true);
        assert!(!uout.has_errors(), "unexpected errors: {:?}", uout.errors);
        assert!(uout.messages.iter().all(|m| m.starts_with("[dry-run]")));

        let after: Vec<String> = McpClient::ALL
            .iter()
            .map(|c| fs::read_to_string(c.config_path(&home)).unwrap())
            .collect();
        assert_eq!(before, after);

        let _ = fs::remove_dir_all(&home);
    }

    #[test]
    fn invalid_json_or_toml_fails_fast_and_leaves_file_untouched() {
        let home = temp_home("corrupt");
        let bin = Path::new(r"C:\Users\dev\AppData\Local\axish\bin\axish.exe");

        let claude_path = McpClient::Claude.config_path(&home);
        let bad_json = "{ not valid json";
        fs::write(&claude_path, bad_json).unwrap();
        let out = install_mcp_clients(
            &home,
            bin,
            &McpTarget::Clients(vec![McpClient::Claude]),
            false,
        );
        assert!(out.messages.is_empty());
        assert_eq!(out.errors.len(), 1);
        assert!(
            out.errors[0].contains(".claude.json"),
            "error missing path: {}",
            out.errors[0]
        );
        assert_eq!(fs::read_to_string(&claude_path).unwrap(), bad_json);

        let codex_path = McpClient::Codex.config_path(&home);
        fs::create_dir_all(codex_path.parent().unwrap()).unwrap();
        let bad_toml = "[mcp_servers\nbroken = ";
        fs::write(&codex_path, bad_toml).unwrap();
        let out = install_mcp_clients(
            &home,
            bin,
            &McpTarget::Clients(vec![McpClient::Codex]),
            false,
        );
        assert!(out.messages.is_empty());
        assert_eq!(out.errors.len(), 1);
        assert!(
            out.errors[0].contains("config.toml"),
            "error missing path: {}",
            out.errors[0]
        );
        assert_eq!(fs::read_to_string(&codex_path).unwrap(), bad_toml);

        // Uninstall also records the error without overwriting corrupted files
        let uout = uninstall_mcp_clients(&home, &McpTarget::Clients(vec![McpClient::Codex]), false);
        assert!(uout.messages.is_empty());
        assert_eq!(uout.errors.len(), 1);
        assert!(
            uout.errors[0].contains("config.toml"),
            "error missing path: {}",
            uout.errors[0]
        );
        assert_eq!(fs::read_to_string(&codex_path).unwrap(), bad_toml);

        let _ = fs::remove_dir_all(&home);
    }

    #[test]
    fn multi_client_install_continues_past_corrupt_config_and_reports_both_outcomes() {
        let home = temp_home("multi-install-partial");
        let bin = Path::new(r"C:\Users\dev\AppData\Local\axish\bin\axish.exe");

        // Corrupt Codex TOML in the middle of McpClient::ALL
        let codex_path = McpClient::Codex.config_path(&home);
        fs::create_dir_all(codex_path.parent().unwrap()).unwrap();
        let bad_toml = "[mcp_servers\nbroken = ";
        fs::write(&codex_path, bad_toml).unwrap();

        let out = install_mcp_clients(&home, bin, &McpTarget::All, false);
        assert_eq!(out.messages.len(), 3, "messages: {:?}", out.messages);
        assert_eq!(out.errors.len(), 1, "errors: {:?}", out.errors);
        assert!(
            out.errors[0].contains("config.toml") && out.errors[0].contains("codex"),
            "unexpected error: {}",
            out.errors[0]
        );
        assert_eq!(fs::read_to_string(&codex_path).unwrap(), bad_toml);

        // All three healthy clients were updated on disk
        for client in [McpClient::Claude, McpClient::Gemini, McpClient::Antigravity] {
            let parsed: Value =
                serde_json::from_str(&fs::read_to_string(client.config_path(&home)).unwrap())
                    .unwrap();
            assert_eq!(
                parsed["mcpServers"]["axish"]["command"],
                r"C:\Users\dev\AppData\Local\axish\bin\axish.exe"
            );
        }

        let _ = fs::remove_dir_all(&home);
    }

    #[test]
    fn multi_client_uninstall_continues_past_corrupt_config_and_reports_both_outcomes() {
        let home = temp_home("multi-uninstall-partial");
        let bin = Path::new(r"C:\Users\dev\AppData\Local\axish\bin\axish.exe");

        let setup = install_mcp_clients(&home, bin, &McpTarget::All, false);
        assert!(!setup.has_errors());

        // Corrupt Claude JSON (first client in McpClient::ALL)
        let claude_path = McpClient::Claude.config_path(&home);
        let bad_json = "{ broken json";
        fs::write(&claude_path, bad_json).unwrap();

        let out = uninstall_mcp_clients(&home, &McpTarget::All, false);
        assert_eq!(out.messages.len(), 3, "messages: {:?}", out.messages);
        assert_eq!(out.errors.len(), 1, "errors: {:?}", out.errors);
        assert!(
            out.errors[0].contains(".claude.json") && out.errors[0].contains("claude"),
            "unexpected error: {}",
            out.errors[0]
        );
        // Corrupt file untouched
        assert_eq!(fs::read_to_string(&claude_path).unwrap(), bad_json);

        // Remaining healthy clients had axish removed
        for client in [McpClient::Gemini, McpClient::Antigravity] {
            let parsed: Value =
                serde_json::from_str(&fs::read_to_string(client.config_path(&home)).unwrap())
                    .unwrap();
            assert!(parsed.get("mcpServers").is_none());
        }
        let codex_raw = fs::read_to_string(McpClient::Codex.config_path(&home)).unwrap();
        assert!(!codex_raw.contains("axish"));

        let _ = fs::remove_dir_all(&home);
    }

    #[test]
    fn dry_run_with_corrupt_config_reports_healthy_previews_and_error_without_writes() {
        let home = temp_home("dryrun-corrupt");
        let bin = Path::new(r"C:\Users\dev\AppData\Local\axish\bin\axish.exe");

        let gemini_path = McpClient::Gemini.config_path(&home);
        fs::create_dir_all(gemini_path.parent().unwrap()).unwrap();
        let bad_json = "{ not json";
        fs::write(&gemini_path, bad_json).unwrap();

        let iout = install_mcp_clients(&home, bin, &McpTarget::All, true);
        assert_eq!(iout.messages.len(), 3, "messages: {:?}", iout.messages);
        assert!(iout.messages.iter().all(|m| m.starts_with("[dry-run]")));
        assert_eq!(iout.errors.len(), 1, "errors: {:?}", iout.errors);
        assert!(iout.errors[0].contains("settings.json"));
        assert_eq!(fs::read_to_string(&gemini_path).unwrap(), bad_json);
        for client in [McpClient::Claude, McpClient::Codex, McpClient::Antigravity] {
            assert!(!client.config_path(&home).exists());
        }

        let uout = uninstall_mcp_clients(&home, &McpTarget::All, true);
        assert_eq!(uout.messages.len(), 3, "messages: {:?}", uout.messages);
        assert!(uout.messages.iter().all(|m| m.starts_with("[dry-run]")));
        assert_eq!(uout.errors.len(), 1, "errors: {:?}", uout.errors);
        assert!(uout.errors[0].contains("settings.json"));
        assert_eq!(fs::read_to_string(&gemini_path).unwrap(), bad_json);

        let _ = fs::remove_dir_all(&home);
    }
}
