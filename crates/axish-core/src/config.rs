use std::collections::BTreeMap;
use std::fmt;
use std::fs;
use std::io;
use std::path::{Component, Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

use crate::axi::{default_data_dir, AxiPolicy};
use crate::ipc::CallerInterface;

static SAVE_SEQ: AtomicU64 = AtomicU64::new(1);

pub const DEFAULT_MAX_LINES: usize = 180;
pub const DEFAULT_HEAD_LINES: usize = 60;
pub const DEFAULT_TAIL_LINES: usize = 100;
pub const DEFAULT_MAX_BYTES: usize = 16 * 1024;
pub const DEFAULT_TIMEOUT_MS: u64 = 120_000;
pub const DEFAULT_IDLE_SECS: u64 = 30 * 60;

/// Default Windows destructive-command blocklist matching Desktop Commander's baseline.
pub const DEFAULT_BLOCKED_COMMANDS: &[&str] = &[
    "diskpart", "format", "bcdedit", "reg", "netsh", "sc", "shutdown", "takeown", "cipher",
];

/// Configuration keys that control security guardrails and cannot be mutated by MCP by default.
pub const SECURITY_KEYS: &[&str] = &[
    "blocked_commands",
    "allowed_directories",
    "allow_mcp_security_edits",
];

/// All valid runtime configuration keys.
pub const ALL_CONFIG_KEYS: &[&str] = &[
    "max_lines",
    "head_lines",
    "tail_lines",
    "max_bytes",
    "default_timeout_ms",
    "idle_secs",
    "blocked_commands",
    "allowed_directories",
    "allow_mcp_security_edits",
];

fn default_max_lines() -> usize {
    DEFAULT_MAX_LINES
}

fn default_head_lines() -> usize {
    DEFAULT_HEAD_LINES
}

fn default_tail_lines() -> usize {
    DEFAULT_TAIL_LINES
}

fn default_max_bytes() -> usize {
    DEFAULT_MAX_BYTES
}

fn default_timeout_ms() -> u64 {
    DEFAULT_TIMEOUT_MS
}

fn default_idle_secs() -> u64 {
    DEFAULT_IDLE_SECS
}

fn default_blocked_commands() -> Vec<String> {
    DEFAULT_BLOCKED_COMMANDS
        .iter()
        .map(|s| (*s).to_string())
        .collect()
}

/// Persistent daemon-managed runtime configuration stored at `%LOCALAPPDATA%\axish\config.json`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RuntimeConfig {
    #[serde(default = "default_max_lines")]
    pub max_lines: usize,
    #[serde(default = "default_head_lines")]
    pub head_lines: usize,
    #[serde(default = "default_tail_lines")]
    pub tail_lines: usize,
    #[serde(default = "default_max_bytes")]
    pub max_bytes: usize,
    #[serde(default = "default_timeout_ms")]
    pub default_timeout_ms: u64,
    #[serde(default = "default_idle_secs")]
    pub idle_secs: u64,
    #[serde(default = "default_blocked_commands")]
    pub blocked_commands: Vec<String>,
    #[serde(default)]
    pub allowed_directories: Vec<String>,
    #[serde(default)]
    pub allow_mcp_security_edits: bool,
}

impl Default for RuntimeConfig {
    fn default() -> Self {
        Self {
            max_lines: DEFAULT_MAX_LINES,
            head_lines: DEFAULT_HEAD_LINES,
            tail_lines: DEFAULT_TAIL_LINES,
            max_bytes: DEFAULT_MAX_BYTES,
            default_timeout_ms: DEFAULT_TIMEOUT_MS,
            idle_secs: DEFAULT_IDLE_SECS,
            blocked_commands: default_blocked_commands(),
            allowed_directories: Vec::new(),
            allow_mcp_security_edits: false,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ConfigError {
    PermissionDenied(String),
    Invalid(String),
    UnknownKey(String),
}

impl ConfigError {
    pub fn axi_prefix(&self) -> &'static str {
        match self {
            ConfigError::PermissionDenied(_) => "[AXI: permission_denied]",
            ConfigError::Invalid(_) | ConfigError::UnknownKey(_) => "[AXI: invalid_config]",
        }
    }

    pub fn format_axi(&self) -> String {
        format!("{} {self}", self.axi_prefix())
    }
}

impl fmt::Display for ConfigError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            ConfigError::PermissionDenied(msg)
            | ConfigError::Invalid(msg)
            | ConfigError::UnknownKey(msg) => f.write_str(msg),
        }
    }
}

impl std::error::Error for ConfigError {}

/// Live `PythonPool` health reported in daemon diagnostics.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PyPoolDiagnostics {
    pub status: String,
    pub warm_workers: usize,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}

/// Structured live diagnostics returned by `DaemonRequest::Diagnostics` and `get_config`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DaemonDiagnostics {
    pub build_id: String,
    pub config_path: String,
    /// Why the daemon is not running on `config.json`: the file cannot be loaded now, or could not
    /// be loaded at startup.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub config_error: Option<String>,
    pub pypool: PyPoolDiagnostics,
    pub active_jobs: usize,
    pub shells: BTreeMap<String, Option<String>>,
}

/// Combined response for `DaemonRequest::GetConfig` and MCP `get_config`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ConfigSnapshot {
    pub config_path: String,
    pub config: RuntimeConfig,
    pub diagnostics: DaemonDiagnostics,
}

/// Words that can stand before the program name of a command.
const SHELL_PREFIXES: &[&str] = &[
    "&", ".", "!", "{", "(", "do", "then", "else", "elif", "if", "while", "until", "time",
];

/// Removes the bodies of heredocs: they are data, not commands.
pub fn without_heredoc_bodies(command: &str) -> String {
    let mut out = Vec::new();
    let mut end_tag: Option<String> = None;
    for line in command.lines() {
        if let Some(tag) = &end_tag {
            if line.trim() == tag {
                end_tag = None;
            }
            continue;
        }
        out.push(line);
        if let Some((_, rest)) = line.split_once("<<") {
            let tag: String = rest
                .trim_start_matches('-')
                .trim_start()
                .trim_start_matches(['\'', '"', '\\'])
                .chars()
                .take_while(|c| c.is_alphanumeric() || *c == '_')
                .collect();
            end_tag = (!tag.is_empty() && !rest.starts_with('<')).then_some(tag);
        }
    }
    out.join("\n")
}

impl RuntimeConfig {
    pub fn default_path() -> PathBuf {
        default_data_dir().join("config.json")
    }

    /// Loads `config.json` from `path`, falling back to defaults if missing, malformed, or invalid.
    pub fn load(path: &Path) -> Self {
        Self::try_load(path).unwrap_or_default()
    }

    /// Like `load`, but reports why an existing `config.json` cannot be used. A missing file is
    /// not an error.
    pub fn try_load(path: &Path) -> Result<Self, String> {
        let raw = match fs::read_to_string(path) {
            Ok(raw) => raw,
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(Self::default()),
            Err(e) => return Err(e.to_string()),
        };
        let mut cfg: Self = serde_json::from_str(&raw).map_err(|e| e.to_string())?;
        cfg.normalize_lists();
        cfg.validate()?;
        Ok(cfg)
    }

    /// Loads `config.json` from `path` and applies `AXISH_TIMEOUT_MS` / `AXISH_IDLE_SECS`
    /// startup overrides when present and valid in the process environment.
    pub fn load_with_env(path: &Path) -> Self {
        let mut cfg = Self::load(path);
        cfg.apply_env_overrides(|k| std::env::var(k).ok());
        cfg
    }

