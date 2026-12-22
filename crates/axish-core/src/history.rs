use std::collections::VecDeque;
use std::fs::{self, OpenOptions};
use std::io::{self, BufRead, Write};
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::axi::default_data_dir;

/// Maximum number of tool call entries kept in memory (and retained on file trim).
pub const MAX_HISTORY_ENTRIES: usize = 1_000;

/// Maximum byte length of each stored output preview (4 KiB).
pub const MAX_STORED_OUTPUT_BYTES: usize = 4 * 1024;

/// Maximum byte size of `tool-history.jsonl` before trimming (5 MiB).
pub const MAX_HISTORY_FILE_BYTES: u64 = 5 * 1024 * 1024;

/// Maximum byte length of summarized tool arguments stored in a history entry.
pub const MAX_ARGUMENT_SUMMARY_BYTES: usize = 1024;

/// Default number of entries returned by `get_recent_tool_calls` when `max_results` is omitted.
pub const DEFAULT_RECENT_LIMIT: usize = 50;

/// Tool name excluded from history recording to avoid recursive log growth.
pub const EXCLUDED_HISTORY_TOOL: &str = "get_recent_tool_calls";

const TRUNCATION_SUFFIX: &str = "\n...[truncated]";
const REDACTED: &str = "[REDACTED]";

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ToolCallRecord {
    /// RFC 3339 / ISO-8601 UTC timestamp, e.g. `2026-12-22T23:19:18.123Z`.
    pub timestamp: String,
    /// Unix epoch milliseconds for deterministic ordering and `since` filtering.
    #[serde(default)]
    pub timestamp_ms: u64,
    /// MCP tool name (e.g. `exec`, `search`, `read_log`, `job`).
    pub tool_name: String,
    /// Compact, redacted summary of tool arguments (never includes raw `env` maps).
    pub arguments: String,
    /// Exit code when applicable.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub exit_code: Option<i32>,
    /// True if the tool call returned an error or non-zero exit status.
    pub is_error: bool,
    /// Execution route (e.g. `builtin`, `rg-inproc`, `python-warm`, `fallback`, `local`).
    pub route: String,
    /// Wall-clock or execution duration in milliseconds.
    pub duration_ms: u64,
    /// Redacted output preview capped at `MAX_STORED_OUTPUT_BYTES`.
    pub output_preview: String,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ToolHistoryFilter {
    #[serde(default)]
    pub max_results: Option<usize>,
    #[serde(default)]
    pub tool_name: Option<String>,
    #[serde(default)]
    pub since: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ToolHistoryResponse {
    pub total_stored: usize,
    pub returned: usize,
    pub entries: Vec<ToolCallRecord>,
}

pub struct ToolHistory {
    path: PathBuf,
    entries: VecDeque<ToolCallRecord>,
    max_entries: usize,
    max_file_bytes: u64,
}

impl ToolHistory {
    pub fn default_path() -> PathBuf {
        default_data_dir().join("tool-history.jsonl")
    }

    pub fn load(path: PathBuf) -> Self {
        Self::load_with_limits(path, MAX_HISTORY_ENTRIES, MAX_HISTORY_FILE_BYTES)
    }

    pub fn load_with_limits(path: PathBuf, max_entries: usize, max_file_bytes: u64) -> Self {
        let mut entries = VecDeque::with_capacity(max_entries.min(MAX_HISTORY_ENTRIES));
        if let Ok(file) = fs::File::open(&path) {
            let reader = io::BufReader::new(file);
            for line in reader.lines().map_while(Result::ok) {
                let trimmed = line.trim();
                if trimmed.is_empty() {
                    continue;
                }
                if let Ok(mut record) = serde_json::from_str::<ToolCallRecord>(trimmed) {
                    if record.timestamp_ms == 0 {
                        if let Some(ms) = parse_timestamp_ms(&record.timestamp) {
                            record.timestamp_ms = ms;
                        }
                    }
                    if max_entries > 0 {
                        if entries.len() >= max_entries {
                            entries.pop_front();
                        }
                        entries.push_back(record);
                    }
                }
            }
        }
        Self {
            path,
            entries,
            max_entries,
            max_file_bytes,
        }
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    pub fn len(&self) -> usize {
        self.entries.len()
    }

    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    /// Records a completed tool call in memory and appends it to `tool-history.jsonl`.
    /// Calls to `get_recent_tool_calls` are silently skipped to prevent recursive growth.
    /// Disk write errors are returned to the caller so they can be ignored without failing tool execution.
    pub fn record(&mut self, mut record: ToolCallRecord) -> io::Result<()> {
        if record.tool_name == EXCLUDED_HISTORY_TOOL {
            return Ok(());
        }

        if record.timestamp_ms == 0 {
            record.timestamp_ms = parse_timestamp_ms(&record.timestamp).unwrap_or_else(now_ms);
        }
        if record.timestamp.is_empty() {
            record.timestamp = format_utc_timestamp_ms(record.timestamp_ms);
        }

        record.arguments = truncate_utf8_bytes(
            &redact_secrets(&record.arguments),
            MAX_ARGUMENT_SUMMARY_BYTES,
        );
        record.output_preview = truncate_utf8_bytes(
            &redact_secrets(&record.output_preview),
            MAX_STORED_OUTPUT_BYTES,
        );

        if self.max_entries > 0 {
            while self.entries.len() >= self.max_entries {
                self.entries.pop_front();
            }
            self.entries.push_back(record.clone());
        }

        self.append_and_maybe_trim(&record)
    }

    /// Queries stored history filtered by `tool_name`, `since`, and `max_results`.
    /// Returns the most recent matching slice ordered from oldest to newest.
    pub fn query(&self, filter: &ToolHistoryFilter) -> Result<ToolHistoryResponse, String> {
        let since_ms = match filter.since.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
            Some(raw) => Some(
                parse_timestamp_ms(raw)
                    .ok_or_else(|| format!("invalid `since` timestamp: {raw} (expected ISO-8601 UTC like 2026-12-22T15:00:00Z or Unix epoch milliseconds)"))?,
            ),
            None => None,
        };

        let tool_filter = filter
            .tool_name
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty());

        let limit = filter
            .max_results
            .unwrap_or(DEFAULT_RECENT_LIMIT)
            .min(self.max_entries.max(MAX_HISTORY_ENTRIES));

        let mut matched: Vec<ToolCallRecord> = self
            .entries
            .iter()
            .filter(|entry| {
                if let Some(name) = tool_filter {
                    if entry.tool_name != name {
                        return false;
                    }
                }
                if let Some(min_ms) = since_ms {
                    let entry_ms = if entry.timestamp_ms > 0 {
                        entry.timestamp_ms
                    } else {
                        parse_timestamp_ms(&entry.timestamp).unwrap_or(0)
                    };
                    if entry_ms < min_ms {
                        return false;
                    }
                }
                true
            })
            .cloned()
            .collect();

        if matched.len() > limit {
            let drain_count = matched.len() - limit;
            matched.drain(..drain_count);
        }

        Ok(ToolHistoryResponse {
            total_stored: self.entries.len(),
            returned: matched.len(),
            entries: matched,
        })
    }

    fn append_and_maybe_trim(&mut self, record: &ToolCallRecord) -> io::Result<()> {
        if let Some(parent) = self.path.parent() {
            fs::create_dir_all(parent)?;
        }
        let line = serde_json::to_string(record)
            .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))?;
        {
            let mut file = OpenOptions::new()
                .create(true)
                .append(true)
                .open(&self.path)?;
            file.write_all(line.as_bytes())?;
            file.write_all(b"\n")?;
            file.flush()?;
        }

        if let Ok(meta) = fs::metadata(&self.path) {
            if meta.len() > self.max_file_bytes {
                self.trim_file()?;
            }
        }
        Ok(())
    }

    fn trim_file(&mut self) -> io::Result<()> {
        // Keep the newest entries that fit within `max_file_bytes`.
        let mut serialized_rev: Vec<String> = Vec::with_capacity(self.entries.len());
        let mut total_bytes: u64 = 0;

        for entry in self.entries.iter().rev() {
            let line = serde_json::to_string(entry)
                .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))?;
            let line_bytes = (line.len() + 1) as u64;
            if total_bytes + line_bytes > self.max_file_bytes && !serialized_rev.is_empty() {
                break;
            }
            if line_bytes > self.max_file_bytes {
                break;
            }
            total_bytes += line_bytes;
            serialized_rev.push(line);
        }
        serialized_rev.reverse();

        // Keep in-memory entries aligned with the trimmed file if the byte cap dropped extra lines.
        let keep_count = serialized_rev.len();
        while self.entries.len() > keep_count {
            self.entries.pop_front();
        }

        let tmp = self.path.with_extension("jsonl.tmp");
        {
            let mut out = io::BufWriter::new(fs::File::create(&tmp)?);
            for line in &serialized_rev {
                out.write_all(line.as_bytes())?;
                out.write_all(b"\n")?;
            }
            out.flush()?;
        }
        fs::rename(tmp, &self.path)
    }
}

