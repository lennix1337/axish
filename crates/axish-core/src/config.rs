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

/// Configuration keys that store lists and support incremental `add` / `remove` edits.
pub const LIST_CONFIG_KEYS: &[&str] = &["blocked_commands", "allowed_directories"];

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

/// Result status of attempting to load `config.json`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ConfigLoadStatus {
    Loaded,
    Missing,
    ReadError,
    ParseError,
    ValidationError,
}

impl ConfigLoadStatus {
    pub fn as_str(&self) -> &'static str {
        match self {
            ConfigLoadStatus::Loaded => "loaded",
            ConfigLoadStatus::Missing => "missing",
            ConfigLoadStatus::ReadError => "read_error",
            ConfigLoadStatus::ParseError => "parse_error",
            ConfigLoadStatus::ValidationError => "validation_error",
        }
    }

    pub fn is_error(&self) -> bool {
        matches!(
            self,
            ConfigLoadStatus::ReadError
                | ConfigLoadStatus::ParseError
                | ConfigLoadStatus::ValidationError
        )
    }
}

impl fmt::Display for ConfigLoadStatus {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// Outcome of loading `config.json`, preserving soft fallback to defaults alongside load status.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ConfigLoadOutcome {
    pub config: RuntimeConfig,
    pub status: ConfigLoadStatus,
    pub error: Option<String>,
}

impl ConfigLoadOutcome {
    pub fn has_error(&self) -> bool {
        self.status.is_error()
    }

    pub fn warning_message(&self, path: &Path) -> Option<String> {
        let err = self.error.as_deref()?;
        Some(format!(
            "[AXI: config_warning] failed to load {} ({}): {err}; using built-in defaults",
            path.display(),
            self.status.as_str()
        ))
    }
}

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
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub config_status: Option<ConfigLoadStatus>,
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
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub config_status: Option<ConfigLoadStatus>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub config_error: Option<String>,
    pub config: RuntimeConfig,
    pub diagnostics: DaemonDiagnostics,
}

impl RuntimeConfig {
    pub fn default_path() -> PathBuf {
        default_data_dir().join("config.json")
    }

    /// Loads `config.json` from `path`, falling back to defaults if missing, malformed, or invalid,
    /// while reporting the load status and any error message.
    pub fn load(path: &Path) -> ConfigLoadOutcome {
        let raw = match fs::read_to_string(path) {
            Ok(raw) => raw,
            Err(err) if err.kind() == io::ErrorKind::NotFound => {
                return ConfigLoadOutcome {
                    config: Self::default(),
                    status: ConfigLoadStatus::Missing,
                    error: None,
                };
            }
            Err(err) => {
                return ConfigLoadOutcome {
                    config: Self::default(),
                    status: ConfigLoadStatus::ReadError,
                    error: Some(err.to_string()),
                };
            }
        };
        let mut cfg = match serde_json::from_str::<Self>(&raw) {
            Ok(cfg) => cfg,
            Err(err) => {
                return ConfigLoadOutcome {
                    config: Self::default(),
                    status: ConfigLoadStatus::ParseError,
                    error: Some(err.to_string()),
                };
            }
        };
        cfg.normalize_lists();
        if let Err(err) = cfg.validate() {
            return ConfigLoadOutcome {
                config: Self::default(),
                status: ConfigLoadStatus::ValidationError,
                error: Some(err),
            };
        }
        ConfigLoadOutcome {
            config: cfg,
            status: ConfigLoadStatus::Loaded,
            error: None,
        }
    }