    /// Applies `AXISH_TIMEOUT_MS` and `AXISH_IDLE_SECS` overrides from a lookup closure.
    pub fn apply_env_overrides<F>(&mut self, get_env: F)
    where
        F: Fn(&str) -> Option<String>,
    {
        if let Some(val) = get_env("AXISH_TIMEOUT_MS")
            .and_then(|s| s.trim().parse::<u64>().ok())
            .filter(|&n| n > 0)
        {
            self.default_timeout_ms = val;
        }
        if let Some(val) = get_env("AXISH_IDLE_SECS")
            .and_then(|s| s.trim().parse::<u64>().ok())
            .filter(|&n| n > 0)
        {
            self.idle_secs = val;
        }
    }

    /// Persists the configuration atomically via write-to-temp-file and rename.
    pub fn save(&self, path: &Path) -> io::Result<()> {
        self.validate()
            .map_err(|e| io::Error::new(io::ErrorKind::InvalidInput, e))?;
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent)?;
        }
        let seq = SAVE_SEQ.fetch_add(1, Ordering::Relaxed);
        let file_name = path
            .file_name()
            .and_then(|n| n.to_str())
            .unwrap_or("config.json");
        let tmp = path.with_file_name(format!("{file_name}.tmp.{}.{seq}", std::process::id()));
        let data = serde_json::to_vec_pretty(self)
            .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))?;
        fs::write(&tmp, data)?;
        if let Err(err) = fs::rename(&tmp, path) {
            let _ = fs::remove_file(&tmp);
            return Err(err);
        }
        Ok(())
    }

    pub fn validate(&self) -> Result<(), String> {
        if self.max_lines == 0 {
            return Err("max_lines must be greater than 0".to_string());
        }
        if self.max_bytes == 0 {
            return Err("max_bytes must be greater than 0".to_string());
        }
        let sum = self
            .head_lines
            .checked_add(self.tail_lines)
            .ok_or_else(|| "head_lines + tail_lines overflows".to_string())?;
        if sum > self.max_lines {
            return Err(format!(
                "head_lines ({}) + tail_lines ({}) must be <= max_lines ({})",
                self.head_lines, self.tail_lines, self.max_lines
            ));
        }
        if self.default_timeout_ms == 0 {
            return Err("default_timeout_ms must be greater than 0".to_string());
        }
        if self.idle_secs == 0 {
            return Err("idle_secs must be greater than 0".to_string());
        }
        Ok(())
    }

    pub fn to_axi_policy(&self) -> AxiPolicy {
        self.to_axi_policy_with_log_dir(default_data_dir().join("logs"))
    }

    pub fn to_axi_policy_with_log_dir(&self, log_dir: PathBuf) -> AxiPolicy {
        AxiPolicy {
            max_lines: self.max_lines,
            head_lines: self.head_lines,
            tail_lines: self.tail_lines,
            max_bytes: self.max_bytes,
            log_dir,
        }
    }

    pub fn is_security_key(key: &str) -> bool {
        SECURITY_KEYS.contains(&key)
    }

    pub fn get_key(&self, key: &str) -> Result<Value, ConfigError> {
        match key {
            "max_lines" => Ok(json!(self.max_lines)),
            "head_lines" => Ok(json!(self.head_lines)),
            "tail_lines" => Ok(json!(self.tail_lines)),
            "max_bytes" => Ok(json!(self.max_bytes)),
            "default_timeout_ms" => Ok(json!(self.default_timeout_ms)),
            "idle_secs" => Ok(json!(self.idle_secs)),
            "blocked_commands" => Ok(json!(self.blocked_commands)),
            "allowed_directories" => Ok(json!(self.allowed_directories)),
            "allow_mcp_security_edits" => Ok(json!(self.allow_mcp_security_edits)),
            _ => Err(ConfigError::UnknownKey(format!(
                "unknown config key '{key}'; valid keys: {}",
                ALL_CONFIG_KEYS.join(", ")
            ))),
        }
    }

    /// Parses a CLI string value for `axish config set <key> <value>` into a typed JSON value.
    pub fn parse_cli_value(key: &str, raw: &str) -> Result<Value, ConfigError> {
        match key {
            "max_lines" | "head_lines" | "tail_lines" | "max_bytes" | "default_timeout_ms"
            | "idle_secs" => {
                let n = raw.trim().parse::<u64>().map_err(|_| {
                    ConfigError::Invalid(format!(
                        "invalid value '{raw}' for '{key}': expected a positive integer"
                    ))
                })?;
                Ok(json!(n))
            }
            "allow_mcp_security_edits" => match raw.trim().to_ascii_lowercase().as_str() {
                "true" | "1" | "yes" => Ok(json!(true)),
                "false" | "0" | "no" => Ok(json!(false)),
                _ => Err(ConfigError::Invalid(format!(
                    "invalid value '{raw}' for '{key}': expected true or false"
                ))),
            },
            "blocked_commands" | "allowed_directories" => {
                let trimmed = raw.trim();
                if trimmed.is_empty() || trimmed == "[]" {
                    return Ok(json!([]));
                }
                if trimmed.starts_with('[') {
                    let parsed: Value = serde_json::from_str(trimmed).map_err(|e| {
                        ConfigError::Invalid(format!("invalid JSON array for '{key}': {e}"))
                    })?;
                    return Ok(parsed);
                }
                let items: Vec<String> = trimmed
                    .split(',')
                    .map(|s| s.trim().to_string())
                    .filter(|s| !s.is_empty())
                    .collect();
                Ok(json!(items))
            }
            _ => Err(ConfigError::UnknownKey(format!(
                "unknown config key '{key}'; valid keys: {}",
                ALL_CONFIG_KEYS.join(", ")
            ))),
        }
    }

    /// Validates caller permissions and value bounds before updating `self` in place.
    pub fn set_key(
        &mut self,
        key: &str,
        value: &Value,
        caller: CallerInterface,
    ) -> Result<(), ConfigError> {
        if !ALL_CONFIG_KEYS.contains(&key) {
            return Err(ConfigError::UnknownKey(format!(
                "unknown config key '{key}'; valid keys: {}",
                ALL_CONFIG_KEYS.join(", ")
            )));
        }

        if caller == CallerInterface::Mcp
            && Self::is_security_key(key)
            && !self.allow_mcp_security_edits
        {
            return Err(ConfigError::PermissionDenied(format!(
                "MCP cannot modify security key '{key}' while allow_mcp_security_edits is false; edit it locally with 'axish config set {key} <value>'"
            )));
        }

        let mut candidate = self.clone();
        match key {
            "max_lines" => candidate.max_lines = parse_usize_value(key, value)?,
            "head_lines" => candidate.head_lines = parse_usize_value(key, value)?,
            "tail_lines" => candidate.tail_lines = parse_usize_value(key, value)?,
            "max_bytes" => candidate.max_bytes = parse_usize_value(key, value)?,
            "default_timeout_ms" => candidate.default_timeout_ms = parse_u64_value(key, value)?,
            "idle_secs" => candidate.idle_secs = parse_u64_value(key, value)?,
            "allow_mcp_security_edits" => {
                candidate.allow_mcp_security_edits = value.as_bool().ok_or_else(|| {
                    ConfigError::Invalid(format!("'{key}' expects a boolean value"))
                })?;
            }
            "blocked_commands" => {
                candidate.blocked_commands = parse_string_list_value(key, value)?;
            }
            "allowed_directories" => {
                candidate.allowed_directories = parse_string_list_value(key, value)?;
            }
            _ => unreachable!(),
        }

        candidate.normalize_lists();
        candidate.validate().map_err(ConfigError::Invalid)?;
        *self = candidate;
        Ok(())
    }

    fn normalize_lists(&mut self) {
        let mut seen = Vec::with_capacity(self.blocked_commands.len());
        for item in &self.blocked_commands {
            let norm = normalize_command_stem(item);
            if !norm.is_empty() && !seen.contains(&norm) {
                seen.push(norm);
            }
        }
        self.blocked_commands = seen;

        let mut dirs = Vec::with_capacity(self.allowed_directories.len());
        for dir in &self.allowed_directories {
            let trimmed = dir.trim();
            if !trimmed.is_empty() && !dirs.iter().any(|d: &String| d == trimmed) {
                dirs.push(trimmed.to_string());
            }
        }
        self.allowed_directories = dirs;
    }

    /// Returns the matched blocked command name if `program` (bare name or full path) is blocked.
    pub fn find_blocked_program(&self, program: &str) -> Option<String> {
        if self.blocked_commands.is_empty() {
            return None;
        }
        let stem = normalize_command_stem(program);
        if stem.is_empty() {
            return None;
        }
        self.blocked_commands
            .iter()
            .find(|b| normalize_command_stem(b) == stem)
            .cloned()
    }

    /// Inspects a raw POSIX-lite or PowerShell command line and returns the first blocked command
    /// found in command position (including pipelines, boolean chains, subshells, and common
    /// shell wrappers such as `cmd /c`, `pwsh -Command`, `powershell -Command`, `Start-Process`).
    pub fn find_blocked_in_command_line(&self, command: &str) -> Option<String> {
        if self.blocked_commands.is_empty() {
            return None;
        }
        self.scan_command_line(&without_heredoc_bodies(command), None, 0)
    }

    /// Same as [`Self::find_blocked_in_command_line`], resolving relative script paths (such as
    /// `pwsh -File script.ps1`) against the command's working directory `cwd`.
    pub fn find_blocked_in_command_line_in(&self, command: &str, cwd: &Path) -> Option<String> {
        if self.blocked_commands.is_empty() {
            return None;
        }
        self.scan_command_line(&without_heredoc_bodies(command), Some(cwd), 0)
    }

    /// Checks a parsed simple command (`program` + `args`) after word expansion, including common
    /// wrapper invocations such as `cmd /c "..."` or `pwsh -Command "..."`.
    pub fn find_blocked_in_invocation(&self, program: &str, args: &[String]) -> Option<String> {
        if self.blocked_commands.is_empty() {
            return None;
        }
        if let Some(hit) = self.find_blocked_program(program) {
            return Some(hit);
        }
        self.check_wrapper_args(program, args, None, 0)
    }

    /// Same as [`Self::find_blocked_in_invocation`], resolving relative script paths (such as
    /// `pwsh -File script.ps1`) against the command's working directory `cwd`.
    pub fn find_blocked_in_invocation_in(
        &self,
        program: &str,
        args: &[String],
        cwd: &Path,
    ) -> Option<String> {
        if self.blocked_commands.is_empty() {
            return None;
        }
        if let Some(hit) = self.find_blocked_program(program) {
            return Some(hit);
        }
        self.check_wrapper_args(program, args, Some(cwd), 0)
    }

    fn scan_command_line(&self, command: &str, cwd: Option<&Path>, depth: usize) -> Option<String> {
        if depth > 6 {
            return None;
        }
        let segments = split_command_segments(command);
        for seg in segments {
            let tokens = tokenize_segment(&seg);
            if tokens.is_empty() {
                continue;
            }
            // Also inspect any nested command substitutions inside tokens: $(...) or `...`
            for tok in &tokens {
                for nested in extract_substitutions(tok) {
                    if let Some(hit) = self.scan_command_line(&nested, cwd, depth + 1) {
                        return Some(hit);
                    }
                }
            }

            let mut idx = 0;
            while idx < tokens.len() {
                let raw = strip_outer_quotes(&tokens[idx]);
                if is_env_assignment(raw) || SHELL_PREFIXES.contains(&raw) || raw.ends_with("()") {
                    idx += 1;
                    continue;
                }
                break;
            }
            if idx >= tokens.len() {
                continue;
            }
            let cmd_tok = strip_outer_quotes(&tokens[idx]);
            if let Some(hit) = self.find_blocked_program(cmd_tok) {
                return Some(hit);
            }
            let rest: Vec<String> = tokens[idx + 1..]
                .iter()
                .map(|t| strip_outer_quotes(t).to_string())
                .collect();
            if let Some(hit) = self.check_wrapper_args(cmd_tok, &rest, cwd, depth) {
                return Some(hit);
            }
        }
        None
    }

    fn check_wrapper_args(
        &self,
        program: &str,
        args: &[String],
        cwd: Option<&Path>,
        depth: usize,
    ) -> Option<String> {
        if self.blocked_commands.is_empty() || depth > 6 {
            return None;
        }
        let stem = normalize_command_stem(program);
        match stem.as_str() {
            "cmd" => {
                for (i, arg) in args.iter().enumerate() {
                    let bytes = arg.as_bytes();
                    if bytes.len() >= 2
                        && bytes[0] == b'/'
                        && matches!(bytes[1].to_ascii_lowercase(), b'c' | b'k' | b'r')
                    {
                        let attached = strip_outer_quotes(&arg[2..]);
                        let tail = join_inline_and_rest(attached, &args[i + 1..]);
                        return self.scan_command_line(&tail, cwd, depth + 1);
                    }
                }
                None
            }
            "pwsh" | "powershell" => {
                for (i, arg) in args.iter().enumerate() {
                    if arg == "--" {
                        break;
                    }
                    let Some((name, inline_val)) = parse_pwsh_flag(arg) else {
                        continue;
                    };
                    if is_pwsh_command_flag(&name) {
                        let first = inline_val.map(strip_outer_quotes).unwrap_or("");
                        let tail = join_inline_and_rest(first, &args[i + 1..]);
                        return self.scan_command_line(&tail, cwd, depth + 1);
                    }
                    if is_pwsh_encoded_command_flag(&name) {
                        let raw_payload = inline_val
                            .filter(|v| !v.is_empty())
                            .or_else(|| args.get(i + 1).map(|s| s.as_str()))
                            .map(strip_outer_quotes);
                        let Some(decoded) = raw_payload.and_then(decode_pwsh_encoded_command)
                        else {
                            return Some(format!("{stem} -EncodedCommand"));
                        };
                        return self.scan_command_line(&decoded, cwd, depth + 1);
                    }
                    if is_pwsh_file_flag(&name) {
                        let raw_path = inline_val
                            .filter(|v| !v.is_empty())
                            .or_else(|| args.get(i + 1).map(|s| s.as_str()))
                            .map(strip_outer_quotes);
                        let script = raw_path.and_then(|p| read_pwsh_script_file(p, cwd))?;
                        return self.scan_command_line(&script, cwd, depth + 1);
                    }
                }
                None
            }
            "axish" | "sh" | "bash" => {
                for (i, arg) in args.iter().enumerate() {
                    if arg == "--" {
                        break;
                    }
                    let low = arg.to_ascii_lowercase();
                    if let Some(val) = low.strip_prefix("--command=").map(|_| &arg[10..]) {
                        let cmd = strip_outer_quotes(val);
                        return self.scan_command_line(cmd, cwd, depth + 1);
                    }
                    let is_cmd_flag = low == "-c"
                        || low == "--command"
                        || (stem == "axish" && (low == "/c" || low == "-command"))
                        || is_posix_short_c_flag(arg);
                    if is_cmd_flag {
                        if stem == "axish" {
                            let tail = args[i + 1..].join(" ");
                            return self.scan_command_line(&tail, cwd, depth + 1);
                        }
                        if let Some(next) = args.get(i + 1) {
                            return self.scan_command_line(
                                strip_outer_quotes(next),
                                cwd,
                                depth + 1,
                            );
                        }
                        return None;
                    }
                }
                None
            }
            "start-process" | "saps" | "start" => {
                let mut i = 0;
                while i < args.len() {
                    if let Some(inline_target) = parse_start_process_filepath_flag(&args[i]) {
                        let target = inline_target
                            .filter(|v| !v.is_empty())
                            .or_else(|| args.get(i + 1).map(|s| s.as_str()));
                        if let Some(target) = target {
                            return self.find_blocked_program(target);
                        }
                        return None;
                    }
                    if args[i].starts_with('-') {
                        let has_inline_value = args[i].contains(':');
                        // Skip flag and potential value if next arg isn't a flag
                        i += 1;
                        if !has_inline_value && i < args.len() && !args[i].starts_with('-') {
                            i += 1;
                        }
                        continue;
                    }
                    return self.find_blocked_program(&args[i]);
                }
                None
            }
            _ => None,
        }
    }

    /// Validates that `cwd` falls inside at least one configured `allowed_directories` entry.
    /// When `allowed_directories` is empty, all directories are permitted.
    pub fn check_allowed_directory(&self, cwd: &Path) -> Result<(), String> {
        if self.allowed_directories.is_empty() {
            return Ok(());
        }
        let norm_cwd = normalize_dir_for_compare(cwd);
        let allowed = self.allowed_directories.iter().any(|entry| {
            let norm_entry = normalize_dir_for_compare(Path::new(entry));
            is_path_within(&norm_cwd, &norm_entry)
        });
        if allowed {
            Ok(())
        } else {
            Err(format_blocked_directory_error(cwd))
        }
    }
}