/// Returns the current Unix epoch timestamp in milliseconds.
pub fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis() as u64
}

/// Formats Unix epoch milliseconds as an RFC 3339 / ISO-8601 UTC timestamp (`YYYY-MM-DDTHH:MM:SS.sssZ`).
pub fn format_utc_timestamp_ms(epoch_ms: u64) -> String {
    let total_secs = (epoch_ms / 1000) as i64;
    let millis = epoch_ms % 1000;
    let days = total_secs.div_euclid(86_400);
    let secs_of_day = total_secs.rem_euclid(86_400);
    let (year, month, day) = civil_from_days(days);
    let hour = secs_of_day / 3600;
    let minute = (secs_of_day % 3600) / 60;
    let second = secs_of_day % 60;
    format!("{year:04}-{month:02}-{day:02}T{hour:02}:{minute:02}:{second:02}.{millis:03}Z")
}

/// Parses an ISO-8601 / RFC 3339 timestamp (`YYYY-MM-DDTHH:MM:SS[.sss](Z|±HH:MM)`) or
/// numeric Unix epoch milliseconds into Unix epoch milliseconds.
pub fn parse_timestamp_ms(input: &str) -> Option<u64> {
    let s = input.trim();
    if s.is_empty() {
        return None;
    }
    if s.bytes().all(|b| b.is_ascii_digit()) {
        return s.parse::<u64>().ok();
    }

    // Minimum form: "YYYY-MM-DDTHH:MM:SSZ" (20 chars)
    let bytes = s.as_bytes();
    if bytes.len() < 19 {
        return None;
    }
    if bytes[4] != b'-'
        || bytes[7] != b'-'
        || (bytes[10] != b'T' && bytes[10] != b't' && bytes[10] != b' ')
        || bytes[13] != b':'
        || bytes[16] != b':'
    {
        return None;
    }

    let year: i64 = s[0..4].parse().ok()?;
    let month: u32 = s[5..7].parse().ok()?;
    let day: u32 = s[8..10].parse().ok()?;
    let hour: u32 = s[11..13].parse().ok()?;
    let minute: u32 = s[14..16].parse().ok()?;
    let second: u32 = s[17..19].parse().ok()?;

    if !(1..=12).contains(&month)
        || !(1..=days_in_month(year, month)).contains(&day)
        || hour > 23
        || minute > 59
        || second > 59
    {
        return None;
    }

    let mut rest = &s[19..];
    let mut millis: u64 = 0;

    if let Some(after_dot) = rest.strip_prefix('.') {
        let frac_len = after_dot.bytes().take_while(|b| b.is_ascii_digit()).count();
        if frac_len == 0 {
            return None;
        }
        let frac_str = &after_dot[..frac_len];
        // Normalize fractional seconds to milliseconds (first 3 digits, zero-padded on right).
        let mut ms_val = 0u64;
        for (i, b) in frac_str.bytes().take(3).enumerate() {
            let digit = (b - b'0') as u64;
            let mult = match i {
                0 => 100,
                1 => 10,
                _ => 1,
            };
            ms_val += digit * mult;
        }
        millis = ms_val;
        rest = &after_dot[frac_len..];
    }

    let offset_secs: i64 = if rest.is_empty() || rest == "Z" || rest == "z" {
        0
    } else if (rest.starts_with('+') || rest.starts_with('-')) && rest.len() == 6 {
        let sign: i64 = if rest.starts_with('+') { 1 } else { -1 };
        if rest.as_bytes()[3] != b':' {
            return None;
        }
        let off_h: i64 = rest[1..3].parse().ok()?;
        let off_m: i64 = rest[4..6].parse().ok()?;
        if off_h > 23 || off_m > 59 {
            return None;
        }
        sign * (off_h * 3600 + off_m * 60)
    } else {
        return None;
    };

    let days = days_from_civil(year, month, day);
    let secs =
        days * 86_400 + (hour as i64) * 3600 + (minute as i64) * 60 + (second as i64) - offset_secs;
    if secs < 0 {
        return None;
    }
    Some((secs as u64).saturating_mul(1000).saturating_add(millis))
}

