use std::fs;
use std::path::{Path, PathBuf};

use serde_json::{json, Map, Value};
use toml_edit::{Array, DocumentMut, Item, Table};

const SUPPORTED_CLIENTS_LIST: &str =
    "claude, codex, gemini, antigravity, cursor, vscode, windsurf, claude-desktop, opencode";
const SUPPORTED_CLIENTS_CSV: &str =
    "claude,codex,gemini,antigravity,cursor,vscode,windsurf,claude-desktop,opencode";

/// Root directories used to resolve MCP client configuration paths.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct McpRoots<'a> {
    pub home: &'a Path,
    pub appdata: Option<&'a Path>,
}

impl<'a> McpRoots<'a> {
    pub fn new(home: &'a Path, appdata: Option<&'a Path>) -> Self {
        Self { home, appdata }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum JsonEntryShape {
    /// `{ "command": "<bin>", "args": ["--mcp"] }` with optional `"type": "stdio"`.
    CommandArgs { include_stdio_type: bool },
    /// `{ "type": "local", "command": ["<bin>", "--mcp"], "enabled": true }`.
    OpenCodeLocal,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct JsonSchema {
    container_key: &'static str,
    shape: JsonEntryShape,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum McpClient {
    Claude,
    Codex,
    Gemini,
    Antigravity,
    Cursor,
    VsCode,
    Windsurf,
    ClaudeDesktop,
    OpenCode,
}

impl McpClient {
    pub const ALL: [McpClient; 9] = [
        McpClient::Claude,
        McpClient::Codex,
        McpClient::Gemini,
        McpClient::Antigravity,
        McpClient::Cursor,
        McpClient::VsCode,
        McpClient::Windsurf,
        McpClient::ClaudeDesktop,
        McpClient::OpenCode,
    ];

    pub fn from_name(raw: &str) -> Option<Self> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "claude" => Some(Self::Claude),
            "codex" => Some(Self::Codex),
            "gemini" => Some(Self::Gemini),
            "antigravity" => Some(Self::Antigravity),
            "cursor" => Some(Self::Cursor),
            "vscode" => Some(Self::VsCode),
            "windsurf" => Some(Self::Windsurf),
            "claude-desktop" => Some(Self::ClaudeDesktop),
            "opencode" => Some(Self::OpenCode),
            _ => None,
        }
    }

    pub fn id(self) -> &'static str {
        match self {
            Self::Claude => "claude",
            Self::Codex => "codex",
            Self::Gemini => "gemini",
            Self::Antigravity => "antigravity",
            Self::Cursor => "cursor",
            Self::VsCode => "vscode",
            Self::Windsurf => "windsurf",
            Self::ClaudeDesktop => "claude-desktop",
            Self::OpenCode => "opencode",
        }
    }

    pub fn display_name(self) -> &'static str {
        match self {
            Self::Claude => "Claude Code",
            Self::Codex => "Codex CLI",
            Self::Gemini => "Gemini CLI",
            Self::Antigravity => "Antigravity CLI",
            Self::Cursor => "Cursor",
            Self::VsCode => "VS Code",
            Self::Windsurf => "Windsurf",
            Self::ClaudeDesktop => "Claude Desktop",
            Self::OpenCode => "OpenCode",
        }
    }

    pub fn config_path(self, roots: &McpRoots<'_>) -> Result<PathBuf, String> {
        match self {
            Self::Claude => Ok(roots.home.join(".claude.json")),
            Self::Codex => Ok(roots.home.join(".codex").join("config.toml")),
            Self::Gemini => Ok(roots.home.join(".gemini").join("settings.json")),
            Self::Antigravity => Ok(roots
                .home
                .join(".gemini")
                .join("config")
                .join("mcp_config.json")),
            Self::Cursor => Ok(roots.home.join(".cursor").join("mcp.json")),
            Self::VsCode => roots
                .appdata
                .map(|a| a.join("Code").join("User").join("mcp.json"))
                .ok_or_else(|| "APPDATA not set; cannot locate config directory".to_string()),
            // Devin Desktop (the renamed Windsurf) reads `%APPDATA%\devin`; older builds read
            // `~/.codeium/windsurf`.
            Self::Windsurf => Ok(roots
                .appdata
                .map(|a| a.join("devin"))
                .filter(|dir| dir.is_dir())
                .unwrap_or_else(|| roots.home.join(".codeium").join("windsurf"))
                .join("mcp_config.json")),
            Self::ClaudeDesktop => roots
                .appdata
                .map(|a| a.join("Claude").join("claude_desktop_config.json"))
                .ok_or_else(|| "APPDATA not set; cannot locate config directory".to_string()),
            Self::OpenCode => Ok(roots
                .home
                .join(".config")
                .join("opencode")
                .join("opencode.json")),
        }
    }