pub fn format_blocked_command_error(matched: &str) -> String {
    format!(
        "[AXI: blocked_command] '{matched}' is blocked by axish safety config. To allow it, update blocked_commands locally via: axish config set blocked_commands <list>\n"
    )
}

pub fn format_blocked_directory_error(cwd: &Path) -> String {
    format!(
        "[AXI: blocked_directory] '{}' is outside allowed_directories. To allow it, update allowed_directories locally via: axish config set allowed_directories <list>\n",
        cwd.display()
    )
}

pub fn format_config_load_error(path: &Path, err: &str) -> String {
    format!(
        "[AXI: config_load_error] {} is not in effect: {err}. Fix the file and run axish daemon stop, or discard its settings with axish config reset\n",
        path.display()
    )
}

fn parse_usize_value(key: &str, value: &Value) -> Result<usize, ConfigError> {
    let raw = parse_u64_value(key, value)?;
    usize::try_from(raw)
        .map_err(|_| ConfigError::Invalid(format!("'{key}' value {raw} is too large")))
}

fn parse_u64_value(key: &str, value: &Value) -> Result<u64, ConfigError> {
    value
        .as_u64()
        .ok_or_else(|| ConfigError::Invalid(format!("'{key}' expects a non-negative integer")))
}

fn parse_string_list_value(key: &str, value: &Value) -> Result<Vec<String>, ConfigError> {
    let arr = value
        .as_array()
        .ok_or_else(|| ConfigError::Invalid(format!("'{key}' expects an array of strings")))?;
    let mut out = Vec::with_capacity(arr.len());
    for item in arr {
        let s = item
            .as_str()
            .ok_or_else(|| ConfigError::Invalid(format!("'{key}' elements must be strings")))?;
        out.push(s.to_string());
    }
    Ok(out)
}