fn is_leap_year(year: i64) -> bool {
    (year % 4 == 0 && year % 100 != 0) || (year % 400 == 0)
}

fn days_in_month(year: i64, month: u32) -> u32 {
    match month {
        1 | 3 | 5 | 7 | 8 | 10 | 12 => 31,
        4 | 6 | 9 | 11 => 30,
        2 => {
            if is_leap_year(year) {
                29
            } else {
                28
            }
        }
        _ => 0,
    }
}

/// Howard Hinnant's civil-from-days algorithm (days since 1970-01-01 -> (year, month, day)).
fn civil_from_days(z: i64) -> (i64, u32, u32) {
    let z = z + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = (z - era * 146_097) as u64;
    let yoe = (doe - doe / 1460 + doe / 36524 - doe / 146_096) / 365;
    let y = (yoe as i64) + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let y = y + i64::from(m <= 2);
    (y, m as u32, d as u32)
}

/// Howard Hinnant's days-from-civil algorithm ((year, month, day) -> days since 1970-01-01).
fn days_from_civil(year: i64, month: u32, day: u32) -> i64 {
    let y = year - i64::from(month <= 2);
    let era = if y >= 0 { y } else { y - 399 } / 400;
    let yoe = (y - era * 400) as u64;
    let m = month as u64;
    let doy = (153 * (if m > 2 { m - 3 } else { m + 9 }) + 2) / 5 + (day as u64) - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    era * 146_097 + (doe as i64) - 719_468
}

/// Truncates `text` to at most `max_bytes` UTF-8 bytes on a valid char boundary.
pub fn truncate_utf8_bytes(text: &str, max_bytes: usize) -> String {
    if text.len() <= max_bytes {
        return text.to_string();
    }
    if max_bytes <= TRUNCATION_SUFFIX.len() {
        let mut end = max_bytes;
        while end > 0 && !text.is_char_boundary(end) {
            end -= 1;
        }
        return text[..end].to_string();
    }
    let mut end = max_bytes - TRUNCATION_SUFFIX.len();
    while end > 0 && !text.is_char_boundary(end) {
        end -= 1;
    }
    let mut out = String::with_capacity(end + TRUNCATION_SUFFIX.len());
    out.push_str(&text[..end]);
    out.push_str(TRUNCATION_SUFFIX);
    out
}

