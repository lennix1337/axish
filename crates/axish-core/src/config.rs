use std::collections::BTreeMap;
use std::fmt;
use std::fs;
use std::io;
use std::path::{Component, Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

use crate::axi::{default_data_dir, AxiPolicy};
use crate::env_policy::{
    insert_env_case_insensitive, validate_env_overrides, EnvInherit, ShellEnvironmentPolicy,
    DEFAULT_ENV_INHERIT, VALID_ENV_INHERIT,
};
use crate::heredoc::{parse_heredoc_delimiter, read_heredoc_body, HeredocSpec};
use crate::ipc::CallerInterface;

static SAVE_SEQ: AtomicU64 = AtomicU64::new(1);

pub const DEFAULT_MAX_LINES: usize = 180;
pub const DEFAULT_HEAD_LINES: usize = 60;
pub const DEFAULT_TAIL_LINES: usize = 100;
pub const DEFAULT_MAX_BYTES: usize = 16 * 1024;
pub const DEFAULT_TIMEOUT_MS: u64 = 120_000;
pub const DEFAULT_IDLE_SECS: u64 = 30 * 60;
pub const DEFAULT_SHELL: &str = "auto";

/// Valid values for `default_shell` and per-call `shell` selection.
pub const VALID_SHELLS: &[&str] = &["auto", "bash", "pwsh", "powershell", "cmd"];

/// Internal IPC shell selector used by CLI `-Command` invocations to prefer `pwsh` and fall back
/// to `powershell` regardless of `config.default_shell`.
pub const PWSH_AUTO_SHELL: &str = "pwsh-auto";

/// Supported execution shell modes.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum ShellKind {
    #[default]
    Auto,
    Bash,
    Pwsh,
    PowerShell,
    /// Prefer PowerShell 7 (`pwsh`) and fall back to Windows PowerShell (`powershell`).
    PwshAuto,
    Cmd,
}

impl ShellKind {
    pub fn parse(raw: &str) -> Result<Self, ConfigError> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "auto" => Ok(Self::Auto),
            "bash" => Ok(Self::Bash),
            "pwsh" => Ok(Self::Pwsh),
            "powershell" => Ok(Self::PowerShell),
            "cmd" => Ok(Self::Cmd),
            _ => Err(ConfigError::Invalid(format!(
                "invalid shell '{raw}'; expected one of: {}",
                VALID_SHELLS.join(", ")
            ))),
        }
    }

    /// Parses a per-request IPC shell selector, accepting the internal [`PWSH_AUTO_SHELL`] mode
    /// in addition to the public [`VALID_SHELLS`].
    pub fn parse_request(raw: &str) -> Result<Self, ConfigError> {
        if raw.trim().eq_ignore_ascii_case(PWSH_AUTO_SHELL) {
            return Ok(Self::PwshAuto);
        }
        Self::parse(raw)
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Auto => "auto",
            Self::Bash => "bash",
            Self::Pwsh => "pwsh",
            Self::PowerShell => "powershell",
            Self::PwshAuto => PWSH_AUTO_SHELL,
            Self::Cmd => "cmd",
        }
    }

    /// Returns true when this shell mode explicitly targets PowerShell (`pwsh`, `powershell`, or
    /// `pwsh-auto`).
    pub fn is_powershell(self) -> bool {
        matches!(self, Self::Pwsh | Self::PowerShell | Self::PwshAuto)
    }
}

/// Default Windows destructive-command blocklist matching Desktop Commander's baseline.
pub const DEFAULT_BLOCKED_COMMANDS: &[&str] = &[
    "diskpart", "format", "bcdedit", "reg", "netsh", "sc", "shutdown", "takeown", "cipher",
];

/// Configuration keys that control security guardrails and cannot be mutated by MCP by default.
pub const SECURITY_KEYS: &[&str] = &[
    "blocked_commands",
    "blocked_rules",
    "allowed_directories",
    "allow_mcp_security_edits",
    "env_inherit",
    "env_ignore_default_excludes",
    "env_exclude",
    "env_include_only",
    "env_set",
];

/// Configuration keys that control the subprocess environment policy.
pub const ENV_POLICY_KEYS: &[&str] = &[
    "env_inherit",
    "env_ignore_default_excludes",
    "env_exclude",
    "env_include_only",
    "env_set",
];

/// All valid runtime configuration keys.
pub const ALL_CONFIG_KEYS: &[&str] = &[
    "max_lines",
    "head_lines",
    "tail_lines",
    "max_bytes",
    "default_timeout_ms",
    "idle_secs",
    "default_shell",
    "blocked_commands",
    "blocked_rules",
    "allowed_directories",
    "allow_mcp_security_edits",
    "env_inherit",
    "env_ignore_default_excludes",
    "env_exclude",
    "env_include_only",
    "env_set",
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

fn default_shell() -> String {
    DEFAULT_SHELL.to_string()
}

fn default_blocked_commands() -> Vec<String> {
    DEFAULT_BLOCKED_COMMANDS
        .iter()
        .map(|s| (*s).to_string())
        .collect()
}

/// Default destructive subcommand rules active out of the box alongside [`DEFAULT_BLOCKED_COMMANDS`].
pub fn default_blocked_rules() -> Vec<BlockedRule> {
    vec![
        BlockedRule {
            pattern: vec![
                PatternToken::Single("git".to_string()),
                PatternToken::Single("push".to_string()),
                PatternToken::Alts(vec!["--force".to_string(), "-f".to_string()]),
            ],
            justification: Some(
                "Force-pushing rewrites remote history; use --force-with-lease instead".to_string(),
            ),
        },
        BlockedRule {
            pattern: vec![
                PatternToken::Single("git".to_string()),
                PatternToken::Single("reset".to_string()),
                PatternToken::Single("--hard".to_string()),
            ],
            justification: Some(
                "Hard reset discards uncommitted working tree and index changes".to_string(),
            ),
        },
        BlockedRule {
            pattern: vec![
                PatternToken::Single("git".to_string()),
                PatternToken::Single("clean".to_string()),
                PatternToken::Alts(vec!["--force".to_string(), "-f".to_string()]),
            ],
            justification: Some(
                "git clean -f permanently deletes untracked files; preview with git clean -n first"
                    .to_string(),
            ),
        },
    ]
}

fn default_env_ignore_default_excludes() -> bool {
    true
}

fn default_env_inherit() -> String {
    DEFAULT_ENV_INHERIT.to_string()
}

/// One matcher token in a [`BlockedRule`] pattern: either a single token or a list of
/// alternative tokens. Position 0 matches the normalized command stem; non-flag tokens match
/// subcommand/positional arguments in order; flag tokens (`-...`) match in any order (including
/// POSIX bundled short flags such as `-fd` for `-f`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(untagged)]
pub enum PatternToken {
    Single(String),
    Alts(Vec<String>),
}

impl PatternToken {
    fn matches_program(&self, normalized_stem: &str) -> bool {
        match self {
            PatternToken::Single(s) => normalize_command_stem(s) == normalized_stem,
            PatternToken::Alts(alts) => alts
                .iter()
                .any(|s| normalize_command_stem(s) == normalized_stem),
        }
    }

    fn is_flag(&self) -> bool {
        fn is_flag_str(s: &str) -> bool {
            s.starts_with('-') && s != "-" && s != "--"
        }
        match self {
            PatternToken::Single(s) => is_flag_str(s),
            PatternToken::Alts(alts) => !alts.is_empty() && alts.iter().all(|s| is_flag_str(s)),
        }
    }

    fn matches_arg(&self, arg: &str) -> bool {
        match self {
            PatternToken::Single(s) => s == arg,
            PatternToken::Alts(alts) => alts.iter().any(|s| s == arg),
        }
    }

    fn matches_flag(&self, arg: &str) -> bool {
        fn single_matches_flag(pat: &str, arg: &str) -> bool {
            if pat == arg {
                return true;
            }
            // Match POSIX bundled short flags, e.g. `-f` matches `-fd`, `-df`, `-fdx`, `-uf`.
            let bytes = pat.as_bytes();
            if bytes.len() == 2 && bytes[0] == b'-' && bytes[1].is_ascii_alphabetic() {
                let arg_bytes = arg.as_bytes();
                if arg_bytes.len() > 2
                    && arg_bytes[0] == b'-'
                    && arg_bytes[1] != b'-'
                    && arg_bytes[1..].iter().all(u8::is_ascii_alphabetic)
                {
                    return arg_bytes[1..].contains(&bytes[1]);
                }
            }
            false
        }
        match self {
            PatternToken::Single(s) => single_matches_flag(s, arg),
            PatternToken::Alts(alts) => alts.iter().any(|s| single_matches_flag(s, arg)),
        }
    }

    fn display(&self) -> String {
        match self {
            PatternToken::Single(s) => s.clone(),
            PatternToken::Alts(alts) => {
                if alts.len() == 1 {
                    alts[0].clone()
                } else {
                    format!("[{}]", alts.join("|"))
                }
            }
        }
    }
}

/// Subcommand/flag blocklist rule with optional human-readable rationale.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct BlockedRule {
    pub pattern: Vec<PatternToken>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub justification: Option<String>,
}

impl BlockedRule {
    /// Formats the rule's pattern for display in error messages and dry-run output.
    pub fn display_pattern(&self) -> String {
        self.pattern
            .iter()
            .map(PatternToken::display)
            .collect::<Vec<_>>()
            .join(" ")
    }

    fn matches(&self, normalized_stem: &str, args: &[String]) -> bool {
        if self.pattern.is_empty() {
            return false;
        }
        if !self.pattern[0].matches_program(normalized_stem) {
            return false;
        }
        if self.pattern.len() == 1 {
            return true;
        }

        let mut positionals: Vec<&PatternToken> = Vec::new();
        let mut flags: Vec<&PatternToken> = Vec::new();
        for tok in &self.pattern[1..] {
            if tok.is_flag() {
                flags.push(tok);
            } else {
                positionals.push(tok);
            }
        }

        // 1. Anchor the first positional token (subcommand) after any leading global flags
        //    (e.g. `git -C repo push ...`, `git --no-pager push ...`, `npm --prefix dir publish`),
        //    while refusing to skip a different subcommand (e.g. `npm run publish` does not match
        //    `npm publish`, and `git commit -m push` does not match `git push`).
        let mut arg_idx = 0usize;
        if let Some((first_pos, rest_pos)) = positionals.split_first() {
            let mut matched_first = false;
            while arg_idx < args.len() {
                let arg = &args[arg_idx];
                if first_pos.matches_arg(arg) {
                    arg_idx += 1;
                    matched_first = true;
                    break;
                }
                if arg == "--" {
                    return false;
                }
                if arg.starts_with('-') && arg != "-" {
                    arg_idx += 1;
                    // Skip a single option-value argument (e.g. `-C repo`) when the flag did not
                    // embed `=` and the next token is neither another flag nor the subcommand.
                    if !arg.contains('=')
                        && arg_idx < args.len()
                        && !args[arg_idx].starts_with('-')
                        && !first_pos.matches_arg(&args[arg_idx])
                    {
                        arg_idx += 1;
                    }
                    continue;
                }
                return false;
            }
            if !matched_first {
                return false;
            }

            // 2. Match any additional positional tokens in order as a subsequence of `args[arg_idx..]`.
            let mut pos_search = arg_idx;
            for pat in rest_pos {
                let Some(rel) = args[pos_search..].iter().position(|a| pat.matches_arg(a)) else {
                    return false;
                };
                pos_search += rel + 1;
            }
        }

        // 3. Match all flag tokens in any order among `args[arg_idx..]` before `--`.
        if !flags.is_empty() {
            let flag_slice = match args[arg_idx..].iter().position(|a| a == "--") {
                Some(end) => &args[arg_idx..arg_idx + end],
                None => &args[arg_idx..],
            };
            for flag_pat in flags {
                if !flag_slice.iter().any(|a| flag_pat.matches_flag(a)) {
                    return false;
                }
            }
        }

        true
    }
}