/// Normalizes a command token (which may include a Windows or POSIX path and executable suffix)
/// into its lowercase executable stem.
pub fn normalize_command_stem(raw: &str) -> String {
    let trimmed = raw.trim().trim_matches('"').trim_matches('\'');
    if trimmed.is_empty() {
        return String::new();
    }
    // Extract basename across both Windows and POSIX path separators.
    let base = trimmed
        .rsplit(['\\', '/'])
        .next()
        .unwrap_or(trimmed)
        .to_ascii_lowercase();
    for ext in [".exe", ".cmd", ".bat", ".com", ".ps1"] {
        if let Some(stem) = base.strip_suffix(ext) {
            return stem.to_string();
        }
    }
    base
}

fn strip_outer_quotes(s: &str) -> &str {
    let bytes = s.as_bytes();
    if bytes.len() >= 2
        && ((bytes[0] == b'"' && bytes[bytes.len() - 1] == b'"')
            || (bytes[0] == b'\'' && bytes[bytes.len() - 1] == b'\''))
    {
        &s[1..s.len() - 1]
    } else {
        s
    }
}

fn join_inline_and_rest(inline: &str, rest: &[String]) -> String {
    if inline.is_empty() {
        rest.join(" ")
    } else if rest.is_empty() {
        inline.to_string()
    } else {
        format!("{inline} {}", rest.join(" "))
    }
}

/// Parses a PowerShell CLI flag accepting `-` or `/` prefixes and optional `:value` suffixes.
fn parse_pwsh_flag(arg: &str) -> Option<(String, Option<&str>)> {
    let rest = arg.strip_prefix('-').or_else(|| arg.strip_prefix('/'))?;
    if rest.is_empty() || rest.starts_with('-') || rest.starts_with('/') {
        return None;
    }
    if let Some((name, val)) = rest.split_once(':') {
        if name.is_empty() {
            return None;
        }
        Some((name.to_ascii_lowercase(), Some(val)))
    } else {
        Some((rest.to_ascii_lowercase(), None))
    }
}

fn is_pwsh_command_flag(name: &str) -> bool {
    (!name.is_empty() && "command".starts_with(name))
        || name == "cwa"
        || (name.len() >= 8 && "commandwithargs".starts_with(name))
}

fn is_pwsh_encoded_command_flag(name: &str) -> bool {
    name == "e" || name == "ec" || (name.len() >= 2 && "encodedcommand".starts_with(name))
}

fn is_pwsh_file_flag(name: &str) -> bool {
    !name.is_empty() && "file".starts_with(name)
}

/// Matches POSIX short flags ending in lowercase `c` (e.g., `-c`, `-lc`, `-xc`).
fn is_posix_short_c_flag(arg: &str) -> bool {
    let Some(rest) = arg.strip_prefix('-') else {
        return false;
    };
    !rest.is_empty()
        && !rest.starts_with('-')
        && rest.ends_with('c')
        && rest.bytes().all(|b| b.is_ascii_alphabetic())
}

/// Matches `Start-Process` `-FilePath` parameter prefixes (`-f`..`-filepath`) with optional `:target`.
fn parse_start_process_filepath_flag(arg: &str) -> Option<Option<&str>> {
    let rest = arg.strip_prefix('-')?;
    if rest.is_empty() || rest.starts_with('-') {
        return None;
    }
    let (name, val) = match rest.split_once(':') {
        Some((n, v)) => (n, Some(v)),
        None => (rest, None),
    };
    let low = name.to_ascii_lowercase();
    if !low.is_empty() && "filepath".starts_with(&low) {
        Some(val)
    } else {
        None
    }
}