/// Summarizes MCP tool arguments into a compact, redacted string while stripping any `env` field.
pub fn summarize_arguments(args: &Value) -> String {
    let sanitized = sanitize_arg_value(args);
    let raw = match sanitized {
        Value::Object(ref map) if map.is_empty() => "{}".to_string(),
        _ => serde_json::to_string(&sanitized).unwrap_or_else(|_| "{}".to_string()),
    };
    truncate_utf8_bytes(&raw, MAX_ARGUMENT_SUMMARY_BYTES)
}

fn sanitize_arg_value(value: &Value) -> Value {
    match value {
        Value::Object(map) => {
            let mut out = serde_json::Map::new();
            for (k, v) in map {
                if k.eq_ignore_ascii_case("env") {
                    continue;
                }
                if is_secret_key_name(k) {
                    out.insert(k.clone(), Value::String(REDACTED.to_string()));
                } else {
                    out.insert(k.clone(), sanitize_arg_value(v));
                }
            }
            Value::Object(out)
        }
        Value::Array(arr) => Value::Array(arr.iter().map(sanitize_arg_value).collect()),
        Value::String(s) => Value::String(redact_secrets(s)),
        other => other.clone(),
    }
}

/// Redacts common secret patterns (bearer/basic tokens, API keys, inline password/token flags,
/// secret key/value assignments, and URL credentials) before writing to disk.
pub fn redact_secrets(input: &str) -> String {
    let step1 = redact_url_credentials(input);
    let step2 = redact_auth_schemes(&step1);
    let step3 = redact_cli_secret_flags(&step2);
    let step4 = redact_kv_secrets(&step3);
    redact_known_key_prefixes(&step4)
}

fn is_token_char(b: u8) -> bool {
    b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-' | b'.' | b'+' | b'/' | b'=' | b'~' | b':')
}

fn is_secret_value_char(b: u8) -> bool {
    !b.is_ascii_whitespace()
        && !matches!(
            b,
            b'"' | b'\'' | b',' | b';' | b')' | b']' | b'}' | b'&' | b'|' | b'<' | b'>'
        )
}

fn scan_value_span(bytes: &[u8], start: usize) -> usize {
    if start >= bytes.len() {
        return start;
    }
    if bytes[start] == b'"' || bytes[start] == b'\'' {
        let quote = bytes[start];
        let mut i = start + 1;
        while i < bytes.len() {
            if bytes[i] == b'\\' && i + 1 < bytes.len() {
                i += 2;
                continue;
            }
            if bytes[i] == quote {
                return i + 1;
            }
            i += 1;
        }
        return bytes.len();
    }
    let mut i = start;
    while i < bytes.len() && is_secret_value_char(bytes[i]) {
        i += 1;
    }
    i
}

/// Redacts `scheme://user:password@host` -> `scheme://user:[REDACTED]@host`.
fn redact_url_credentials(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    let mut pos = 0;
    while let Some(rel) = input[pos..].find("://") {
        let scheme_end = pos + rel + 3;
        out.push_str(&input[pos..scheme_end]);
        pos = scheme_end;

        // Scan up to whitespace, quote, or path separator to see if `@` appears in authority.
        let auth_end = input[pos..]
            .find(|c: char| {
                c.is_whitespace() || matches!(c, '/' | '?' | '#' | '"' | '\'' | ',' | ';')
            })
            .map(|r| pos + r)
            .unwrap_or(input.len());
        let authority = &input[pos..auth_end];
        if let Some(at_rel) = authority.rfind('@') {
            let userinfo = &authority[..at_rel];
            if let Some(colon_rel) = userinfo.find(':') {
                out.push_str(&userinfo[..=colon_rel]);
                out.push_str(REDACTED);
                out.push_str(&authority[at_rel..]);
                pos = auth_end;
                continue;
            }
        }
        out.push_str(authority);
        pos = auth_end;
    }
    out.push_str(&input[pos..]);
    out
}

/// Redacts `Bearer <token>` and `Basic <token>` (case-insensitive).
fn redact_auth_schemes(input: &str) -> String {
    let bytes = input.as_bytes();
    let lower = input.to_ascii_lowercase();
    let lower_bytes = lower.as_bytes();
    let mut out = String::with_capacity(input.len());
    let mut i = 0;

    while i < bytes.len() {
        let matched_len = if lower_bytes[i..].starts_with(b"bearer ") {
            Some(7)
        } else if lower_bytes[i..].starts_with(b"basic ") {
            Some(6)
        } else {
            None
        };

        if let Some(prefix_len) = matched_len {
            let boundary_ok = i == 0 || !bytes[i - 1].is_ascii_alphanumeric();
            if boundary_ok {
                let mut val_start = i + prefix_len;
                while val_start < bytes.len() && bytes[val_start] == b' ' {
                    val_start += 1;
                }
                let mut val_end = val_start;
                while val_end < bytes.len() && is_token_char(bytes[val_end]) {
                    val_end += 1;
                }
                if val_end > val_start && &input[val_start..val_end] != REDACTED {
                    out.push_str(&input[i..val_start]);
                    out.push_str(REDACTED);
                    i = val_end;
                    continue;
                }
            }
        }

        let ch = input[i..].chars().next().unwrap();
        out.push(ch);
        i += ch.len_utf8();
    }
    out
}