    pub fn is_detected(self, roots: &McpRoots<'_>) -> bool {
        match self {
            Self::Claude => {
                roots.home.join(".claude.json").exists() || roots.home.join(".claude").is_dir()
            }
            Self::Codex => {
                roots.home.join(".codex").join("config.toml").exists()
                    || roots.home.join(".codex").is_dir()
            }
            Self::Gemini => {
                let gemini_dir = roots.home.join(".gemini");
                gemini_dir.join("settings.json").exists()
                    || is_gemini_dir_with_cli_presence(&gemini_dir)
            }
            Self::Antigravity => {
                let cfg_dir = roots.home.join(".gemini").join("config");
                cfg_dir.join("mcp_config.json").exists() || cfg_dir.is_dir()
            }
            Self::Cursor => {
                let dir = roots.home.join(".cursor");
                dir.join("mcp.json").exists() || dir.is_dir()
            }
            Self::VsCode => roots.appdata.is_some_and(|a| {
                let dir = a.join("Code").join("User");
                dir.join("mcp.json").exists() || dir.is_dir()
            }),
            Self::Windsurf => {
                roots.appdata.is_some_and(|a| a.join("devin").is_dir())
                    || roots.home.join(".codeium").join("windsurf").is_dir()
            }
            Self::ClaudeDesktop => roots.appdata.is_some_and(|a| {
                let dir = a.join("Claude");
                dir.join("claude_desktop_config.json").exists() || dir.is_dir()
            }),
            Self::OpenCode => {
                let dir = roots.home.join(".config").join("opencode");
                dir.join("opencode.json").exists() || dir.is_dir()
            }
        }
    }

    fn json_schema(self) -> Option<JsonSchema> {
        match self {
            // Cursor documents `type` as required for stdio servers.
            Self::Claude | Self::Cursor => Some(JsonSchema {
                container_key: "mcpServers",
                shape: JsonEntryShape::CommandArgs {
                    include_stdio_type: true,
                },
            }),
            Self::Gemini | Self::Antigravity | Self::Windsurf | Self::ClaudeDesktop => {
                Some(JsonSchema {
                    container_key: "mcpServers",
                    shape: JsonEntryShape::CommandArgs {
                        include_stdio_type: false,
                    },
                })
            }
            Self::VsCode => Some(JsonSchema {
                container_key: "servers",
                shape: JsonEntryShape::CommandArgs {
                    include_stdio_type: true,
                },
            }),
            Self::OpenCode => Some(JsonSchema {
                container_key: "mcp",
                shape: JsonEntryShape::OpenCodeLocal,
            }),
            Self::Codex => None,
        }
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
            return Err(format!(
                "empty client list for '--mcp=' (expected {SUPPORTED_CLIENTS_LIST}, or all)"
            ));
        }