/// Decodes a PowerShell `-EncodedCommand` payload (Base64-encoded UTF-16LE).
fn decode_pwsh_encoded_command(encoded: &str) -> Option<String> {
    let bytes = decode_base64(encoded)?;
    let (pairs, rem) = bytes.as_chunks::<2>();
    if pairs.is_empty() || !rem.is_empty() {
        return None;
    }
    let units: Vec<u16> = pairs.iter().map(|&pair| u16::from_le_bytes(pair)).collect();
    let decoded = String::from_utf16(&units).ok()?;
    Some(
        decoded
            .strip_prefix('\u{FEFF}')
            .unwrap_or(&decoded)
            .to_string(),
    )
}

/// Standard Base64 decoder accepting ASCII whitespace and optional trailing `=` padding.
fn decode_base64(input: &str) -> Option<Vec<u8>> {
    let clean: Vec<u8> = input.bytes().filter(|b| !b.is_ascii_whitespace()).collect();
    if clean.is_empty() {
        return None;
    }

    let pad = clean.iter().rev().take_while(|&&b| b == b'=').count();
    if pad > 2 || (pad > 0 && !clean.len().is_multiple_of(4)) {
        return None;
    }
    let data = &clean[..clean.len() - pad];
    if data.is_empty() || data.len() % 4 == 1 {
        return None;
    }

    let mut out = Vec::with_capacity((data.len() * 3) / 4);
    let mut vals = Vec::with_capacity(data.len());
    for &b in data {
        let v = match b {
            b'A'..=b'Z' => b - b'A',
            b'a'..=b'z' => b - b'a' + 26,
            b'0'..=b'9' => b - b'0' + 52,
            b'+' => 62,
            b'/' => 63,
            _ => return None,
        };
        vals.push(v);
    }

    let (chunks, rem) = vals.as_chunks::<4>();
    for c in chunks {
        out.push((c[0] << 2) | (c[1] >> 4));
        out.push((c[1] << 4) | (c[2] >> 2));
        out.push((c[2] << 6) | c[3]);
    }
    match rem.len() {
        0 => {}
        2 => {
            out.push((rem[0] << 2) | (rem[1] >> 4));
        }
        3 => {
            out.push((rem[0] << 2) | (rem[1] >> 4));
            out.push((rem[1] << 4) | (rem[2] >> 2));
        }
        _ => return None,
    }
    Some(out)
}

/// Reads a bounded regular PowerShell script file (UTF-8, UTF-16 with BOM, or ANSI) for static
/// scanning, resolving relative paths strictly against `cwd` (never the process working directory).
fn read_pwsh_script_file(path: &str, cwd: Option<&Path>) -> Option<String> {
    if path.is_empty() || path == "-" {
        return None;
    }
    let candidate = Path::new(path);
    let resolved = if candidate.is_absolute() {
        candidate.to_path_buf()
    } else {
        cwd?.join(candidate)
    };
    let meta = fs::metadata(&resolved).ok()?;
    if !meta.is_file() || meta.len() > 1024 * 1024 {
        return None;
    }
    let bytes = fs::read(&resolved).ok()?;
    if let Some(rest) = bytes.strip_prefix(&[0xFF, 0xFE]) {
        let (pairs, rem) = rest.as_chunks::<2>();
        if !rem.is_empty() {
            return None;
        }
        let units: Vec<u16> = pairs.iter().map(|&pair| u16::from_le_bytes(pair)).collect();
        return String::from_utf16(&units).ok();
    }
    if let Some(rest) = bytes.strip_prefix(&[0xFE, 0xFF]) {
        let (pairs, rem) = rest.as_chunks::<2>();
        if !rem.is_empty() {
            return None;
        }
        let units: Vec<u16> = pairs.iter().map(|&pair| u16::from_be_bytes(pair)).collect();
        return String::from_utf16(&units).ok();
    }
    let text = String::from_utf8_lossy(&bytes);
    Some(text.strip_prefix('\u{FEFF}').unwrap_or(&text).to_string())
}

fn is_env_assignment(token: &str) -> bool {
    let Some((name, _)) = token.split_once('=') else {
        return false;
    };
    let mut chars = name.chars();
    let Some(first) = chars.next() else {
        return false;
    };
    (first.is_ascii_alphabetic() || first == '_')
        && chars.all(|c| c.is_ascii_alphanumeric() || c == '_')
}

/// Splits a shell/PowerShell line into command segments on unquoted separators:
/// `;`, `|`, `&&`, `||`, `\n`, `\r`, `(`, `)`, `{`, `}`.
/// Note: a standalone `&` at the start of a segment (PowerShell call operator `& "cmd"`) is kept
/// inside the segment so the caller skips `&` and inspects the target command.
fn split_command_segments(input: &str) -> Vec<String> {
    let mut segments = Vec::new();
    let mut cur = String::new();
    let mut in_single = false;
    let mut in_double = false;
    let chars: Vec<char> = input.chars().collect();
    let mut i = 0;

    while i < chars.len() {
        let c = chars[i];
        if in_single {
            cur.push(c);
            if c == '\'' {
                in_single = false;
            }
            i += 1;
            continue;
        }
        if in_double {
            cur.push(c);
            if c == '\\' && i + 1 < chars.len() {
                i += 1;
                cur.push(chars[i]);
            } else if c == '"' {
                in_double = false;
            }
            i += 1;
            continue;
        }

        match c {
            '\'' => {
                in_single = true;
                cur.push(c);
                i += 1;
            }
            '"' => {
                in_double = true;
                cur.push(c);
                i += 1;
            }
            ';' | '\n' | '\r' | '(' | ')' | '{' | '}' => {
                if !cur.trim().is_empty() {
                    segments.push(std::mem::take(&mut cur));
                } else {
                    cur.clear();
                }
                i += 1;
            }
            '|' => {
                if !cur.trim().is_empty() {
                    segments.push(std::mem::take(&mut cur));
                } else {
                    cur.clear();
                }
                if i + 1 < chars.len() && chars[i + 1] == '|' {
                    i += 2;
                } else {
                    i += 1;
                }
            }
            '&' => {
                if i + 1 < chars.len() && chars[i + 1] == '&' {
                    if !cur.trim().is_empty() {
                        segments.push(std::mem::take(&mut cur));
                    } else {
                        cur.clear();
                    }
                    i += 2;
                } else if cur.trim().is_empty() {
                    // PowerShell call operator at start of segment: `& diskpart`
                    cur.push(c);
                    i += 1;
                } else {
                    // Background separator `cmd1 & cmd2`
                    segments.push(std::mem::take(&mut cur));
                    i += 1;
                }
            }
            _ => {
                cur.push(c);
                i += 1;
            }
        }
    }

    if !cur.trim().is_empty() {
        segments.push(cur);
    }
    segments
}

/// Splits one command segment into whitespace-separated tokens while preserving quoted strings.
fn tokenize_segment(seg: &str) -> Vec<String> {
    let mut tokens = Vec::new();
    let mut cur = String::new();
    let mut in_single = false;
    let mut in_double = false;
    let chars: Vec<char> = seg.chars().collect();
    let mut i = 0;

    while i < chars.len() {
        let c = chars[i];
        if in_single {
            cur.push(c);
            if c == '\'' {
                in_single = false;
            }
            i += 1;
            continue;
        }
        if in_double {
            cur.push(c);
            if c == '\\' && i + 1 < chars.len() {
                i += 1;
                cur.push(chars[i]);
            } else if c == '"' {
                in_double = false;
            }
            i += 1;
            continue;
        }

        match c {
            '\'' => {
                in_single = true;
                cur.push(c);
                i += 1;
            }
            '"' => {
                in_double = true;
                cur.push(c);
                i += 1;
            }
            c if c.is_whitespace() => {
                if !cur.is_empty() {
                    tokens.push(std::mem::take(&mut cur));
                }
                i += 1;
            }
            _ => {
                cur.push(c);
                i += 1;
            }
        }
    }
    if !cur.is_empty() {
        tokens.push(cur);
    }
    tokens
}