/// Redacts inline CLI flags such as `--password <val>`, `--password=<val>`, `--token <val>`,
/// `--api-key=<val>`, `--secret <val>`, `-p=<val>`.
fn redact_cli_secret_flags(input: &str) -> String {
    const FLAGS: &[&str] = &[
        "--password",
        "--passwd",
        "--pass",
        "--token",
        "--access-token",
        "--auth-token",
        "--api-key",
        "--apikey",
        "--secret",
        "--client-secret",
        "--auth",
        "-p=",
    ];

    let bytes = input.as_bytes();
    let lower = input.to_ascii_lowercase();
    let lower_bytes = lower.as_bytes();
    let mut out = String::with_capacity(input.len());
    let mut i = 0;

    while i < bytes.len() {
        let boundary_ok = i == 0
            || bytes[i - 1].is_ascii_whitespace()
            || matches!(bytes[i - 1], b'"' | b'\'' | b'(');
        if boundary_ok {
            let mut found = None;
            for flag in FLAGS {
                if lower_bytes[i..].starts_with(flag.as_bytes()) {
                    let after = i + flag.len();
                    if flag.ends_with('=') {
                        found = Some((after, after));
                        break;
                    }
                    if after < bytes.len() && (bytes[after] == b'=' || bytes[after] == b' ') {
                        let mut val_start = after + 1;
                        while val_start < bytes.len() && bytes[val_start] == b' ' {
                            val_start += 1;
                        }
                        found = Some((val_start, val_start));
                        break;
                    }
                }
            }

            if let Some((prefix_end, val_start)) = found {
                let val_end = scan_value_span(bytes, val_start);
                if val_end > val_start {
                    out.push_str(&input[i..prefix_end]);
                    if bytes[val_start] == b'"' || bytes[val_start] == b'\'' {
                        let q = bytes[val_start] as char;
                        out.push(q);
                        out.push_str(REDACTED);
                        out.push(q);
                    } else {
                        out.push_str(REDACTED);
                    }
                    i = val_end;
                    continue;
                }
            }
        }

        let ch = input[i..].chars().next().unwrap();
        out.push(ch);
        i += ch.len_utf8();
    }
    out
}

/// Redacts `KEY=value` and `Header: value` pairs whose key looks like a secret.
fn redact_kv_secrets(input: &str) -> String {
    let bytes = input.as_bytes();
    let mut out = String::with_capacity(input.len());
    let mut i = 0;

    while i < bytes.len() {
        if bytes[i].is_ascii_alphabetic() || bytes[i] == b'_' {
            let boundary_ok = i == 0
                || !(bytes[i - 1].is_ascii_alphanumeric()
                    || bytes[i - 1] == b'_'
                    || bytes[i - 1] == b'-');
            if boundary_ok {
                let mut k_end = i;
                while k_end < bytes.len()
                    && (bytes[k_end].is_ascii_alphanumeric()
                        || bytes[k_end] == b'_'
                        || bytes[k_end] == b'-')
                {
                    k_end += 1;
                }
                let key = &input[i..k_end];
                if is_secret_key_name(key) {
                    // Handle optional closing quote around JSON key: `"api_key": "secret"`
                    let mut sep_pos = k_end;
                    let key_quoted = i > 0
                        && bytes[i - 1] == b'"'
                        && sep_pos < bytes.len()
                        && bytes[sep_pos] == b'"';
                    if key_quoted {
                        sep_pos += 1;
                    }
                    while sep_pos < bytes.len() && bytes[sep_pos] == b' ' {
                        sep_pos += 1;
                    }
                    if sep_pos < bytes.len() && (bytes[sep_pos] == b'=' || bytes[sep_pos] == b':') {
                        let mut val_start = sep_pos + 1;
                        while val_start < bytes.len() && bytes[val_start] == b' ' {
                            val_start += 1;
                        }
                        let val_end = scan_value_span(bytes, val_start);
                        if val_end > val_start {
                            let val_slice = &input[val_start..val_end];
                            if !val_slice.contains(REDACTED) {
                                out.push_str(&input[i..val_start]);
                                if bytes[val_start] == b'"' || bytes[val_start] == b'\'' {
                                    let q = bytes[val_start] as char;
                                    out.push(q);
                                    out.push_str(REDACTED);
                                    out.push(q);
                                } else {
                                    out.push_str(REDACTED);
                                }
                                i = val_end;
                                continue;
                            }
                        }
                    }
                }
            }
        }

        let ch = input[i..].chars().next().unwrap();
        out.push(ch);
        i += ch.len_utf8();
    }
    out
}

fn is_secret_key_name(key: &str) -> bool {
    let upper = key.to_ascii_uppercase().replace('-', "_");
    matches!(
        upper.as_str(),
        "PASSWORD"
            | "PASSWD"
            | "SECRET"
            | "TOKEN"
            | "API_KEY"
            | "APIKEY"
            | "AUTH_TOKEN"
            | "ACCESS_TOKEN"
            | "REFRESH_TOKEN"
            | "PRIVATE_KEY"
            | "CLIENT_SECRET"
            | "AUTHORIZATION"
            | "X_API_KEY"
            | "X_AUTH_TOKEN"
    ) || upper.ends_with("_API_KEY")
        || upper.ends_with("_APIKEY")
        || upper.ends_with("_SECRET")
        || upper.ends_with("_SECRET_KEY")
        || upper.ends_with("_TOKEN")
        || upper.ends_with("_PASSWORD")
        || upper.ends_with("_PASSWD")
        || upper.ends_with("_PRIVATE_KEY")
}