    /// Loads `config.json` from `path` and applies `AXISH_TIMEOUT_MS` / `AXISH_IDLE_SECS`
    /// startup overrides when present and valid in the process environment.
    pub fn load_with_env(path: &Path) -> ConfigLoadOutcome {
        let mut outcome = Self::load(path);
        outcome
            .config
            .apply_env_overrides(|k| std::env::var(k).ok());
        outcome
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

    fn check_list_key_access(
        &self,
        key: &str,
        caller: CallerInterface,
        action: &str,
    ) -> Result<(), ConfigError> {
        if !ALL_CONFIG_KEYS.contains(&key) {
            return Err(ConfigError::UnknownKey(format!(
                "unknown config key '{key}'; valid keys: {}",
                ALL_CONFIG_KEYS.join(", ")
            )));
        }
        if !LIST_CONFIG_KEYS.contains(&key) {
            return Err(ConfigError::Invalid(format!(
                "'{key}' is not a list config key; supported list keys: {}",
                LIST_CONFIG_KEYS.join(", ")
            )));
        }
        if caller == CallerInterface::Mcp
            && Self::is_security_key(key)
            && !self.allow_mcp_security_edits
        {
            return Err(ConfigError::PermissionDenied(format!(
                "MCP cannot modify security key '{key}' while allow_mcp_security_edits is false; edit it locally with 'axish config {action} {key} <value>'"
            )));
        }
        Ok(())
    }

    /// Appends a single normalized entry to a list config key (`blocked_commands` or
    /// `allowed_directories`) without overwriting existing entries.
    pub fn add_list_item(
        &mut self,
        key: &str,
        item: &str,
        caller: CallerInterface,
    ) -> Result<(), ConfigError> {
        self.check_list_key_access(key, caller, "add")?;

        let mut candidate = self.clone();
        match key {
            "blocked_commands" => {
                if normalize_command_stem(item).is_empty() {
                    return Err(ConfigError::Invalid(
                        "blocked_commands item cannot be empty".to_string(),
                    ));
                }
                candidate.blocked_commands.push(item.to_string());
            }
            "allowed_directories" => {
                if item.trim().is_empty() {
                    return Err(ConfigError::Invalid(
                        "allowed_directories item cannot be empty".to_string(),
                    ));
                }
                candidate.allowed_directories.push(item.to_string());
            }
            _ => unreachable!(),
        }

        candidate.normalize_lists();
        candidate.validate().map_err(ConfigError::Invalid)?;
        *self = candidate;
        Ok(())
    }

    /// Removes a single entry from a list config key (`blocked_commands` or
    /// `allowed_directories`) while preserving all other entries.
    pub fn remove_list_item(
        &mut self,
        key: &str,
        item: &str,
        caller: CallerInterface,
    ) -> Result<(), ConfigError> {
        self.check_list_key_access(key, caller, "remove")?;

        let mut candidate = self.clone();
        candidate.normalize_lists();
        match key {
            "blocked_commands" => {
                let target = normalize_command_stem(item);
                if target.is_empty() {
                    return Err(ConfigError::Invalid(
                        "blocked_commands item cannot be empty".to_string(),
                    ));
                }
                candidate
                    .blocked_commands
                    .retain(|entry| normalize_command_stem(entry) != target);
            }
            "allowed_directories" => {
                let target = item.trim();
                if target.is_empty() {
                    return Err(ConfigError::Invalid(
                        "allowed_directories item cannot be empty".to_string(),
                    ));
                }
                let norm_target = normalize_dir_for_compare(Path::new(target));
                candidate.allowed_directories.retain(|entry| {
                    entry.trim() != target
                        && normalize_dir_for_compare(Path::new(entry)) != norm_target
                });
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
        self.scan_command_line(command, 0)
    }

    /// Checks a parsed simple command (`program` + `args`) after word expansion, including common
    /// wrapper invocations such as `cmd /c "..."` or `pwsh -Command "..."`.
    pub fn find_blocked_in_invocation(&self, program: &str, args: &[String]) -> Option<String> {
        if let Some(hit) = self.find_blocked_program(program) {
            return Some(hit);
        }
        self.check_wrapper_args(program, args, 0)
    }

    fn scan_command_line(&self, command: &str, depth: usize) -> Option<String> {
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
                    if let Some(hit) = self.scan_command_line(&nested, depth + 1) {
                        return Some(hit);
                    }
                }
            }

            let mut idx = 0;
            while idx < tokens.len() {
                let raw = strip_outer_quotes(&tokens[idx]);
                if is_env_assignment(raw) || raw == "&" || raw == "." || raw == "!" {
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
            if let Some(hit) = self.check_wrapper_args(cmd_tok, &rest, depth) {
                return Some(hit);
            }
        }
        None
    }

    fn check_wrapper_args(&self, program: &str, args: &[String], depth: usize) -> Option<String> {
        if depth > 6 {
            return None;
        }
        let stem = normalize_command_stem(program);
        match stem.as_str() {
            "cmd" => {
                for (i, arg) in args.iter().enumerate() {
                    let low = arg.to_ascii_lowercase();
                    if low == "/c" || low == "/k" {
                        let tail = args[i + 1..].join(" ");
                        return self.scan_command_line(&tail, depth + 1);
                    }
                }
                None
            }
            "pwsh" | "powershell" | "axish" | "sh" | "bash" => {
                for (i, arg) in args.iter().enumerate() {
                    let low = arg.to_ascii_lowercase();
                    if low == "-c" || low == "/c" || low == "-command" {
                        let tail = args[i + 1..].join(" ");
                        return self.scan_command_line(&tail, depth + 1);
                    }
                }
                None
            }
            "start-process" | "saps" | "start" => {
                let mut i = 0;
                while i < args.len() {
                    let low = args[i].to_ascii_lowercase();
                    if low == "-filepath" {
                        if let Some(target) = args.get(i + 1) {
                            return self.find_blocked_program(target);
                        }
                    }
                    if low.starts_with('-') {
                        // Skip flag and potential value if next arg isn't a flag
                        i += 1;
                        if i < args.len() && !args[i].starts_with('-') {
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
        "[AXI: blocked_command] '{matched}' is blocked by axish safety config. To allow it, run locally: axish config remove blocked_commands {matched}\n"
    )
}

pub fn format_blocked_directory_error(cwd: &Path) -> String {
    let dir = cwd.display().to_string();
    let arg = if dir.chars().any(char::is_whitespace) {
        format!("\"{dir}\"")
    } else {
        dir.clone()
    };
    format!(
        "[AXI: blocked_directory] '{dir}' is outside allowed_directories. To allow it, run locally: axish config add allowed_directories {arg}\n"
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
        assert_eq!(loaded.status, ConfigLoadStatus::Loaded);
        assert_eq!(loaded.error, None);
        assert_eq!(loaded.config, cfg);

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

    #[test]
    fn load_reports_missing_read_parse_and_validation_errors_with_default_fallback() {
        let dir = std::env::temp_dir().join(format!("axish-cfg-load-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();

        // Missing file -> Missing status, no error
        let missing = RuntimeConfig::load(&dir.join("missing.json"));
        assert_eq!(missing.status, ConfigLoadStatus::Missing);
        assert_eq!(missing.error, None);
        assert!(!missing.has_error());
        assert_eq!(missing.config, RuntimeConfig::default());

        // Directory path -> ReadError
        let read_err = RuntimeConfig::load(&dir);
        assert_eq!(read_err.status, ConfigLoadStatus::ReadError);
        assert!(read_err.has_error());
        assert!(read_err.error.is_some());
        assert_eq!(read_err.config, RuntimeConfig::default());

        // Malformed JSON -> ParseError
        let bad_json_path = dir.join("bad.json");
        fs::write(&bad_json_path, "{ not valid json").unwrap();
        let parse_err = RuntimeConfig::load(&bad_json_path);
        assert_eq!(parse_err.status, ConfigLoadStatus::ParseError);
        assert!(parse_err.has_error());
        assert!(parse_err.error.as_deref().is_some_and(|e| !e.is_empty()));
        assert!(parse_err
            .warning_message(&bad_json_path)
            .is_some_and(|w| w.contains("parse_error") && w.contains("using built-in defaults")));
        assert_eq!(parse_err.config, RuntimeConfig::default());

        // Semantically invalid config -> ValidationError
        let invalid_path = dir.join("invalid.json");
        fs::write(&invalid_path, r#"{"max_lines": 0}"#).unwrap();
        let val_err = RuntimeConfig::load(&invalid_path);
        assert_eq!(val_err.status, ConfigLoadStatus::ValidationError);
        assert!(val_err.has_error());
        assert!(val_err
            .error
            .as_deref()
            .is_some_and(|e| e.contains("max_lines")));
        assert_eq!(val_err.config, RuntimeConfig::default());

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn diagnostics_and_snapshot_serde_are_backwards_compatible() {
        let legacy_diag = r#"{
            "build_id": "b1",
            "config_path": "C:\\axish\\config.json",
            "pypool": {"status": "ready", "warm_workers": 2},
            "active_jobs": 0,
            "shells": {}
        }"#;
        let diag: DaemonDiagnostics = serde_json::from_str(legacy_diag).unwrap();
        assert_eq!(diag.config_status, None);
        assert_eq!(diag.config_error, None);

        let serialized = serde_json::to_value(&diag).unwrap();
        assert!(serialized.get("config_status").is_none());
        assert!(serialized.get("config_error").is_none());

        let with_err = DaemonDiagnostics {
            config_status: Some(ConfigLoadStatus::ParseError),
            config_error: Some("expected value at line 1 column 2".to_string()),
            ..diag
        };
        let snap = ConfigSnapshot {
            config_path: with_err.config_path.clone(),
            config_status: with_err.config_status,
            config_error: with_err.config_error.clone(),
            config: RuntimeConfig::default(),
            diagnostics: with_err,
        };
        let snap_json = serde_json::to_value(&snap).unwrap();
        assert_eq!(snap_json["config_status"], "parse_error");
        assert_eq!(
            snap_json["config_error"],
            "expected value at line 1 column 2"
        );
        assert_eq!(snap_json["diagnostics"]["config_status"], "parse_error");
    }

    #[test]
    fn incremental_list_edits_preserve_other_entries_and_enforce_security_permissions() {
        let mut cfg = RuntimeConfig::default();
        assert_eq!(cfg.blocked_commands.len(), DEFAULT_BLOCKED_COMMANDS.len());

        // Remove single blocked command -> preserves the other 8 defaults
        cfg.remove_list_item("blocked_commands", "reg", CallerInterface::Cli)
            .unwrap();
        assert_eq!(
            cfg.blocked_commands.len(),
            DEFAULT_BLOCKED_COMMANDS.len() - 1
        );
        assert!(!cfg.blocked_commands.contains(&"reg".to_string()));
        assert!(cfg.blocked_commands.contains(&"diskpart".to_string()));
        assert!(cfg.blocked_commands.contains(&"cipher".to_string()));

        // Add blocked command normalizes stem and deduplicates
        cfg.add_list_item("blocked_commands", "REG.EXE", CallerInterface::Cli)
            .unwrap();
        cfg.add_list_item("blocked_commands", "reg", CallerInterface::Cli)
            .unwrap();
        assert_eq!(
            cfg.blocked_commands.iter().filter(|c| *c == "reg").count(),
            1
        );

        // Add allowed directories appends without erasing existing entries
        cfg.add_list_item("allowed_directories", r"C:\existing", CallerInterface::Cli)
            .unwrap();
        cfg.add_list_item("allowed_directories", r"C:\work", CallerInterface::Cli)
            .unwrap();
        assert_eq!(cfg.allowed_directories, vec![r"C:\existing", r"C:\work"]);

        // Remove allowed directory removes only target
        cfg.remove_list_item("allowed_directories", r"C:\existing", CallerInterface::Cli)
            .unwrap();
        assert_eq!(cfg.allowed_directories, vec![r"C:\work"]);

        // MCP is denied by default on list security keys
        assert!(matches!(
            cfg.add_list_item("allowed_directories", r"C:\tmp", CallerInterface::Mcp),
            Err(ConfigError::PermissionDenied(_))
        ));
        assert!(matches!(
            cfg.remove_list_item("blocked_commands", "diskpart", CallerInterface::Mcp),
            Err(ConfigError::PermissionDenied(_))
        ));

        // Non-list keys are rejected
        assert!(matches!(
            cfg.add_list_item("max_lines", "300", CallerInterface::Cli),
            Err(ConfigError::Invalid(_))
        ));
        assert!(matches!(
            cfg.remove_list_item("unknown_key", "x", CallerInterface::Cli),
            Err(ConfigError::UnknownKey(_))
        ));
    }

    #[test]
    fn blocked_error_formatters_recommend_incremental_cli_commands() {
        let cmd_err = format_blocked_command_error("reg");
        assert!(cmd_err.contains("[AXI: blocked_command]"), "{cmd_err}");
        assert!(
            cmd_err.contains("axish config remove blocked_commands reg"),
            "{cmd_err}"
        );

        let dir_err = format_blocked_directory_error(Path::new(r"C:\work"));
        assert!(dir_err.contains("[AXI: blocked_directory]"), "{dir_err}");
        assert!(
            dir_err.contains(r"axish config add allowed_directories C:\work"),
            "{dir_err}"
        );
    }
}