/// Identifies whether a blocklist match came from legacy `blocked_commands` or `blocked_rules`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum BlockedMatchSource {
    BlockedCommands,
    BlockedRules,
}

/// Structured metadata returned when a command or subcommand invocation is blocked.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BlockedMatch {
    pub matched: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub justification: Option<String>,
    pub source: BlockedMatchSource,
}

impl BlockedMatch {
    pub fn command(stem: impl Into<String>) -> Self {
        Self {
            matched: stem.into(),
            justification: None,
            source: BlockedMatchSource::BlockedCommands,
        }
    }

    pub fn rule(pattern: impl Into<String>, justification: Option<String>) -> Self {
        Self {
            matched: pattern.into(),
            justification,
            source: BlockedMatchSource::BlockedRules,
        }
    }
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
    #[serde(default = "default_shell")]
    pub default_shell: String,
    #[serde(default = "default_blocked_commands")]
    pub blocked_commands: Vec<String>,
    #[serde(default = "default_blocked_rules")]
    pub blocked_rules: Vec<BlockedRule>,
    #[serde(default)]
    pub allowed_directories: Vec<String>,
    #[serde(default)]
    pub allow_mcp_security_edits: bool,
    #[serde(default = "default_env_inherit")]
    pub env_inherit: String,
    /// Secret-name stripping is opt-in: programs get the environment of their caller.
    #[serde(default = "default_env_ignore_default_excludes")]
    pub env_ignore_default_excludes: bool,
    #[serde(default)]
    pub env_exclude: Vec<String>,
    #[serde(default)]
    pub env_include_only: Vec<String>,
    #[serde(default)]
    pub env_set: BTreeMap<String, String>,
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
            default_shell: default_shell(),
            blocked_commands: default_blocked_commands(),
            blocked_rules: default_blocked_rules(),
            allowed_directories: Vec::new(),
            allow_mcp_security_edits: false,
            env_inherit: default_env_inherit(),
            env_ignore_default_excludes: default_env_ignore_default_excludes(),
            env_exclude: Vec::new(),
            env_include_only: Vec::new(),
            env_set: BTreeMap::new(),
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

/// Removes the literal bodies of valid POSIX heredocs: they are data, not commands.
///
/// Tracks single quotes, double quotes, backslash escapes, `#` comments, `$((...))` / `((...))`
/// arithmetic expressions, and `<<<` here-strings so non-heredoc `<<` tokens never suppress
/// subsequent lines. Unterminated heredocs fail closed (remaining lines are preserved). For
/// unquoted heredocs, active `$(...)` and backtick command substitutions are extracted onto their
/// own lines so blocked-command scanning still inspects them.
pub fn without_heredoc_bodies(command: &str) -> String {
    if !command.contains("<<") {
        return command.to_string();
    }
    let mut out = String::with_capacity(command.len());
    let mut pending: Vec<HeredocSpec> = Vec::new();
    let mut rest = command;

    while let Some(c) = rest.chars().next() {
        let mut taken = c.len_utf8();
        match c {
            '\\' => {
                if rest.starts_with("\\\r\n") {
                    taken = 3;
                } else {
                    taken += rest[1..].chars().next().map_or(0, char::len_utf8);
                }
            }
            '\'' => {
                taken = rest[1..].find('\'').map_or(rest.len(), |i| i + 2);
            }
            '"' => {
                taken = consume_double_quoted(rest);
            }
            '#' if out.is_empty()
                || out.ends_with([' ', '\t', '\n', '\r', ';', '(', ')', '&', '|', '{', '}']) =>
            {
                taken = rest.find('\n').unwrap_or(rest.len());
            }
            '$' if rest.starts_with("$'")
                && dollar_is_active(&command[..command.len() - rest.len()]) =>
            {
                // Unterminated $'...' fails closed by preserving the remainder verbatim
                // without stripping any subsequent lines as heredoc bodies.
                taken = consume_ansi_c_quoted(rest).unwrap_or(rest.len());
            }
            '$' if rest.starts_with("$((") => {
                taken = consume_arithmetic(rest, 3);
            }
            '(' if rest.starts_with("((") => {
                taken = consume_arithmetic(rest, 2);
            }
            '<' if rest.starts_with("<<<") => {
                taken = 3;
            }
            '<' if rest.starts_with("<<") => {
                if let Some((doc, len)) = parse_heredoc_delimiter(rest) {
                    pending.push(doc);
                    out.push_str(&rest[..len]);
                    rest = &rest[len..];
                    continue;
                }
                taken = 2;
            }
            '\n' if !pending.is_empty() => {
                out.push('\n');
                rest = &rest[1..];
                for doc in pending.drain(..) {
                    match read_heredoc_body(rest, &doc) {
                        Some((body, after)) => {
                            if !doc.quoted {
                                for sub in extract_heredoc_substitutions(&body) {
                                    out.push_str(&sub);
                                    out.push('\n');
                                }
                            }
                            rest = after;
                        }
                        None => {
                            // Unterminated heredoc: fail closed and keep remaining lines scanned.
                            out.push_str(rest);
                            rest = "";
                            break;
                        }
                    }
                }
                continue;
            }
            _ => {}
        }
        out.push_str(&rest[..taken]);
        rest = &rest[taken..];
    }
    out
}

fn consume_ansi_c_quoted(text: &str) -> Option<usize> {
    debug_assert!(text.starts_with("$'"));
    let mut chars = text.char_indices().skip(2);
    while let Some((at, c)) = chars.next() {
        match c {
            '\\' => {
                chars.next();
            }
            '\'' => return Some(at + 1),
            _ => {}
        }
    }
    None
}

/// Whether a `$` that follows `before` starts its own expansion: in `\$'` and `$$'` the quote is
/// a plain single quote.
fn dollar_is_active(before: &str) -> bool {
    let rest = before.trim_end_matches('$');
    let dollars = before.len() - rest.len();
    let escaped = (rest.len() - rest.trim_end_matches('\\').len()) % 2 == 1;
    if escaped {
        // The first `$` of the run (this one, if there is no run) is literal.
        dollars > 0 && !dollars.is_multiple_of(2)
    } else {
        dollars.is_multiple_of(2)
    }
}

fn consume_double_quoted(text: &str) -> usize {
    let mut chars = text.char_indices().skip(1);
    while let Some((at, c)) = chars.next() {
        match c {
            '\\' => {
                chars.next();
            }
            '"' => return at + 1,
            _ => {}
        }
    }
    text.len()
}

fn consume_arithmetic(text: &str, start: usize) -> usize {
    let mut depth = 2usize;
    let mut in_single = false;
    let mut in_double = false;
    let mut chars = text[start..].char_indices().peekable();
    while let Some((rel, c)) = chars.next() {
        let at = start + rel;
        if in_single {
            if c == '\'' {
                in_single = false;
            }
            continue;
        }
        if in_double {
            if c == '\\' {
                chars.next();
            } else if c == '"' {
                in_double = false;
            }
            continue;
        }
        match c {
            '\\' => {
                chars.next();
            }
            '$' if text[at..].starts_with("$'") && dollar_is_active(&text[..at]) => {
                if let Some(len) = consume_ansi_c_quoted(&text[at..]) {
                    let target = at + len;
                    while let Some(&(next_rel, _)) = chars.peek() {
                        if start + next_rel >= target {
                            break;
                        }
                        chars.next();
                    }
                } else {
                    return text.len();
                }
            }
            '\'' => in_single = true,
            '"' => in_double = true,
            '(' => depth += 1,
            ')' => {
                depth -= 1;
                if depth == 0 {
                    return at + 1;
                }
            }
            _ => {}
        }
    }
    text.len()
}

/// If `rest` starts with `$(` or `` ` ``, consumes the command substitution, appends any non-empty
/// body to `out`, and returns the number of bytes consumed.
fn try_extract_substitution(rest: &str, out: &mut Vec<String>) -> Option<usize> {
    let (inner, consumed) = if rest.starts_with("$(") {
        consume_command_subst(rest)
    } else if rest.starts_with('`') {
        consume_backtick_subst(rest)
    } else {
        return None;
    };
    if !inner.trim().is_empty() {
        out.push(inner);
    }
    Some(consumed)
}

/// Extracts active `$(...)` and `` `...` `` command substitutions from an unquoted POSIX heredoc
/// body. Per POSIX, `'` and `"` are not quote delimiters at top level of an unquoted heredoc, while
/// `\` escapes `$`, `` ` ``, `\`, and newline.
fn extract_heredoc_substitutions(body: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut rest = body;
    while let Some(c) = rest.chars().next() {
        if c == '\\' {
            let skip = if rest.starts_with("\\\r\n") {
                3
            } else {
                1 + rest[1..].chars().next().map_or(0, char::len_utf8)
            };
            rest = &rest[skip..];
        } else if let Some(consumed) = try_extract_substitution(rest, &mut out) {
            rest = &rest[consumed..];
        } else {
            rest = &rest[c.len_utf8()..];
        }
    }
    out
}

fn consume_command_subst(text: &str) -> (String, usize) {
    let start = 2;
    let mut depth = 1usize;
    let mut in_single = false;
    let mut in_double = false;
    let mut prev_is_delim = true;
    let mut chars = text[start..].char_indices().peekable();
    while let Some((rel, c)) = chars.next() {
        let at = start + rel;
        if in_single {
            if c == '\'' {
                in_single = false;
            }
            prev_is_delim = false;
            continue;
        }
        if in_double {
            if c == '\\' {
                chars.next();
            } else if c == '"' {
                in_double = false;
            }
            prev_is_delim = false;
            continue;
        }
        match c {
            '\\' => {
                chars.next();
                prev_is_delim = false;
            }
            '$' if text[at..].starts_with("$'") && dollar_is_active(&text[..at]) => {
                if let Some(len) = consume_ansi_c_quoted(&text[at..]) {
                    let target = at + len;
                    while let Some(&(next_rel, _)) = chars.peek() {
                        if start + next_rel >= target {
                            break;
                        }
                        chars.next();
                    }
                } else {
                    // Unterminated $'...': fail closed by skipping the quote delimiter so
                    // remaining text is scanned.
                    chars.next();
                }
                prev_is_delim = false;
            }
            '\'' => {
                in_single = true;
                prev_is_delim = false;
            }
            '"' => {
                in_double = true;
                prev_is_delim = false;
            }
            '#' if prev_is_delim => {
                for (_, ch) in chars.by_ref() {
                    if ch == '\n' {
                        break;
                    }
                }
                prev_is_delim = true;
            }
            '(' => {
                depth += 1;
                prev_is_delim = true;
            }
            ')' => {
                depth -= 1;
                if depth == 0 {
                    return (text[start..at].to_string(), at + 1);
                }
                prev_is_delim = true;
            }
            _ => {
                prev_is_delim = matches!(c, ' ' | '\t' | '\n' | '\r' | ';' | '&' | '|' | '{' | '}');
            }
        }
    }
    // Unclosed `$(`: fail closed and scan the remainder.
    (text[start..].to_string(), text.len())
}

fn consume_backtick_subst(text: &str) -> (String, usize) {
    let mut inner = String::new();
    let mut chars = text[1..].char_indices().peekable();
    while let Some((rel, c)) = chars.next() {
        let at = 1 + rel;
        match c {
            '\\' => match chars.peek().copied() {
                Some((_, next @ ('`' | '$' | '\\'))) => {
                    chars.next();
                    inner.push(next);
                }
                Some((_, '\n')) => {
                    chars.next();
                }
                Some((_, '\r')) => {
                    chars.next();
                    if matches!(chars.peek(), Some((_, '\n'))) {
                        chars.next();
                    }
                }
                Some((_, next)) => {
                    chars.next();
                    inner.push('\\');
                    inner.push(next);
                }
                None => inner.push('\\'),
            },
            '`' => return (inner, at + 1),
            _ => inner.push(c),
        }
    }
    // Unclosed backtick: fail closed and scan the remainder.
    (inner, text.len())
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
        ShellKind::parse(&self.default_shell).map_err(|e| e.to_string())?;
        EnvInherit::parse(&self.env_inherit).map_err(|e| e.to_string())?;
        validate_env_overrides(&self.env_set).map_err(|e| e.to_string())?;
        for pat in self.env_exclude.iter().chain(self.env_include_only.iter()) {
            if pat.contains('\0') {
                return Err("environment pattern cannot contain NUL bytes".to_string());
            }
        }
        validate_blocked_rules(&self.blocked_rules)?;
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

    pub fn to_env_policy(&self) -> ShellEnvironmentPolicy {
        ShellEnvironmentPolicy {
            inherit: EnvInherit::parse(&self.env_inherit).unwrap_or_default(),
            ignore_default_excludes: self.env_ignore_default_excludes,
            exclude: self.env_exclude.clone(),
            include_only: self.env_include_only.clone(),
            set: self.env_set.clone(),
        }
    }

    pub fn is_security_key(key: &str) -> bool {
        SECURITY_KEYS.contains(&key)
    }

    pub fn is_env_policy_key(key: &str) -> bool {
        ENV_POLICY_KEYS.contains(&key)
    }

    pub fn get_key(&self, key: &str) -> Result<Value, ConfigError> {
        match key {
            "max_lines" => Ok(json!(self.max_lines)),
            "head_lines" => Ok(json!(self.head_lines)),
            "tail_lines" => Ok(json!(self.tail_lines)),
            "max_bytes" => Ok(json!(self.max_bytes)),
            "default_timeout_ms" => Ok(json!(self.default_timeout_ms)),
            "idle_secs" => Ok(json!(self.idle_secs)),
            "default_shell" => Ok(json!(self.default_shell)),
            "blocked_commands" => Ok(json!(self.blocked_commands)),
            "blocked_rules" => Ok(json!(self.blocked_rules)),
            "allowed_directories" => Ok(json!(self.allowed_directories)),
            "allow_mcp_security_edits" => Ok(json!(self.allow_mcp_security_edits)),
            "env_inherit" => Ok(json!(self.env_inherit)),
            "env_ignore_default_excludes" => Ok(json!(self.env_ignore_default_excludes)),
            "env_exclude" => Ok(json!(self.env_exclude)),
            "env_include_only" => Ok(json!(self.env_include_only)),
            "env_set" => Ok(json!(self.env_set)),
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
            "allow_mcp_security_edits" | "env_ignore_default_excludes" => {
                match raw.trim().to_ascii_lowercase().as_str() {
                    "true" | "1" | "yes" => Ok(json!(true)),
                    "false" | "0" | "no" => Ok(json!(false)),
                    _ => Err(ConfigError::Invalid(format!(
                        "invalid value '{raw}' for '{key}': expected true or false"
                    ))),
                }
            }
            "default_shell" => {
                let kind = ShellKind::parse(raw)?;
                Ok(json!(kind.as_str()))
            }
            "env_inherit" => {
                let mode = EnvInherit::parse(raw)?;
                Ok(json!(mode.as_str()))
            }
            "blocked_commands" | "allowed_directories" | "env_exclude" | "env_include_only" => {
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
            "blocked_rules" => {
                let trimmed = raw.trim();
                if trimmed.is_empty() || trimmed == "[]" {
                    return Ok(json!([]));
                }
                let parsed: Value = serde_json::from_str(trimmed).map_err(|e| {
                    ConfigError::Invalid(format!("invalid JSON array for '{key}': {e}"))
                })?;
                if !parsed.is_array() {
                    return Err(ConfigError::Invalid(format!(
                        "'{key}' expects a JSON array of rule objects"
                    )));
                }
                Ok(parsed)
            }
            "env_set" => {
                let trimmed = raw.trim();
                if trimmed.is_empty() || trimmed == "{}" {
                    return Ok(json!({}));
                }
                if trimmed.starts_with('{') {
                    let parsed: Value = serde_json::from_str(trimmed).map_err(|e| {
                        ConfigError::Invalid(format!("invalid JSON object for '{key}': {e}"))
                    })?;
                    return Ok(parsed);
                }
                let mut map = BTreeMap::new();
                for pair in trimmed.split(',') {
                    let pair = pair.trim();
                    if pair.is_empty() {
                        continue;
                    }
                    let Some((k, v)) = pair.split_once('=') else {
                        return Err(ConfigError::Invalid(format!(
                            "invalid entry '{pair}' for '{key}': expected KEY=VALUE or JSON object"
                        )));
                    };
                    let k = k.trim().to_string();
                    let v = v.to_string();
                    insert_env_case_insensitive(&mut map, k, v);
                }
                validate_env_overrides(&map)?;
                Ok(json!(map))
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
            "default_shell" => {
                let raw = value.as_str().ok_or_else(|| {
                    ConfigError::Invalid(format!(
                        "'{key}' expects a string value ({})",
                        VALID_SHELLS.join(", ")
                    ))
                })?;
                candidate.default_shell = ShellKind::parse(raw)?.as_str().to_string();
            }
            "allow_mcp_security_edits" => {
                candidate.allow_mcp_security_edits = value.as_bool().ok_or_else(|| {
                    ConfigError::Invalid(format!("'{key}' expects a boolean value"))
                })?;
            }
            "blocked_commands" => {
                candidate.blocked_commands = parse_string_list_value(key, value)?;
            }
            "blocked_rules" => {
                candidate.blocked_rules = parse_blocked_rules_value(key, value)?;
            }
            "allowed_directories" => {
                candidate.allowed_directories = parse_string_list_value(key, value)?;
            }
            "env_inherit" => {
                let raw = value.as_str().ok_or_else(|| {
                    ConfigError::Invalid(format!(
                        "'{key}' expects a string value ({})",
                        VALID_ENV_INHERIT.join(", ")
                    ))
                })?;
                candidate.env_inherit = EnvInherit::parse(raw)?.as_str().to_string();
            }
            "env_ignore_default_excludes" => {
                candidate.env_ignore_default_excludes = value.as_bool().ok_or_else(|| {
                    ConfigError::Invalid(format!("'{key}' expects a boolean value"))
                })?;
            }
            "env_exclude" => {
                candidate.env_exclude = parse_string_list_value(key, value)?;
            }
            "env_include_only" => {
                candidate.env_include_only = parse_string_list_value(key, value)?;
            }
            "env_set" => {
                candidate.env_set = parse_env_map_value(key, value)?;
            }
            _ => unreachable!(),
        }

        candidate.normalize_lists();
        candidate.validate().map_err(ConfigError::Invalid)?;
        *self = candidate;
        Ok(())
    }

    fn normalize_lists(&mut self) {
        if let Ok(kind) = ShellKind::parse(&self.default_shell) {
            self.default_shell = kind.as_str().to_string();
        }
        if let Ok(mode) = EnvInherit::parse(&self.env_inherit) {
            self.env_inherit = mode.as_str().to_string();
        }
        let mut seen = Vec::with_capacity(self.blocked_commands.len());
        for item in &self.blocked_commands {
            let norm = normalize_command_stem(item);
            if !norm.is_empty() && !seen.contains(&norm) {
                seen.push(norm);
            }
        }
        self.blocked_commands = seen;

        for rule in &mut self.blocked_rules {
            if let Some(first) = rule.pattern.first_mut() {
                match first {
                    PatternToken::Single(s) => *s = normalize_command_stem(s),
                    PatternToken::Alts(alts) => {
                        let mut deduped = Vec::with_capacity(alts.len());
                        for alt in alts.drain(..) {
                            let norm = normalize_command_stem(&alt);
                            // Keep empty normalized stems so `validate()` rejects them explicitly.
                            if norm.is_empty() || !deduped.contains(&norm) {
                                deduped.push(norm);
                            }
                        }
                        *alts = deduped;
                    }
                }
            }
            for tok in rule.pattern.iter_mut().skip(1) {
                if let PatternToken::Alts(alts) = tok {
                    let mut deduped = Vec::with_capacity(alts.len());
                    for alt in alts.drain(..) {
                        if alt.trim().is_empty() || !deduped.contains(&alt) {
                            deduped.push(alt);
                        }
                    }
                    *alts = deduped;
                }
            }
            if let Some(j) = rule.justification.as_mut() {
                let trimmed = j.trim().to_string();
                if trimmed.is_empty() {
                    rule.justification = None;
                } else {
                    *j = trimmed;
                }
            }
        }

        let mut dirs = Vec::with_capacity(self.allowed_directories.len());
        for dir in &self.allowed_directories {
            let trimmed = dir.trim();
            if !trimmed.is_empty() && !dirs.iter().any(|d: &String| d == trimmed) {
                dirs.push(trimmed.to_string());
            }
        }
        self.allowed_directories = dirs;

        self.env_exclude = normalize_pattern_list(&self.env_exclude);
        self.env_include_only = normalize_pattern_list(&self.env_include_only);

        let mut env_set = BTreeMap::new();
        for (k, v) in &self.env_set {
            insert_env_case_insensitive(&mut env_set, k.clone(), v.clone());
        }
        self.env_set = env_set;
    }

    fn has_blocklist(&self) -> bool {
        !self.blocked_commands.is_empty() || !self.blocked_rules.is_empty()
    }

    /// Returns the matched blocked command metadata if `program` (bare name or full path) is
    /// blocked by `blocked_commands`.
    pub fn find_blocked_program(&self, program: &str) -> Option<BlockedMatch> {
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
            .map(BlockedMatch::command)
    }

    /// Returns the first matching `blocked_rules` entry for `program` + `args`.
    pub fn find_blocked_rule(&self, program: &str, args: &[String]) -> Option<BlockedMatch> {
        if self.blocked_rules.is_empty() {
            return None;
        }
        let stem = normalize_command_stem(program);
        if stem.is_empty() {
            return None;
        }
        self.blocked_rules
            .iter()
            .find(|rule| rule.matches(&stem, args))
            .map(|rule| BlockedMatch::rule(rule.display_pattern(), rule.justification.clone()))
    }

    fn find_blocked_invocation_direct(
        &self,
        program: &str,
        args: &[String],
    ) -> Option<BlockedMatch> {
        if let Some(hit) = self.find_blocked_program(program) {
            return Some(hit);
        }
        self.find_blocked_rule(program, args)
    }

    /// Inspects a raw POSIX-lite or PowerShell command line and returns the first blocked command
    /// or subcommand rule found in command position (including pipelines, boolean chains,
    /// subshells, and common shell wrappers such as `cmd /c`, `pwsh -Command`,
    /// `powershell -Command`, `Start-Process`).
    pub fn find_blocked_in_command_line(&self, command: &str) -> Option<BlockedMatch> {
        if !self.has_blocklist() {
            return None;
        }
        self.scan_command_line_with_mode(&without_heredoc_bodies(command), 0, QuoteMode::Posix)
    }

    /// Inspects a raw command line without POSIX `<<` heredoc stripping (used for PowerShell
    /// fallback, where `<<` is not a heredoc operator).
    pub fn find_blocked_in_raw_command_line(&self, command: &str) -> Option<BlockedMatch> {
        if !self.has_blocklist() {
            return None;
        }
        self.scan_command_line_with_mode(command, 0, QuoteMode::PowerShell)
    }

    /// Inspects a raw `cmd.exe` command line without POSIX `<<` heredoc stripping or single-quote
    /// delimiters (`cmd.exe` treats `'` as a literal character, honors `"` quotes without `\`
    /// escapes, and uses `^` as an escape character outside double quotes).
    pub fn find_blocked_in_cmd_command_line(&self, command: &str) -> Option<BlockedMatch> {
        if !self.has_blocklist() {
            return None;
        }
        self.scan_command_line_with_mode(command, 0, QuoteMode::Cmd)
    }

    /// Inspects `command` using the quoting and heredoc rules appropriate for `shell`.
    pub fn find_blocked_for_shell(&self, command: &str, shell: ShellKind) -> Option<BlockedMatch> {
        match shell {
            ShellKind::Auto | ShellKind::Bash => self.find_blocked_in_command_line(command),
            ShellKind::Pwsh | ShellKind::PowerShell | ShellKind::PwshAuto => {
                self.find_blocked_in_raw_command_line(command)
            }
            ShellKind::Cmd => self.find_blocked_in_cmd_command_line(command),
        }
    }

    /// Checks a parsed simple command (`program` + `args`) after word expansion, including common
    /// wrapper invocations such as `cmd /c "..."`, `pwsh -Command "..."`, and `Start-Process`.
    pub fn find_blocked_in_invocation(
        &self,
        program: &str,
        args: &[String],
    ) -> Option<BlockedMatch> {
        if !self.has_blocklist() {
            return None;
        }
        if let Some(hit) = self.find_blocked_invocation_direct(program, args) {
            return Some(hit);
        }
        self.check_wrapper_args(program, args, 0)
    }

    fn scan_command_line_with_mode(
        &self,
        command: &str,
        depth: usize,
        mode: QuoteMode,
    ) -> Option<BlockedMatch> {
        if depth > 6 {
            return None;
        }
        let segments = split_command_segments(command, mode);
        for seg in segments {
            let tokens = tokenize_segment(&seg, mode);
            if tokens.is_empty() {
                continue;
            }
            // Also inspect any nested command substitutions inside tokens: $(...) or `...`
            for tok in &tokens {
                for nested in extract_substitutions(tok, mode) {
                    if let Some(hit) = self.scan_command_line_with_mode(&nested, depth + 1, mode) {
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
            let rest: Vec<String> = tokens[idx + 1..]
                .iter()
                .map(|t| strip_outer_quotes(t).to_string())
                .collect();
            if let Some(hit) = self.find_blocked_invocation_direct(cmd_tok, &rest) {
                return Some(hit);
            }
            if let Some(hit) = self.check_wrapper_args(cmd_tok, &rest, depth) {
                return Some(hit);
            }
        }
        None
    }

    fn check_wrapper_args(
        &self,
        program: &str,
        args: &[String],
        depth: usize,
    ) -> Option<BlockedMatch> {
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
                        return self.scan_command_line_with_mode(&tail, depth + 1, QuoteMode::Cmd);
                    }
                }
                None
            }
            "pwsh" | "powershell" | "axish" | "sh" | "bash" => {
                let mode = match stem.as_str() {
                    "pwsh" | "powershell" => QuoteMode::PowerShell,
                    _ => QuoteMode::Posix,
                };
                for (i, arg) in args.iter().enumerate() {
                    let low = arg.to_ascii_lowercase();
                    if low == "-c" || low == "/c" || low == "-command" {
                        let tail = args[i + 1..].join(" ");
                        return self.scan_command_line_with_mode(&tail, depth + 1, mode);
                    }
                }
                None
            }
            "start-process" | "saps" | "start" => {
                let (file_path, arg_tokens) = parse_start_process_args(&stem, args);
                let target = file_path?;
                if let Some(hit) = self.find_blocked_invocation_direct(&target, &arg_tokens) {
                    return Some(hit);
                }
                self.check_wrapper_args(&target, &arg_tokens, depth + 1)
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

pub fn format_blocked_command_error(matched: &BlockedMatch) -> String {
    match matched.source {
        BlockedMatchSource::BlockedCommands => format!(
            "[AXI: blocked_command] '{}' is blocked by axish safety config. To allow it, update blocked_commands locally via: axish config set blocked_commands <list>\n",
            matched.matched
        ),
        BlockedMatchSource::BlockedRules => {
            if let Some(reason) = matched
                .justification
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
            {
                let sep = if reason.ends_with(['.', '!', '?']) {
                    ""
                } else {
                    "."
                };
                format!(
                    "[AXI: blocked_command] '{}' is blocked by axish safety config: {reason}{sep} To allow it, update blocked_rules locally via: axish config set blocked_rules <json>\n",
                    matched.matched
                )
            } else {
                format!(
                    "[AXI: blocked_command] '{}' is blocked by axish safety config. To allow it, update blocked_rules locally via: axish config set blocked_rules <json>\n",
                    matched.matched
                )
            }
        }
    }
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

fn parse_blocked_rules_value(key: &str, value: &Value) -> Result<Vec<BlockedRule>, ConfigError> {
    let arr = value
        .as_array()
        .ok_or_else(|| ConfigError::Invalid(format!("'{key}' expects an array of rule objects")))?;
    let mut out = Vec::with_capacity(arr.len());
    for (idx, item) in arr.iter().enumerate() {
        let obj = item
            .as_object()
            .ok_or_else(|| ConfigError::Invalid(format!("'{key}[{idx}]' must be a JSON object")))?;
        for field in obj.keys() {
            if field != "pattern" && field != "justification" {
                return Err(ConfigError::Invalid(format!(
                    "'{key}[{idx}]' has unknown field '{field}'; expected 'pattern' and optional 'justification'"
                )));
            }
        }
        let pattern_val = obj.get("pattern").ok_or_else(|| {
            ConfigError::Invalid(format!(
                "'{key}[{idx}]' is missing required field 'pattern'"
            ))
        })?;
        let pattern_arr = pattern_val.as_array().ok_or_else(|| {
            ConfigError::Invalid(format!("'{key}[{idx}].pattern' must be an array"))
        })?;
        let mut pattern = Vec::with_capacity(pattern_arr.len());
        for (pos, tok) in pattern_arr.iter().enumerate() {
            if let Some(s) = tok.as_str() {
                pattern.push(PatternToken::Single(s.to_string()));
            } else if let Some(alts_arr) = tok.as_array() {
                let mut alts = Vec::with_capacity(alts_arr.len());
                for (alt_idx, alt) in alts_arr.iter().enumerate() {
                    let s = alt.as_str().ok_or_else(|| {
                        ConfigError::Invalid(format!(
                            "'{key}[{idx}].pattern[{pos}][{alt_idx}]' must be a string"
                        ))
                    })?;
                    alts.push(s.to_string());
                }
                pattern.push(PatternToken::Alts(alts));
            } else {
                return Err(ConfigError::Invalid(format!(
                    "'{key}[{idx}].pattern[{pos}]' must be a string or array of strings"
                )));
            }
        }
        let justification = match obj.get("justification") {
            None | Some(Value::Null) => None,
            Some(v) => Some(
                v.as_str()
                    .ok_or_else(|| {
                        ConfigError::Invalid(format!(
                            "'{key}[{idx}].justification' must be a string"
                        ))
                    })?
                    .to_string(),
            ),
        };
        out.push(BlockedRule {
            pattern,
            justification,
        });
    }
    Ok(out)
}

fn validate_blocked_rules(rules: &[BlockedRule]) -> Result<(), String> {
    for (idx, rule) in rules.iter().enumerate() {
        if rule.pattern.is_empty() {
            return Err(format!("blocked_rules[{idx}].pattern must not be empty"));
        }
        for (pos, tok) in rule.pattern.iter().enumerate() {
            match tok {
                PatternToken::Single(s) => {
                    validate_pattern_token_str(idx, pos, None, s)?;
                }
                PatternToken::Alts(alts) => {
                    if alts.is_empty() {
                        return Err(format!(
                            "blocked_rules[{idx}].pattern[{pos}] must not be empty"
                        ));
                    }
                    for (alt_idx, s) in alts.iter().enumerate() {
                        validate_pattern_token_str(idx, pos, Some(alt_idx), s)?;
                    }
                }
            }
        }
        if let Some(j) = &rule.justification {
            if j.contains('\0') {
                return Err(format!(
                    "blocked_rules[{idx}].justification cannot contain NUL bytes"
                ));
            }
        }
    }
    Ok(())
}

fn validate_pattern_token_str(
    rule_idx: usize,
    pos: usize,
    alt_idx: Option<usize>,
    s: &str,
) -> Result<(), String> {
    let label = match alt_idx {
        Some(a) => format!("blocked_rules[{rule_idx}].pattern[{pos}][{a}]"),
        None => format!("blocked_rules[{rule_idx}].pattern[{pos}]"),
    };
    if s.contains('\0') {
        return Err(format!("{label} cannot contain NUL bytes"));
    }
    if pos == 0 {
        if normalize_command_stem(s).is_empty() {
            return Err(format!("{label} must not be empty"));
        }
    } else if s.trim().is_empty() {
        return Err(format!("{label} must not be empty"));
    }
    Ok(())
}

/// Extracts `(file_path, argument_tokens)` from `Start-Process`, `saps`, or `start` wrapper args.
fn parse_start_process_args(stem: &str, args: &[String]) -> (Option<String>, Vec<String>) {
    const PWSH_SWITCH_FLAGS: &[&str] = &[
        "-wait",
        "-nonewwindow",
        "-passthru",
        "-loaduserprofile",
        "-usenewenvironment",
    ];
    let mut file_path: Option<String> = None;
    let mut arg_tokens: Vec<String> = Vec::new();
    let mut i = 0;

    while i < args.len() {
        let raw = &args[i];
        let low = raw.to_ascii_lowercase();

        if low == "-filepath" {
            if let Some(target) = args.get(i + 1) {
                file_path = Some(target.clone());
                i += 2;
                continue;
            }
            break;
        }
        if let Some(val) = raw
            .get(..10)
            .filter(|p| p.eq_ignore_ascii_case("-filepath:"))
            .and_then(|_| raw.get(10..))
        {
            file_path = Some(strip_outer_quotes(val).to_string());
            i += 1;
            continue;
        }

        if low == "-argumentlist" || low == "-args" {
            i += 1;
            if i >= args.len() {
                break;
            }
            let mut expect_comma_continuation = true;
            while i < args.len() {
                let item = &args[i];
                let item_low = item.to_ascii_lowercase();
                if !expect_comma_continuation
                    && item_low.starts_with('-')
                    && is_start_process_param(&item_low)
                {
                    break;
                }
                if !expect_comma_continuation && item_low.starts_with('-') && file_path.is_none() {
                    break;
                }
                let trimmed = item.trim();
                let continues = trimmed.ends_with(',')
                    || args
                        .get(i + 1)
                        .is_some_and(|next| next.trim().starts_with(','));
                arg_tokens.extend(parse_argument_list_token(item));
                i += 1;
                expect_comma_continuation = continues;
                if !continues {
                    break;
                }
            }
            continue;
        }
        if let Some(val) = strip_pwsh_named_arg_value(raw, &["-argumentlist:", "-args:"]) {
            arg_tokens.extend(parse_argument_list_token(val));
            i += 1;
            continue;
        }

        if PWSH_SWITCH_FLAGS.contains(&low.as_str()) {
            i += 1;
            continue;
        }

        if stem == "start" && low.starts_with('/') {
            i += 1;
            if low == "/d" && i < args.len() {
                i += 1;
            }
            continue;
        }

        if low.starts_with('-') && (file_path.is_none() || is_start_process_param(&low)) {
            i += 1;
            if !low.contains(':') && i < args.len() && !args[i].starts_with('-') {
                i += 1;
            }
            continue;
        }

        if file_path.is_none() {
            if stem == "start" && raw.trim().is_empty() {
                // `cmd` `start "" <program> ...` passes an empty window title before the program.
                i += 1;
                continue;
            }
            file_path = Some(raw.clone());
        } else {
            arg_tokens.extend(parse_argument_list_token(raw));
        }
        i += 1;
    }

    (file_path, arg_tokens)
}

fn is_start_process_param(low: &str) -> bool {
    let base = low.split(':').next().unwrap_or(low);
    matches!(
        base,
        "-filepath"
            | "-argumentlist"
            | "-args"
            | "-workingdirectory"
            | "-verb"
            | "-windowstyle"
            | "-credential"
            | "-redirectstandardinput"
            | "-redirectstandardoutput"
            | "-redirectstandarderror"
            | "-wait"
            | "-nonewwindow"
            | "-passthru"
            | "-loaduserprofile"
            | "-usenewenvironment"
    )
}

fn strip_pwsh_named_arg_value<'a>(raw: &'a str, prefixes: &[&str]) -> Option<&'a str> {
    for prefix in prefixes {
        if raw
            .get(..prefix.len())
            .is_some_and(|p| p.eq_ignore_ascii_case(prefix))
        {
            return raw.get(prefix.len()..);
        }
    }
    None
}

fn parse_argument_list_token(raw: &str) -> Vec<String> {
    let mut out = Vec::new();
    let trimmed = raw.trim();
    if trimmed.is_empty() || trimmed == "," {
        return out;
    }
    if trimmed.contains(',') {
        for piece in trimmed.split(',') {
            let cleaned = piece.trim().trim_matches('"').trim_matches('\'').trim();
            if cleaned.is_empty() {
                continue;
            }
            if cleaned.chars().any(char::is_whitespace) {
                for tok in tokenize_segment(cleaned, QuoteMode::PowerShell) {
                    let s = strip_outer_quotes(&tok);
                    if !s.is_empty() {
                        out.push(s.to_string());
                    }
                }
            } else {
                out.push(cleaned.to_string());
            }
        }
        return out;
    }
    if trimmed.chars().any(char::is_whitespace) {
        for tok in tokenize_segment(trimmed, QuoteMode::PowerShell) {
            let s = strip_outer_quotes(&tok);
            if !s.is_empty() {
                out.push(s.to_string());
            }
        }
        return out;
    }
    let cleaned = strip_outer_quotes(trimmed);
    if !cleaned.is_empty() {
        out.push(cleaned.to_string());
    }
    out
}

fn parse_env_map_value(key: &str, value: &Value) -> Result<BTreeMap<String, String>, ConfigError> {
    let obj = value.as_object().ok_or_else(|| {
        ConfigError::Invalid(format!(
            "'{key}' expects an object mapping variable names to string values"
        ))
    })?;
    let mut out = BTreeMap::new();
    for (k, v) in obj {
        let s = v
            .as_str()
            .ok_or_else(|| ConfigError::Invalid(format!("'{key}' values must be strings")))?;
        insert_env_case_insensitive(&mut out, k.clone(), s.to_string());
    }
    validate_env_overrides(&out)?;
    Ok(out)
}

fn normalize_pattern_list(patterns: &[String]) -> Vec<String> {
    let mut out: Vec<String> = Vec::with_capacity(patterns.len());
    for pat in patterns {
        let trimmed = pat.trim();
        if !trimmed.is_empty() && !out.iter().any(|p| p.eq_ignore_ascii_case(trimmed)) {
            out.push(trimmed.to_string());
        }
    }
    out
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

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum QuoteMode {
    /// POSIX / Bash quoting: `'...'`, `$'...'`, `"..."`, and `#` comments.
    Posix,
    /// PowerShell: `'...'` and `"..."`. `$'` is not ANSI-C quoting and `<#` opens a block comment.
    PowerShell,
    /// Windows `cmd.exe` quoting: `'` is literal, `"..."` has no `\` escape, and `^` escapes
    /// non-newline characters outside double quotes.
    Cmd,
}

struct QuoteState {
    mode: QuoteMode,
    preserve_cmd_caret: bool,
    track_comments: bool,
    in_single: bool,
    in_double: bool,
    // Comment text is still scanned, but its quotes must not reach the next line.
    in_comment: bool,
}

impl QuoteState {
    fn new(mode: QuoteMode, preserve_cmd_caret: bool, track_comments: bool) -> Self {
        Self {
            mode,
            preserve_cmd_caret,
            track_comments,
            in_single: false,
            in_double: false,
            in_comment: false,
        }
    }

    /// Consumes one quoting, escaping, or comment-tracking step from `rest` into `cur`.
    /// Returns the number of bytes consumed when handled, or `None` if `rest` starts with an
    /// unquoted character that the caller should classify.
    fn step(&mut self, rest: &str, cur: &mut String) -> Option<usize> {
        let c = rest.chars().next()?;
        if self.in_single {
            cur.push(c);
            if c == '\'' {
                self.in_single = false;
            }
            return Some(c.len_utf8());
        }
        if self.in_double {
            cur.push(c);
            if self.mode != QuoteMode::Cmd && c == '\\' {
                if let Some(next) = rest[1..].chars().next() {
                    cur.push(next);
                    return Some(1 + next.len_utf8());
                }
            } else if c == '"' {
                self.in_double = false;
            }
            return Some(c.len_utf8());
        }

        if self.track_comments {
            if matches!(c, '\n' | '\r') {
                self.in_comment = false;
            } else if self.in_comment && matches!(c, '\'' | '"') {
                cur.push(c);
                return Some(1);
            }
        }

        match c {
            '\\' if self.mode == QuoteMode::Posix
                && matches!(rest[1..].chars().next(), Some('\'' | '"' | '\\')) =>
            {
                cur.push_str(&rest[..2]);
                Some(2)
            }
            '$' if self.mode == QuoteMode::Posix
                && rest.starts_with("$'")
                && !self.in_comment
                && dollar_is_active(cur) =>
            {
                // Unterminated $'...': fail closed by stepping past `$'` and scanning the rest.
                let taken = consume_ansi_c_quoted(rest).unwrap_or(2);
                cur.push_str(&rest[..taken]);
                Some(taken)
            }
            '\'' if self.mode != QuoteMode::Cmd => {
                self.in_single = true;
                cur.push(c);
                Some(1)
            }
            '"' => {
                self.in_double = true;
                cur.push(c);
                Some(1)
            }
            '^' if self.mode == QuoteMode::Cmd => {
                let next = rest[1..].chars().next()?;
                if matches!(next, '\n' | '\r') {
                    return None;
                }
                if self.preserve_cmd_caret {
                    cur.push('^');
                }
                cur.push(next);
                Some(1 + next.len_utf8())
            }
            '#' if self.track_comments
                && self.mode == QuoteMode::Posix
                && (cur.is_empty() || cur.ends_with(char::is_whitespace)) =>
            {
                self.in_comment = true;
                cur.push(c);
                Some(1)
            }
            _ => None,
        }
    }
}

/// Splits a shell/PowerShell/cmd.exe line into command segments on unquoted separators:
/// `;`, `|`, `&&`, `||`, `\n`, `\r`, `(`, `)`, `{`, `}`.
/// Note: a standalone `&` at the start of a segment (PowerShell call operator `& "cmd"`) is kept
/// inside the segment so the caller skips `&` and inspects the target command.
fn split_command_segments(input: &str, mode: QuoteMode) -> Vec<String> {
    let mut segments = Vec::new();
    let mut cur = String::new();
    let mut quotes = QuoteState::new(mode, true, true);
    let mut rest = input;

    while let Some(c) = rest.chars().next() {
        if let Some(consumed) = quotes.step(rest, &mut cur) {
            rest = &rest[consumed..];
            continue;
        }

        match c {
            ';' | '\n' | '\r' | '(' | ')' | '{' | '}' => {
                if !cur.trim().is_empty() {
                    segments.push(std::mem::take(&mut cur));
                } else {
                    cur.clear();
                }
                rest = &rest[1..];
            }
            '|' => {
                if !cur.trim().is_empty() {
                    segments.push(std::mem::take(&mut cur));
                } else {
                    cur.clear();
                }
                rest = &rest[if rest.starts_with("||") { 2 } else { 1 }..];
            }
            '&' => {
                if rest.starts_with("&&") {
                    if !cur.trim().is_empty() {
                        segments.push(std::mem::take(&mut cur));
                    } else {
                        cur.clear();
                    }
                    rest = &rest[2..];
                } else if cur.trim().is_empty() {
                    // PowerShell call operator at start of segment: `& diskpart`
                    cur.push(c);
                    rest = &rest[1..];
                } else {
                    // Background separator `cmd1 & cmd2`
                    segments.push(std::mem::take(&mut cur));
                    rest = &rest[1..];
                }
            }
            _ => {
                cur.push(c);
                rest = &rest[c.len_utf8()..];
            }
        }
    }

    if !cur.trim().is_empty() {
        segments.push(cur);
    }
    segments
}

/// Splits one command segment into whitespace-separated tokens while preserving quoted strings.
fn tokenize_segment(seg: &str, mode: QuoteMode) -> Vec<String> {
    let mut tokens = Vec::new();
    let mut cur = String::new();
    let mut quotes = QuoteState::new(mode, false, false);
    let mut rest = seg;

    while let Some(c) = rest.chars().next() {
        if let Some(consumed) = quotes.step(rest, &mut cur) {
            rest = &rest[consumed..];
            continue;
        }

        if c.is_whitespace() {
            if !cur.is_empty() {
                tokens.push(std::mem::take(&mut cur));
            }
        } else {
            cur.push(c);
        }
        rest = &rest[c.len_utf8()..];
    }
    if !cur.is_empty() {
        tokens.push(cur);
    }
    tokens
}

/// Extracts `$(...)` and `` `...` `` command substitution bodies from a token while tracking
/// quote state consistently (`'...'`, `$'...'`, and `"..."`).
fn extract_substitutions(tok: &str, mode: QuoteMode) -> Vec<String> {
    let mut out = Vec::new();
    let mut rest = tok.trim();
    let mut in_double = false;

    while let Some(c) = rest.chars().next() {
        if in_double {
            if let Some(consumed) = try_extract_substitution(rest, &mut out) {
                rest = &rest[consumed..];
                continue;
            }
            match c {
                '\\' if mode == QuoteMode::Posix => {
                    let skip = 1 + rest[1..].chars().next().map_or(0, char::len_utf8);
                    rest = &rest[skip..];
                }
                '"' => {
                    in_double = false;
                    rest = &rest[1..];
                }
                _ => {
                    rest = &rest[c.len_utf8()..];
                }
            }
            continue;
        }

        if let Some(consumed) = try_extract_substitution(rest, &mut out) {
            rest = &rest[consumed..];
            continue;
        }

        match c {
            '\\' if mode == QuoteMode::Posix => {
                let skip = 1 + rest[1..].chars().next().map_or(0, char::len_utf8);
                rest = &rest[skip..];
            }
            '$' if mode == QuoteMode::Posix
                && rest.starts_with("$'")
                && dollar_is_active(&tok.trim()[..tok.trim().len() - rest.len()]) =>
            {
                // Unterminated $'...': fail closed by stepping past `$'` and scanning the rest.
                let skip = consume_ansi_c_quoted(rest).unwrap_or(2);
                rest = &rest[skip..];
            }
            '\'' if mode != QuoteMode::Cmd => {
                // Unterminated quote: fail closed by scanning what follows it.
                let skip = rest[1..].find('\'').map_or(1, |i| i + 2);
                rest = &rest[skip..];
            }
            '"' => {
                in_double = true;
                rest = &rest[1..];
            }
            _ => {
                rest = &rest[c.len_utf8()..];
            }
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
            let val = match *key {
                "allow_mcp_security_edits" | "env_ignore_default_excludes" => json!(true),
                "env_inherit" => json!("core"),
                "env_set" => json!({"FOO": "bar"}),
                _ => json!([]),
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
            Some(BlockedMatch::command("diskpart"))
        );
        assert_eq!(
            cfg.find_blocked_in_command_line(r"C:\Windows\System32\REG.EXE delete HKCU\Foo"),
            Some(BlockedMatch::command("reg"))
        );
        assert_eq!(
            cfg.find_blocked_in_command_line("echo ok && shutdown /s /t 0"),
            Some(BlockedMatch::command("shutdown"))
        );
        assert_eq!(
            cfg.find_blocked_in_command_line("echo hi | format C:"),
            Some(BlockedMatch::command("format"))
        );
        assert_eq!(
            cfg.find_blocked_in_command_line("Get-Process | ForEach-Object { sc stop wuauserv }"),
            Some(BlockedMatch::command("sc"))
        );
        assert_eq!(
            cfg.find_blocked_in_command_line(r#"& "C:\Windows\System32\bcdedit.exe" /enum"#),
            Some(BlockedMatch::command("bcdedit"))
        );
        assert_eq!(
            cfg.find_blocked_in_command_line(
                r#"cmd /c "netsh advfirewall set allprofiles state off""#
            ),
            Some(BlockedMatch::command("netsh"))
        );
        assert_eq!(
            cfg.find_blocked_in_command_line(r#"powershell -Command "takeown /f C:\Windows""#),
            Some(BlockedMatch::command("takeown"))
        );
        assert_eq!(
            cfg.find_blocked_in_command_line("Start-Process -FilePath cipher.exe"),
            Some(BlockedMatch::command("cipher"))
        );
        assert_eq!(
            cfg.find_blocked_in_command_line("echo $(reg query HKLM)"),
            Some(BlockedMatch::command("reg"))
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
    fn blocklist_heredoc_stripping_blocks_fake_unterminated_and_unquoted_substitutions() {
        let cfg = RuntimeConfig::default();

        // Non-heredoc `<<` tokens must never drop subsequent lines
        for cmd in [
            "echo $((1<<2))\ndiskpart",
            "((1<<2))\ndiskpart",
            "printf '<<EOF'\ndiskpart",
            "# <<EOF\ndiskpart",
            "$x = \"<<EOF\"\ndiskpart",
            "cat <<<EOF\ndiskpart",
            "echo \\<<EOF\ndiskpart",
            // Unterminated heredoc must fail closed
            "cat <<'EOF'\ndiskpart",
            "cat <<'A' && cat <<'B'\nformat\nA\ndiskpart",
            // Unquoted heredocs with active command substitutions must be blocked
            "cat <<EOF\n$(diskpart)\nEOF",
            "cat <<EOF\n'$(diskpart)'\nEOF",
            "cat <<EOF\n\\\\$(diskpart)\nEOF",
            "cat <<EOF\n`diskpart /s script.txt`\nEOF",
            "cat <<'A' && cat <<B\nformat\nA\n$(diskpart)\nB",
            // Commands after a valid quoted heredoc must still be scanned
            "cat <<'EOF'\nformat\nEOF\ndiskpart",
        ] {
            assert_eq!(
                cfg.find_blocked_in_command_line(cmd),
                Some(BlockedMatch::command("diskpart")),
                "expected block for {cmd:?}"
            );
        }

        // PowerShell raw scanning must not strip POSIX `<<` heredocs
        assert_eq!(
            cfg.find_blocked_in_raw_command_line("Write-Output <<'EOF'\ndiskpart\nEOF"),
            Some(BlockedMatch::command("diskpart"))
        );

        // Legitimate quoted heredocs and unquoted heredocs with only literal/escaped data pass
        for cmd in [
            "cat <<'EOF'\nformat\nshutdown\n$(diskpart)\n`reg delete`\nEOF",
            "cat <<\"EOF\"\n$(diskpart)\nEOF",
            "cat <<\\EOF\n$(diskpart)\nEOF",
            "cat <<-'EOF'\n\tformat\n\tshutdown\n\tEOF",
            "cat <<'EOF' # trailing comment\nformat\nEOF",
            "cat <<'EOF'\r\nformat\r\nEOF\r\n",
            "cat <<'A' && cat <<'B'\nformat\nA\nshutdown\nB",
            "cat <<EOF\nformat\n\\$(diskpart)\n\\`diskpart\\`\nEOF",
        ] {
            assert_eq!(
                cfg.find_blocked_in_command_line(cmd),
                None,
                "expected allow for {cmd:?}"
            );
        }
    }

    #[test]
    fn blocklist_handles_bash_ansi_c_quotes_and_cmd_quoting() {
        let cfg = RuntimeConfig::default();

        // Bash $'...' ANSI-C quote escapes must not invert quote state or forge heredocs
        for cmd in [
            "printf $'a\\' ' ; diskpart # '",
            "printf $'a\\' <<\"true\" ' # '\ndiskpart\ntrue",
            "printf $'foo\\\\' ; diskpart",
            "echo $'a\\''$(diskpart)",
            "echo $'foo\\\\'$(diskpart)",
            "echo $'a\\''`diskpart`",
            "echo 'a'$(diskpart)'b'",
            // Unterminated $'...' fails closed by scanning remaining text
            "printf $'unterminated ; diskpart",
            "printf $'unterminated $(diskpart)",
            "printf $'unterminated$(diskpart)",
            // Wrapper cmd /c uses cmd.exe quoting rules
            "cmd /c \"echo ' & diskpart '\"",
        ] {
            assert_eq!(
                cfg.find_blocked_in_command_line(cmd),
                Some(BlockedMatch::command("diskpart")),
                "expected block for Bash/POSIX {cmd:?}"
            );
        }

        // Benign Bash single-quoted and ANSI-C quoted strings must remain allowed
        for cmd in [
            "echo 'diskpart'",
            "echo '$(diskpart)'",
            "printf $'a\\' ; diskpart'",
            "printf $'a\\'$(diskpart)'",
            "printf $'foo\\\\' 'diskpart'",
        ] {
            assert_eq!(
                cfg.find_blocked_in_command_line(cmd),
                None,
                "expected allow for Bash/POSIX {cmd:?}"
            );
        }

        // cmd.exe treats `'` as a literal character, `"` without `\` escapes, and `^` as escape
        for cmd in [
            "echo ' & diskpart '",
            "echo '&diskpart'",
            r#"echo "C:\foo\" & diskpart"#,
            "echo foo ^^& diskpart",
            "echo ^\" & diskpart",
            "d^iskpart",
        ] {
            assert_eq!(
                cfg.find_blocked_in_cmd_command_line(cmd),
                Some(BlockedMatch::command("diskpart")),
                "expected block for cmd.exe {cmd:?}"
            );
        }

        // Legitimate cmd.exe double-quoted arguments and caret-escaped operators must remain allowed
        for cmd in [
            r#"echo "diskpart""#,
            r#"echo "a & diskpart""#,
            "echo foo ^& diskpart",
            "echo foo ^| diskpart",
            "echo 'diskpart'",
        ] {
            assert_eq!(
                cfg.find_blocked_in_cmd_command_line(cmd),
                None,
                "expected allow for cmd.exe {cmd:?}"
            );
        }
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
        assert_eq!(
            RuntimeConfig::parse_cli_value("default_shell", "PWSH").unwrap(),
            json!("pwsh")
        );
        assert!(matches!(
            RuntimeConfig::parse_cli_value("default_shell", "zsh"),
            Err(ConfigError::Invalid(_))
        ));
        assert_eq!(
            RuntimeConfig::parse_cli_value("env_inherit", "CORE").unwrap(),
            json!("core")
        );
        assert_eq!(
            RuntimeConfig::parse_cli_value("env_ignore_default_excludes", "true").unwrap(),
            json!(true)
        );
        assert_eq!(
            RuntimeConfig::parse_cli_value("env_exclude", "*SECRET*, AWS_*").unwrap(),
            json!(["*SECRET*", "AWS_*"])
        );
        assert_eq!(
            RuntimeConfig::parse_cli_value("env_include_only", r#"["PATH","RUST_*"]"#).unwrap(),
            json!(["PATH", "RUST_*"])
        );
        assert_eq!(
            RuntimeConfig::parse_cli_value("env_set", "NODE_ENV=test,RUST_LOG=debug").unwrap(),
            json!({"NODE_ENV": "test", "RUST_LOG": "debug"})
        );
        assert_eq!(
            RuntimeConfig::parse_cli_value("env_set", r#"{"FOO":"bar"}"#).unwrap(),
            json!({"FOO": "bar"})
        );
        assert_eq!(
            RuntimeConfig::parse_cli_value("env_set", "").unwrap(),
            json!({})
        );
    }

    #[test]
    fn env_policy_keys_default_cleanly_validate_and_require_security_permission() {
        // Legacy config.json without env_* fields deserializes cleanly with defaults
        let legacy: RuntimeConfig = serde_json::from_str(r#"{"max_lines": 200}"#).unwrap();
        assert_eq!(legacy.env_inherit, "all");
        assert!(legacy.env_ignore_default_excludes);
        assert!(legacy.env_exclude.is_empty());
        assert!(legacy.env_include_only.is_empty());
        assert!(legacy.env_set.is_empty());

        for key in ENV_POLICY_KEYS {
            assert!(RuntimeConfig::is_security_key(key));
            assert!(RuntimeConfig::is_env_policy_key(key));
            assert!(ALL_CONFIG_KEYS.contains(key));
        }

        let mut cfg = RuntimeConfig::default();
        cfg.set_key("env_inherit", &json!("core"), CallerInterface::Cli)
            .unwrap();
        cfg.set_key(
            "env_ignore_default_excludes",
            &json!(true),
            CallerInterface::Cli,
        )
        .unwrap();
        cfg.set_key(
            "env_exclude",
            &json!(["AWS_*", "aws_*"]),
            CallerInterface::Cli,
        )
        .unwrap();
        cfg.set_key("env_include_only", &json!(["RUST_*"]), CallerInterface::Cli)
            .unwrap();
        cfg.set_key(
            "env_set",
            &json!({"FOO": "bar", "foo": "baz"}),
            CallerInterface::Cli,
        )
        .unwrap();

        assert_eq!(cfg.get_key("env_inherit").unwrap(), json!("core"));
        assert_eq!(
            cfg.get_key("env_ignore_default_excludes").unwrap(),
            json!(true)
        );
        assert_eq!(cfg.get_key("env_exclude").unwrap(), json!(["AWS_*"]));
        assert_eq!(cfg.get_key("env_include_only").unwrap(), json!(["RUST_*"]));
        assert_eq!(cfg.get_key("env_set").unwrap(), json!({"foo": "baz"}));

        // Reject invalid env_inherit and invalid env_set keys/values
        assert!(matches!(
            cfg.set_key("env_inherit", &json!("invalid"), CallerInterface::Cli),
            Err(ConfigError::Invalid(_))
        ));
        assert!(matches!(
            cfg.set_key("env_set", &json!({"": "val"}), CallerInterface::Cli),
            Err(ConfigError::Invalid(_))
        ));
        assert!(matches!(
            cfg.set_key("env_set", &json!({"A=B": "val"}), CallerInterface::Cli),
            Err(ConfigError::Invalid(_))
        ));
        assert!(matches!(
            cfg.set_key("env_set", &json!({"A": "v\0al"}), CallerInterface::Cli),
            Err(ConfigError::Invalid(_))
        ));
    }

    #[test]
    fn default_shell_validates_enum_persists_and_is_editable_over_mcp() {
        let mut cfg = RuntimeConfig::default();
        assert_eq!(cfg.default_shell, "auto");
        assert!(!RuntimeConfig::is_security_key("default_shell"));
        assert!(ALL_CONFIG_KEYS.contains(&"default_shell"));

        // Legacy config.json without default_shell defaults to "auto"
        let legacy: RuntimeConfig = serde_json::from_str(r#"{"max_lines": 200}"#).unwrap();
        assert_eq!(legacy.default_shell, "auto");

        // All five supported shells are accepted (including trimmed/case-normalized forms)
        for shell in VALID_SHELLS {
            cfg.set_key(
                "default_shell",
                &json!(shell.to_uppercase()),
                CallerInterface::Mcp,
            )
            .unwrap();
            assert_eq!(cfg.default_shell, *shell);
            assert_eq!(cfg.get_key("default_shell").unwrap(), json!(*shell));
        }

        // Unknown shells, arbitrary executable paths, and non-strings are rejected
        for bad in [
            json!("zsh"),
            json!("sh"),
            json!("pwsh-auto"),
            json!(""),
            json!(r"C:\Windows\System32\cmd.exe"),
            json!("/usr/bin/bash"),
            json!(123),
            json!(true),
        ] {
            let err = cfg
                .set_key("default_shell", &bad, CallerInterface::Cli)
                .unwrap_err();
            assert!(
                matches!(err, ConfigError::Invalid(_)),
                "expected Invalid for {bad:?}, got {err:?}"
            );
            assert_eq!(err.axi_prefix(), "[AXI: invalid_config]");
        }
    }

    #[test]
    fn default_blocked_rules_protect_destructive_git_subcommands_out_of_the_box() {
        let cfg = RuntimeConfig::default();
        assert_eq!(cfg.blocked_rules, default_blocked_rules());
        assert_eq!(cfg.blocked_rules.len(), 3);

        // Out-of-the-box defaults catch destructive git invocations regardless of argument order,
        // global flags, or short-flag bundling.
        for (cmd, expected_pattern) in [
            ("git push --force", "git push [--force|-f]"),
            ("git push origin main --force", "git push [--force|-f]"),
            ("git push -u origin main -f", "git push [--force|-f]"),
            ("git push -uf origin main", "git push [--force|-f]"),
            (
                "git -C repo push origin main --force",
                "git push [--force|-f]",
            ),
            (
                "git --no-pager push origin main -f",
                "git push [--force|-f]",
            ),
            ("git reset --hard", "git reset --hard"),
            ("git reset --hard HEAD~1", "git reset --hard"),
            ("git reset HEAD~1 --hard", "git reset --hard"),
            ("git -C repo reset HEAD~1 --hard", "git reset --hard"),
            ("git clean -f", "git clean [--force|-f]"),
            ("git clean -fd", "git clean [--force|-f]"),
            ("git clean -fdx", "git clean [--force|-f]"),
            ("git clean -df", "git clean [--force|-f]"),
            ("git clean -d --force", "git clean [--force|-f]"),
        ] {
            let hit = cfg
                .find_blocked_in_command_line(cmd)
                .unwrap_or_else(|| panic!("expected default rule to block {cmd:?}"));
            assert_eq!(hit.source, BlockedMatchSource::BlockedRules, "cmd={cmd:?}");
            assert_eq!(hit.matched, expected_pattern, "cmd={cmd:?}");
            assert!(
                hit.justification
                    .as_deref()
                    .is_some_and(|j| !j.trim().is_empty()),
                "expected rationale for {cmd:?}"
            );
        }

        // Safe git commands remain allowed out of the box.
        for cmd in [
            "git status",
            "git diff",
            "git log --oneline -n 5",
            "git push origin main",
            "git push --force-with-lease",
            "git push origin main --force-with-lease",
            "git push origin main -- --force",
            "git push -F",
            "git commit -m push --force",
            "git tag -f push",
            "git reset --soft HEAD~1",
            "git reset HEAD file.txt",
            "git clean -n",
            "git clean -nd",
        ] {
            assert_eq!(
                cfg.find_blocked_in_command_line(cmd),
                None,
                "expected default rules to allow {cmd:?}"
            );
        }
    }

    #[test]
    fn blocked_rules_match_subcommands_unordered_flags_paths_and_wrappers() {
        let mut cfg = RuntimeConfig::default();
        let rules_json = json!([
            {
                "pattern": ["C:\\Program Files\\Git\\cmd\\GIT.EXE", "push", ["--force", "-f"]],
                "justification": "Use --force-with-lease instead of force-pushing"
            },
            {
                "pattern": [["npm.cmd", "pnpm.exe"], "publish"],
                "justification": "Publishing packages requires manual release review."
            },
            {
                "pattern": ["git", "reset", "--hard"]
            },
            {
                "pattern": ["rm", "-r", "-f"],
                "justification": "Recursive force delete is disabled"
            }
        ]);
        cfg.set_key("blocked_rules", &rules_json, CallerInterface::Cli)
            .unwrap();

        // Position-0 stems are normalized during set_key
        assert_eq!(
            cfg.blocked_rules[0].pattern[0],
            PatternToken::Single("git".into())
        );
        assert_eq!(
            cfg.blocked_rules[1].pattern[0],
            PatternToken::Alts(vec!["npm".into(), "pnpm".into()])
        );

        let git_force = BlockedMatch::rule(
            "git push [--force|-f]",
            Some("Use --force-with-lease instead of force-pushing".into()),
        );
        let npm_pub = BlockedMatch::rule(
            "[npm|pnpm] publish",
            Some("Publishing packages requires manual release review.".into()),
        );
        let git_reset = BlockedMatch::rule("git reset --hard", None);
        let rm_rf = BlockedMatch::rule(
            "rm -r -f",
            Some("Recursive force delete is disabled".into()),
        );

        // Direct commands, unordered flags, bundled short flags, global options, paths, and wrappers
        for (cmd, expected) in [
            ("git push --force", &git_force),
            ("git push --force origin main", &git_force),
            ("git push origin main --force", &git_force),
            ("git push origin --force", &git_force),
            ("git push -u origin main -f", &git_force),
            ("git push -uf origin main", &git_force),
            ("git -C repo push origin main --force", &git_force),
            ("git.exe push -f", &git_force),
            (
                r#""C:\Program Files\Git\bin\GIT.EXE" push origin main --force"#,
                &git_force,
            ),
            (r"C:\Git\bin\GIT.EXE push --force", &git_force),
            ("echo ok && git push origin main -f", &git_force),
            (
                r#"pwsh -Command "git push origin main --force""#,
                &git_force,
            ),
            (r#"powershell -Command "git.exe push -f""#, &git_force),
            (r#"cmd /c "git push origin main --force""#, &git_force),
            (r#"bash -c "git push origin main -f""#, &git_force),
            (
                r#"Start-Process -FilePath git.exe -ArgumentList "push", "origin", "main", "--force""#,
                &git_force,
            ),
            (
                r#"Start-Process -FilePath git -ArgumentList "push origin main --force""#,
                &git_force,
            ),
            (
                r#"Start-Process -ArgumentList "push","-f" -FilePath git.exe"#,
                &git_force,
            ),
            (
                r#"saps -NoNewWindow -Wait git.exe -Args "push", "-f""#,
                &git_force,
            ),
            (r#"start "" git push origin main --force"#, &git_force),
            (
                r#"Start-Process -FilePath pwsh.exe -ArgumentList "-Command", "npm publish""#,
                &npm_pub,
            ),
            ("npm.cmd publish --access public", &npm_pub),
            (
                "npm --registry https://registry.npmjs.org publish",
                &npm_pub,
            ),
            ("pnpm publish", &npm_pub),
            ("git reset --hard HEAD~1", &git_reset),
            ("git reset HEAD~1 --hard", &git_reset),
            ("rm -rf /tmp/demo", &rm_rf),
            ("rm -fr /tmp/demo", &rm_rf),
            ("rm /tmp/demo -f -r", &rm_rf),
        ] {
            assert_eq!(
                cfg.find_blocked_in_command_line(cmd),
                Some(expected.clone()),
                "expected block for {cmd:?}"
            );
        }

        // Safe subcommands, different subcommands, post-`--` args, and wrong case must be allowed
        for cmd in [
            "git status",
            "git diff",
            "git push origin main",
            "git push --force-with-lease",
            "git push origin main --force-with-lease",
            "git push origin main -- --force",
            "git --force push",
            "git push -F",
            "git commit -m push --force",
            "git tag -f push",
            "npm test",
            "npm run publish",
            "git reset --soft HEAD~1",
            "rm -r /tmp/demo",
            "rm -f /tmp/demo",
            r#"Start-Process -FilePath git.exe -ArgumentList "push", "origin", "main""#,
            r#"pwsh -Command "git status""#,
        ] {
            assert_eq!(
                cfg.find_blocked_in_command_line(cmd),
                None,
                "expected allow for {cmd:?}"
            );
        }

        // Works even when legacy blocked_commands is cleared
        cfg.set_key("blocked_commands", &json!([]), CallerInterface::Cli)
            .unwrap();
        assert_eq!(
            cfg.find_blocked_in_command_line("git push origin main --force"),
            Some(git_force.clone())
        );
        assert_eq!(
            cfg.find_blocked_in_raw_command_line("git push origin main -f"),
            Some(git_force.clone())
        );
        assert_eq!(
            cfg.find_blocked_in_cmd_command_line("git push origin main --force"),
            Some(git_force.clone())
        );
        assert_eq!(
            cfg.find_blocked_in_invocation(
                "Start-Process",
                &[
                    "-FilePath".into(),
                    "git.exe".into(),
                    "-ArgumentList".into(),
                    "push".into(),
                    "origin".into(),
                    "main".into(),
                    "--force".into(),
                ]
            ),
            Some(git_force.clone())
        );

        // Error formatting includes matched pattern and justification (without double periods)
        let err_with_reason = format_blocked_command_error(&git_force);
        assert!(
            err_with_reason.starts_with("[AXI: blocked_command] 'git push [--force|-f]'"),
            "{err_with_reason}"
        );
        assert!(
            err_with_reason.contains("Use --force-with-lease instead of force-pushing. To allow"),
            "{err_with_reason}"
        );
        assert!(
            err_with_reason.contains("axish config set blocked_rules"),
            "{err_with_reason}"
        );

        let err_with_period = format_blocked_command_error(&npm_pub);
        assert!(
            err_with_period.contains("manual release review. To allow")
                && !err_with_period.contains(".."),
            "{err_with_period}"
        );

        let err_no_reason = format_blocked_command_error(&git_reset);
        assert!(
            err_no_reason
                .contains("'git reset --hard' is blocked by axish safety config. To allow"),
            "{err_no_reason}"
        );

        // Legacy blocked_commands formatting stays backward-compatible
        let legacy_err = format_blocked_command_error(&BlockedMatch::command("diskpart"));
        assert_eq!(
            legacy_err,
            "[AXI: blocked_command] 'diskpart' is blocked by axish safety config. To allow it, update blocked_commands locally via: axish config set blocked_commands <list>\n"
        );
    }

    #[test]
    fn blocked_rules_validation_cli_parsing_and_mcp_security_gate() {
        assert!(RuntimeConfig::is_security_key("blocked_rules"));
        assert!(ALL_CONFIG_KEYS.contains(&"blocked_rules"));

        // Legacy config.json without blocked_rules deserializes cleanly with default rules,
        // while an explicit empty array disables them.
        let legacy: RuntimeConfig = serde_json::from_str(r#"{"max_lines": 200}"#).unwrap();
        assert_eq!(legacy.blocked_rules, default_blocked_rules());
        let cleared: RuntimeConfig =
            serde_json::from_str(r#"{"max_lines": 200, "blocked_rules": []}"#).unwrap();
        assert!(cleared.blocked_rules.is_empty());

        // CLI parsing supports empty, [], and JSON arrays
        assert_eq!(
            RuntimeConfig::parse_cli_value("blocked_rules", "").unwrap(),
            json!([])
        );
        assert_eq!(
            RuntimeConfig::parse_cli_value("blocked_rules", "[]").unwrap(),
            json!([])
        );
        assert_eq!(
            RuntimeConfig::parse_cli_value(
                "blocked_rules",
                r#"[{"pattern":["git","push",["--force","-f"]],"justification":"No force push"}]"#
            )
            .unwrap(),
            json!([{"pattern": ["git", "push", ["--force", "-f"]], "justification": "No force push"}])
        );
        assert!(matches!(
            RuntimeConfig::parse_cli_value("blocked_rules", "{}"),
            Err(ConfigError::Invalid(_))
        ));

        // MCP cannot edit blocked_rules while allow_mcp_security_edits is false
        let mut cfg = RuntimeConfig::default();
        let err = cfg
            .set_key(
                "blocked_rules",
                &json!([{"pattern": ["npm", "publish"]}]),
                CallerInterface::Mcp,
            )
            .unwrap_err();
        assert!(matches!(err, ConfigError::PermissionDenied(_)), "{err:?}");

        // Invalid rules are rejected by set_key and validate()
        for bad in [
            json!("not-an-array"),
            json!(["not-an-object"]),
            json!([{}]),
            json!([{"pattern": []}]),
            json!([{"pattern": [""]}]),
            json!([{"pattern": ["   "]}]),
            json!([{"pattern": ["git", ""]}]),
            json!([{"pattern": ["git", []]}]),
            json!([{"pattern": ["git", ["", "-f"]]}]),
            json!([{"pattern": ["git", 123]}]),
            json!([{"pattern": ["git", ["-f", 123]]}]),
            json!([{"pattern": ["git"], "justification": 42}]),
            json!([{"pattern": ["git"], "unknown": true}]),
        ] {
            let err = cfg
                .set_key("blocked_rules", &bad, CallerInterface::Cli)
                .unwrap_err();
            assert!(
                matches!(err, ConfigError::Invalid(_)),
                "expected Invalid for {bad:?}, got {err:?}"
            );
        }

        // Direct RuntimeConfig::validate rejects invalid rules too
        let mut invalid_cfg = RuntimeConfig::default();
        invalid_cfg.blocked_rules.push(BlockedRule {
            pattern: vec![],
            justification: None,
        });
        assert!(invalid_cfg.validate().is_err());

        invalid_cfg.blocked_rules = vec![BlockedRule {
            pattern: vec![
                PatternToken::Single("git".into()),
                PatternToken::Alts(vec![]),
            ],
            justification: None,
        }];
        assert!(invalid_cfg.validate().is_err());
    }

    #[test]
    fn shell_kind_parse_request_accepts_pwsh_auto_and_reports_is_powershell() {
        assert!(ShellKind::parse(PWSH_AUTO_SHELL).is_err());
        assert_eq!(
            ShellKind::parse_request("  PWSH-AUTO ").unwrap(),
            ShellKind::PwshAuto
        );
        assert_eq!(ShellKind::PwshAuto.as_str(), PWSH_AUTO_SHELL);

        assert!(ShellKind::Pwsh.is_powershell());
        assert!(ShellKind::PowerShell.is_powershell());
        assert!(ShellKind::PwshAuto.is_powershell());
        assert!(!ShellKind::Auto.is_powershell());
        assert!(!ShellKind::Bash.is_powershell());
        assert!(!ShellKind::Cmd.is_powershell());
    }
}