/// Redacts standalone tokens with well-known API key prefixes (OpenAI, Anthropic, GitHub, AWS, Slack, Google, GitLab).
fn redact_known_key_prefixes(input: &str) -> String {
    const PREFIXES: &[(&str, usize)] = &[
        ("sk-proj-", 16),
        ("sk-ant-", 16),
        ("sk-", 20),
        ("github_pat_", 20),
        ("ghp_", 16),
        ("gho_", 16),
        ("ghu_", 16),
        ("ghs_", 16),
        ("ghr_", 16),
        ("AKIA", 16),
        ("xoxb-", 12),
        ("xoxp-", 12),
        ("xoxa-", 12),
        ("xoxr-", 12),
        ("AIza", 20),
        ("glpat-", 12),
    ];

    let bytes = input.as_bytes();
    let mut out = String::with_capacity(input.len());
    let mut i = 0;

    while i < bytes.len() {
        let boundary_ok = i == 0 || !(bytes[i - 1].is_ascii_alphanumeric() || bytes[i - 1] == b'_');
        if boundary_ok {
            let mut matched = None;
            for &(prefix, min_rest) in PREFIXES {
                if bytes[i..].starts_with(prefix.as_bytes()) {
                    let mut end = i + prefix.len();
                    while end < bytes.len()
                        && (bytes[end].is_ascii_alphanumeric()
                            || bytes[end] == b'_'
                            || bytes[end] == b'-')
                    {
                        end += 1;
                    }
                    if end - (i + prefix.len()) >= min_rest {
                        matched = Some(end);
                        break;
                    }
                }
            }
            if let Some(end) = matched {
                out.push_str(REDACTED);
                i = end;
                continue;
            }
        }

        let ch = input[i..].chars().next().unwrap();
        out.push(ch);
        i += ch.len_utf8();
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn temp_history_path(tag: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "axish-history-{tag}-{}-{}",
            std::process::id(),
            now_ms()
        ));
        let _ = fs::remove_dir_all(&dir);
        dir.join("tool-history.jsonl")
    }

    fn sample_record(tool: &str, ts_ms: u64, args: &str, out: &str) -> ToolCallRecord {
        ToolCallRecord {
            timestamp: format_utc_timestamp_ms(ts_ms),
            timestamp_ms: ts_ms,
            tool_name: tool.to_string(),
            arguments: args.to_string(),
            exit_code: Some(0),
            is_error: false,
            route: "builtin".to_string(),
            duration_ms: 5,
            output_preview: out.to_string(),
        }
    }

    #[test]
    fn utc_timestamp_format_and_parse_round_trip() {
        let ms = 1_766_444_358_123u64; // 2025-12-22T22:59:18.123Z
        let formatted = format_utc_timestamp_ms(ms);
        assert!(formatted.ends_with(".123Z"), "{formatted}");
        assert_eq!(parse_timestamp_ms(&formatted), Some(ms));

        // Known epoch dates
        assert_eq!(format_utc_timestamp_ms(0), "1970-01-01T00:00:00.000Z");
        assert_eq!(parse_timestamp_ms("1970-01-01T00:00:00Z"), Some(0));
        assert_eq!(
            parse_timestamp_ms("2026-12-22T15:30:00Z"),
            Some(1_797_953_400_000)
        );
        assert_eq!(
            parse_timestamp_ms("2026-12-22T17:30:00+02:00"),
            Some(1_797_953_400_000)
        );
        assert_eq!(parse_timestamp_ms("1797953400000"), Some(1_797_953_400_000));
        assert_eq!(parse_timestamp_ms("not-a-timestamp"), None);
        assert_eq!(parse_timestamp_ms("2026-02-30T00:00:00Z"), None);
    }

    #[test]
    fn record_persists_and_reloads_across_restart() {
        let path = temp_history_path("persist");
        let mut hist = ToolHistory::load(path.clone());
        hist.record(sample_record(
            "exec",
            1_700_000_001_000,
            r#"{"command":"echo 1"}"#,
            "1\n",
        ))
        .unwrap();
        hist.record(sample_record(
            "search",
            1_700_000_002_000,
            r#"{"pattern":"foo"}"#,
            "a.rs:1:foo\n",
        ))
        .unwrap();

        // Reload from disk simulating daemon restart
        let reloaded = ToolHistory::load(path.clone());
        assert_eq!(reloaded.len(), 2);
        let res = reloaded.query(&ToolHistoryFilter::default()).unwrap();
        assert_eq!(res.total_stored, 2);
        assert_eq!(res.returned, 2);
        assert_eq!(res.entries[0].tool_name, "exec");
        assert_eq!(res.entries[1].tool_name, "search");

        let _ = fs::remove_dir_all(path.parent().unwrap());
    }

    #[test]
    fn excludes_get_recent_tool_calls_from_recording() {
        let path = temp_history_path("exclude");
        let mut hist = ToolHistory::load(path.clone());
        hist.record(sample_record("exec", 1_700_000_001_000, "{}", "ok"))
            .unwrap();
        hist.record(sample_record(
            "get_recent_tool_calls",
            1_700_000_002_000,
            "{}",
            "[]",
        ))
        .unwrap();

        assert_eq!(hist.len(), 1);
        let reloaded = ToolHistory::load(path.clone());
        assert_eq!(reloaded.len(), 1);
        assert_eq!(
            reloaded
                .query(&ToolHistoryFilter::default())
                .unwrap()
                .entries[0]
                .tool_name,
            "exec"
        );

        let _ = fs::remove_dir_all(path.parent().unwrap());
    }

    #[test]
    fn filters_by_tool_name_since_and_max_results_oldest_to_newest() {
        let path = temp_history_path("filter");
        let mut hist = ToolHistory::load(path.clone());
        for i in 1..=6u64 {
            let tool = if i % 2 == 0 { "exec" } else { "search" };
            hist.record(sample_record(
                tool,
                1_700_000_000_000 + i * 1000,
                &format!(r#"{{"i":{i}}}"#),
                &format!("out-{i}"),
            ))
            .unwrap();
        }

        // Filter by tool_name = "exec" and max_results = 2 -> should get i=4 and i=6, oldest to newest
        let res = hist
            .query(&ToolHistoryFilter {
                tool_name: Some("exec".to_string()),
                max_results: Some(2),
                since: None,
            })
            .unwrap();
        assert_eq!(res.total_stored, 6);
        assert_eq!(res.returned, 2);
        assert_eq!(res.entries[0].output_preview, "out-4");
        assert_eq!(res.entries[1].output_preview, "out-6");

        // Filter by since timestamp (ISO-8601)
        let since_iso = format_utc_timestamp_ms(1_700_000_004_000);
        let res_since = hist
            .query(&ToolHistoryFilter {
                since: Some(since_iso),
                ..Default::default()
            })
            .unwrap();
        assert_eq!(res_since.returned, 3);
        assert_eq!(res_since.entries[0].output_preview, "out-4");
        assert_eq!(res_since.entries[2].output_preview, "out-6");

        // Invalid since returns an error
        assert!(hist
            .query(&ToolHistoryFilter {
                since: Some("yesterday".to_string()),
                ..Default::default()
            })
            .is_err());

        let _ = fs::remove_dir_all(path.parent().unwrap());
    }

    #[test]
    fn caps_output_preview_at_4_kib_preserving_utf8_boundaries() {
        let path = temp_history_path("cap4k");
        let mut hist = ToolHistory::load(path.clone());
        // Multi-byte UTF-8 characters (3 bytes each) exceeding 4 KiB
        let big_output = "é".repeat(3000); // 6000 bytes
        hist.record(sample_record("exec", 1_700_000_001_000, "{}", &big_output))
            .unwrap();

        let res = hist.query(&ToolHistoryFilter::default()).unwrap();
        let stored = &res.entries[0].output_preview;
        assert!(
            stored.len() <= MAX_STORED_OUTPUT_BYTES,
            "len={}",
            stored.len()
        );
        assert!(stored.ends_with(TRUNCATION_SUFFIX));

        let _ = fs::remove_dir_all(path.parent().unwrap());
    }

    #[test]
    fn enforces_in_memory_cap_and_trims_file_cleanly_without_corrupting_jsonl() {
        let path = temp_history_path("trim");
        // Use small byte limit (8 KiB) to exercise trimming deterministically and fast
        let max_file_bytes = 8 * 1024;
        let mut hist = ToolHistory::load_with_limits(path.clone(), 50, max_file_bytes);

        let payload = "x".repeat(1000);
        for i in 0..30u64 {
            hist.record(sample_record(
                "exec",
                1_700_000_000_000 + i * 1000,
                &format!(r#"{{"i":{i}}}"#),
                &payload,
            ))
            .unwrap();
        }

        let meta = fs::metadata(&path).unwrap();
        assert!(
            meta.len() <= max_file_bytes,
            "file exceeded trim cap: {} > {max_file_bytes}",
            meta.len()
        );

        // Every line in the trimmed file must be valid JSONL
        let raw = fs::read_to_string(&path).unwrap();
        let lines: Vec<&str> = raw.lines().collect();
        assert!(!lines.is_empty());
        for line in &lines {
            let rec: ToolCallRecord = serde_json::from_str(line).expect("valid JSONL after trim");
            assert_eq!(rec.tool_name, "exec");
        }

        // Newest entry must be preserved
        let last: ToolCallRecord = serde_json::from_str(lines.last().unwrap()).unwrap();
        assert_eq!(last.arguments, r#"{"i":29}"#);

        let _ = fs::remove_dir_all(path.parent().unwrap());
    }

    #[test]
    fn enforces_1000_entry_memory_cap() {
        let path = temp_history_path("cap1000");
        let mut hist = ToolHistory::load(path.clone());
        for i in 0..1025u64 {
            hist.record(sample_record(
                "exec",
                1_700_000_000_000 + i,
                &format!(r#"{{"i":{i}}}"#),
                "ok",
            ))
            .unwrap();
        }
        assert_eq!(hist.len(), MAX_HISTORY_ENTRIES);
        let res = hist
            .query(&ToolHistoryFilter {
                max_results: Some(MAX_HISTORY_ENTRIES),
                ..Default::default()
            })
            .unwrap();
        assert_eq!(res.returned, MAX_HISTORY_ENTRIES);
        assert_eq!(res.entries.first().unwrap().arguments, r#"{"i":25}"#);
        assert_eq!(res.entries.last().unwrap().arguments, r#"{"i":1024}"#);

        let _ = fs::remove_dir_all(path.parent().unwrap());
    }

    #[test]
    fn redacts_secrets_and_strips_env_maps() {
        let args = json!({
            "command": "curl -H 'Authorization: Bearer eyJhbGciOiJIUzI1NiJ9.abc.def' --password \"mySecretPass123\" --api-key=sk-proj-1234567890abcdefghijklmnop https://alice:hunter2@example.com/api",
            "env": {
                "AWS_SECRET_ACCESS_KEY": "super-secret-env-val",
                "PATH": "C:\\Windows"
            }
        });
        let summary = summarize_arguments(&args);
        assert!(!summary.contains("env"), "env map leaked: {summary}");
        assert!(!summary.contains("super-secret-env-val"), "{summary}");
        assert!(!summary.contains("eyJhbGciOiJIUzI1NiJ9"), "{summary}");
        assert!(!summary.contains("mySecretPass123"), "{summary}");
        assert!(!summary.contains("sk-proj-1234567890"), "{summary}");
        assert!(!summary.contains("hunter2"), "{summary}");
        assert!(summary.contains("[REDACTED]"), "{summary}");
        // Summary remains valid JSON when not truncated
        let parsed: Value = serde_json::from_str(&summary).expect("valid JSON summary");
        assert!(parsed.get("env").is_none());

        let output = "OPENAI_API_KEY=sk-1234567890abcdefghijklmnop\nghp_1234567890abcdef1234567890\nAKIAIOSFODNN7EXAMPLE\nDB_PASSWORD=topsecret\n";
        let redacted = redact_secrets(output);
        assert!(!redacted.contains("sk-1234567890"), "{redacted}");
        assert!(!redacted.contains("ghp_1234567890"), "{redacted}");
        assert!(!redacted.contains("AKIAIOSFODNN7EXAMPLE"), "{redacted}");
        assert!(!redacted.contains("topsecret"), "{redacted}");
        assert!(redacted.contains("DB_PASSWORD=[REDACTED]"), "{redacted}");
    }

    #[test]
    fn trims_history_file_exceeding_real_5_mib_threshold_without_corrupting_jsonl() {
        let path = temp_history_path("trim5mib");
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        // Pre-populate file slightly over 5 MiB with valid JSONL records
        let payload = "a".repeat(3800);
        let rec = sample_record(
            "exec",
            1_700_000_000_000,
            r#"{"command":"echo big"}"#,
            &payload,
        );
        let line = serde_json::to_string(&rec).unwrap();
        let repeats = (MAX_HISTORY_FILE_BYTES as usize / (line.len() + 1)) + 5;
        {
            let mut f = io::BufWriter::new(fs::File::create(&path).unwrap());
            for _ in 0..repeats {
                f.write_all(line.as_bytes()).unwrap();
                f.write_all(b"\n").unwrap();
            }
            f.flush().unwrap();
        }
        assert!(fs::metadata(&path).unwrap().len() > MAX_HISTORY_FILE_BYTES);

        let mut hist = ToolHistory::load(path.clone());
        hist.record(sample_record(
            "search",
            1_700_000_999_000,
            r#"{"pattern":"latest"}"#,
            "latest-hit",
        ))
        .unwrap();

        let trimmed_size = fs::metadata(&path).unwrap().len();
        assert!(
            trimmed_size <= MAX_HISTORY_FILE_BYTES,
            "trimmed file still > 5 MiB: {trimmed_size}"
        );
        let content = fs::read_to_string(&path).unwrap();
        let lines: Vec<&str> = content.lines().collect();
        assert!(!lines.is_empty());
        for l in &lines {
            let _: ToolCallRecord =
                serde_json::from_str(l).expect("valid JSONL line after 5 MiB trim");
        }
        let last: ToolCallRecord = serde_json::from_str(lines.last().unwrap()).unwrap();
        assert_eq!(last.tool_name, "search");
        assert_eq!(last.output_preview, "latest-hit");

        let _ = fs::remove_dir_all(path.parent().unwrap());
    }

    #[test]
    fn load_skips_malformed_jsonl_lines() {
        let path = temp_history_path("malformed");
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        let good =
            serde_json::to_string(&sample_record("exec", 1_700_000_001_000, "{}", "ok")).unwrap();
        fs::write(&path, format!("{good}\n{{corrupted line\n\n{good}\n")).unwrap();

        let hist = ToolHistory::load(path.clone());
        assert_eq!(hist.len(), 2);

        let _ = fs::remove_dir_all(path.parent().unwrap());
    }
}