        let mut clients = Vec::new();
        let mut saw_all = false;
        for part in trimmed.split(',') {
            let token = part.trim();
            if token.is_empty() {
                return Err(format!(
                    "empty client name in '--mcp={raw}' (expected {SUPPORTED_CLIENTS_LIST}, or all)"
                ));
            }
            if token.eq_ignore_ascii_case("all") {
                saw_all = true;
                continue;
            }
            let Some(client) = McpClient::from_name(token) else {
                return Err(format!(
                    "unknown MCP client '{token}' (expected {SUPPORTED_CLIENTS_LIST}, or all)"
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

    pub fn resolve_for_install(&self, roots: &McpRoots<'_>) -> Vec<McpClient> {
        match self {
            Self::Auto => McpClient::ALL
                .iter()
                .copied()
                .filter(|c| c.is_detected(roots))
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

/// Registers `axish --mcp` for all targeted MCP clients under `roots`.
///
/// Continues through every targeted client even when one config fails to parse or write,
/// returning all completed messages alongside any per-client errors.
pub fn install_mcp_clients(
    roots: &McpRoots<'_>,
    bin_path: &Path,
    target: &McpTarget,
    dry_run: bool,
) -> McpBatchOutcome {
    let clients = target.resolve_for_install(roots);
    if clients.is_empty() {
        let searched = match roots.appdata {
            Some(appdata) => format!("{} or {}", roots.home.display(), appdata.display()),
            None => format!("{}", roots.home.display()),
        };
        return McpBatchOutcome {
            messages: vec![format!(
                "MCP: no supported client directories detected under {searched} (use --mcp={SUPPORTED_CLIENTS_CSV} or --mcp=all)"
            )],
            errors: Vec::new(),
        };
    }

    let mut outcome = McpBatchOutcome {
        messages: Vec::with_capacity(clients.len()),
        errors: Vec::new(),
    };
    for client in clients {
        let path = match client.config_path(roots) {
            Ok(p) => p,
            Err(e) => {
                let prefix = if dry_run { "[dry-run] " } else { "" };
                outcome.errors.push(format!(
                    "{prefix}MCP ({} / {}): {e}",
                    client.display_name(),
                    client.id()
                ));
                continue;
            }
        };
        let res = match client.json_schema() {
            Some(schema) => patch_json_install(&path, bin_path, schema, dry_run),
            None => patch_toml_install(&path, bin_path, dry_run),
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

/// Removes `axish` MCP entries for targeted clients under `roots`.
///
/// Continues through every targeted client even when one config fails to parse or write,
/// returning all completed messages alongside any per-client errors.
pub fn uninstall_mcp_clients(
    roots: &McpRoots<'_>,
    target: &McpTarget,
    dry_run: bool,
) -> McpBatchOutcome {
    let clients = target.resolve_for_uninstall();
    let mut outcome = McpBatchOutcome {
        messages: Vec::with_capacity(clients.len()),
        errors: Vec::new(),
    };
    for client in clients {
        let path = match client.config_path(roots) {
            Ok(p) => p,
            Err(e) => {
                let prefix = if dry_run { "[dry-run] " } else { "" };
                outcome.errors.push(format!(
                    "{prefix}MCP ({} / {}): {e}",
                    client.display_name(),
                    client.id()
                ));
                continue;
            }
        };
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
        let res = match client.json_schema() {
            Some(schema) => patch_json_uninstall(&path, schema.container_key, dry_run),
            None => patch_toml_uninstall(&path, dry_run),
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
    match client.json_schema() {
        Some(JsonSchema {
            container_key,
            shape:
                JsonEntryShape::CommandArgs {
                    include_stdio_type: true,
                },
        }) => format!(
            "{container_key}.axish = {{\"type\": \"stdio\", \"command\": {cmd:?}, \"args\": [\"--mcp\"]}}"
        ),
        Some(JsonSchema {
            container_key,
            shape:
                JsonEntryShape::CommandArgs {
                    include_stdio_type: false,
                },
        }) => format!("{container_key}.axish = {{\"command\": {cmd:?}, \"args\": [\"--mcp\"]}}"),
        Some(JsonSchema {
            container_key,
            shape: JsonEntryShape::OpenCodeLocal,
        }) => format!(
            "{container_key}.axish = {{\"type\": \"local\", \"command\": [{cmd:?}, \"--mcp\"], \"enabled\": true}}"
        ),
        None => format!("[mcp_servers.axish] command = {cmd:?}, args = [\"--mcp\"]"),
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
    schema: JsonSchema,
    dry_run: bool,
) -> Result<PatchAction, String> {
    let mut root = read_json_object(path)?;
    let bin_str = bin_path.to_string_lossy().into_owned();
    let container_key = schema.container_key;

    let root_obj = root
        .as_object_mut()
        .ok_or_else(|| format!("{} is not a JSON object", path.display()))?;
    let servers = root_obj
        .entry(container_key)
        .or_insert_with(|| Value::Object(Map::new()))
        .as_object_mut()
        .ok_or_else(|| format!("{}: '{container_key}' is not a JSON object", path.display()))?;

    let action = match servers.get_mut("axish") {
        Some(existing) => {
            let obj = existing.as_object_mut().ok_or_else(|| {
                format!(
                    "{}: '{container_key}.axish' is not a JSON object",
                    path.display()
                )
            })?;
            let changed = match schema.shape {
                JsonEntryShape::CommandArgs { include_stdio_type } => {
                    let desired_args = json!(["--mcp"]);
                    let mut changed = false;
                    if include_stdio_type
                        && obj.get("type").and_then(Value::as_str) != Some("stdio")
                    {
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
                    changed
                }
                JsonEntryShape::OpenCodeLocal => {
                    let desired_cmd = json!([bin_str, "--mcp"]);
                    let mut changed = false;
                    if obj.get("type").and_then(Value::as_str) != Some("local") {
                        obj.insert("type".to_string(), Value::String("local".to_string()));
                        changed = true;
                    }
                    if obj.get("command") != Some(&desired_cmd) {
                        obj.insert("command".to_string(), desired_cmd);
                        changed = true;
                    }
                    if obj.get("enabled").and_then(Value::as_bool) != Some(true) {
                        obj.insert("enabled".to_string(), Value::Bool(true));
                        changed = true;
                    }
                    changed
                }
            };
            if changed {
                PatchAction::Updated
            } else {
                PatchAction::Unchanged
            }
        }
        None => {
            let mut entry = Map::new();
            match schema.shape {
                JsonEntryShape::CommandArgs { include_stdio_type } => {
                    if include_stdio_type {
                        entry.insert("type".to_string(), Value::String("stdio".to_string()));
                    }
                    entry.insert("command".to_string(), Value::String(bin_str));
                    entry.insert("args".to_string(), json!(["--mcp"]));
                }
                JsonEntryShape::OpenCodeLocal => {
                    entry.insert("type".to_string(), Value::String("local".to_string()));
                    entry.insert("command".to_string(), json!([bin_str, "--mcp"]));
                    entry.insert("enabled".to_string(), Value::Bool(true));
                }
            }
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

fn patch_json_uninstall(path: &Path, container_key: &str, dry_run: bool) -> Result<bool, String> {
    let mut root = read_json_object(path)?;
    let root_obj = root
        .as_object_mut()
        .ok_or_else(|| format!("{} is not a JSON object", path.display()))?;

    let Some(servers_val) = root_obj.get_mut(container_key) else {
        return Ok(false);
    };
    let servers = servers_val
        .as_object_mut()
        .ok_or_else(|| format!("{}: '{container_key}' is not a JSON object", path.display()))?;

    if servers.remove("axish").is_none() {
        return Ok(false);
    }
    if servers.is_empty() {
        root_obj.remove(container_key);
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

    struct TempRoots {
        base: PathBuf,
        home: PathBuf,
        appdata: PathBuf,
    }

    impl TempRoots {
        fn new(tag: &str) -> Self {
            static SEQ: AtomicU32 = AtomicU32::new(0);
            let n = SEQ.fetch_add(1, Ordering::Relaxed);
            let base =
                std::env::temp_dir().join(format!("axish-mcp-{tag}-{}-{n}", std::process::id()));
            let _ = fs::remove_dir_all(&base);
            let home = base.join("home");
            let appdata = base.join("appdata");
            fs::create_dir_all(&home).unwrap();
            fs::create_dir_all(&appdata).unwrap();
            Self {
                base,
                home,
                appdata,
            }
        }

        fn roots(&self) -> McpRoots<'_> {
            McpRoots::new(&self.home, Some(&self.appdata))
        }

        fn roots_without_appdata(&self) -> McpRoots<'_> {
            McpRoots::new(&self.home, None)
        }
    }

    impl Drop for TempRoots {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.base);
        }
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
        assert_eq!(
            McpTarget::parse_clients("cursor, vscode, windsurf, claude-desktop, OpenCode, cursor"),
            Ok(McpTarget::Clients(vec![
                McpClient::Cursor,
                McpClient::VsCode,
                McpClient::Windsurf,
                McpClient::ClaudeDesktop,
                McpClient::OpenCode,
            ]))
        );
        for bad in ["", "   ", "claude,", ",codex", "unknown", "claude,bogus"] {
            let err =
                McpTarget::parse_clients(bad).expect_err(&format!("expected error for '{bad}'"));
            for client in McpClient::ALL {
                assert!(
                    err.contains(client.id()),
                    "error for '{bad}' missing client '{}': {err}",
                    client.id()
                );
            }
        }
    }

    #[test]
    fn install_all_clients_is_idempotent_and_updates_on_path_change() {
        let tmp = TempRoots::new("all9");
        let roots = tmp.roots();
        let bin1 = Path::new(r"C:\Users\dev\AppData\Local\axish\bin\axish.exe");
        let bin2 = Path::new(r"D:\tools\axish\axish.exe");

        let out1 = install_mcp_clients(&roots, bin1, &McpTarget::All, false);
        assert!(!out1.has_errors(), "unexpected errors: {:?}", out1.errors);
        assert_eq!(out1.messages.len(), McpClient::ALL.len());
        assert!(out1.messages.iter().all(|m| m.contains("installed")));

        // Verify Claude JSON includes type = stdio under mcpServers
        let claude: Value = serde_json::from_str(
            &fs::read_to_string(McpClient::Claude.config_path(&roots).unwrap()).unwrap(),
        )
        .unwrap();
        assert_eq!(claude["mcpServers"]["axish"]["type"], "stdio");
        assert_eq!(
            claude["mcpServers"]["axish"]["command"],
            r"C:\Users\dev\AppData\Local\axish\bin\axish.exe"
        );
        assert_eq!(claude["mcpServers"]["axish"]["args"], json!(["--mcp"]));

        // Verify Gemini, Antigravity, Windsurf, and Claude Desktop JSON
        for client in [
            McpClient::Gemini,
            McpClient::Antigravity,
            McpClient::Windsurf,
            McpClient::ClaudeDesktop,
        ] {
            let parsed: Value = serde_json::from_str(
                &fs::read_to_string(client.config_path(&roots).unwrap()).unwrap(),
            )
            .unwrap();
            assert!(
                parsed["mcpServers"]["axish"].get("type").is_none(),
                "unexpected type field for {:?}",
                client
            );
            assert_eq!(
                parsed["mcpServers"]["axish"]["command"],
                r"C:\Users\dev\AppData\Local\axish\bin\axish.exe"
            );
            assert_eq!(parsed["mcpServers"]["axish"]["args"], json!(["--mcp"]));
        }

        // Verify VS Code JSON uses servers container and type = stdio
        let vscode: Value = serde_json::from_str(
            &fs::read_to_string(McpClient::VsCode.config_path(&roots).unwrap()).unwrap(),
        )
        .unwrap();
        assert_eq!(vscode["servers"]["axish"]["type"], "stdio");
        assert_eq!(
            vscode["servers"]["axish"]["command"],
            r"C:\Users\dev\AppData\Local\axish\bin\axish.exe"
        );
        assert_eq!(vscode["servers"]["axish"]["args"], json!(["--mcp"]));

        // Verify OpenCode JSON uses mcp container with local array command and enabled = true
        let opencode: Value = serde_json::from_str(
            &fs::read_to_string(McpClient::OpenCode.config_path(&roots).unwrap()).unwrap(),
        )
        .unwrap();
        assert_eq!(opencode["mcp"]["axish"]["type"], "local");
        assert_eq!(
            opencode["mcp"]["axish"]["command"],
            json!([r"C:\Users\dev\AppData\Local\axish\bin\axish.exe", "--mcp"])
        );
        assert_eq!(opencode["mcp"]["axish"]["enabled"], true);

        // Verify Codex TOML
        let codex_raw = fs::read_to_string(McpClient::Codex.config_path(&roots).unwrap()).unwrap();
        assert!(codex_raw.contains("[mcp_servers.axish]"));
        let codex_doc: DocumentMut = codex_raw.parse().unwrap();
        assert_eq!(
            codex_doc["mcp_servers"]["axish"]["command"].as_str(),
            Some(r"C:\Users\dev\AppData\Local\axish\bin\axish.exe")
        );

        // Second run with same path is idempotent
        let out2 = install_mcp_clients(&roots, bin1, &McpTarget::All, false);
        assert!(!out2.has_errors(), "unexpected errors: {:?}", out2.errors);
        assert_eq!(out2.messages.len(), McpClient::ALL.len());
        assert!(out2
            .messages
            .iter()
            .all(|m| m.contains("already up to date")));

        // Re-running with new path updates in place
        let out3 = install_mcp_clients(&roots, bin2, &McpTarget::All, false);
        assert!(!out3.has_errors(), "unexpected errors: {:?}", out3.errors);
        assert_eq!(out3.messages.len(), McpClient::ALL.len());
        assert!(out3.messages.iter().all(|m| m.contains("updated")));

        let claude_after: Value = serde_json::from_str(
            &fs::read_to_string(McpClient::Claude.config_path(&roots).unwrap()).unwrap(),
        )
        .unwrap();
        assert_eq!(
            claude_after["mcpServers"]["axish"]["command"],
            r"D:\tools\axish\axish.exe"
        );

        let vscode_after: Value = serde_json::from_str(
            &fs::read_to_string(McpClient::VsCode.config_path(&roots).unwrap()).unwrap(),
        )
        .unwrap();
        assert_eq!(
            vscode_after["servers"]["axish"]["command"],
            r"D:\tools\axish\axish.exe"
        );

        let opencode_after: Value = serde_json::from_str(
            &fs::read_to_string(McpClient::OpenCode.config_path(&roots).unwrap()).unwrap(),
        )
        .unwrap();
        assert_eq!(
            opencode_after["mcp"]["axish"]["command"],
            json!([r"D:\tools\axish\axish.exe", "--mcp"])
        );
    }

    #[test]
    fn preserves_json_key_order_toml_comments_and_sibling_servers() {
        let tmp = TempRoots::new("preserve");
        let roots = tmp.roots();
        let bin = Path::new(r"C:\Users\dev\AppData\Local\axish\bin\axish.exe");

        // Claude JSON with custom key order and sibling MCP server
        let claude_path = McpClient::Claude.config_path(&roots).unwrap();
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

        // VS Code JSON with custom key order and sibling server under "servers"
        let vscode_path = McpClient::VsCode.config_path(&roots).unwrap();
        fs::create_dir_all(vscode_path.parent().unwrap()).unwrap();
        fs::write(
            &vscode_path,
            r#"{
  "inputs": [],
  "servers": {
    "sibling": {
      "type": "stdio",
      "command": "sibling.exe",
      "args": []
    }
  }
}
"#,
        )
        .unwrap();

        // OpenCode JSON with custom key order and sibling server under "mcp"
        let opencode_path = McpClient::OpenCode.config_path(&roots).unwrap();
        fs::create_dir_all(opencode_path.parent().unwrap()).unwrap();
        fs::write(
            &opencode_path,
            r#"{
  "$schema": "https://opencode.ai/config.json",
  "mcp": {
    "docs": {
      "type": "local",
      "command": ["docs-mcp"],
      "enabled": true
    }
  },
  "theme": "dark"
}
"#,
        )
        .unwrap();

        // Codex TOML with comments and sibling server
        let codex_path = McpClient::Codex.config_path(&roots).unwrap();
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
            &roots,
            bin,
            &McpTarget::Clients(vec![
                McpClient::Claude,
                McpClient::VsCode,
                McpClient::OpenCode,
                McpClient::Codex,
            ]),
            false,
        );
        assert!(!out.has_errors(), "unexpected errors: {:?}", out.errors);

        let claude_after = fs::read_to_string(&claude_path).unwrap();
        assert!(claude_after.find("\"zeta\"").unwrap() < claude_after.find("\"alpha\"").unwrap());
        let claude_val: Value = serde_json::from_str(&claude_after).unwrap();
        assert_eq!(claude_val["mcpServers"]["other"]["command"], "other.exe");
        assert_eq!(claude_val["mcpServers"]["axish"]["type"], "stdio");

        let vscode_val: Value =
            serde_json::from_str(&fs::read_to_string(&vscode_path).unwrap()).unwrap();
        assert_eq!(vscode_val["servers"]["sibling"]["command"], "sibling.exe");
        assert_eq!(vscode_val["servers"]["axish"]["type"], "stdio");

        let opencode_after = fs::read_to_string(&opencode_path).unwrap();
        assert!(
            opencode_after.find("\"$schema\"").unwrap() < opencode_after.find("\"theme\"").unwrap()
        );
        let opencode_val: Value = serde_json::from_str(&opencode_after).unwrap();
        assert_eq!(opencode_val["mcp"]["docs"]["command"], json!(["docs-mcp"]));
        assert_eq!(opencode_val["mcp"]["axish"]["type"], "local");

        let codex_after = fs::read_to_string(&codex_path).unwrap();
        assert!(codex_after.contains("# Top-level user comment"));
        assert!(codex_after.contains("# Keep this sibling server comment"));
        assert!(codex_after.contains("[mcp_servers.filesystem]"));
        assert!(codex_after.contains("[mcp_servers.axish]"));

        // Uninstall removes only axish and preserves siblings & comments
        let uout = uninstall_mcp_clients(&roots, &McpTarget::All, false);
        assert!(!uout.has_errors(), "unexpected errors: {:?}", uout.errors);

        let claude_uninstalled: Value =
            serde_json::from_str(&fs::read_to_string(&claude_path).unwrap()).unwrap();
        assert!(claude_uninstalled["mcpServers"].get("axish").is_none());
        assert_eq!(
            claude_uninstalled["mcpServers"]["other"]["command"],
            "other.exe"
        );

        let vscode_uninstalled: Value =
            serde_json::from_str(&fs::read_to_string(&vscode_path).unwrap()).unwrap();
        assert!(vscode_uninstalled["servers"].get("axish").is_none());
        assert_eq!(
            vscode_uninstalled["servers"]["sibling"]["command"],
            "sibling.exe"
        );

        let opencode_uninstalled: Value =
            serde_json::from_str(&fs::read_to_string(&opencode_path).unwrap()).unwrap();
        assert!(opencode_uninstalled["mcp"].get("axish").is_none());
        assert_eq!(
            opencode_uninstalled["mcp"]["docs"]["command"],
            json!(["docs-mcp"])
        );

        let codex_uninstalled = fs::read_to_string(&codex_path).unwrap();
        assert!(codex_uninstalled.contains("# Top-level user comment"));
        assert!(codex_uninstalled.contains("# Keep this sibling server comment"));
        assert!(codex_uninstalled.contains("[mcp_servers.filesystem]"));
        assert!(!codex_uninstalled.contains("axish"));
    }

    #[test]
    fn uninstall_cleans_up_empty_containers_only_when_empty() {
        let tmp = TempRoots::new("cleanup");
        let roots = tmp.roots();
        let bin = Path::new(r"C:\Users\dev\AppData\Local\axish\bin\axish.exe");

        let iout = install_mcp_clients(&roots, bin, &McpTarget::All, false);
        assert!(!iout.has_errors(), "unexpected errors: {:?}", iout.errors);
        let uout = uninstall_mcp_clients(&roots, &McpTarget::All, false);
        assert!(!uout.has_errors(), "unexpected errors: {:?}", uout.errors);

        for client in McpClient::ALL {
            let path = client.config_path(&roots).unwrap();
            if let Some(schema) = client.json_schema() {
                let parsed: Value =
                    serde_json::from_str(&fs::read_to_string(&path).unwrap()).unwrap();
                assert!(
                    parsed.get(schema.container_key).is_none(),
                    "expected empty '{}' removed for {:?}",
                    schema.container_key,
                    client
                );
            } else {
                let codex_raw = fs::read_to_string(&path).unwrap();
                assert!(!codex_raw.contains("mcp_servers"));
            }
        }
    }

    #[test]
    fn auto_detection_distinguishes_clients_across_home_and_appdata() {
        let tmp = TempRoots::new("detect");
        let roots = tmp.roots();
        let bin = Path::new(r"C:\Users\dev\AppData\Local\axish\bin\axish.exe");

        assert!(McpTarget::Auto.resolve_for_install(&roots).is_empty());
        let empty_out = install_mcp_clients(&roots, bin, &McpTarget::Auto, false);
        assert!(!empty_out.has_errors());
        assert_eq!(empty_out.messages.len(), 1);
        for client in McpClient::ALL {
            assert!(
                empty_out.messages[0].contains(client.id()),
                "zero-clients message missing '{}': {}",
                client.id(),
                empty_out.messages[0]
            );
            assert!(!client.config_path(&roots).unwrap().exists());
        }

        // Only ~/.gemini/config -> Antigravity only
        fs::create_dir_all(tmp.home.join(".gemini").join("config")).unwrap();
        assert_eq!(
            McpTarget::Auto.resolve_for_install(&roots),
            vec![McpClient::Antigravity]
        );

        // Adding ~/.gemini/settings.json -> both Gemini and Antigravity
        fs::write(tmp.home.join(".gemini").join("settings.json"), "{}\n").unwrap();
        assert_eq!(
            McpTarget::Auto.resolve_for_install(&roots),
            vec![McpClient::Gemini, McpClient::Antigravity]
        );

        // Adding IDE and OpenCode directories under home and appdata
        fs::create_dir_all(tmp.home.join(".cursor")).unwrap();
        fs::create_dir_all(tmp.appdata.join("Code").join("User")).unwrap();
        fs::create_dir_all(tmp.home.join(".codeium").join("windsurf")).unwrap();
        fs::create_dir_all(tmp.appdata.join("Claude")).unwrap();
        fs::create_dir_all(tmp.home.join(".config").join("opencode")).unwrap();
        assert_eq!(
            McpTarget::Auto.resolve_for_install(&roots),
            vec![
                McpClient::Gemini,
                McpClient::Antigravity,
                McpClient::Cursor,
                McpClient::VsCode,
                McpClient::Windsurf,
                McpClient::ClaudeDesktop,
                McpClient::OpenCode,
            ]
        );

        // Auto install writes only detected clients and does not create files for undetected ones
        let partial_out = install_mcp_clients(&roots, bin, &McpTarget::Auto, false);
        assert!(!partial_out.has_errors());
        assert_eq!(partial_out.messages.len(), 7);
        assert!(!McpClient::Claude.config_path(&roots).unwrap().exists());
        assert!(!McpClient::Codex.config_path(&roots).unwrap().exists());

        // Adding ~/.claude and ~/.codex -> all nine
        fs::create_dir_all(tmp.home.join(".claude")).unwrap();
        fs::create_dir_all(tmp.home.join(".codex")).unwrap();
        assert_eq!(
            McpTarget::Auto.resolve_for_install(&roots),
            McpClient::ALL.to_vec()
        );
    }

    #[test]
    fn cursor_gets_stdio_type_and_devin_desktop_wins_over_legacy_windsurf() {
        let tmp = TempRoots::new("cursor-devin");
        let roots = tmp.roots();
        let bin = Path::new(r"C:\Users\dev\AppData\Local\axish\bin\axish.exe");
        fs::create_dir_all(tmp.home.join(".codeium").join("windsurf")).unwrap();
        fs::create_dir_all(tmp.appdata.join("devin")).unwrap();

        let out = install_mcp_clients(
            &roots,
            bin,
            &McpTarget::Clients(vec![McpClient::Cursor, McpClient::Windsurf]),
            false,
        );
        assert!(!out.has_errors(), "{:?}", out.errors);

        let cursor: Value = serde_json::from_str(
            &fs::read_to_string(tmp.home.join(".cursor").join("mcp.json")).unwrap(),
        )
        .unwrap();
        assert_eq!(cursor["mcpServers"]["axish"]["type"], "stdio");
        assert!(tmp.appdata.join("devin").join("mcp_config.json").exists());
    }

    #[test]
    fn dry_run_makes_zero_filesystem_modifications() {
        let tmp = TempRoots::new("dryrun");
        let roots = tmp.roots();
        let bin = Path::new(r"C:\Users\dev\AppData\Local\axish\bin\axish.exe");

        let out = install_mcp_clients(&roots, bin, &McpTarget::All, true);
        assert!(!out.has_errors(), "unexpected errors: {:?}", out.errors);
        assert_eq!(out.messages.len(), McpClient::ALL.len());
        assert!(out.messages.iter().all(|m| m.starts_with("[dry-run]")));
        assert!(out
            .messages
            .iter()
            .any(|m| m.contains("vscode") && m.contains("servers.axish")));
        assert!(out
            .messages
            .iter()
            .any(|m| m.contains("opencode") && m.contains("mcp.axish") && m.contains("\"local\"")));
        for client in McpClient::ALL {
            let path = client.config_path(&roots).unwrap();
            assert!(!path.exists(), "dry-run created {:?}", path);
        }

        // Now install for real, then dry-run uninstall and verify files are untouched
        let real_out = install_mcp_clients(&roots, bin, &McpTarget::All, false);
        assert!(!real_out.has_errors());
        let before: Vec<String> = McpClient::ALL
            .iter()
            .map(|c| fs::read_to_string(c.config_path(&roots).unwrap()).unwrap())
            .collect();

        let uout = uninstall_mcp_clients(&roots, &McpTarget::All, true);
        assert!(!uout.has_errors(), "unexpected errors: {:?}", uout.errors);
        assert_eq!(uout.messages.len(), McpClient::ALL.len());
        assert!(uout.messages.iter().all(|m| m.starts_with("[dry-run]")));

        let after: Vec<String> = McpClient::ALL
            .iter()
            .map(|c| fs::read_to_string(c.config_path(&roots).unwrap()).unwrap())
            .collect();
        assert_eq!(before, after);
    }

    #[test]
    fn invalid_json_or_toml_fails_fast_and_leaves_file_untouched() {
        let tmp = TempRoots::new("corrupt");
        let roots = tmp.roots();
        let bin = Path::new(r"C:\Users\dev\AppData\Local\axish\bin\axish.exe");

        let claude_path = McpClient::Claude.config_path(&roots).unwrap();
        let bad_json = "{ not valid json";
        fs::write(&claude_path, bad_json).unwrap();
        let out = install_mcp_clients(
            &roots,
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

        let codex_path = McpClient::Codex.config_path(&roots).unwrap();
        fs::create_dir_all(codex_path.parent().unwrap()).unwrap();
        let bad_toml = "[mcp_servers\nbroken = ";
        fs::write(&codex_path, bad_toml).unwrap();
        let out = install_mcp_clients(
            &roots,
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
        let uout =
            uninstall_mcp_clients(&roots, &McpTarget::Clients(vec![McpClient::Codex]), false);
        assert!(uout.messages.is_empty());
        assert_eq!(uout.errors.len(), 1);
        assert!(
            uout.errors[0].contains("config.toml"),
            "error missing path: {}",
            uout.errors[0]
        );
        assert_eq!(fs::read_to_string(&codex_path).unwrap(), bad_toml);
    }

    #[test]
    fn multi_client_install_continues_past_corrupt_config_and_reports_both_outcomes() {
        let tmp = TempRoots::new("multi-install-partial");
        let roots = tmp.roots();
        let bin = Path::new(r"C:\Users\dev\AppData\Local\axish\bin\axish.exe");

        // Corrupt Codex TOML in the middle of McpClient::ALL
        let codex_path = McpClient::Codex.config_path(&roots).unwrap();
        fs::create_dir_all(codex_path.parent().unwrap()).unwrap();
        let bad_toml = "[mcp_servers\nbroken = ";
        fs::write(&codex_path, bad_toml).unwrap();

        let out = install_mcp_clients(&roots, bin, &McpTarget::All, false);
        assert_eq!(
            out.messages.len(),
            McpClient::ALL.len() - 1,
            "messages: {:?}",
            out.messages
        );
        assert_eq!(out.errors.len(), 1, "errors: {:?}", out.errors);
        assert!(
            out.errors[0].contains("config.toml") && out.errors[0].contains("codex"),
            "unexpected error: {}",
            out.errors[0]
        );
        assert_eq!(fs::read_to_string(&codex_path).unwrap(), bad_toml);

        // All healthy JSON clients were updated on disk
        for client in McpClient::ALL
            .into_iter()
            .filter(|c| *c != McpClient::Codex)
        {
            let schema = client.json_schema().unwrap();
            let parsed: Value = serde_json::from_str(
                &fs::read_to_string(client.config_path(&roots).unwrap()).unwrap(),
            )
            .unwrap();
            assert!(
                parsed[schema.container_key].get("axish").is_some(),
                "missing axish entry for {:?}",
                client
            );
        }
    }

    #[test]
    fn multi_client_uninstall_continues_past_corrupt_config_and_reports_both_outcomes() {
        let tmp = TempRoots::new("multi-uninstall-partial");
        let roots = tmp.roots();
        let bin = Path::new(r"C:\Users\dev\AppData\Local\axish\bin\axish.exe");

        let setup = install_mcp_clients(&roots, bin, &McpTarget::All, false);
        assert!(!setup.has_errors());

        // Corrupt Claude JSON (first client in McpClient::ALL)
        let claude_path = McpClient::Claude.config_path(&roots).unwrap();
        let bad_json = "{ broken json";
        fs::write(&claude_path, bad_json).unwrap();

        let out = uninstall_mcp_clients(&roots, &McpTarget::All, false);
        assert_eq!(
            out.messages.len(),
            McpClient::ALL.len() - 1,
            "messages: {:?}",
            out.messages
        );
        assert_eq!(out.errors.len(), 1, "errors: {:?}", out.errors);
        assert!(
            out.errors[0].contains(".claude.json") && out.errors[0].contains("claude"),
            "unexpected error: {}",
            out.errors[0]
        );
        // Corrupt file untouched
        assert_eq!(fs::read_to_string(&claude_path).unwrap(), bad_json);

        // Remaining healthy clients had axish removed
        for client in McpClient::ALL
            .into_iter()
            .filter(|c| *c != McpClient::Claude)
        {
            let path = client.config_path(&roots).unwrap();
            if let Some(schema) = client.json_schema() {
                let parsed: Value =
                    serde_json::from_str(&fs::read_to_string(&path).unwrap()).unwrap();
                assert!(
                    parsed.get(schema.container_key).is_none(),
                    "expected '{}' removed for {:?}",
                    schema.container_key,
                    client
                );
            } else {
                let codex_raw = fs::read_to_string(&path).unwrap();
                assert!(!codex_raw.contains("axish"));
            }
        }
    }

    #[test]
    fn dry_run_with_corrupt_config_reports_healthy_previews_and_error_without_writes() {
        let tmp = TempRoots::new("dryrun-corrupt");
        let roots = tmp.roots();
        let bin = Path::new(r"C:\Users\dev\AppData\Local\axish\bin\axish.exe");

        let gemini_path = McpClient::Gemini.config_path(&roots).unwrap();
        fs::create_dir_all(gemini_path.parent().unwrap()).unwrap();
        let bad_json = "{ not json";
        fs::write(&gemini_path, bad_json).unwrap();

        let iout = install_mcp_clients(&roots, bin, &McpTarget::All, true);
        assert_eq!(
            iout.messages.len(),
            McpClient::ALL.len() - 1,
            "messages: {:?}",
            iout.messages
        );
        assert!(iout.messages.iter().all(|m| m.starts_with("[dry-run]")));
        assert_eq!(iout.errors.len(), 1, "errors: {:?}", iout.errors);
        assert!(iout.errors[0].contains("settings.json"));
        assert_eq!(fs::read_to_string(&gemini_path).unwrap(), bad_json);
        for client in McpClient::ALL
            .into_iter()
            .filter(|c| *c != McpClient::Gemini)
        {
            assert!(!client.config_path(&roots).unwrap().exists());
        }

        let uout = uninstall_mcp_clients(&roots, &McpTarget::All, true);
        assert_eq!(
            uout.messages.len(),
            McpClient::ALL.len() - 1,
            "messages: {:?}",
            uout.messages
        );
        assert!(uout.messages.iter().all(|m| m.starts_with("[dry-run]")));
        assert_eq!(uout.errors.len(), 1, "errors: {:?}", uout.errors);
        assert!(uout.errors[0].contains("settings.json"));
        assert_eq!(fs::read_to_string(&gemini_path).unwrap(), bad_json);
    }

    #[test]
    fn missing_appdata_reports_per_client_errors_and_processes_userprofile_targets() {
        let tmp = TempRoots::new("no-appdata");
        let roots = tmp.roots_without_appdata();
        let bin = Path::new(r"C:\Users\dev\AppData\Local\axish\bin\axish.exe");

        // Auto-detect only sees USERPROFILE clients and does not error on missing APPDATA
        fs::create_dir_all(tmp.home.join(".cursor")).unwrap();
        fs::create_dir_all(tmp.home.join(".config").join("opencode")).unwrap();
        assert_eq!(
            McpTarget::Auto.resolve_for_install(&roots),
            vec![McpClient::Cursor, McpClient::OpenCode]
        );

        // Dry-run install for All reports errors for APPDATA clients and previews USERPROFILE clients
        let dry_out = install_mcp_clients(&roots, bin, &McpTarget::All, true);
        assert_eq!(dry_out.messages.len(), McpClient::ALL.len() - 2);
        assert!(dry_out.messages.iter().all(|m| m.starts_with("[dry-run]")));
        assert_eq!(dry_out.errors.len(), 2, "errors: {:?}", dry_out.errors);
        assert!(dry_out
            .errors
            .iter()
            .all(|e| e.starts_with("[dry-run]") && e.contains("APPDATA")));

        // Real install for All installs USERPROFILE clients and reports per-client APPDATA errors
        let install_out = install_mcp_clients(&roots, bin, &McpTarget::All, false);
        assert_eq!(install_out.messages.len(), McpClient::ALL.len() - 2);
        assert_eq!(
            install_out.errors.len(),
            2,
            "errors: {:?}",
            install_out.errors
        );
        assert!(install_out
            .errors
            .iter()
            .any(|e| e.contains("vscode") && e.contains("APPDATA")));
        assert!(install_out
            .errors
            .iter()
            .any(|e| e.contains("claude-desktop") && e.contains("APPDATA")));
        assert!(McpClient::Cursor.config_path(&roots).unwrap().exists());
        assert!(McpClient::OpenCode.config_path(&roots).unwrap().exists());

        // Uninstall for All cleans USERPROFILE clients and reports per-client APPDATA errors
        let uninstall_out = uninstall_mcp_clients(&roots, &McpTarget::All, false);
        assert_eq!(uninstall_out.messages.len(), McpClient::ALL.len() - 2);
        assert_eq!(
            uninstall_out.errors.len(),
            2,
            "errors: {:?}",
            uninstall_out.errors
        );
        assert!(uninstall_out
            .errors
            .iter()
            .any(|e| e.contains("vscode") && e.contains("APPDATA")));
        assert!(uninstall_out
            .errors
            .iter()
            .any(|e| e.contains("claude-desktop") && e.contains("APPDATA")));
    }
}