/// Extracts `$(...)` and `` `...` `` command substitution bodies from a token (respecting single quotes).
fn extract_substitutions(tok: &str) -> Vec<String> {
    let trimmed = tok.trim();
    if trimmed.starts_with('\'') && trimmed.ends_with('\'') && trimmed.len() >= 2 {
        return Vec::new();
    }
    let mut out = Vec::new();
    let chars: Vec<char> = trimmed.chars().collect();
    let mut i = 0;
    while i < chars.len() {
        if chars[i] == '$' && i + 1 < chars.len() && chars[i + 1] == '(' {
            let start = i + 2;
            let mut depth = 1usize;
            let mut j = start;
            while j < chars.len() && depth > 0 {
                if chars[j] == '(' {
                    depth += 1;
                } else if chars[j] == ')' {
                    depth -= 1;
                }
                j += 1;
            }
            if depth == 0 && j > start {
                let inner: String = chars[start..j - 1].iter().collect();
                if !inner.trim().is_empty() {
                    out.push(inner);
                }
            }
            i = j;
        } else if chars[i] == '`' {
            let start = i + 1;
            let mut j = start;
            while j < chars.len() && chars[j] != '`' {
                j += 1;
            }
            if j < chars.len() && j > start {
                let inner: String = chars[start..j].iter().collect();
                if !inner.trim().is_empty() {
                    out.push(inner);
                }
                i = j + 1;
            } else {
                i += 1;
            }
        } else {
            i += 1;
        }
    }
    out
}

fn normalize_dir_for_compare(path: &Path) -> Vec<String> {
    let resolved = fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf());
    let s = resolved.to_string_lossy();
    let stripped = s
        .strip_prefix(r"\\?\")
        .filter(|rest| !rest.starts_with("UNC\\"))
        .unwrap_or(&s);
    let unified = stripped.replace('\\', "/");
    let mut parts = Vec::new();
    for comp in Path::new(&unified).components() {
        match comp {
            Component::Prefix(p) => {
                parts.push(p.as_os_str().to_string_lossy().to_ascii_lowercase());
            }
            Component::RootDir => parts.push("/".to_string()),
            Component::CurDir => {}
            Component::ParentDir => {
                if parts.last().is_some_and(|p| p != "/") {
                    parts.pop();
                }
            }
            Component::Normal(c) => {
                let s = c.to_string_lossy();
                if cfg!(windows) {
                    parts.push(s.to_ascii_lowercase());
                } else {
                    parts.push(s.into_owned());
                }
            }
        }
    }
    parts
}

fn is_path_within(candidate: &[String], allowed: &[String]) -> bool {
    if allowed.is_empty() || candidate.len() < allowed.len() {
        return false;
    }
    candidate[..allowed.len()] == allowed[..]
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn default_config_includes_windows_blocklist_and_validates() {
        let cfg = RuntimeConfig::default();
        assert_eq!(cfg.max_lines, 180);
        assert_eq!(cfg.head_lines, 60);
        assert_eq!(cfg.tail_lines, 100);
        assert_eq!(cfg.max_bytes, 16 * 1024);
        assert_eq!(cfg.default_timeout_ms, 120_000);
        assert_eq!(cfg.idle_secs, 1800);
        assert!(!cfg.allow_mcp_security_edits);
        assert!(cfg.allowed_directories.is_empty());
        for cmd in DEFAULT_BLOCKED_COMMANDS {
            assert!(
                cfg.blocked_commands.contains(&(*cmd).to_string()),
                "missing default blocked command: {cmd}"
            );
        }
        assert!(cfg.validate().is_ok());
    }

    #[test]
    fn atomic_save_and_load_round_trip() {
        let dir = std::env::temp_dir().join(format!("axish-cfg-test-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        let path = dir.join("config.json");

        let cfg = RuntimeConfig {
            max_lines: 400,
            max_bytes: 32 * 1024,
            default_timeout_ms: 60_000,
            ..Default::default()
        };
        cfg.save(&path).unwrap();

        let loaded = RuntimeConfig::load(&path);
        assert_eq!(loaded, cfg);

        // No leftover temp files in directory
        let entries: Vec<_> = fs::read_dir(&dir)
            .unwrap()
            .flatten()
            .map(|e| e.file_name().to_string_lossy().into_owned())
            .collect();
        assert_eq!(entries, vec!["config.json".to_string()]);

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn try_load_reports_unusable_files_while_load_falls_back_to_defaults() {
        let dir = std::env::temp_dir().join(format!("axish-cfg-load-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let path = dir.join("config.json");

        assert_eq!(
            RuntimeConfig::try_load(&path),
            Ok(RuntimeConfig::default()),
            "a missing file is not an error"
        );
        for (body, reason) in [
            ("{ not json", "line 1"),
            (r#"{"max_lines": 0}"#, "max_lines"),
        ] {
            fs::write(&path, body).unwrap();
            let err = RuntimeConfig::try_load(&path).unwrap_err();
            assert!(err.contains(reason), "{body}: {err}");
            assert_eq!(RuntimeConfig::load(&path), RuntimeConfig::default());
        }

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn env_overrides_apply_timeout_and_idle_secs() {
        let mut cfg = RuntimeConfig::default();
        cfg.apply_env_overrides(|k| match k {
            "AXISH_TIMEOUT_MS" => Some("45000".to_string()),
            "AXISH_IDLE_SECS" => Some("900".to_string()),
            _ => None,
        });
        assert_eq!(cfg.default_timeout_ms, 45_000);
        assert_eq!(cfg.idle_secs, 900);

        // Invalid / zero env vars are ignored
        cfg.apply_env_overrides(|k| match k {
            "AXISH_TIMEOUT_MS" => Some("0".to_string()),
            "AXISH_IDLE_SECS" => Some("not-a-number".to_string()),
            _ => None,
        });
        assert_eq!(cfg.default_timeout_ms, 45_000);
        assert_eq!(cfg.idle_secs, 900);
    }

    #[test]
    fn validation_rejects_invalid_numeric_bounds() {
        let mut cfg = RuntimeConfig::default();
        assert!(matches!(
            cfg.set_key("max_lines", &json!(0), CallerInterface::Cli),
            Err(ConfigError::Invalid(_))
        ));
        assert!(matches!(
            cfg.set_key("max_bytes", &json!(0), CallerInterface::Cli),
            Err(ConfigError::Invalid(_))
        ));
        // Default head_lines (60) + tail_lines (100) = 160 > 120
        assert!(matches!(
            cfg.set_key("max_lines", &json!(120), CallerInterface::Cli),
            Err(ConfigError::Invalid(_))
        ));
        assert!(matches!(
            cfg.set_key("default_timeout_ms", &json!(0), CallerInterface::Cli),
            Err(ConfigError::Invalid(_))
        ));
        assert!(matches!(
            cfg.set_key("idle_secs", &json!(0), CallerInterface::Cli),
            Err(ConfigError::Invalid(_))
        ));
        // Original config remains intact after failed mutations
        assert_eq!(cfg, RuntimeConfig::default());
    }

    #[test]
    fn mcp_cannot_edit_security_keys_unless_explicitly_enabled() {
        let mut cfg = RuntimeConfig::default();
        for key in SECURITY_KEYS {
            let val = if *key == "allow_mcp_security_edits" {
                json!(true)
            } else {
                json!([])
            };
            let err = cfg.set_key(key, &val, CallerInterface::Mcp).unwrap_err();
            assert!(
                matches!(err, ConfigError::PermissionDenied(_)),
                "expected PermissionDenied for {key}, got {err:?}"
            );
        }

        // Non-security keys succeed over MCP
        cfg.set_key("max_lines", &json!(300), CallerInterface::Mcp)
            .unwrap();
        assert_eq!(cfg.max_lines, 300);

        // CLI can edit security keys
        cfg.set_key(
            "blocked_commands",
            &json!(["diskpart"]),
            CallerInterface::Cli,
        )
        .unwrap();
        assert_eq!(cfg.blocked_commands, vec!["diskpart"]);

        // Once locally enabled, MCP can edit security keys
        cfg.set_key(
            "allow_mcp_security_edits",
            &json!(true),
            CallerInterface::Cli,
        )
        .unwrap();
        cfg.set_key(
            "blocked_commands",
            &json!(["diskpart", "format"]),
            CallerInterface::Mcp,
        )
        .unwrap();
        assert_eq!(cfg.blocked_commands, vec!["diskpart", "format"]);
    }

    #[test]
    fn blocklist_matches_direct_paths_pipelines_and_pwsh_wrappers_without_false_positives() {
        let cfg = RuntimeConfig::default();

        // Direct, case-insensitive, paths, extensions
        assert_eq!(
            cfg.find_blocked_in_command_line("diskpart"),
            Some("diskpart".into())
        );
        assert_eq!(
            cfg.find_blocked_in_command_line(r"C:\Windows\System32\REG.EXE delete HKCU\Foo"),
            Some("reg".into())
        );
        assert_eq!(
            cfg.find_blocked_in_command_line("echo ok && shutdown /s /t 0"),
            Some("shutdown".into())
        );
        assert_eq!(
            cfg.find_blocked_in_command_line("echo hi | format C:"),
            Some("format".into())
        );
        assert_eq!(
            cfg.find_blocked_in_command_line("Get-Process | ForEach-Object { sc stop wuauserv }"),
            Some("sc".into())
        );
        assert_eq!(
            cfg.find_blocked_in_command_line(r#"& "C:\Windows\System32\bcdedit.exe" /enum"#),
            Some("bcdedit".into())
        );
        assert_eq!(
            cfg.find_blocked_in_command_line(
                r#"cmd /c "netsh advfirewall set allprofiles state off""#
            ),
            Some("netsh".into())
        );
        assert_eq!(
            cfg.find_blocked_in_command_line(r#"powershell -Command "takeown /f C:\Windows""#),
            Some("takeown".into())
        );
        assert_eq!(
            cfg.find_blocked_in_command_line("Start-Process -FilePath cipher.exe"),
            Some("cipher".into())
        );
        assert_eq!(
            cfg.find_blocked_in_command_line("echo $(reg query HKLM)"),
            Some("reg".into())
        );

        // Non-blocked commands and arguments mentioning blocked names must pass
        assert_eq!(cfg.find_blocked_in_command_line("echo diskpart"), None);
        assert_eq!(
            cfg.find_blocked_in_command_line("git log --format=%H"),
            None
        );
        assert_eq!(cfg.find_blocked_in_command_line("rg shutdown src/"), None);
        assert_eq!(
            cfg.find_blocked_in_command_line("scp file.txt host:/tmp"),
            None
        );
        assert_eq!(cfg.find_blocked_in_command_line("echo 'reg delete'"), None);
    }

    fn encode_pwsh_utf16le_base64(script: &str) -> String {
        const TABLE: &[u8; 64] =
            b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
        let mut bytes = Vec::with_capacity(script.len() * 2);
        for unit in script.encode_utf16() {
            bytes.extend_from_slice(&unit.to_le_bytes());
        }
        let mut out = String::with_capacity(bytes.len().div_ceil(3) * 4);
        let (chunks, rem) = bytes.as_chunks::<3>();
        for c in chunks {
            out.push(TABLE[(c[0] >> 2) as usize] as char);
            out.push(TABLE[(((c[0] & 0x03) << 4) | (c[1] >> 4)) as usize] as char);
            out.push(TABLE[(((c[1] & 0x0F) << 2) | (c[2] >> 6)) as usize] as char);
            out.push(TABLE[(c[2] & 0x3F) as usize] as char);
        }
        match rem.len() {
            1 => {
                out.push(TABLE[(rem[0] >> 2) as usize] as char);
                out.push(TABLE[((rem[0] & 0x03) << 4) as usize] as char);
                out.push_str("==");
            }
            2 => {
                out.push(TABLE[(rem[0] >> 2) as usize] as char);
                out.push(TABLE[(((rem[0] & 0x03) << 4) | (rem[1] >> 4)) as usize] as char);
                out.push(TABLE[((rem[1] & 0x0F) << 2) as usize] as char);
                out.push('=');
            }
            _ => {}
        }
        out
    }

    #[test]
    fn blocklist_hardens_shell_wrapper_flags_and_encoded_commands() {
        let cfg = RuntimeConfig::default();

        // cmd attached and alternate switches (/c, /k, /r)
        assert_eq!(
            cfg.find_blocked_in_command_line(r#"cmd /c"reg /?""#),
            Some("reg".into())
        );
        assert_eq!(
            cfg.find_blocked_in_command_line("cmd /creg /?"),
            Some("reg".into())
        );
        assert_eq!(
            cfg.find_blocked_in_command_line(r#"cmd /d /s /k"netsh advfirewall show all""#),
            Some("netsh".into())
        );
        assert_eq!(
            cfg.find_blocked_in_command_line(r#"cmd /r "format C:""#),
            Some("format".into())
        );
        assert_eq!(
            cfg.find_blocked_in_command_line(r#"cmd /c"echo hello""#),
            None
        );

        // PowerShell abbreviated, slash-prefixed, and colon-delimited -Command
        assert_eq!(
            cfg.find_blocked_in_command_line(r#"pwsh -Comm "reg /?""#),
            Some("reg".into())
        );
        assert_eq!(
            cfg.find_blocked_in_command_line(r#"pwsh -NoProfile -co "reg query HKLM""#),
            Some("reg".into())
        );
        assert_eq!(
            cfg.find_blocked_in_command_line("powershell /command:reg"),
            Some("reg".into())
        );
        assert_eq!(
            cfg.find_blocked_in_command_line(r#"pwsh /c:"takeown /f C:\Windows""#),
            Some("takeown".into())
        );
        assert_eq!(
            cfg.find_blocked_in_command_line(
                r#"pwsh -ExecutionPolicy Bypass -Command "Write-Output ok""#
            ),
            None
        );

        // PowerShell -EncodedCommand (standard, unpadded, BOM-prefixed, benign, and fail-closed)
        let reg_b64 = encode_pwsh_utf16le_base64("reg /?");
        assert_eq!(
            cfg.find_blocked_in_command_line(&format!("pwsh -ec {reg_b64}")),
            Some("reg".into())
        );
        assert_eq!(
            cfg.find_blocked_in_command_line(&format!("powershell /EncodedCommand:{reg_b64}")),
            Some("reg".into())
        );
        assert_eq!(
            cfg.find_blocked_in_command_line(&format!("pwsh -e {}", reg_b64.trim_end_matches('='))),
            Some("reg".into())
        );
        let bom_reg_b64 = encode_pwsh_utf16le_base64("\u{FEFF}reg /?");
        assert_eq!(
            cfg.find_blocked_in_command_line(&format!("pwsh -enc {bom_reg_b64}")),
            Some("reg".into())
        );
        let benign_b64 = encode_pwsh_utf16le_base64("Write-Output 'hello world'");
        assert_eq!(
            cfg.find_blocked_in_command_line(&format!("pwsh -ec {benign_b64}")),
            None
        );

        // Fail closed on undecodable / malformed / odd-byte / invalid surrogate -EncodedCommand
        assert!(cfg
            .find_blocked_in_command_line("pwsh -ec !!!not-base64!!!")
            .is_some());
        assert!(cfg.find_blocked_in_command_line("pwsh -ec").is_some());
        // Single byte ("A" -> "QQ==" -> [0x41], odd byte length for UTF-16LE)
        assert!(cfg.find_blocked_in_command_line("pwsh -ec QQ==").is_some());
        // Unpaired UTF-16 high surrogate 0xD800 (LE bytes [0x00, 0xD8] -> "ANg=")
        assert!(cfg.find_blocked_in_command_line("pwsh -ec ANg=").is_some());

        // PowerShell -File: scans readable script files resolved against command cwd without
        // blocking normal relative invocations or not-yet-resolved paths
        let dir = std::env::temp_dir().join(format!("axish-ps1-test-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let safe_ps1 = dir.join("safe.ps1");
        let evil_ps1 = dir.join("evil.ps1");
        let ansi_ps1 = dir.join("ansi.ps1");
        let missing_ps1 = dir.join("missing.ps1");
        fs::write(&safe_ps1, "Write-Output 'ok'\n").unwrap();
        fs::write(&evil_ps1, "reg query HKLM\n").unwrap();
        fs::write(
            &ansi_ps1,
            b"# coment\xe1rio em Windows-1252\nWrite-Output 'ok'\n",
        )
        .unwrap();

        // Absolute paths work with or without cwd
        assert_eq!(
            cfg.find_blocked_in_command_line(&format!(r#"pwsh -File "{}""#, safe_ps1.display())),
            None
        );
        assert_eq!(
            cfg.find_blocked_in_command_line(&format!(r#"pwsh -f:"{}""#, evil_ps1.display())),
            Some("reg".into())
        );
        // Relative paths resolve against the command's cwd
        assert_eq!(
            cfg.find_blocked_in_command_line_in("pwsh -File safe.ps1", &dir),
            None
        );
        assert_eq!(
            cfg.find_blocked_in_command_line_in("pwsh -File ansi.ps1", &dir),
            None
        );
        assert_eq!(
            cfg.find_blocked_in_command_line_in("pwsh -File evil.ps1", &dir),
            Some("reg".into())
        );
        assert_eq!(
            cfg.find_blocked_in_invocation_in("pwsh", &["-File".into(), "evil.ps1".into()], &dir),
            Some("reg".into())
        );
        assert_eq!(
            cfg.find_blocked_in_invocation_in(
                "pwsh",
                &[
                    "-File".into(),
                    "safe.ps1".into(),
                    "-Command".into(),
                    "reg".into()
                ],
                &dir
            ),
            None
        );
        // Without cwd (or when the file does not exist at pre-scan time, e.g. after `cd`), do not
        // falsely block normal invocations
        assert_eq!(
            cfg.find_blocked_in_command_line("pwsh -File script.ps1"),
            None
        );
        assert_eq!(
            cfg.find_blocked_in_command_line_in(
                &format!(r#"pwsh -File "{}""#, missing_ps1.display()),
                &dir
            ),
            None
        );
        assert_eq!(cfg.find_blocked_in_command_line("pwsh -f"), None);
        let _ = fs::remove_dir_all(&dir);

        // POSIX combined short flags and --command
        assert_eq!(
            cfg.find_blocked_in_command_line(r#"bash -lc "reg /?""#),
            Some("reg".into())
        );
        assert_eq!(
            cfg.find_blocked_in_command_line(r#"sh -xc "diskpart""#),
            Some("diskpart".into())
        );
        assert_eq!(
            cfg.find_blocked_in_command_line(r#"bash --command "reg /?""#),
            Some("reg".into())
        );
        assert_eq!(
            cfg.find_blocked_in_command_line(r#"bash --command="reg /?""#),
            Some("reg".into())
        );
        assert_eq!(
            cfg.find_blocked_in_command_line(r#"bash -lc "echo ok" reg"#),
            None
        );
        assert_eq!(
            cfg.find_blocked_in_command_line(r#"bash -lc "git status""#),
            None
        );

        // Start-Process parameter prefixes and colon syntax
        assert_eq!(
            cfg.find_blocked_in_command_line("Start-Process -File:cipher.exe"),
            Some("cipher".into())
        );
        assert_eq!(
            cfg.find_blocked_in_command_line("Start-Process -f reg.exe"),
            Some("reg".into())
        );
        assert_eq!(
            cfg.find_blocked_in_command_line(r#"saps -WorkingDirectory:C:\temp cipher.exe"#),
            Some("cipher".into())
        );
        assert_eq!(
            cfg.find_blocked_in_command_line("Start-Process -File:notepad.exe"),
            None
        );

        // Empty blocklist must preserve non-blocked behavior even for opaque wrappers
        let empty_cfg = RuntimeConfig {
            blocked_commands: Vec::new(),
            ..Default::default()
        };
        assert_eq!(
            empty_cfg.find_blocked_in_command_line("pwsh -ec !!!not-base64!!!"),
            None
        );
        assert_eq!(
            empty_cfg.find_blocked_in_command_line("pwsh -File missing.ps1"),
            None
        );
        assert_eq!(
            empty_cfg
                .find_blocked_in_invocation("pwsh", &["-ec".into(), "!!!not-base64!!!".into()]),
            None
        );
    }

    #[test]
    fn allowed_directories_enforces_containment_when_non_empty() {
        let base = std::env::temp_dir().join(format!("axish-allowdir-{}", std::process::id()));
        let sub = base.join("project");
        let sibling =
            std::env::temp_dir().join(format!("axish-allowdir-{}-other", std::process::id()));
        let _ = fs::remove_dir_all(&base);
        let _ = fs::remove_dir_all(&sibling);
        fs::create_dir_all(&sub).unwrap();
        fs::create_dir_all(&sibling).unwrap();

        let mut cfg = RuntimeConfig::default();
        assert!(cfg.check_allowed_directory(&sibling).is_ok());

        cfg.allowed_directories = vec![base.to_string_lossy().into_owned()];
        assert!(cfg.check_allowed_directory(&base).is_ok());
        assert!(cfg.check_allowed_directory(&sub).is_ok());
        let err = cfg.check_allowed_directory(&sibling).unwrap_err();
        assert!(err.contains("[AXI: blocked_directory]"), "{err}");

        let _ = fs::remove_dir_all(&base);
        let _ = fs::remove_dir_all(&sibling);
    }

    #[test]
    fn parse_cli_value_supports_numbers_booleans_and_lists() {
        assert_eq!(
            RuntimeConfig::parse_cli_value("max_lines", "250").unwrap(),
            json!(250)
        );
        assert_eq!(
            RuntimeConfig::parse_cli_value("allow_mcp_security_edits", "true").unwrap(),
            json!(true)
        );
        assert_eq!(
            RuntimeConfig::parse_cli_value("blocked_commands", "diskpart, format").unwrap(),
            json!(["diskpart", "format"])
        );
        assert_eq!(
            RuntimeConfig::parse_cli_value("blocked_commands", r#"["reg","sc"]"#).unwrap(),
            json!(["reg", "sc"])
        );
        assert_eq!(
            RuntimeConfig::parse_cli_value("blocked_commands", "").unwrap(),
            json!([])
        );
    }
}
