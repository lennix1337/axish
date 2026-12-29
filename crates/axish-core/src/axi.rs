use std::borrow::Cow;
use std::collections::hash_map::DefaultHasher;
use std::collections::{BTreeMap, VecDeque};
use std::fmt::Write as _;
use std::fs::{self, File};
use std::hash::{Hash, Hasher};
use std::io::{self, BufRead, BufWriter, Write as _};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, PoisonError};
use std::thread;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};

use crate::ipc::CallerInterface;

static RUN_SEQ: AtomicU64 = AtomicU64::new(1);
static LAST_GC_SECS: AtomicU64 = AtomicU64::new(0);
static GC_IN_FLIGHT: AtomicBool = AtomicBool::new(false);

pub const DEFAULT_SPILL_MAX_AGE: Duration = Duration::from_secs(24 * 60 * 60);
pub const DEFAULT_SPILL_MAX_BYTES: u64 = 50 * 1024 * 1024;
pub const DEFAULT_LOG_PAGE_LINES: usize = 200;
pub const DEFAULT_LOG_READ_MAX_BYTES: usize = 32 * 1024;
/// Upper ceiling for per-call `max_output_lines` overrides to bound daemon memory.
pub const MAX_PER_CALL_OUTPUT_LINES: usize = 10_000;
/// Upper ceiling for per-call `max_output_bytes` overrides to bound daemon memory.
pub const MAX_PER_CALL_OUTPUT_BYTES: usize = 4 * 1024 * 1024;
const LINE_CLIP_MARKER: &str = " ... [clipped]";

/// Optional per-call output line and byte caps applied on top of global policy defaults.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct OutputBudget {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_lines: Option<usize>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_bytes: Option<usize>,
}

impl OutputBudget {
    /// Returns `true` when neither `max_lines` nor `max_bytes` is set.
    pub fn is_empty(self) -> bool {
        self.max_lines.is_none() && self.max_bytes.is_none()
    }

    /// Rejects zero or out-of-range values with `[AXI: invalid_config]` errors.
    pub fn validate(self) -> Result<(), String> {
        if let Some(n) = self.max_lines {
            if n == 0 || n > MAX_PER_CALL_OUTPUT_LINES {
                return Err(format!(
                    "[AXI: invalid_config] 'max_output_lines' must be between 1 and {MAX_PER_CALL_OUTPUT_LINES} (got {n})"
                ));
            }
        }
        if let Some(n) = self.max_bytes {
            if n == 0 || n > MAX_PER_CALL_OUTPUT_BYTES {
                return Err(format!(
                    "[AXI: invalid_config] 'max_output_bytes' must be between 1 and {MAX_PER_CALL_OUTPUT_BYTES} (got {n})"
                ));
            }
        }
        Ok(())
    }

    /// Clamps any provided limits into `1..=MAX_PER_CALL_OUTPUT_*`.
    pub fn clamped(self) -> Self {
        Self {
            max_lines: self
                .max_lines
                .map(|n| n.clamp(1, MAX_PER_CALL_OUTPUT_LINES)),
            max_bytes: self
                .max_bytes
                .map(|n| n.clamp(1, MAX_PER_CALL_OUTPUT_BYTES)),
        }
    }
}

#[derive(Debug, Clone)]
pub struct AxiPolicy {
    pub max_lines: usize,
    pub head_lines: usize,
    pub tail_lines: usize,
    pub max_bytes: usize,
    pub log_dir: PathBuf,
}

impl AxiPolicy {
    /// Returns a copy of this policy with optional per-call line/byte budget overrides applied.
    ///
    /// Provided limits are clamped to `1..=MAX_PER_CALL_OUTPUT_*`. When `max_lines` is overridden,
    /// `head_lines` and `tail_lines` are scaled proportionally so `head_lines + tail_lines <= max_lines`
    /// always holds.
    pub fn with_budget_overrides(&self, budget: Option<OutputBudget>) -> Self {
        let Some(raw_budget) = budget.filter(|b| !b.is_empty()) else {
            return self.clone();
        };
        let budget = raw_budget.clamped();
        let mut policy = self.clone();
        if let Some(max_bytes) = budget.max_bytes {
            policy.max_bytes = max_bytes;
        }
        if let Some(new_max_lines) = budget.max_lines {
            policy.max_lines = new_max_lines;
            let orig_max = self.max_lines.max(1) as u128;
            let mut new_head = ((self.head_lines as u128).saturating_mul(new_max_lines as u128)
                / orig_max) as usize;
            let mut new_tail = ((self.tail_lines as u128).saturating_mul(new_max_lines as u128)
                / orig_max) as usize;
            if new_head == 0 && new_tail == 0 && new_max_lines > 0 {
                if self.tail_lines >= self.head_lines && self.tail_lines > 0 {
                    new_tail = 1;
                } else if self.head_lines > 0 {
                    new_head = 1;
                }
            }
            if new_head.saturating_add(new_tail) > new_max_lines {
                let excess = new_head.saturating_add(new_tail) - new_max_lines;
                let trim_tail = excess.min(new_tail);
                new_tail -= trim_tail;
                let remaining = excess - trim_tail;
                new_head = new_head.saturating_sub(remaining);
            }
            policy.head_lines = new_head;
            policy.tail_lines = new_tail;
        }
        policy
    }
}

impl Default for AxiPolicy {
    fn default() -> Self {
        Self {
            max_lines: 180,
            head_lines: 60,
            tail_lines: 100,
            max_bytes: 16 * 1024,
            log_dir: default_data_dir().join("logs"),
        }
    }
}

pub fn default_data_dir() -> PathBuf {
    std::env::var_os("LOCALAPPDATA")
        .map(PathBuf::from)
        .unwrap_or_else(std::env::temp_dir)
        .join("axish")
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum RgOutputMode {
    Content,
    Files,
    Count,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AxiFormatted {
    pub text: String,
    pub truncated: bool,
    pub run_id: Option<String>,
    pub raw_bytes: usize,
    pub emitted_bytes: usize,
}

/// A truncated result and the input that gave it.
struct Formatted {
    hash: u64,
    raw_len: usize,
    raw: Arc<[u8]>,
    rg_mode: Option<RgOutputMode>,
    caller: CallerInterface,
    /// `max_lines`, `head_lines`, `tail_lines` and `max_bytes`.
    limits: [usize; 4],
    log: PathBuf,
    made: Instant,
    result: AxiFormatted,
}

const MAX_FORMATTED: usize = 8;
pub const MAX_FORMATTED_INPUT: usize = 1 << 20;
/// The oldest logs go first when the folder is trimmed, so an old one is not handed out again.
const FORMATTED_TTL: Duration = Duration::from_secs(600);

static FORMATTED: Mutex<VecDeque<Formatted>> = Mutex::new(VecDeque::new());

fn hash_raw_output(raw: &[u8]) -> u64 {
    let mut hasher = DefaultHasher::new();
    raw.hash(&mut hasher);
    hasher.finish()
}

/// Forgets the formatted outputs.
pub fn release_formatted() {
    *FORMATTED.lock().unwrap_or_else(PoisonError::into_inner) = VecDeque::new();
}

/// [`format_axi_output_reader`], or the one for `rg`, of `raw`. The same bytes under the same
/// policy and mode give the same result, so a truncated one is answered again with the log that it
/// wrote, which costs far less than writing that log a second time.
pub fn format_axi_output_again<'a>(
    raw: impl Into<Cow<'a, [u8]>>,
    rg_mode: Option<RgOutputMode>,
    policy: &AxiPolicy,
    caller: CallerInterface,
) -> io::Result<AxiFormatted> {
    format_axi_output_again_with_ttl(raw.into(), rg_mode, policy, caller, FORMATTED_TTL)
}

fn format_axi_output_again_with_ttl(
    raw: Cow<'_, [u8]>,
    rg_mode: Option<RgOutputMode>,
    policy: &AxiPolicy,
    caller: CallerInterface,
    ttl: Duration,
) -> io::Result<AxiFormatted> {
    let limits = [
        policy.max_lines,
        policy.head_lines,
        policy.tail_lines,
        policy.max_bytes,
    ];
    let raw_len = raw.len();
    let cacheable = raw_len <= MAX_FORMATTED_INPUT;
    let hash = if cacheable {
        let hash = hash_raw_output(raw.as_ref());
        let candidates: Vec<(Arc<[u8]>, PathBuf, AxiFormatted)> = {
            let kept = FORMATTED.lock().unwrap_or_else(PoisonError::into_inner);
            kept.iter()
                .filter(|k| {
                    k.hash == hash
                        && k.raw_len == raw_len
                        && k.rg_mode == rg_mode
                        && k.caller == caller
                        && k.limits == limits
                        && k.log.parent() == Some(&policy.log_dir)
                        && k.made.elapsed() < ttl
                })
                .map(|k| (Arc::clone(&k.raw), k.log.clone(), k.result.clone()))
                .collect()
        };
        for (candidate_raw, log, result) in candidates {
            if candidate_raw.as_ref() == raw.as_ref() && log.exists() {
                return Ok(result);
            }
        }
        Some(hash)
    } else {
        None
    };

    let mut reader = raw.as_ref();
    let result = match rg_mode {
        Some(mode) => format_rg_axi_output_reader_with_mode(&mut reader, mode, policy, caller)?,
        None => format_axi_output_reader(&mut reader, policy, caller)?,
    };
    if let (Some(hash), Some(run_id)) = (hash, result.run_id.as_ref()) {
        let raw_arc: Arc<[u8]> = match raw {
            Cow::Borrowed(slice) => Arc::from(slice),
            Cow::Owned(vec) => Arc::from(vec),
        };
        let log = policy.log_dir.join(format!("{run_id}.log"));
        let entry_result = result.clone();
        let mut kept = FORMATTED.lock().unwrap_or_else(PoisonError::into_inner);
        // A log that was gone, or an old entry, gives way.
        kept.retain(|k| {
            !(k.rg_mode == rg_mode && k.caller == caller && k.hash == hash && k.raw_len == raw_len)
        });
        if kept.len() >= MAX_FORMATTED {
            kept.pop_front();
        }
        kept.push_back(Formatted {
            hash,
            raw_len,
            raw: raw_arc,
            rg_mode,
            caller,
            limits,
            log,
            made: Instant::now(),
            result: entry_result,
        });
    }
    Ok(result)
}

/// Remove códigos ANSI e colapsa sobrescritas de progresso feitas com '\r'.
pub fn clean_output(raw: &[u8]) -> String {
    let mut lines_out = Vec::new();
    let mut i = 0;
    let mut current_line = Vec::new();

    while i < raw.len() {
        if raw[i] == b'\r' && i + 1 < raw.len() && raw[i + 1] == b'\n' {
            lines_out.push(collapse_cr_and_strip(&current_line));
            current_line.clear();
            i += 2;
        } else if raw[i] == b'\n' {
            lines_out.push(collapse_cr_and_strip(&current_line));
            current_line.clear();
            i += 1;
        } else {
            current_line.push(raw[i]);
            i += 1;
        }
    }
    if !current_line.is_empty() || raw.ends_with(b"\n") {
        lines_out.push(collapse_cr_and_strip(&current_line));
    }

    lines_out.join("\n")
}

fn decode_utf8_or_win1252(bytes: &[u8]) -> String {
    if let Ok(s) = std::str::from_utf8(bytes) {
        return s.to_string();
    }
    const CP1252_80_9F: [char; 32] = [
        '\u{20AC}', '\u{FFFD}', '\u{201A}', '\u{0192}', '\u{201E}', '\u{2026}', '\u{2020}',
        '\u{2021}', '\u{02C6}', '\u{2030}', '\u{0160}', '\u{2039}', '\u{0152}', '\u{FFFD}',
        '\u{017D}', '\u{FFFD}', '\u{FFFD}', '\u{2018}', '\u{2019}', '\u{201C}', '\u{201D}',
        '\u{2022}', '\u{2013}', '\u{2014}', '\u{02DC}', '\u{2122}', '\u{0161}', '\u{203A}',
        '\u{0153}', '\u{FFFD}', '\u{017E}', '\u{0178}',
    ];
    let mut out = String::with_capacity(bytes.len());
    for &b in bytes {
        match b {
            0x00..=0x7F | 0xA0..=0xFF => out.push(b as char),
            0x80..=0x9F => out.push(CP1252_80_9F[(b - 0x80) as usize]),
        }
    }
    out
}

fn clean_segment(seg: &[u8]) -> String {
    if seg.is_empty() {
        return String::new();
    }
    // Nearly every segment: printable ASCII has nothing to decode or strip.
    if seg.iter().all(|b| (0x20..0x7f).contains(b)) {
        return seg.iter().map(|&b| b as char).collect();
    }
    // Decode legacy CP1252 before ANSI stripping so `vte` does not replace 0x80..0xFF with U+FFFD
    let decoded = decode_utf8_or_win1252(seg);
    let stripped = strip_ansi_escapes::strip(decoded.as_bytes());
    String::from_utf8_lossy(&stripped).into_owned()
}

fn collapse_cr_and_strip(line: &[u8]) -> String {
    // Nearly every line: printable ASCII has nothing to decode or strip.
    if line.iter().all(|b| (0x20..0x7f).contains(b)) {
        return line.iter().map(|&b| b as char).collect();
    }
    if !line.contains(&b'\r') {
        return clean_segment(line);
    }
    for seg in line.rsplit(|&b| b == b'\r') {
        let text = clean_segment(seg);
        if !text.is_empty() {
            return text;
        }
    }
    String::new()
}

/// Fixed raw byte cap for the active `\r`-delimited segment buffer inside `TrailingLineTracker`.
const MAX_RAW_SEGMENT_BYTES: usize = 4 * 1024;
/// Maximum trailing raw bytes preserved across compaction so split ANSI escapes or UTF-8
/// codepoints near the buffer boundary are not broken.
const MAX_PRESERVED_TAIL_BYTES: usize = 64;

fn safe_compaction_split(buf: &[u8]) -> usize {
    let mut split_at = buf.len();

    // Avoid splitting an incomplete multi-byte UTF-8 character at the end of `buf`.
    let mut cont = 0usize;
    while cont < 3 && split_at > 0 && (buf[split_at - 1] & 0xC0) == 0x80 {
        split_at -= 1;
        cont += 1;
    }
    if split_at > 0 {
        let lead = buf[split_at - 1];
        let expected_len = if (lead & 0xE0) == 0xC0 {
            2
        } else if (lead & 0xF0) == 0xE0 {
            3
        } else if (lead & 0xF8) == 0xF0 {
            4
        } else {
            0
        };
        if expected_len > 0 && cont + 1 < expected_len {
            split_at -= 1;
        } else {
            // Either complete UTF-8 or non-UTF-8 (e.g. CP1252); restore `split_at`.
            split_at = buf.len();
        }
    }

    // Avoid splitting an incomplete ANSI escape sequence near the end of `buf`.
    let search_start = split_at.saturating_sub(MAX_PRESERVED_TAIL_BYTES);
    if let Some(rel_esc) = buf[search_start..split_at].iter().rposition(|&b| b == 0x1b) {
        let esc_idx = search_start + rel_esc;
        if esc_idx > 0 {
            split_at = esc_idx;
        }
    }

    if split_at == 0 {
        buf.len()
    } else {
        split_at
    }
}

/// Bounded incremental tracker for an incomplete trailing line (bytes after the last `\n`).
///
/// Mirrors `collapse_cr_and_strip` semantics in O(delta) time and O(1) memory: tracks the active
/// `\r`-delimited segment up to `MAX_RAW_SEGMENT_BYTES`, compacts on overflow, drops further bytes
/// once cleaned output exceeds `max_line_bytes`, and falls back to the last non-empty `\r`-ended
/// segment when the active segment cleans to empty.
#[derive(Debug, Clone)]
pub struct TrailingLineTracker {
    max_line_bytes: usize,
    compacted_prefix: String,
    current_segment: Vec<u8>,
    current_segment_oversized: bool,
    committed_non_empty: bool,
    committed_line: String,
}

impl TrailingLineTracker {
    pub fn new(max_line_bytes: usize) -> Self {
        Self {
            max_line_bytes,
            compacted_prefix: String::new(),
            current_segment: Vec::new(),
            current_segment_oversized: false,
            committed_non_empty: false,
            committed_line: String::new(),
        }
    }

    /// Clears all trailing-line state (called when `\n` arrives or the index resets).
    pub fn reset(&mut self) {
        self.clear_current_segment();
        self.committed_non_empty = false;
        self.committed_line.clear();
    }

    fn clear_current_segment(&mut self) {
        self.compacted_prefix.clear();
        self.current_segment.clear();
        self.current_segment_oversized = false;
    }

    /// Feeds bytes known to contain no `\n` (may contain `\r`) into the tracker.
    pub fn feed_without_newlines(&mut self, bytes: &[u8]) {
        if bytes.is_empty() {
            return;
        }
        let Some(first_cr) = bytes.iter().position(|&b| b == b'\r') else {
            self.push_segment_bytes(bytes);
            return;
        };
        let last_cr = bytes.iter().rposition(|&b| b == b'\r').unwrap();
        let after_last_cr = &bytes[last_cr + 1..];

        // If there are complete `\r`-delimited segments strictly inside `bytes`
        // (between `first_cr` and `last_cr`), scan right-to-left: the rightmost
        // non-empty cleaned segment supersedes everything before it.
        let mut superseded = false;
        if first_cr < last_cr {
            for seg in bytes[first_cr + 1..last_cr].rsplit(|&b| b == b'\r') {
                if seg.is_empty() {
                    continue;
                }
                if seg.len() <= MAX_RAW_SEGMENT_BYTES {
                    let cleaned = clean_segment(seg);
                    if !cleaned.is_empty() {
                        self.committed_non_empty = true;
                        if cleaned.len() <= self.max_line_bytes {
                            self.committed_line = cleaned;
                        } else {
                            self.committed_line.clear();
                        }
                        self.clear_current_segment();
                        superseded = true;
                        break;
                    }
                } else {
                    let mut probe = Self::new(self.max_line_bytes);
                    probe.push_segment_bytes(seg);
                    probe.finish_segment();
                    if probe.committed_non_empty {
                        self.committed_non_empty = true;
                        self.committed_line = probe.committed_line;
                        self.clear_current_segment();
                        superseded = true;
                        break;
                    }
                }
            }
        }

        if !superseded {
            self.push_segment_bytes(&bytes[..first_cr]);
            self.finish_segment();
        }

        self.push_segment_bytes(after_last_cr);
    }

    fn push_segment_bytes(&mut self, mut bytes: &[u8]) {
        if self.current_segment_oversized || bytes.is_empty() {
            return;
        }
        while !bytes.is_empty() && !self.current_segment_oversized {
            let space = MAX_RAW_SEGMENT_BYTES.saturating_sub(self.current_segment.len());
            if space == 0 {
                self.compact_current_segment();
                if self.current_segment_oversized {
                    break;
                }
                continue;
            }
            let take = bytes.len().min(space);
            self.current_segment.extend_from_slice(&bytes[..take]);
            bytes = &bytes[take..];
            if self.current_segment.len() >= MAX_RAW_SEGMENT_BYTES {
                self.compact_current_segment();
            }
        }
    }

    fn compact_current_segment(&mut self) {
        if self.current_segment.is_empty() || self.current_segment_oversized {
            return;
        }
        let split_at = safe_compaction_split(&self.current_segment);
        let cleaned = clean_segment(&self.current_segment[..split_at]);
        if self.compacted_prefix.len() + cleaned.len() > self.max_line_bytes {
            self.current_segment_oversized = true;
            self.compacted_prefix.clear();
            self.current_segment.clear();
        } else {
            self.compacted_prefix.push_str(&cleaned);
            self.current_segment.drain(..split_at);
        }
    }

    fn finish_segment(&mut self) {
        if self.current_segment_oversized {
            self.committed_non_empty = true;
            self.committed_line.clear();
            self.clear_current_segment();
            return;
        }
        if !self.compacted_prefix.is_empty() || !self.current_segment.is_empty() {
            let tail_cleaned = if self.current_segment.is_empty() {
                String::new()
            } else {
                clean_segment(&self.current_segment)
            };
            let total_len = self.compacted_prefix.len() + tail_cleaned.len();
            if total_len > 0 {
                self.committed_non_empty = true;
                if total_len <= self.max_line_bytes {
                    if self.compacted_prefix.is_empty() {
                        self.committed_line = tail_cleaned;
                    } else {
                        let mut combined = std::mem::take(&mut self.compacted_prefix);
                        combined.push_str(&tail_cleaned);
                        self.committed_line = combined;
                    }
                } else {
                    self.committed_line.clear();
                }
            }
            self.clear_current_segment();
        }
    }

    /// Resolves `(trailing_non_empty, trailing_line)` for the current incomplete line.
    ///
    /// When the cleaned trailing line exceeds `max_line_bytes`, `trailing_non_empty` is `true`
    /// and `trailing_line` is empty.
    pub fn resolve_trailing(&self) -> (bool, String) {
        if self.current_segment_oversized {
            return (true, String::new());
        }
        if !self.compacted_prefix.is_empty() || !self.current_segment.is_empty() {
            let tail_cleaned = if self.current_segment.is_empty() {
                String::new()
            } else {
                clean_segment(&self.current_segment)
            };
            let total_len = self.compacted_prefix.len() + tail_cleaned.len();
            if total_len > 0 {
                if total_len <= self.max_line_bytes {
                    if self.compacted_prefix.is_empty() {
                        return (true, tail_cleaned);
                    }
                    let mut combined = String::with_capacity(total_len);
                    combined.push_str(&self.compacted_prefix);
                    combined.push_str(&tail_cleaned);
                    return (true, combined);
                }
                return (true, String::new());
            }
        }
        (self.committed_non_empty, self.committed_line.clone())
    }

    /// Current heap capacity held by the tracker's internal buffers (for memory-bound tests).
    pub fn buffered_bytes(&self) -> usize {
        self.current_segment.capacity()
            + self.compacted_prefix.capacity()
            + self.committed_line.capacity()
    }
}

/// Schedules spill log GC on a coalesced background thread at most once every 60 seconds.
pub fn maybe_gc_spill_logs(log_dir: &Path) {
    let _ = maybe_gc_spill_logs_with(log_dir, &LAST_GC_SECS, &GC_IN_FLIGHT, |dir| {
        let _ = cleanup_spill_logs(&dir, DEFAULT_SPILL_MAX_AGE, DEFAULT_SPILL_MAX_BYTES);
    });
}

fn maybe_gc_spill_logs_with<F>(
    log_dir: &Path,
    last_gc_secs: &'static AtomicU64,
    gc_in_flight: &'static AtomicBool,
    work: F,
) -> bool
where
    F: FnOnce(PathBuf) + Send + 'static,
{
    let now_secs = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs();
    let prev = last_gc_secs.load(Ordering::Relaxed);
    if now_secs.saturating_sub(prev) < 60 {
        return false;
    }
    if gc_in_flight
        .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
        .is_err()
    {
        return false;
    }
    if last_gc_secs
        .compare_exchange(prev, now_secs, Ordering::SeqCst, Ordering::Relaxed)
        .is_err()
    {
        gc_in_flight.store(false, Ordering::Release);
        return false;
    }

    let dir = log_dir.to_path_buf();
    let spawned = thread::Builder::new()
        .name("axish-spill-gc".to_string())
        .spawn(move || {
            struct GcGuard(&'static AtomicBool);
            impl Drop for GcGuard {
                fn drop(&mut self) {
                    self.0.store(false, Ordering::Release);
                }
            }
            let _guard = GcGuard(gc_in_flight);
            work(dir);
        });

    if spawned.is_err() {
        let _ = last_gc_secs.compare_exchange(now_secs, prev, Ordering::SeqCst, Ordering::Relaxed);
        gc_in_flight.store(false, Ordering::Release);
        return false;
    }

    true
}

/// Removes `.log` files older than `max_age` and trims oldest remaining logs down to `max_total_bytes`.
pub fn cleanup_spill_logs(
    log_dir: &Path,
    max_age: Duration,
    max_total_bytes: u64,
) -> io::Result<usize> {
    let Ok(entries) = fs::read_dir(log_dir) else {
        return Ok(0);
    };
    let now = SystemTime::now();
    let mut kept: Vec<(PathBuf, u64, SystemTime)> = Vec::new();
    let mut removed = 0usize;

    for entry in entries.flatten() {
        let path = entry.path();
        if path.extension().and_then(|e| e.to_str()) != Some("log") {
            continue;
        }
        let Ok(meta) = entry.metadata() else {
            continue;
        };
        if !meta.is_file() {
            continue;
        }
        let modified = meta.modified().unwrap_or(UNIX_EPOCH);
        let expired = now
            .duration_since(modified)
            .map(|age| age > max_age)
            .unwrap_or(false);
        if expired {
            if fs::remove_file(&path).is_ok() {
                removed += 1;
            }
        } else {
            kept.push((path, meta.len(), modified));
        }
    }

    let mut total_bytes: u64 = kept.iter().map(|(_, len, _)| *len).sum();
    if total_bytes > max_total_bytes {
        // Oldest first
        kept.sort_by_key(|(_, _, modified)| *modified);
        for (path, len, _) in kept {
            if total_bytes <= max_total_bytes {
                break;
            }
            if fs::remove_file(&path).is_ok() {
                total_bytes = total_bytes.saturating_sub(len);
                removed += 1;
            }
        }
    }

    Ok(removed)
}

/// Clips `line` to at most `max_bytes` UTF-8 bytes, appending an inline clipping marker when
/// shortened and space permits.
pub fn clip_line_to_bytes(line: &str, max_bytes: usize) -> String {
    if line.len() <= max_bytes {
        return line.to_string();
    }
    if max_bytes <= LINE_CLIP_MARKER.len() {
        let end = line.floor_char_boundary(max_bytes);
        return line[..end].to_string();
    }
    let keep = max_bytes - LINE_CLIP_MARKER.len();
    let end = line.floor_char_boundary(keep);
    let mut out = String::with_capacity(end + LINE_CLIP_MARKER.len());
    out.push_str(&line[..end]);
    out.push_str(LINE_CLIP_MARKER);
    out
}

/// Formats a bounded fallback payload when reading a captured buffer or writing a spill log fails.
///
/// Cleans and caps `preview_bytes` to `policy.max_bytes` on a UTF-8 character boundary, appends
/// an explicit `[AXI: spill_format_error ...]` banner with the I/O error kind and `raw_bytes`,
/// and marks `truncated = true`.
pub fn format_spill_error_fallback(
    preview_bytes: &[u8],
    raw_bytes: usize,
    err: &io::Error,
    policy: &AxiPolicy,
) -> AxiFormatted {
    let cleaned = clean_output(preview_bytes);
    let byte_end = cleaned.floor_char_boundary(policy.max_bytes);
    let mut out = String::new();
    out.push_str(&cleaned[..byte_end]);
    if !out.is_empty() && !out.ends_with('\n') {
        out.push('\n');
    }
    let kind = err.kind();
    let _ = writeln!(
        out,
        "[AXI: spill_format_error ({kind:?}): {err} ({raw_bytes} bytes total; output capped at {} bytes)]",
        policy.max_bytes
    );
    let emitted_bytes = out.len();
    AxiFormatted {
        text: out,
        truncated: true,
        run_id: None,
        raw_bytes,
        emitted_bytes,
    }
}

fn bounded_page_end(start_line: usize, end_line: usize) -> usize {
    let first = start_line.max(1);
    end_line.min(first.saturating_add(DEFAULT_LOG_PAGE_LINES - 1))
}

struct LineRef<'a> {
    text: &'a str,
    orig_len: usize,
}

fn joined_lines_len(lines: &[LineRef<'_>]) -> usize {
    lines.iter().map(|l| l.orig_len).sum::<usize>() + lines.len().saturating_sub(1)
}

fn render_lines_within_budget(
    lines: &[LineRef<'_>],
    budget: usize,
    prefer_end: bool,
) -> (String, usize) {
    if lines.is_empty() || budget == 0 {
        return (String::new(), lines.len());
    }
    let total_len = joined_lines_len(lines);
    if total_len <= budget {
        let mut out = String::with_capacity(total_len);
        for (idx, line) in lines.iter().enumerate() {
            if idx > 0 {
                out.push('\n');
            }
            out.push_str(line.text);
        }
        return (out, 0);
    }

    let min_per_line = LINE_CLIP_MARKER.len() + 32;
    let max_lines_to_show = (budget / min_per_line).max(1).min(lines.len());
    let omitted = lines.len() - max_lines_to_show;
    let selected = if prefer_end {
        &lines[omitted..]
    } else {
        &lines[..max_lines_to_show]
    };

    let k = selected.len();
    let sep_bytes = k.saturating_sub(1);
    let text_budget = budget.saturating_sub(sep_bytes);

    let mut cap = text_budget / k;
    let mut short_sum = 0usize;
    let mut long_count = 0usize;
    for l in selected {
        if l.orig_len <= cap {
            short_sum += l.orig_len;
        } else {
            long_count += 1;
        }
    }
    if let Some(new_cap) = text_budget
        .saturating_sub(short_sum)
        .checked_div(long_count)
    {
        cap = new_cap;
    }

    let mut out = String::with_capacity(budget.min(total_len));
    let mut used_text = 0usize;
    for (idx, l) in selected.iter().enumerate() {
        if idx > 0 {
            out.push('\n');
        }
        let remaining_text = text_budget.saturating_sub(used_text);
        let limit = cap.min(remaining_text);
        if l.orig_len <= limit {
            out.push_str(l.text);
            used_text += l.text.len();
        } else {
            let clipped = clip_line_to_bytes(l.text, limit);
            out.push_str(&clipped);
            used_text += clipped.len();
        }
    }
    (out, omitted)
}

#[allow(clippy::too_many_arguments)]
fn render_line_truncated(
    head: &[LineRef<'_>],
    tail: &[LineRef<'_>],
    total_lines: usize,
    raw_bytes: usize,
    last_had_newline: bool,
    salient_hits: &[(usize, String)],
    salient_total: usize,
    run_id: &str,
    policy: &AxiPolicy,
    caller: CallerInterface,
) -> String {
    let head_total_bytes = joined_lines_len(head);
    let tail_total_bytes = joined_lines_len(tail);

    let full_salient = format_salient_hits(salient_hits, salient_total, run_id, caller);
    let needs_byte_budget =
        head_total_bytes + tail_total_bytes + full_salient.len() > policy.max_bytes;

    let salient_section = if needs_byte_budget && !full_salient.is_empty() {
        format_salient_hits_bounded(
            salient_hits,
            salient_total,
            run_id,
            caller,
            policy.max_bytes / 4,
        )
    } else {
        full_salient
    };

    let (head_text, head_dropped, tail_text, tail_dropped) = if !needs_byte_budget {
        let (h, hd) = render_lines_within_budget(head, head_total_bytes, false);
        let (t, td) = render_lines_within_budget(tail, tail_total_bytes, true);
        (h, hd, t, td)
    } else {
        let head_tail_budget = policy.max_bytes.saturating_sub(salient_section.len());
        let (head_budget, tail_budget) = if head.is_empty() {
            (0, head_tail_budget)
        } else if tail.is_empty() {
            (head_tail_budget, 0)
        } else {
            let half = head_tail_budget / 2;
            let other_half = head_tail_budget - half;
            if head_total_bytes <= half {
                (head_total_bytes, head_tail_budget - head_total_bytes)
            } else if tail_total_bytes <= other_half {
                (head_tail_budget - tail_total_bytes, tail_total_bytes)
            } else {
                (half, other_half)
            }
        };
        let (h, hd) = render_lines_within_budget(head, head_budget, false);
        let (t, td) = render_lines_within_budget(tail, tail_budget, true);
        (h, hd, t, td)
    };

    let head_shown = head.len() - head_dropped;
    let tail_shown = tail.len() - tail_dropped;
    let omitted = total_lines - head_shown - tail_shown;
    let start_line = head_shown + 1;
    let end_line = total_lines - tail_shown;
    let page_end = bounded_page_end(start_line, end_line);
    let range_hint = format_log_range_hint(run_id, start_line, page_end, caller);

    let mut out = String::new();
    out.push_str(&head_text);
    out.push_str(&format!(
        "\n\n[AXI: truncated {omitted} lines ({raw_bytes} bytes total) -> full output: {range_hint}]\n"
    ));
    out.push_str(&salient_section);
    out.push('\n');
    out.push_str(&tail_text);
    if last_had_newline {
        out.push('\n');
    }
    out
}

fn render_byte_truncated(
    byte_prefix: &str,
    byte_branch_salient: &[(usize, usize, String)],
    total_lines: usize,
    raw_bytes: usize,
    run_id: &str,
    policy: &AxiPolicy,
    caller: CallerInterface,
) -> String {
    let mut truncated_hits: Vec<(usize, String)> = Vec::new();
    let mut truncated_total = 0usize;
    for (line_no, line_end_byte, clipped) in byte_branch_salient {
        if *line_end_byte > policy.max_bytes {
            truncated_total += 1;
            if truncated_hits.len() < MAX_SALIENT_LINES {
                truncated_hits.push((*line_no, clipped.clone()));
            }
        }
    }

    let salient_section = if truncated_total > 0 {
        format_salient_hits_bounded(
            &truncated_hits,
            truncated_total,
            run_id,
            caller,
            policy.max_bytes / 2,
        )
    } else {
        String::new()
    };

    let prefix_budget = policy.max_bytes.saturating_sub(salient_section.len());
    let byte_end = byte_prefix.floor_char_boundary(prefix_budget);
    let end_line = bounded_page_end(1, total_lines.max(1));
    let range_hint = format_log_range_hint(run_id, 1, end_line, caller);
    let pattern_hint = format_log_pattern_hint(run_id, caller);

    let mut out = String::new();
    out.push_str(&byte_prefix[..byte_end]);
    out.push_str(&format!(
        "\n[AXI: truncated long output ({raw_bytes} bytes total) -> inspect: {range_hint} or {pattern_hint}]\n"
    ));
    if !salient_section.is_empty() {
        out.push_str(&salient_section);
    }
    out
}

pub fn format_log_range_hint(
    run_id: &str,
    start_line: usize,
    end_line: usize,
    caller: CallerInterface,
) -> String {
    match caller {
        CallerInterface::Cli => format!("axish log {run_id} --lines {start_line}..{end_line}"),
        CallerInterface::Mcp => {
            format!("read_log(run_id=\"{run_id}\", start_line={start_line}, end_line={end_line})")
        }
    }
}

pub fn format_log_pattern_hint(run_id: &str, caller: CallerInterface) -> String {
    match caller {
        CallerInterface::Cli => format!("axish log {run_id} --pattern <regex>"),
        CallerInterface::Mcp => format!("read_log(run_id=\"{run_id}\", pattern=\"<regex>\")"),
    }
}

fn escape_hint_string(s: &str) -> String {
    let mut escaped = String::with_capacity(s.len());
    for ch in s.chars() {
        match ch {
            '\\' => escaped.push_str("\\\\"),
            '"' => escaped.push_str("\\\""),
            '\n' => escaped.push_str("\\n"),
            '\r' => escaped.push_str("\\r"),
            '\t' => escaped.push_str("\\t"),
            c if c.is_control() => {
                let _ = write!(escaped, "\\u{:04x}", c as u32);
            }
            c => escaped.push(c),
        }
    }
    escaped
}

pub fn format_log_filtered_hint(
    run_id: &str,
    start_line: usize,
    end_line: Option<usize>,
    pattern: &str,
    ignore_case: bool,
    caller: CallerInterface,
) -> String {
    let escaped = escape_hint_string(pattern);
    match caller {
        CallerInterface::Cli => {
            let mut out = match end_line {
                Some(end) => {
                    format!(
                        "axish log {run_id} --lines {start_line}..{end} --pattern \"{escaped}\""
                    )
                }
                None => {
                    format!("axish log {run_id} --lines {start_line}.. --pattern \"{escaped}\"")
                }
            };
            if ignore_case {
                out.push_str(" -i");
            }
            out
        }
        CallerInterface::Mcp => {
            let mut out = format!("read_log(run_id=\"{run_id}\", start_line={start_line}");
            if let Some(end) = end_line {
                let _ = write!(out, ", end_line={end}");
            }
            let _ = write!(out, ", pattern=\"{escaped}\"");
            if ignore_case {
                out.push_str(", ignore_case=true");
            }
            out.push(')');
            out
        }
    }
}

/// Most error-like lines lifted from the omitted middle of a truncated output.
const MAX_SALIENT_LINES: usize = 20;
const MAX_SALIENT_CHARS: usize = 200;

/// True for lines that look like a failure report (compiler errors, panics, stack traces).
fn is_salient_line(line: &str) -> bool {
    const MARKERS: &[&str] = &[
        "error",
        "fail",
        "panic",
        "exception",
        "traceback",
        "fatal",
        "assert",
    ];
    // Summary lines such as "0 failed" or "0 errors" report success, not a failure.
    const BENIGN: &[&str] = &["0 failed", "0 errors", "0 error", "no errors", "0 failures"];
    // Every line of a large output comes here, and almost none has a marker: find that out
    // without a lowercase copy.
    let bytes = line.as_bytes();
    let marked = (0..bytes.len()).any(|at| {
        matches!(bytes[at] | 0x20, b'e' | b'f' | b'p' | b't' | b'a')
            && MARKERS.iter().any(|m| {
                bytes[at..]
                    .get(..m.len())
                    .is_some_and(|part| part.eq_ignore_ascii_case(m.as_bytes()))
            })
    });
    if !marked {
        return false;
    }
    let lower = line.to_ascii_lowercase();
    !BENIGN.iter().any(|b| lower.contains(b))
}

fn open_spill_log(log_dir: &Path) -> io::Result<(String, BufWriter<File>)> {
    fs::create_dir_all(log_dir)?;
    let run_id = next_run_id();
    let log_path = log_dir.join(format!("{run_id}.log"));
    let file = File::create(&log_path)?;
    Ok((run_id, BufWriter::with_capacity(16 * 1024, file)))
}

fn read_cleaned_line<R: BufRead>(
    reader: &mut R,
    raw_line: &mut Vec<u8>,
) -> io::Result<Option<(String, bool)>> {
    raw_line.clear();
    let n = reader.read_until(b'\n', raw_line)?;
    if n == 0 {
        return Ok(None);
    }
    let had_newline = raw_line.last() == Some(&b'\n');
    let mut end = raw_line.len();
    if had_newline {
        end -= 1;
        if end > 0 && raw_line[end - 1] == b'\r' {
            end -= 1;
        }
    }
    let cleaned = collapse_cr_and_strip(&raw_line[..end]);
    Ok(Some((cleaned, had_newline)))
}

fn push_capped_utf8(dst: &mut String, src: &str, max_bytes: usize, full: &mut bool) {
    if *full || src.is_empty() {
        return;
    }
    let remaining = max_bytes.saturating_sub(dst.len());
    if remaining == 0 {
        *full = true;
        return;
    }
    if src.len() <= remaining {
        dst.push_str(src);
    } else {
        let end = src.floor_char_boundary(remaining);
        dst.push_str(&src[..end]);
        *full = true;
    }
}

fn format_salient_hits(
    hits: &[(usize, String)],
    total_hits: usize,
    run_id: &str,
    caller: CallerInterface,
) -> String {
    if total_hits == 0 {
        return String::new();
    }
    let mut out = format!("[AXI: {total_hits} error-like lines in the truncated part:]\n");
    for (no, clipped) in hits.iter().take(MAX_SALIENT_LINES) {
        out.push_str(&format!("{no}: {clipped}\n"));
    }
    if total_hits > MAX_SALIENT_LINES {
        let pattern_hint = format_log_pattern_hint(run_id, caller);
        out.push_str(&format!(
            "[AXI: +{} more -> {pattern_hint}]\n",
            total_hits - MAX_SALIENT_LINES
        ));
    }
    out
}

fn format_salient_hits_bounded(
    hits: &[(usize, String)],
    total_hits: usize,
    run_id: &str,
    caller: CallerInterface,
    max_bytes: usize,
) -> String {
    if total_hits == 0 {
        return String::new();
    }
    let full = format_salient_hits(hits, total_hits, run_id, caller);
    if full.len() <= max_bytes {
        return full;
    }

    let header = format!("[AXI: {total_hits} error-like lines in the truncated part:]\n");
    let pattern_hint = format_log_pattern_hint(run_id, caller);
    let mut out = header;
    let mut shown = 0usize;

    for (no, clipped) in hits.iter().take(MAX_SALIENT_LINES) {
        let prefix = format!("{no}: ");
        let remaining_after = total_hits.saturating_sub(shown + 1);
        let footer_reserve = if remaining_after > 0 {
            format!("[AXI: +{remaining_after} more -> {pattern_hint}]\n").len()
        } else {
            0
        };
        let entry_len = prefix.len() + clipped.len() + 1;
        if out.len() + entry_len + footer_reserve <= max_bytes {
            out.push_str(&prefix);
            out.push_str(clipped);
            out.push('\n');
            shown += 1;
        } else if shown == 0 {
            let avail = max_bytes
                .saturating_sub(out.len())
                .saturating_sub(footer_reserve)
                .saturating_sub(prefix.len() + 1);
            let short = clip_line_to_bytes(clipped, avail.max(24));
            out.push_str(&prefix);
            out.push_str(&short);
            out.push('\n');
            shown += 1;
            break;
        } else {
            break;
        }
    }

    if total_hits > shown {
        out.push_str(&format!(
            "[AXI: +{} more -> {pattern_hint}]\n",
            total_hits - shown
        ));
    }
    out
}

struct BoundedLine {
    text: String,
    orig_len: usize,
    salient_excerpt: Option<String>,
}

impl BoundedLine {
    fn from_cleaned(mut cleaned: String, max_bytes: usize) -> Self {
        let salient_excerpt = if is_salient_line(&cleaned) {
            Some(cleaned.chars().take(MAX_SALIENT_CHARS).collect())
        } else {
            None
        };
        let orig_len = cleaned.len();
        if cleaned.len() > max_bytes {
            let end = cleaned.floor_char_boundary(max_bytes);
            cleaned.truncate(end);
            cleaned.shrink_to_fit();
        }
        Self {
            text: cleaned,
            orig_len,
            salient_excerpt,
        }
    }

    fn as_ref(&self) -> LineRef<'_> {
        LineRef {
            text: &self.text,
            orig_len: self.orig_len,
        }
    }
}

/// Streams raw bytes line by line from `reader`, cleaning each line incrementally with
/// `collapse_cr_and_strip`, spilling directly to `<run_id>.log` once `policy` is exceeded,
/// and keeping only `head_lines`, a `tail_lines` ring buffer, up to `MAX_SALIENT_LINES`
/// salient hits, and exact byte/line counters in RAM.
pub fn format_axi_output_reader<R: BufRead>(
    reader: &mut R,
    policy: &AxiPolicy,
    caller: CallerInterface,
) -> io::Result<AxiFormatted> {
    let mut raw_line = Vec::with_capacity(256);
    let mut small_buf = String::new();
    let mut spill: Option<(String, BufWriter<File>)> = None;

    let mut head: Vec<BoundedLine> = Vec::new();
    let mut tail: VecDeque<(usize, BoundedLine)> = VecDeque::new();
    let mut salient_hits: Vec<(usize, String)> = Vec::new();
    let mut salient_total = 0usize;
    let mut byte_branch_salient: Vec<(usize, usize, String)> = Vec::new();

    let mut byte_prefix = String::new();
    let mut byte_prefix_full = false;

    let mut total_lines = 0usize;
    let mut raw_bytes = 0usize;
    let mut last_had_newline = false;
    let line_threshold = policy.head_lines.saturating_add(policy.tail_lines);

    while let Some((cleaned, had_newline)) = read_cleaned_line(reader, &mut raw_line)? {
        total_lines += 1;
        let line_bytes = cleaned.len() + usize::from(had_newline);
        raw_bytes += line_bytes;
        last_had_newline = had_newline;

        push_capped_utf8(
            &mut byte_prefix,
            &cleaned,
            policy.max_bytes,
            &mut byte_prefix_full,
        );
        if had_newline {
            push_capped_utf8(
                &mut byte_prefix,
                "\n",
                policy.max_bytes,
                &mut byte_prefix_full,
            );
        }

        if spill.is_none() && (total_lines > policy.max_lines || raw_bytes > policy.max_bytes) {
            let (run_id, mut writer) = open_spill_log(&policy.log_dir)?;
            if !small_buf.is_empty() {
                writer.write_all(small_buf.as_bytes())?;
                small_buf = String::new();
            }
            spill = Some((run_id, writer));
        }

        if let Some((_, ref mut writer)) = spill {
            writer.write_all(cleaned.as_bytes())?;
            if had_newline {
                writer.write_all(b"\n")?;
            }
        } else {
            small_buf.push_str(&cleaned);
            if had_newline {
                small_buf.push('\n');
            }
        }

        let bounded = BoundedLine::from_cleaned(cleaned, policy.max_bytes);
        if total_lines <= line_threshold {
            if let Some(ref clipped) = bounded.salient_excerpt {
                byte_branch_salient.push((total_lines, raw_bytes, clipped.clone()));
            }
        } else if !byte_branch_salient.is_empty() {
            byte_branch_salient.clear();
            byte_branch_salient.shrink_to_fit();
        }

        if total_lines <= policy.head_lines {
            head.push(bounded);
        } else if policy.tail_lines == 0 {
            if let Some(clipped) = bounded.salient_excerpt {
                salient_total += 1;
                if salient_hits.len() < MAX_SALIENT_LINES {
                    salient_hits.push((total_lines, clipped));
                }
            }
        } else {
            if tail.len() == policy.tail_lines {
                if let Some((evicted_no, evicted_line)) = tail.pop_front() {
                    if let Some(clipped) = evicted_line.salient_excerpt {
                        salient_total += 1;
                        if salient_hits.len() < MAX_SALIENT_LINES {
                            salient_hits.push((evicted_no, clipped));
                        }
                    }
                }
            }
            tail.push_back((total_lines, bounded));
        }
    }

    let Some((run_id, mut writer)) = spill else {
        return Ok(AxiFormatted {
            emitted_bytes: small_buf.len(),
            text: small_buf,
            truncated: false,
            run_id: None,
            raw_bytes,
        });
    };

    writer.flush()?;
    drop(writer);
    maybe_gc_spill_logs(&policy.log_dir);

    let out = if total_lines > line_threshold {
        let head_refs: Vec<LineRef<'_>> = head.iter().map(BoundedLine::as_ref).collect();
        let tail_refs: Vec<LineRef<'_>> = tail.iter().map(|(_, l)| l.as_ref()).collect();
        render_line_truncated(
            &head_refs,
            &tail_refs,
            total_lines,
            raw_bytes,
            last_had_newline,
            &salient_hits,
            salient_total,
            &run_id,
            policy,
            caller,
        )
    } else {
        render_byte_truncated(
            &byte_prefix,
            &byte_branch_salient,
            total_lines,
            raw_bytes,
            &run_id,
            policy,
            caller,
        )
    };

    let emitted_bytes = out.len();
    Ok(AxiFormatted {
        text: out,
        truncated: true,
        run_id: Some(run_id),
        raw_bytes,
        emitted_bytes,
    })
}

fn push_rg_line(grouped: &mut BTreeMap<String, (usize, Vec<String>)>, line: &str) {
    if line.is_empty() || line == "--" {
        return;
    }
    let search_from = if line.len() > 2 && line.as_bytes()[1] == b':' {
        2
    } else {
        0
    };
    let (file, rest) = if let Some(rel_idx) = line[search_from..].find(':') {
        let split_at = search_from + rel_idx;
        (&line[..split_at], Some(&line[split_at + 1..]))
    } else {
        (line, None)
    };
    let entry = grouped
        .entry(file.to_string())
        .or_insert_with(|| (0, Vec::new()));
    entry.0 += 1;
    if entry.1.len() < 2 {
        if let Some(sample) = rest {
            entry.1.push(sample.chars().take(160).collect());
        }
    }
}

fn render_rg_grouped(
    grouped: &BTreeMap<String, (usize, Vec<String>)>,
    non_empty_lines: usize,
    physical_lines: usize,
    raw_bytes: usize,
    run_id: &str,
    policy: &AxiPolicy,
    caller: CallerInterface,
) -> String {
    let total_files = grouped.len();
    let total_physical_lines = physical_lines.max(1);
    let page_end = bounded_page_end(1, total_physical_lines);
    let range_hint = format_log_range_hint(run_id, 1, page_end, caller);
    let pattern_hint = format_log_pattern_hint(run_id, caller);
    let mut out = if total_physical_lines == non_empty_lines {
        format!(
            "[AXI: rg matched {non_empty_lines} lines across {total_files} files ({raw_bytes} bytes) -> full output: {range_hint} or {pattern_hint}]\n"
        )
    } else {
        format!(
            "[AXI: rg matched {non_empty_lines} lines across {total_files} files ({total_physical_lines} log lines, {raw_bytes} bytes) -> full output: {range_hint} or {pattern_hint}]\n"
        )
    };

    let mut body_lines = 0usize;
    let mut body_bytes = 0usize;
    let mut shown_files = 0usize;
    for (file, (count, samples)) in grouped {
        let header_line = format!("{file} ({count} matches):\n");
        if shown_files > 0
            && (body_lines + 1 > policy.max_lines
                || body_bytes.saturating_add(header_line.len()) > policy.max_bytes)
        {
            break;
        }
        out.push_str(&header_line);
        body_lines += 1;
        body_bytes = body_bytes.saturating_add(header_line.len());
        shown_files += 1;
        for sample in samples {
            let sample_line = format!("  {sample}\n");
            if body_lines + 1 > policy.max_lines
                || body_bytes.saturating_add(sample_line.len()) > policy.max_bytes
            {
                break;
            }
            out.push_str(&sample_line);
            body_lines += 1;
            body_bytes = body_bytes.saturating_add(sample_line.len());
        }
    }

    if shown_files < total_files {
        let omitted_files = total_files - shown_files;
        out.push_str(&format!(
            "[AXI: {omitted_files} more files omitted -> inspect: {range_hint} or {pattern_hint}]\n"
        ));
    }

    out
}

enum RgSpillState {
    Content {
        grouped: BTreeMap<String, (usize, Vec<String>)>,
    },
    Files {
        total_files: usize,
        kept_bytes: usize,
        entries: Vec<String>,
    },
    Count {
        total_files: usize,
        total_matches: u64,
        kept_bytes: usize,
        entries: Vec<String>,
    },
}

impl RgSpillState {
    fn new(mode: RgOutputMode) -> Self {
        match mode {
            RgOutputMode::Content => Self::Content {
                grouped: BTreeMap::new(),
            },
            RgOutputMode::Files => Self::Files {
                total_files: 0,
                kept_bytes: 0,
                entries: Vec::new(),
            },
            RgOutputMode::Count => Self::Count {
                total_files: 0,
                total_matches: 0,
                kept_bytes: 0,
                entries: Vec::new(),
            },
        }
    }

    fn push_line(&mut self, line: &str, policy: &AxiPolicy) {
        match self {
            Self::Content { grouped } => push_rg_line(grouped, line),
            Self::Files {
                total_files,
                kept_bytes,
                entries,
            } => {
                if line.is_empty() {
                    return;
                }
                *total_files += 1;
                if entries.len() < policy.max_lines && *kept_bytes < policy.max_bytes {
                    *kept_bytes = kept_bytes.saturating_add(line.len() + 1);
                    entries.push(line.to_string());
                }
            }
            Self::Count {
                total_files,
                total_matches,
                kept_bytes,
                entries,
            } => {
                if line.is_empty() {
                    return;
                }
                *total_files += 1;
                let (count, display) = parse_rg_count_line(line);
                *total_matches = total_matches.saturating_add(count);
                if entries.len() < policy.max_lines && *kept_bytes < policy.max_bytes {
                    *kept_bytes = kept_bytes.saturating_add(display.len() + 1);
                    entries.push(display);
                }
            }
        }
    }

    fn render(
        &self,
        non_empty_lines: usize,
        physical_lines: usize,
        raw_bytes: usize,
        run_id: &str,
        policy: &AxiPolicy,
        caller: CallerInterface,
    ) -> String {
        match self {
            Self::Content { grouped } => render_rg_grouped(
                grouped,
                non_empty_lines,
                physical_lines,
                raw_bytes,
                run_id,
                policy,
                caller,
            ),
            Self::Files {
                total_files,
                entries,
                ..
            } => render_rg_files(
                entries,
                *total_files,
                physical_lines,
                raw_bytes,
                run_id,
                policy,
                caller,
            ),
            Self::Count {
                total_files,
                total_matches,
                entries,
                ..
            } => render_rg_counts(
                entries,
                *total_files,
                *total_matches,
                physical_lines,
                raw_bytes,
                run_id,
                policy,
                caller,
            ),
        }
    }
}

/// Parses a single `rg -c` output line into `(match_count, compact_display)`.
/// Splits on the last colon so Windows drive letters (`C:\...`) are preserved, and also handles
/// single-file count-only output without a `path:` prefix.
fn parse_rg_count_line(line: &str) -> (u64, String) {
    if let Some(colon_idx) = line.rfind(':') {
        if colon_idx > 0 {
            if let Ok(count) = line[colon_idx + 1..].trim().parse::<u64>() {
                return (count, format!("{}:{count}", &line[..colon_idx]));
            }
        }
    }
    if let Ok(count) = line.trim().parse::<u64>() {
        return (count, count.to_string());
    }
    (0, line.to_string())
}

fn append_rg_compact_entries(
    out: &mut String,
    entries: &[String],
    total_files: usize,
    range_hint: &str,
    pattern_hint: &str,
    policy: &AxiPolicy,
) {
    let mut shown_files = 0usize;
    for entry in entries {
        let entry_line = format!("{entry}\n");
        let emitted_lines = shown_files + 1;
        if emitted_lines + 2 > policy.max_lines
            || out.len() + entry_line.len() + 256 > policy.max_bytes
        {
            break;
        }
        out.push_str(&entry_line);
        shown_files += 1;
    }

    if shown_files < total_files {
        let omitted_files = total_files - shown_files;
        out.push_str(&format!(
            "[AXI: {omitted_files} more files omitted -> inspect: {range_hint} or {pattern_hint}]\n"
        ));
    }
}

fn render_rg_files(
    entries: &[String],
    total_files: usize,
    physical_lines: usize,
    raw_bytes: usize,
    run_id: &str,
    policy: &AxiPolicy,
    caller: CallerInterface,
) -> String {
    let total_physical_lines = physical_lines.max(1);
    let page_end = bounded_page_end(1, total_physical_lines);
    let range_hint = format_log_range_hint(run_id, 1, page_end, caller);
    let pattern_hint = format_log_pattern_hint(run_id, caller);
    let mut out = if total_physical_lines == total_files {
        format!(
            "[AXI: rg listed {total_files} files ({raw_bytes} bytes) -> full output: {range_hint} or {pattern_hint}]\n"
        )
    } else {
        format!(
            "[AXI: rg listed {total_files} files ({total_physical_lines} log lines, {raw_bytes} bytes) -> full output: {range_hint} or {pattern_hint}]\n"
        )
    };

    append_rg_compact_entries(
        &mut out,
        entries,
        total_files,
        &range_hint,
        &pattern_hint,
        policy,
    );
    out
}

#[allow(clippy::too_many_arguments)]
fn render_rg_counts(
    entries: &[String],
    total_files: usize,
    total_matches: u64,
    physical_lines: usize,
    raw_bytes: usize,
    run_id: &str,
    policy: &AxiPolicy,
    caller: CallerInterface,
) -> String {
    let total_physical_lines = physical_lines.max(1);
    let page_end = bounded_page_end(1, total_physical_lines);
    let range_hint = format_log_range_hint(run_id, 1, page_end, caller);
    let pattern_hint = format_log_pattern_hint(run_id, caller);
    let mut out = if total_physical_lines == total_files {
        format!(
            "[AXI: rg counted {total_matches} matches across {total_files} files ({raw_bytes} bytes) -> full output: {range_hint} or {pattern_hint}]\n"
        )
    } else {
        format!(
            "[AXI: rg counted {total_matches} matches across {total_files} files ({total_physical_lines} log lines, {raw_bytes} bytes) -> full output: {range_hint} or {pattern_hint}]\n"
        )
    };

    append_rg_compact_entries(
        &mut out,
        entries,
        total_files,
        &range_hint,
        &pattern_hint,
        policy,
    );
    out
}

/// Line-oriented `Write` sink that cleans `rg` output incrementally, spills directly to
/// `<run_id>.log` once `policy` limits are exceeded, and compacts large results according
/// to `RgOutputMode` without buffering the full payload in RAM.
pub struct RgAxiStreamWriter {
    policy: AxiPolicy,
    caller: CallerInterface,
    pending_line: Vec<u8>,
    small_buf: String,
    preview: Vec<u8>,
    spill: Option<(String, BufWriter<File>)>,
    state: RgSpillState,
    physical_lines: usize,
    non_empty_lines: usize,
    raw_bytes: usize,
    raw_input_bytes: usize,
    spill_err: Option<io::Error>,
}

impl RgAxiStreamWriter {
    pub fn new(policy: AxiPolicy, caller: CallerInterface) -> Self {
        Self::with_mode(RgOutputMode::Content, policy, caller)
    }

    pub fn with_mode(mode: RgOutputMode, policy: AxiPolicy, caller: CallerInterface) -> Self {
        Self {
            policy,
            caller,
            pending_line: Vec::with_capacity(256),
            small_buf: String::new(),
            preview: Vec::new(),
            spill: None,
            state: RgSpillState::new(mode),
            physical_lines: 0,
            non_empty_lines: 0,
            raw_bytes: 0,
            raw_input_bytes: 0,
            spill_err: None,
        }
    }

    fn has_spill_error(&self) -> bool {
        self.spill_err.is_some()
    }

    fn process_line(&mut self, line_bytes: &[u8], had_newline: bool) {
        let cleaned = collapse_cr_and_strip(line_bytes);
        self.physical_lines += 1;
        self.raw_bytes += cleaned.len() + usize::from(had_newline);
        if !cleaned.is_empty() {
            self.non_empty_lines += 1;
        }

        if self.spill.is_none()
            && (self.non_empty_lines > self.policy.max_lines
                || self.raw_bytes > self.policy.max_bytes)
        {
            match open_spill_log(&self.policy.log_dir) {
                Ok((run_id, mut writer)) => {
                    if !self.small_buf.is_empty() {
                        if let Err(err) = writer.write_all(self.small_buf.as_bytes()) {
                            self.spill_err = Some(err);
                            return;
                        }
                        for prev in self.small_buf.lines() {
                            self.state.push_line(prev, &self.policy);
                        }
                        self.small_buf = String::new();
                    }
                    self.spill = Some((run_id, writer));
                }
                Err(err) => {
                    self.spill_err = Some(err);
                    return;
                }
            }
        }

        if let Some((_, ref mut writer)) = self.spill {
            if let Err(err) = writer.write_all(cleaned.as_bytes()) {
                self.spill = None;
                self.spill_err = Some(err);
                return;
            }
            if had_newline {
                if let Err(err) = writer.write_all(b"\n") {
                    self.spill = None;
                    self.spill_err = Some(err);
                    return;
                }
            }
            self.state.push_line(&cleaned, &self.policy);
        } else {
            self.small_buf.push_str(&cleaned);
            if had_newline {
                self.small_buf.push('\n');
            }
        }
    }

    fn finish_inner(&mut self) -> io::Result<AxiFormatted> {
        if let Some(err) = self.spill_err.take() {
            self.spill = None;
            return Err(err);
        }

        if !self.pending_line.is_empty() {
            let line = std::mem::take(&mut self.pending_line);
            self.process_line(&line, false);
            if let Some(err) = self.spill_err.take() {
                self.spill = None;
                return Err(err);
            }
        }

        let Some((run_id, mut writer)) = self.spill.take() else {
            let text = std::mem::take(&mut self.small_buf);
            return Ok(AxiFormatted {
                emitted_bytes: text.len(),
                text,
                truncated: false,
                run_id: None,
                raw_bytes: self.raw_bytes,
            });
        };

        writer.flush()?;
        drop(writer);
        maybe_gc_spill_logs(&self.policy.log_dir);

        let out = self.state.render(
            self.non_empty_lines,
            self.physical_lines,
            self.raw_bytes,
            &run_id,
            &self.policy,
            self.caller,
        );

        let emitted_bytes = out.len();
        Ok(AxiFormatted {
            text: out,
            truncated: true,
            run_id: Some(run_id),
            raw_bytes: self.raw_bytes,
            emitted_bytes,
        })
    }

    /// Flushes any trailing unterminated line and finalizes the AXI-formatted output,
    /// returning the first spill-log I/O error if one occurred.
    pub fn finish(mut self) -> io::Result<AxiFormatted> {
        self.finish_inner()
    }

    /// Finalizes the AXI-formatted output, falling back to `format_spill_error_fallback`
    /// with the bounded `policy.max_bytes` preview and total `raw_bytes` if a spill-log
    /// I/O error occurred.
    pub fn finish_or_fallback(mut self) -> AxiFormatted {
        match self.finish_inner() {
            Ok(formatted) => formatted,
            Err(err) => {
                let raw_bytes = self.raw_input_bytes.max(self.raw_bytes);
                format_spill_error_fallback(&self.preview, raw_bytes, &err, &self.policy)
            }
        }
    }
}

impl io::Write for RgAxiStreamWriter {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        if buf.is_empty() {
            return Ok(0);
        }
        self.raw_input_bytes = self.raw_input_bytes.saturating_add(buf.len());
        if self.preview.len() < self.policy.max_bytes {
            let remaining = self.policy.max_bytes - self.preview.len();
            self.preview
                .extend_from_slice(&buf[..buf.len().min(remaining)]);
        }
        if self.spill_err.is_some() {
            return Ok(buf.len());
        }

        let mut rest = buf;
        while let Some(nl) = rest.iter().position(|&b| b == b'\n') {
            if self.pending_line.is_empty() {
                let line = rest[..nl].strip_suffix(b"\r").unwrap_or(&rest[..nl]);
                self.process_line(line, true);
            } else {
                self.pending_line.extend_from_slice(&rest[..nl]);
                if self.pending_line.last() == Some(&b'\r') {
                    self.pending_line.pop();
                }
                let mut line = std::mem::take(&mut self.pending_line);
                self.process_line(&line, true);
                line.clear();
                self.pending_line = line;
            }
            rest = &rest[nl + 1..];
            if self.spill_err.is_some() {
                return Ok(buf.len());
            }
        }
        if !rest.is_empty() {
            self.pending_line.extend_from_slice(rest);
        }
        Ok(buf.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        if self.spill_err.is_some() {
            return Ok(());
        }
        if let Some((_, ref mut writer)) = self.spill {
            if let Err(err) = writer.flush() {
                self.spill = None;
                self.spill_err = Some(err);
            }
        }
        Ok(())
    }
}

/// Streams `rg` content output line by line from `reader`, writing directly to `<run_id>.log` once
/// `policy` is exceeded and compacting large results by file (match counts and initial samples).
pub fn format_rg_axi_output_reader<R: BufRead>(
    reader: &mut R,
    policy: &AxiPolicy,
    caller: CallerInterface,
) -> io::Result<AxiFormatted> {
    format_rg_axi_output_reader_with_mode(reader, RgOutputMode::Content, policy, caller)
}

/// Streams `rg` output line by line from `reader`, writing directly to `<run_id>.log` once
/// `policy` is exceeded and compacting large results according to `mode`.
pub fn format_rg_axi_output_reader_with_mode<R: BufRead>(
    reader: &mut R,
    mode: RgOutputMode,
    policy: &AxiPolicy,
    caller: CallerInterface,
) -> io::Result<AxiFormatted> {
    let mut writer = RgAxiStreamWriter::with_mode(mode, policy.clone(), caller);
    loop {
        let chunk = reader.fill_buf()?;
        if chunk.is_empty() {
            break;
        }
        let len = chunk.len();
        writer.write_all(chunk)?;
        reader.consume(len);
        if writer.has_spill_error() {
            break;
        }
    }
    writer.finish()
}

pub fn is_valid_run_id(run_id: &str) -> bool {
    !run_id.is_empty()
        && run_id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
}

/// Streams lines in the 1-based inclusive range `[start.max(1), end]` from `{run_id}.log`,
/// reusing a single line buffer and stopping as soon as `end` is reached or `on_line` returns
/// `ControlFlow::Break(())`.
pub fn visit_log_range_while<F>(
    log_dir: &Path,
    run_id: &str,
    start: usize,
    end: usize,
    mut on_line: F,
) -> io::Result<()>
where
    F: FnMut(usize, &str) -> std::ops::ControlFlow<()>,
{
    if !is_valid_run_id(run_id) {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            format!("invalid run_id: {run_id}"),
        ));
    }

    let path = log_dir.join(format!("{run_id}.log"));
    let file = fs::File::open(path)?;

    let first_line = start.max(1);
    if end < first_line {
        return Ok(());
    }

    let mut reader = io::BufReader::new(file);
    let mut buf = String::new();
    let mut line_no = 0usize;

    loop {
        buf.clear();
        if reader.read_line(&mut buf)? == 0 {
            break;
        }
        line_no += 1;
        if line_no < first_line {
            continue;
        }
        let line = if let Some(stripped) = buf.strip_suffix('\n') {
            stripped.strip_suffix('\r').unwrap_or(stripped)
        } else {
            buf.as_str()
        };
        if on_line(line_no, line).is_break() || line_no >= end {
            break;
        }
    }

    Ok(())
}

/// Reads lines in `[start.max(1), end]` from `{run_id}.log`, stopping once `max_bytes` is reached.
/// Clips a single oversized line on a UTF-8 boundary and appends a continuation hint when capped.
pub fn read_log_range_capped(
    log_dir: &Path,
    run_id: &str,
    start: usize,
    end: usize,
    max_bytes: usize,
    caller: CallerInterface,
) -> io::Result<String> {
    const MAX_PREALLOC_LINES: usize = 512;
    const EST_BYTES_PER_LINE: usize = 80;

    let first_line = start.max(1);
    let estimated_lines = if end >= first_line {
        end.saturating_sub(first_line)
            .saturating_add(1)
            .min(MAX_PREALLOC_LINES)
    } else {
        0
    };
    let prealloc = estimated_lines
        .saturating_mul(EST_BYTES_PER_LINE)
        .min(max_bytes);
    let mut out = String::with_capacity(prealloc);
    let mut capped_next_line: Option<usize> = None;
    let mut clipped_line_no: Option<usize> = None;

    visit_log_range_while(log_dir, run_id, start, end, |line_no, line| {
        let prefix = format!("{line_no}: ");
        let needed = prefix.len() + line.len() + 1;
        if out.len().saturating_add(needed) <= max_bytes {
            out.push_str(&prefix);
            out.push_str(line);
            out.push('\n');
            std::ops::ControlFlow::Continue(())
        } else if out.is_empty() {
            let avail = max_bytes.saturating_sub(prefix.len() + 1);
            let clipped = clip_line_to_bytes(line, avail);
            out.push_str(&prefix);
            out.push_str(&clipped);
            out.push('\n');
            clipped_line_no = Some(line_no);
            capped_next_line = Some(line_no.saturating_add(1));
            std::ops::ControlFlow::Break(())
        } else {
            capped_next_line = Some(line_no);
            std::ops::ControlFlow::Break(())
        }
    })?;

    if let Some(next_line) = capped_next_line {
        let pattern_hint = format_log_pattern_hint(run_id, caller);
        let clip_note = clipped_line_no
            .map(|n| format!(" (line {n} clipped)"))
            .unwrap_or_default();
        if next_line <= end {
            let next_end = bounded_page_end(next_line, end);
            let next_hint = format_log_range_hint(run_id, next_line, next_end, caller);
            let _ = writeln!(
                out,
                "[AXI: log read capped at {max_bytes} bytes{clip_note} -> continue: {next_hint} or {pattern_hint}]"
            );
        } else if !clip_note.is_empty() {
            let _ = writeln!(
                out,
                "[AXI: log read capped at {max_bytes} bytes{clip_note} -> narrow with {pattern_hint}]"
            );
        }
    }

    Ok(out)
}

fn next_run_id() -> String {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_nanos();
    let seq = RUN_SEQ.fetch_add(1, Ordering::Relaxed);
    format!("{nanos:x}-{:x}-{seq:x}", std::process::id())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn clean_output_strips_ansi_and_collapses_carriage_returns() {
        let raw = b"\x1b[32mDownloading 10%\rDownloading 100%\x1b[0m\r\nDone\r\n";
        assert_eq!(clean_output(raw), "Downloading 100%\nDone\n");
    }

    #[test]
    fn clean_output_decodes_windows_1252_accented_bytes_without_replacement_char() {
        // "Configuração: ação & café €" in CP1252 with ANSI color codes
        let raw = b"\x1b[33mConfigura\xe7\xe3o: a\xe7\xe3o & caf\xe9 \x80\x1b[0m\r\n";
        let cleaned = clean_output(raw);
        assert_eq!(cleaned, "Configuração: ação & café €\n");
        assert!(!cleaned.contains('\u{FFFD}'));
    }

    #[test]
    fn format_truncates_and_reads_back_exact_range() {
        let dir = std::env::temp_dir().join(format!("axish-test-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        let policy = AxiPolicy {
            max_lines: 10,
            head_lines: 3,
            tail_lines: 3,
            max_bytes: 1024,
            log_dir: dir.clone(),
        };

        let raw: String = (1..=20).map(|i| format!("line {i}\n")).collect();
        let mut cursor = io::Cursor::new(raw.as_bytes());
        let res = format_axi_output_reader(&mut cursor, &policy, CallerInterface::Cli).unwrap();
        assert!(res.truncated);
        let run_id = res.run_id.expect("run_id present");
        assert!(res.text.contains("truncated 14 lines"));
        assert!(res
            .text
            .contains(&format!("axish log {run_id} --lines 4..17")));
        assert!(!res.text.contains("read_log"));
        assert!(res.text.contains("line 1\nline 2\nline 3"));
        assert!(res.text.contains("line 18\nline 19\nline 20"));

        let slice = read_log_range_capped(
            &dir,
            &run_id,
            4,
            6,
            DEFAULT_LOG_READ_MAX_BYTES,
            CallerInterface::Cli,
        )
        .unwrap();
        assert_eq!(slice, "4: line 4\n5: line 5\n6: line 6\n");
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn truncation_lifts_error_lines_from_omitted_middle() {
        let dir = std::env::temp_dir().join(format!("axish-salient-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        let policy = AxiPolicy {
            max_lines: 10,
            head_lines: 3,
            tail_lines: 3,
            max_bytes: 1 << 20,
            log_dir: dir.clone(),
        };
        let mut raw = String::new();
        for i in 1..=40 {
            match i {
                12 => raw.push_str("error[E0308]: mismatched types\n"),
                20 => raw.push_str("test result: ok. 3 passed; 0 failed\n"),
                25 => raw.push_str("thread 'main' panicked at src/lib.rs:9\n"),
                _ => raw.push_str(&format!("compiling crate {i}\n")),
            }
        }
        let mut cursor = io::Cursor::new(raw.as_bytes());
        let res = format_axi_output_reader(&mut cursor, &policy, CallerInterface::Cli).unwrap();
        assert!(
            res.text.contains(
                "[AXI: 2 error-like lines in the truncated part:]\n12: error[E0308]: mismatched types\n25: thread 'main' panicked"
            ),
            "{}",
            res.text
        );
        assert!(!res.text.contains("0 failed"));
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn read_log_range_rejects_path_traversal() {
        let dir = std::env::temp_dir();
        let err = read_log_range_capped(
            &dir,
            "../secret",
            1,
            10,
            DEFAULT_LOG_READ_MAX_BYTES,
            CallerInterface::Cli,
        )
        .unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::InvalidInput);
        let err =
            visit_log_range_while(&dir, "", 1, 10, |_, _| std::ops::ControlFlow::Continue(()))
                .unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::InvalidInput);
    }

    #[test]
    fn read_log_range_handles_edge_cases_and_line_endings() {
        let dir = std::env::temp_dir().join(format!("axish-range-edge-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();

        // Missing file returns NotFound even when end < start or end == 0
        let err = read_log_range_capped(
            &dir,
            "missing",
            1,
            10,
            DEFAULT_LOG_READ_MAX_BYTES,
            CallerInterface::Cli,
        )
        .unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::NotFound);
        let err = read_log_range_capped(
            &dir,
            "missing",
            5,
            2,
            DEFAULT_LOG_READ_MAX_BYTES,
            CallerInterface::Cli,
        )
        .unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::NotFound);
        let err = read_log_range_capped(
            &dir,
            "missing",
            0,
            0,
            DEFAULT_LOG_READ_MAX_BYTES,
            CallerInterface::Cli,
        )
        .unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::NotFound);

        // Mixed \r\n, \n, empty line, and final line without trailing newline
        fs::write(dir.join("crlf.log"), "first\r\nsecond\n\r\nfourth").unwrap();

        // start == 0 is treated as line 1
        assert_eq!(
            read_log_range_capped(
                &dir,
                "crlf",
                0,
                2,
                DEFAULT_LOG_READ_MAX_BYTES,
                CallerInterface::Cli,
            )
            .unwrap(),
            "1: first\n2: second\n"
        );
        // Full read including empty CRLF line and final line without trailing newline
        assert_eq!(
            read_log_range_capped(
                &dir,
                "crlf",
                1,
                usize::MAX,
                DEFAULT_LOG_READ_MAX_BYTES,
                CallerInterface::Cli,
            )
            .unwrap(),
            "1: first\n2: second\n3: \n4: fourth\n"
        );
        // end < start and start == 0, end == 0 return empty string on existing file
        assert_eq!(
            read_log_range_capped(
                &dir,
                "crlf",
                4,
                2,
                DEFAULT_LOG_READ_MAX_BYTES,
                CallerInterface::Cli,
            )
            .unwrap(),
            ""
        );
        assert_eq!(
            read_log_range_capped(
                &dir,
                "crlf",
                0,
                0,
                DEFAULT_LOG_READ_MAX_BYTES,
                CallerInterface::Cli,
            )
            .unwrap(),
            ""
        );
        // start past EOF returns empty string
        assert_eq!(
            read_log_range_capped(
                &dir,
                "crlf",
                10,
                20,
                DEFAULT_LOG_READ_MAX_BYTES,
                CallerInterface::Cli,
            )
            .unwrap(),
            ""
        );

        // visit_log_range_while stops at end (invalid UTF-8 after end is never read)
        fs::write(dir.join("early.log"), b"line1\nline2\n\xff\xfe\n").unwrap();
        let mut seen = Vec::new();
        visit_log_range_while(&dir, "early", 1, 2, |no, line| {
            seen.push((no, line.to_string()));
            std::ops::ControlFlow::Continue(())
        })
        .unwrap();
        assert_eq!(
            seen,
            vec![(1, "line1".to_string()), (2, "line2".to_string())]
        );

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn rg_compaction_groups_by_file_with_counts_and_samples() {
        let dir = std::env::temp_dir().join(format!("axish-rggroup-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        let policy = AxiPolicy {
            max_lines: 12,
            head_lines: 4,
            tail_lines: 4,
            max_bytes: 2048,
            log_dir: dir.clone(),
        };

        let mut raw = String::new();
        for f in 1..=3 {
            for line in 1..=8 {
                raw.push_str(&format!(
                    "src\\mod_{f}.rs:{line}:let x_{line} = target();\n"
                ));
            }
        }
        let mut cursor = io::Cursor::new(raw.as_bytes());
        let res = format_rg_axi_output_reader(&mut cursor, &policy, CallerInterface::Cli).unwrap();
        assert!(res.truncated);
        let run_id = res.run_id.expect("spill log created");
        assert!(res.text.contains("24 lines across 3 files"));
        assert!(res
            .text
            .contains(&format!("axish log {run_id} --lines 1..24")));
        assert!(!res.text.contains("read_log"));
        assert!(res.text.contains("src\\mod_1.rs (8 matches):"));
        assert!(res.text.contains("1:let x_1 = target();"));

        let full = read_log_range_capped(
            &dir,
            &run_id,
            1,
            24,
            DEFAULT_LOG_READ_MAX_BYTES,
            CallerInterface::Cli,
        )
        .unwrap();
        assert_eq!(full.lines().count(), 24);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn cleanup_spill_logs_evicts_by_size_and_age() {
        let dir = std::env::temp_dir().join(format!("axish-gctest-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();

        let f1 = dir.join("a.log");
        let f2 = dir.join("b.log");
        let f3 = dir.join("c.log");
        fs::write(&f1, vec![b'x'; 100]).unwrap();
        std::thread::sleep(Duration::from_millis(20));
        fs::write(&f2, vec![b'y'; 100]).unwrap();
        std::thread::sleep(Duration::from_millis(20));
        fs::write(&f3, vec![b'z'; 100]).unwrap();

        // Cap at 210 bytes -> oldest (a.log) must be evicted
        let removed = cleanup_spill_logs(&dir, Duration::from_secs(3600), 210).unwrap();
        assert_eq!(removed, 1);
        assert!(!f1.exists());
        assert!(f2.exists());
        assert!(f3.exists());

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn format_axi_output_emits_caller_aware_hints_for_lines_bytes_and_salient_overflow() {
        let dir = std::env::temp_dir().join(format!("axish-caller-hints-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        let policy = AxiPolicy {
            max_lines: 10,
            head_lines: 2,
            tail_lines: 2,
            max_bytes: 1 << 20,
            log_dir: dir.clone(),
        };

        // > 20 error-like lines in the omitted middle triggers salient overflow hint
        let mut raw = String::new();
        raw.push_str("head 1\nhead 2\n");
        for i in 1..=25 {
            raw.push_str(&format!("error: failure {i}\n"));
        }
        raw.push_str("tail 1\ntail 2\n");

        let mut cli_cursor = io::Cursor::new(raw.as_bytes());
        let cli_res =
            format_axi_output_reader(&mut cli_cursor, &policy, CallerInterface::Cli).unwrap();
        let cli_id = cli_res.run_id.as_deref().unwrap();
        assert!(
            cli_res
                .text
                .contains(&format!("axish log {cli_id} --lines 3..27")),
            "{}",
            cli_res.text
        );
        assert!(
            cli_res.text.contains(&format!(
                "[AXI: +5 more -> axish log {cli_id} --pattern <regex>]"
            )),
            "{}",
            cli_res.text
        );
        assert!(!cli_res.text.contains("read_log"), "{}", cli_res.text);

        let mut mcp_cursor = io::Cursor::new(raw.as_bytes());
        let mcp_res =
            format_axi_output_reader(&mut mcp_cursor, &policy, CallerInterface::Mcp).unwrap();
        let mcp_id = mcp_res.run_id.as_deref().unwrap();
        assert!(
            mcp_res.text.contains(&format!(
                "read_log(run_id=\"{mcp_id}\", start_line=3, end_line=27)"
            )),
            "{}",
            mcp_res.text
        );
        assert!(
            mcp_res.text.contains(&format!(
                "[AXI: +5 more -> read_log(run_id=\"{mcp_id}\", pattern=\"<regex>\")]"
            )),
            "{}",
            mcp_res.text
        );
        assert!(!mcp_res.text.contains("axish log"), "{}", mcp_res.text);

        // Byte-based truncation (few lines, large byte size)
        let byte_policy = AxiPolicy {
            max_lines: 50,
            head_lines: 10,
            tail_lines: 10,
            max_bytes: 64,
            log_dir: dir.clone(),
        };
        let long_line = format!("{}\n{}\n", "a".repeat(80), "b".repeat(80));
        let mut cli_byte_cursor = io::Cursor::new(long_line.as_bytes());
        let cli_byte =
            format_axi_output_reader(&mut cli_byte_cursor, &byte_policy, CallerInterface::Cli)
                .unwrap();
        let cli_byte_id = cli_byte.run_id.as_deref().unwrap();
        assert!(
            cli_byte
                .text
                .contains(&format!("axish log {cli_byte_id} --lines 1..2")),
            "{}",
            cli_byte.text
        );
        assert!(!cli_byte.text.contains("read_log"), "{}", cli_byte.text);

        let mut mcp_byte_cursor = io::Cursor::new(long_line.as_bytes());
        let mcp_byte =
            format_axi_output_reader(&mut mcp_byte_cursor, &byte_policy, CallerInterface::Mcp)
                .unwrap();
        let mcp_byte_id = mcp_byte.run_id.as_deref().unwrap();
        assert!(
            mcp_byte.text.contains(&format!(
                "read_log(run_id=\"{mcp_byte_id}\", start_line=1, end_line=2)"
            )),
            "{}",
            mcp_byte.text
        );
        assert!(!mcp_byte.text.contains("axish log"), "{}", mcp_byte.text);

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn rg_compaction_emits_mcp_hints_including_omitted_files_footer() {
        let dir = std::env::temp_dir().join(format!("axish-rgmcp-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        let policy = AxiPolicy {
            max_lines: 8,
            head_lines: 2,
            tail_lines: 2,
            max_bytes: 2048,
            log_dir: dir.clone(),
        };

        let mut raw = String::new();
        for f in 1..=6 {
            for line in 1..=3 {
                raw.push_str(&format!("src/file_{f}.rs:{line}:match_{line}\n"));
            }
        }
        let mut cursor = io::Cursor::new(raw.as_bytes());
        let mcp_res =
            format_rg_axi_output_reader(&mut cursor, &policy, CallerInterface::Mcp).unwrap();
        let run_id = mcp_res.run_id.as_deref().unwrap();
        let expected_hint = format!("read_log(run_id=\"{run_id}\", start_line=1, end_line=18)");
        assert!(
            mcp_res
                .text
                .contains(&format!("full output: {expected_hint}")),
            "{}",
            mcp_res.text
        );
        assert!(
            mcp_res.text.contains(&format!("inspect: {expected_hint}")),
            "{}",
            mcp_res.text
        );
        assert!(!mcp_res.text.contains("axish log"), "{}", mcp_res.text);

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn clean_output_strips_conpty_vt_and_osc_sequences() {
        let raw = concat!(
            "\x1b[?25l\x1b[2J\x1b[H",
            "\x1b]0;C:\\Windows\\System32\\cmd.exe\x07",
            "\x1b[32m>>> \x1b[0mprint('hi')\r\n",
            "hi\r\n",
            "\x1b[?25h>>> "
        );
        assert_eq!(clean_output(raw.as_bytes()), ">>> print('hi')\nhi\n>>> ");
    }

    #[test]
    fn format_axi_output_reader_handles_all_edge_cases() {
        let dir = std::env::temp_dir().join(format!("axish-stream-edge-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        let line_policy = AxiPolicy {
            max_lines: 10,
            head_lines: 3,
            tail_lines: 3,
            max_bytes: 4096,
            log_dir: dir.clone(),
        };
        let byte_policy = AxiPolicy {
            max_lines: 50,
            head_lines: 10,
            tail_lines: 10,
            max_bytes: 37,
            log_dir: dir.clone(),
        };
        let zero_tail_policy = AxiPolicy {
            max_lines: 4,
            head_lines: 2,
            tail_lines: 0,
            max_bytes: 4096,
            log_dir: dir.clone(),
        };

        // Empty and small inputs (no spill log created)
        let empty = format_axi_output_reader(
            &mut io::Cursor::new(b""),
            &line_policy,
            CallerInterface::Cli,
        )
        .unwrap();
        assert!(!empty.truncated);
        assert!(empty.run_id.is_none());
        assert_eq!(empty.text, "");
        assert_eq!(empty.raw_bytes, 0);
        assert_eq!(empty.emitted_bytes, 0);

        let single_lf = format_axi_output_reader(
            &mut io::Cursor::new(b"\n"),
            &line_policy,
            CallerInterface::Cli,
        )
        .unwrap();
        assert!(!single_lf.truncated);
        assert!(single_lf.run_id.is_none());
        assert_eq!(single_lf.text, "\n");
        assert_eq!(single_lf.raw_bytes, 1);
        assert_eq!(single_lf.emitted_bytes, 1);

        let no_lf = format_axi_output_reader(
            &mut io::Cursor::new(b"hello\nworld"),
            &line_policy,
            CallerInterface::Cli,
        )
        .unwrap();
        assert!(!no_lf.truncated);
        assert!(no_lf.run_id.is_none());
        assert_eq!(no_lf.text, "hello\nworld");
        assert_eq!(no_lf.raw_bytes, 11);
        assert_eq!(no_lf.emitted_bytes, 11);

        let cleaned_small = format_axi_output_reader(
            &mut io::Cursor::new(b"\x1b[32m10%\r100%\x1b[0m\r\nConfigura\xe7\xe3o \x80\r\n"),
            &line_policy,
            CallerInterface::Mcp,
        )
        .unwrap();
        assert!(!cleaned_small.truncated);
        assert!(cleaned_small.run_id.is_none());
        assert_eq!(cleaned_small.text, "100%\nConfiguração €\n");
        assert_eq!(cleaned_small.raw_bytes, cleaned_small.text.len());
        assert_eq!(cleaned_small.emitted_bytes, cleaned_small.text.len());

        // Large CRLF + CR-overwrite + CP1252 + ANSI + >20 salient errors (CLI and MCP)
        let mut large = Vec::new();
        for i in 1..=60 {
            match i {
                5..=30 => {
                    large.extend_from_slice(format!("\x1b[31merror[E{i:04}]: caf").as_bytes());
                    large.extend_from_slice(b"\xe9 \x80 failed\x1b[0m\r\n");
                }
                35 => {
                    large.extend_from_slice(b"test result: ok. 10 passed; 0 failed\r\n");
                }
                _ => {
                    large.extend_from_slice(
                        format!("progress 10%\rprogress 100% line {i}\r\n").as_bytes(),
                    );
                }
            }
        }
        for caller in [CallerInterface::Cli, CallerInterface::Mcp] {
            let res = format_axi_output_reader(&mut io::Cursor::new(&large), &line_policy, caller)
                .unwrap();
            assert!(res.truncated);
            assert_eq!(res.emitted_bytes, res.text.len());
            let run_id = res.run_id.as_deref().expect("spill log created");
            let spill_log = fs::read_to_string(dir.join(format!("{run_id}.log"))).unwrap();
            assert_eq!(res.raw_bytes, spill_log.len());
            assert!(spill_log.ends_with('\n'));
            assert!(!spill_log.contains('\r'));
            assert!(!spill_log.contains('\x1b'));
            assert!(spill_log.contains("error[E0005]: café € failed\n"));

            assert!(res.text.starts_with(
                "progress 100% line 1\nprogress 100% line 2\nprogress 100% line 3\n\n"
            ));
            assert!(res.text.ends_with(
                "\nprogress 100% line 58\nprogress 100% line 59\nprogress 100% line 60\n"
            ));
            assert!(res.text.contains("truncated 54 lines"));
            assert!(res
                .text
                .contains("[AXI: 26 error-like lines in the truncated part:]\n5: error[E0005]: café € failed\n"));
            assert!(res.text.contains("24: error[E0024]: café € failed\n"));
            assert!(!res.text.contains("25: error[E0025]"));
            assert!(!res.text.contains("0 failed"));

            match caller {
                CallerInterface::Cli => {
                    assert!(res
                        .text
                        .contains(&format!("axish log {run_id} --lines 4..57")));
                    assert!(res.text.contains(&format!(
                        "[AXI: +6 more -> axish log {run_id} --pattern <regex>]"
                    )));
                }
                CallerInterface::Mcp => {
                    assert!(res.text.contains(&format!(
                        "read_log(run_id=\"{run_id}\", start_line=4, end_line=57)"
                    )));
                    assert!(res.text.contains(&format!(
                        "[AXI: +6 more -> read_log(run_id=\"{run_id}\", pattern=\"<regex>\")]"
                    )));
                }
            }
        }

        // tail_lines == 0 salient extraction
        let zero_tail = format_axi_output_reader(
            &mut io::Cursor::new(&large),
            &zero_tail_policy,
            CallerInterface::Cli,
        )
        .unwrap();
        assert!(zero_tail.truncated);
        assert_eq!(zero_tail.emitted_bytes, zero_tail.text.len());
        let zt_id = zero_tail.run_id.as_deref().expect("spill log created");
        assert!(zero_tail
            .text
            .starts_with("progress 100% line 1\nprogress 100% line 2\n\n"));
        assert!(zero_tail.text.contains("truncated 58 lines"));
        assert!(zero_tail
            .text
            .contains(&format!("axish log {zt_id} --lines 3..60")));
        assert!(zero_tail.text.contains(
            "[AXI: 26 error-like lines in the truncated part:]\n5: error[E0005]: café € failed\n"
        ));
        assert!(zero_tail.text.contains(&format!(
            "[AXI: +6 more -> axish log {zt_id} --pattern <regex>]\n\n\n"
        )));
        assert!(!zero_tail.text.contains("progress 100% line 60"));

        // Large without trailing newline preserves no trailing newline in output and spill log
        let mut no_trail = large.clone();
        no_trail.extend_from_slice(b"final-no-newline");
        let res_no_trail = format_axi_output_reader(
            &mut io::Cursor::new(&no_trail),
            &line_policy,
            CallerInterface::Cli,
        )
        .unwrap();
        assert!(res_no_trail.truncated);
        assert_eq!(res_no_trail.emitted_bytes, res_no_trail.text.len());
        assert!(res_no_trail.text.ends_with("final-no-newline"));
        assert!(!res_no_trail.text.ends_with('\n'));
        let nt_id = res_no_trail.run_id.as_deref().expect("spill log created");
        let nt_log = fs::read_to_string(dir.join(format!("{nt_id}.log"))).unwrap();
        assert!(nt_log.ends_with("final-no-newline"));
        assert!(!nt_log.ends_with('\n'));

        // Byte-based truncation with multi-byte UTF-8 boundary spanning max_bytes (35 'a' + 3-byte '€')
        let utf8_boundary = format!("{}€€€\nsecond line\n", "a".repeat(35));
        for caller in [CallerInterface::Cli, CallerInterface::Mcp] {
            let res = format_axi_output_reader(
                &mut io::Cursor::new(utf8_boundary.as_bytes()),
                &byte_policy,
                caller,
            )
            .unwrap();
            assert!(res.truncated);
            assert_eq!(res.raw_bytes, utf8_boundary.len());
            assert_eq!(res.emitted_bytes, res.text.len());
            let run_id = res.run_id.as_deref().expect("spill log created");
            let spill_log = fs::read_to_string(dir.join(format!("{run_id}.log"))).unwrap();
            assert_eq!(spill_log, utf8_boundary);

            let expected_prefix = format!("{}\n[AXI: truncated long output", "a".repeat(35));
            assert!(res.text.starts_with(&expected_prefix), "{}", res.text);
            assert!(!res.text.contains('€'));
            match caller {
                CallerInterface::Cli => assert!(res
                    .text
                    .contains(&format!("axish log {run_id} --lines 1..2"))),
                CallerInterface::Mcp => assert!(res.text.contains(&format!(
                    "read_log(run_id=\"{run_id}\", start_line=1, end_line=2)"
                ))),
            }
        }

        // Rg compaction (small untruncated + large with empty lines, `--`, Windows drive paths)
        let small_rg = "C:\\repo\\src\\lib.rs:1:fn main() {}\r\n";
        let small_rg_res = format_rg_axi_output_reader(
            &mut io::Cursor::new(small_rg.as_bytes()),
            &line_policy,
            CallerInterface::Cli,
        )
        .unwrap();
        assert!(!small_rg_res.truncated);
        assert!(small_rg_res.run_id.is_none());
        assert_eq!(small_rg_res.text, "C:\\repo\\src\\lib.rs:1:fn main() {}\n");

        let mut rg_raw = String::new();
        for f in 1..=8 {
            for line in 1..=4 {
                rg_raw.push_str(&format!(
                    "C:\\repo\\src\\mod_{f}.rs:{line}:let x_{line} = target();\r\n"
                ));
            }
            rg_raw.push_str("--\r\n\r\n");
        }
        for caller in [CallerInterface::Cli, CallerInterface::Mcp] {
            let mut cursor = io::Cursor::new(rg_raw.as_bytes());
            let act = format_rg_axi_output_reader(&mut cursor, &line_policy, caller).unwrap();
            assert!(act.truncated);
            assert_eq!(act.emitted_bytes, act.text.len());
            let run_id = act.run_id.as_deref().expect("spill log created");
            let act_log = fs::read_to_string(dir.join(format!("{run_id}.log"))).unwrap();
            assert_eq!(act.raw_bytes, act_log.len());
            assert!(!act_log.contains('\r'));
            assert!(act_log.contains("C:\\repo\\src\\mod_8.rs:4:let x_4 = target();\n--\n\n"));

            assert!(act
                .text
                .contains("rg matched 40 lines across 8 files (48 log lines,"));
            assert!(act.text.contains("C:\\repo\\src\\mod_1.rs (4 matches):\n"));
            assert!(act.text.contains("  1:let x_1 = target();\n"));
            assert!(act.text.contains("  2:let x_2 = target();\n"));
            assert!(!act.text.contains("  3:let x_3 = target();"));
            assert!(!act.text.contains("-- ("));
            assert!(act.text.contains("more files omitted -> inspect:"));
            match caller {
                CallerInterface::Cli => assert!(act
                    .text
                    .contains(&format!("axish log {run_id} --lines 1..48"))),
                CallerInterface::Mcp => assert!(act.text.contains(&format!(
                    "read_log(run_id=\"{run_id}\", start_line=1, end_line=48)"
                ))),
            }
        }

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn spill_error_fallback_caps_utf8_and_reports_error_kind_and_raw_bytes() {
        let policy = AxiPolicy {
            max_lines: 10,
            head_lines: 3,
            tail_lines: 3,
            max_bytes: 20,
            log_dir: std::env::temp_dir(),
        };
        let preview = format!("{}€€€tail", "a".repeat(18));
        let err = io::Error::new(io::ErrorKind::PermissionDenied, "disk full or unwritable");
        let res = format_spill_error_fallback(preview.as_bytes(), 999_999, &err, &policy);

        assert!(res.truncated);
        assert_eq!(res.run_id, None);
        assert_eq!(res.raw_bytes, 999_999);
        assert_eq!(res.emitted_bytes, res.text.len());
        assert!(res.text.starts_with(&"a".repeat(18)), "{}", res.text);
        assert!(
            res.text
                .contains("[AXI: spill_format_error (PermissionDenied):"),
            "{}",
            res.text
        );
        assert!(res.text.contains("999999 bytes total"), "{}", res.text);
        assert!(res.text.contains("capped at 20 bytes"), "{}", res.text);
    }

    #[test]
    fn line_truncation_enforces_max_bytes_on_one_mib_lines_with_utf8_clipping() {
        let dir = std::env::temp_dir().join(format!("axish-line-budget-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        let policy = AxiPolicy {
            max_lines: 10,
            head_lines: 3,
            tail_lines: 3,
            max_bytes: 4096,
            log_dir: dir.clone(),
        };

        // 12 lines (> head_lines + tail_lines = 6), each ~1 MiB with multi-byte UTF-8 chars.
        let one_mib_head = format!("HEAD-{}€€€\n", "x".repeat(1024 * 1024));
        let one_mib_tail = format!("TAIL-{}€€€\n", "y".repeat(1024 * 1024));
        let mut raw = Vec::new();
        for _ in 0..4 {
            raw.extend_from_slice(one_mib_head.as_bytes());
        }
        raw.extend_from_slice(b"error[E0308]: buried failure in middle\n");
        for i in 0..3 {
            raw.extend_from_slice(format!("mid {i}\n").as_bytes());
        }
        for _ in 0..4 {
            raw.extend_from_slice(one_mib_tail.as_bytes());
        }

        for caller in [CallerInterface::Cli, CallerInterface::Mcp] {
            let mut cursor = io::Cursor::new(&raw);
            let res = format_axi_output_reader(&mut cursor, &policy, caller).unwrap();
            assert!(res.truncated);
            assert_eq!(res.emitted_bytes, res.text.len());
            // Bounded by policy.max_bytes + fixed banner overhead (well under 2 KiB overhead).
            assert!(
                res.emitted_bytes <= policy.max_bytes + 512,
                "emitted_bytes={} exceeded budget+overhead",
                res.emitted_bytes
            );
            assert!(res.text.contains(LINE_CLIP_MARKER), "{}", res.text);
            assert!(res.text.contains("HEAD-"), "{}", res.text);
            assert!(res.text.contains("TAIL-"), "{}", res.text);
            assert!(
                res.text.contains("error[E0308]: buried failure in middle"),
                "{}",
                res.text
            );
        }

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn byte_truncation_includes_salient_hits_within_max_bytes_and_bounded_page_hint() {
        let dir = std::env::temp_dir().join(format!("axish-byte-salient-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        // head_lines + tail_lines = 400 so 250 lines enters the byte-truncation branch.
        let policy = AxiPolicy {
            max_lines: 300,
            head_lines: 200,
            tail_lines: 200,
            max_bytes: 1024,
            log_dir: dir.clone(),
        };

        let mut raw = String::new();
        raw.push_str(&format!("{}\n", "a".repeat(2048)));
        for i in 2..=250 {
            if i == 120 {
                raw.push_str("error[E0599]: no method named `foo` found\n");
            } else if i == 240 {
                raw.push_str("fatal: unable to access remote\n");
            } else {
                raw.push_str(&format!("normal line {i}\n"));
            }
        }

        for caller in [CallerInterface::Cli, CallerInterface::Mcp] {
            let mut cursor = io::Cursor::new(raw.as_bytes());
            let res = format_axi_output_reader(&mut cursor, &policy, caller).unwrap();
            let run_id = res.run_id.as_deref().unwrap();
            assert!(res.truncated);
            assert_eq!(res.emitted_bytes, res.text.len());
            assert!(
                res.text
                    .contains("120: error[E0599]: no method named `foo` found"),
                "{}",
                res.text
            );
            assert!(
                res.text.contains("240: fatal: unable to access remote"),
                "{}",
                res.text
            );
            // Bounded first-page hint (1..200, not 1..250) + pattern hint
            match caller {
                CallerInterface::Cli => {
                    assert!(
                        res.text
                            .contains(&format!("axish log {run_id} --lines 1..200")),
                        "{}",
                        res.text
                    );
                    assert!(
                        res.text
                            .contains(&format!("axish log {run_id} --pattern <regex>")),
                        "{}",
                        res.text
                    );
                }
                CallerInterface::Mcp => {
                    assert!(
                        res.text.contains(&format!(
                            "read_log(run_id=\"{run_id}\", start_line=1, end_line=200)"
                        )),
                        "{}",
                        res.text
                    );
                    assert!(
                        res.text.contains(&format!(
                            "read_log(run_id=\"{run_id}\", pattern=\"<regex>\")"
                        )),
                        "{}",
                        res.text
                    );
                }
            }
            // Combined prefix + salient payload stays within policy.max_bytes (only banner is overhead).
            assert!(
                res.emitted_bytes <= policy.max_bytes + 512,
                "emitted_bytes={} exceeded max_bytes+overhead",
                res.emitted_bytes
            );
        }

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn rg_compaction_tracks_physical_lines_and_bounds_first_page_hints() {
        let dir = std::env::temp_dir().join(format!("axish-rg-phys-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        let policy = AxiPolicy {
            max_lines: 10,
            head_lines: 4,
            tail_lines: 4,
            max_bytes: 2048,
            log_dir: dir.clone(),
        };

        // Case 1: 15 non-empty lines + 15 blank separator lines = 30 physical lines (< 200).
        let mut with_blanks = String::new();
        for f in 1..=15 {
            with_blanks.push_str(&format!("src/f{f}.rs:1:match_{f}\n\n"));
        }
        let mut cursor = io::Cursor::new(with_blanks.as_bytes());
        let res = format_rg_axi_output_reader(&mut cursor, &policy, CallerInterface::Cli).unwrap();
        let run_id = res.run_id.as_deref().unwrap();
        assert!(res.text.contains("30 log lines"), "{}", res.text);
        assert!(
            res.text
                .contains(&format!("axish log {run_id} --lines 1..30")),
            "{}",
            res.text
        );
        assert!(
            res.text
                .contains(&format!("axish log {run_id} --pattern <regex>")),
            "{}",
            res.text
        );

        // Case 2: 350 physical lines -> first-page hint is bounded at 1..200.
        let mut huge_rg = String::new();
        for f in 1..=175 {
            huge_rg.push_str(&format!("src/big_{f}.rs:1:hit_{f}\n\n"));
        }
        let mut cursor2 = io::Cursor::new(huge_rg.as_bytes());
        let res2 =
            format_rg_axi_output_reader(&mut cursor2, &policy, CallerInterface::Mcp).unwrap();
        let run_id2 = res2.run_id.as_deref().unwrap();
        assert!(res2.text.contains("350 log lines"), "{}", res2.text);
        assert!(
            res2.text.contains(&format!(
                "read_log(run_id=\"{run_id2}\", start_line=1, end_line=200)"
            )),
            "{}",
            res2.text
        );
        assert!(
            res2.text.contains(&format!(
                "read_log(run_id=\"{run_id2}\", pattern=\"<regex>\")"
            )),
            "{}",
            res2.text
        );

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn read_log_range_enforces_byte_cap_clips_oversized_utf8_line_and_emits_continuation_hint() {
        let dir = std::env::temp_dir().join(format!("axish-read-cap-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();

        // Multi-megabyte log with 10 lines of 256 KiB each.
        let mut multi_mb = String::new();
        for i in 1..=10 {
            multi_mb.push_str(&format!("L{i}-{}€€€\n", "z".repeat(256 * 1024)));
        }
        fs::write(dir.join("big.log"), &multi_mb).unwrap();

        // Default read_log_range_capped stops at DEFAULT_LOG_READ_MAX_BYTES and emits a continuation hint.
        let capped = read_log_range_capped(
            &dir,
            "big",
            1,
            10,
            DEFAULT_LOG_READ_MAX_BYTES,
            CallerInterface::Cli,
        )
        .unwrap();
        assert!(
            capped.len() <= DEFAULT_LOG_READ_MAX_BYTES + 512,
            "capped len {} exceeded default cap + banner",
            capped.len()
        );
        assert!(capped.contains(LINE_CLIP_MARKER), "{capped}");
        assert!(
            capped.contains("(line 1 clipped)"),
            "missing clip notice when later lines remain: {capped}"
        );
        assert!(
            capped.contains("axish log big --lines 2..10"),
            "missing next-line continuation hint: {capped}"
        );
        assert!(
            capped.contains("axish log big --pattern <regex>"),
            "missing pattern hint: {capped}"
        );

        // Single-line range (end == 1) also emits clip notice with narrow-only hint.
        let single_capped = read_log_range_capped(
            &dir,
            "big",
            1,
            1,
            DEFAULT_LOG_READ_MAX_BYTES,
            CallerInterface::Cli,
        )
        .unwrap();
        assert!(
            single_capped.contains("(line 1 clipped)"),
            "{single_capped}"
        );
        assert!(
            single_capped.contains("narrow with axish log big --pattern <regex>"),
            "{single_capped}"
        );

        // Multi-line range capped before line 3 emits continuation starting at line 3.
        let mut medium = String::new();
        for i in 1..=10 {
            medium.push_str(&format!("line-{i}-{}\n", "m".repeat(100)));
        }
        fs::write(dir.join("med.log"), &medium).unwrap();
        let mcp_capped =
            read_log_range_capped(&dir, "med", 1, 10, 250, CallerInterface::Mcp).unwrap();
        assert!(mcp_capped.contains("1: line-1-"), "{mcp_capped}");
        assert!(mcp_capped.contains("2: line-2-"), "{mcp_capped}");
        assert!(!mcp_capped.contains("3: line-3-"), "{mcp_capped}");
        assert!(!mcp_capped.contains("clipped"), "{mcp_capped}");
        assert!(
            mcp_capped.contains("read_log(run_id=\"med\", start_line=3, end_line=10)"),
            "{mcp_capped}"
        );
        assert!(
            mcp_capped.contains("read_log(run_id=\"med\", pattern=\"<regex>\")"),
            "{mcp_capped}"
        );

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn format_log_filtered_hint_preserves_range_case_and_escapes_pattern() {
        assert_eq!(
            format_log_filtered_hint("r1", 413, None, "^err", false, CallerInterface::Cli),
            "axish log r1 --lines 413.. --pattern \"^err\""
        );
        assert_eq!(
            format_log_filtered_hint("r1", 413, Some(900), "^err", true, CallerInterface::Cli),
            "axish log r1 --lines 413..900 --pattern \"^err\" -i"
        );
        assert_eq!(
            format_log_filtered_hint("r1", 413, None, "^err", false, CallerInterface::Mcp),
            "read_log(run_id=\"r1\", start_line=413, pattern=\"^err\")"
        );
        assert_eq!(
            format_log_filtered_hint("r1", 413, Some(900), "^err", true, CallerInterface::Mcp),
            "read_log(run_id=\"r1\", start_line=413, end_line=900, pattern=\"^err\", ignore_case=true)"
        );

        // Quotes, backslashes, and control characters are safely escaped.
        let tricky = "a\"b\\c\nd\re\tf\x1bg\x00";
        let cli_escaped =
            format_log_filtered_hint("r1", 10, None, tricky, false, CallerInterface::Cli);
        assert_eq!(
            cli_escaped,
            "axish log r1 --lines 10.. --pattern \"a\\\"b\\\\c\\nd\\re\\tf\\u001bg\\u0000\""
        );
        assert!(!cli_escaped.contains('\n'));
        assert!(!cli_escaped.contains('\r'));
        assert!(!cli_escaped.contains('\x1b'));
        assert!(!cli_escaped.contains('\0'));

        let mcp_escaped =
            format_log_filtered_hint("r1", 10, Some(20), tricky, true, CallerInterface::Mcp);
        assert_eq!(
            mcp_escaped,
            "read_log(run_id=\"r1\", start_line=10, end_line=20, pattern=\"a\\\"b\\\\c\\nd\\re\\tf\\u001bg\\u0000\", ignore_case=true)"
        );
    }

    #[cfg(target_os = "linux")]
    fn linux_vm_hwm_kib() -> Option<u64> {
        let status = fs::read_to_string("/proc/self/status").ok()?;
        for line in status.lines() {
            if let Some(rest) = line.strip_prefix("VmHWM:") {
                return rest.split_whitespace().next()?.parse::<u64>().ok();
            }
        }
        None
    }

    #[cfg(not(target_os = "linux"))]
    fn linux_vm_hwm_kib() -> Option<u64> {
        None
    }

    /// Synthetic 50 MiB stream reader that generates log lines on the fly without allocating 50 MiB in RAM.
    struct SyntheticLogReader {
        total_lines: usize,
        emitted: usize,
        buf: Vec<u8>,
        pos: usize,
    }

    impl SyntheticLogReader {
        fn new(total_lines: usize) -> Self {
            Self {
                total_lines,
                emitted: 0,
                buf: Vec::with_capacity(256),
                pos: 0,
            }
        }

        fn refill(&mut self) {
            self.buf.clear();
            self.pos = 0;
            if self.emitted >= self.total_lines {
                return;
            }
            self.emitted += 1;
            let idx = self.emitted;
            if idx == 250_000 {
                let _ = io::Write::write_fmt(
                    &mut self.buf,
                    format_args!(
                        "error[E0308]: synthetic failure at line {idx} — {}\n",
                        "x".repeat(48)
                    ),
                );
            } else {
                let _ = io::Write::write_fmt(
                    &mut self.buf,
                    format_args!(
                        "2026-12-24T12:00:00Z INFO compiling target crate_{idx:06} payload={}\n",
                        "a".repeat(38)
                    ),
                );
            }
        }
    }

    impl io::Read for SyntheticLogReader {
        fn read(&mut self, out: &mut [u8]) -> io::Result<usize> {
            let src = self.fill_buf()?;
            let n = src.len().min(out.len());
            out[..n].copy_from_slice(&src[..n]);
            self.consume(n);
            Ok(n)
        }
    }

    impl BufRead for SyntheticLogReader {
        fn fill_buf(&mut self) -> io::Result<&[u8]> {
            if self.pos >= self.buf.len() {
                self.refill();
            }
            Ok(&self.buf[self.pos..])
        }

        fn consume(&mut self, amt: usize) {
            self.pos += amt;
        }
    }

    #[test]
    #[ignore = "50 MiB streaming RSS/latency benchmark; run with cargo test -p axish-core --release -- --ignored --exact axi::tests::bench_50mib_streaming_format_axi_output_reader --nocapture"]
    fn bench_50mib_streaming_format_axi_output_reader() {
        let dir = std::env::temp_dir().join(format!("axish-bench-stream-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        let policy = AxiPolicy {
            log_dir: dir.clone(),
            ..AxiPolicy::default()
        };

        let hwm_before = linux_vm_hwm_kib();
        let mut reader = SyntheticLogReader::new(520_000);
        let t0 = std::time::Instant::now();
        let res = format_axi_output_reader(&mut reader, &policy, CallerInterface::Cli).unwrap();
        let elapsed = t0.elapsed();
        let hwm_after = linux_vm_hwm_kib();
        let delta_kib = hwm_after.zip(hwm_before).map(|(a, b)| a.saturating_sub(b));
        eprintln!(
            "[streaming format_axi_output_reader] raw_bytes={} emitted_bytes={} elapsed={:?} VmHWM_before={:?} KiB VmHWM_after={:?} KiB delta={:?} KiB",
            res.raw_bytes, res.emitted_bytes, elapsed, hwm_before, hwm_after, delta_kib
        );
        assert!(res.truncated);
        assert!(res.raw_bytes >= 50 * 1024 * 1024);
        assert!(res
            .text
            .contains("error[E0308]: synthetic failure at line 250000"));
        if let Some(d) = delta_kib {
            assert!(
                d < 4 * 1024,
                "streaming peak RSS delta exceeded 4 MiB: {d} KiB"
            );
        }
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    #[ignore = "Spill-log GC foreground latency benchmark; run with cargo test -p axish-core --release -- --ignored --exact axi::tests::bench_spill_gc_foreground_latency --nocapture"]
    fn bench_spill_gc_foreground_latency() {
        let dir = std::env::temp_dir().join(format!("axish-bench-gc-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();

        // Populate the log directory with 2,000 existing .log files totaling ~60 MiB
        // (> DEFAULT_SPILL_MAX_BYTES) so GC must stat, sort, and unlink files.
        let existing_files = 2_000usize;
        let payload = vec![b'a'; 32 * 1024];
        for i in 0..existing_files {
            fs::write(dir.join(format!("old_{i:05}.log")), &payload).unwrap();
        }

        let policy = AxiPolicy {
            max_lines: 20,
            head_lines: 5,
            tail_lines: 5,
            max_bytes: 1024,
            log_dir: dir.clone(),
        };

        let mut spill_input = String::new();
        for i in 1..=200 {
            spill_input.push_str(&format!("foreground spill line {i:04}\n"));
        }

        // Force GC to be due on the upcoming foreground spill call.
        wait_for_gc_idle();
        LAST_GC_SECS.store(0, Ordering::SeqCst);

        let mut reader = io::Cursor::new(spill_input.as_bytes());
        let t0 = std::time::Instant::now();
        let res = format_axi_output_reader(&mut reader, &policy, CallerInterface::Cli).unwrap();
        let elapsed = t0.elapsed();

        eprintln!(
            "[spill_gc_foreground_latency] existing_files={} truncated={} elapsed={:?}",
            existing_files, res.truncated, elapsed
        );
        assert!(res.truncated);
        assert!(res.run_id.is_some());

        // Wait for the background GC pass to finish before removing the temp directory.
        wait_for_gc_idle();
        let _ = fs::remove_dir_all(&dir);
    }

    static GC_TEST_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

    fn wait_for_gc_flag_idle(flag: &AtomicBool) {
        let deadline = std::time::Instant::now() + Duration::from_secs(5);
        while flag.load(Ordering::Acquire) {
            assert!(
                std::time::Instant::now() < deadline,
                "timed out waiting for background spill GC to finish"
            );
            std::thread::sleep(Duration::from_millis(5));
        }
    }

    fn wait_for_gc_idle() {
        wait_for_gc_flag_idle(&GC_IN_FLIGHT);
    }

    #[test]
    fn maybe_gc_spill_logs_dispatches_non_blocking_named_thread_and_coalesces_in_flight() {
        static TEST_LAST_GC: AtomicU64 = AtomicU64::new(0);
        static TEST_IN_FLIGHT: AtomicBool = AtomicBool::new(false);

        let dir = std::env::temp_dir().join(format!("axish-gc-coalesce-{}", std::process::id()));
        let (started_tx, started_rx) = std::sync::mpsc::channel();
        let (release_tx, release_rx) = std::sync::mpsc::channel();

        let t0 = std::time::Instant::now();
        let dispatched =
            maybe_gc_spill_logs_with(&dir, &TEST_LAST_GC, &TEST_IN_FLIGHT, move |received_dir| {
                let name = std::thread::current().name().map(str::to_string);
                let _ = started_tx.send((name, received_dir));
                let _ = release_rx.recv();
            });
        let dispatch_elapsed = t0.elapsed();

        assert!(dispatched, "expected first GC call to dispatch");
        assert!(
            dispatch_elapsed < Duration::from_millis(200),
            "maybe_gc_spill_logs blocked caller for {dispatch_elapsed:?}"
        );

        let (thread_name, received_dir) = started_rx
            .recv_timeout(Duration::from_secs(2))
            .expect("background GC worker did not start");
        assert_eq!(thread_name.as_deref(), Some("axish-spill-gc"));
        assert_eq!(received_dir, dir);
        assert!(TEST_IN_FLIGHT.load(Ordering::Acquire));

        // Even if >60s elapse while the worker is still running, gc_in_flight must coalesce.
        TEST_LAST_GC.store(0, Ordering::SeqCst);
        let ran_second = std::sync::Arc::new(AtomicBool::new(false));
        let ran_second_clone = std::sync::Arc::clone(&ran_second);
        let dispatched_second =
            maybe_gc_spill_logs_with(&dir, &TEST_LAST_GC, &TEST_IN_FLIGHT, move |_| {
                ran_second_clone.store(true, Ordering::SeqCst);
            });
        assert!(
            !dispatched_second,
            "second GC call must coalesce while first is in flight"
        );
        assert!(!ran_second.load(Ordering::SeqCst));

        // Release the first worker and verify gc_in_flight resets so future passes can run.
        release_tx.send(()).unwrap();
        wait_for_gc_flag_idle(&TEST_IN_FLIGHT);

        TEST_LAST_GC.store(0, Ordering::SeqCst);
        let (done_tx, done_rx) = std::sync::mpsc::channel();
        let dispatched_third =
            maybe_gc_spill_logs_with(&dir, &TEST_LAST_GC, &TEST_IN_FLIGHT, move |_| {
                let _ = done_tx.send(());
            });
        assert!(
            dispatched_third,
            "expected GC to dispatch after previous pass finished"
        );
        done_rx
            .recv_timeout(Duration::from_secs(2))
            .expect("third GC worker did not complete");
        wait_for_gc_flag_idle(&TEST_IN_FLIGHT);
    }

    #[test]
    fn maybe_gc_spill_logs_resets_in_flight_guard_on_worker_panic() {
        static TEST_LAST_GC: AtomicU64 = AtomicU64::new(0);
        static TEST_IN_FLIGHT: AtomicBool = AtomicBool::new(false);

        let dir = std::env::temp_dir().join(format!("axish-gc-panic-{}", std::process::id()));
        let dispatched = maybe_gc_spill_logs_with(&dir, &TEST_LAST_GC, &TEST_IN_FLIGHT, |_| {
            panic!("simulated spill GC panic");
        });
        assert!(dispatched);

        wait_for_gc_flag_idle(&TEST_IN_FLIGHT);
        assert!(!TEST_IN_FLIGHT.load(Ordering::Acquire));

        // Subsequent dispatch must succeed after panic recovery.
        TEST_LAST_GC.store(0, Ordering::SeqCst);
        let (done_tx, done_rx) = std::sync::mpsc::channel();
        assert!(maybe_gc_spill_logs_with(
            &dir,
            &TEST_LAST_GC,
            &TEST_IN_FLIGHT,
            move |_| {
                let _ = done_tx.send(());
            },
        ));
        done_rx
            .recv_timeout(Duration::from_secs(2))
            .expect("post-panic GC worker did not run");
        wait_for_gc_flag_idle(&TEST_IN_FLIGHT);
    }

    #[test]
    fn maybe_gc_spill_logs_evicts_oversized_logs_asynchronously() {
        let _lock = GC_TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        wait_for_gc_idle();

        let dir = std::env::temp_dir().join(format!("axish-gc-async-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();

        // Write 52 MiB of .log files (> DEFAULT_SPILL_MAX_BYTES = 50 MiB) with oldest first.
        let one_mib = vec![b'x'; 1024 * 1024];
        let oldest = dir.join("00_oldest.log");
        let second_oldest = dir.join("01_oldest.log");
        fs::write(&oldest, &one_mib).unwrap();
        fs::write(&second_oldest, &one_mib).unwrap();
        std::thread::sleep(Duration::from_millis(25));
        for i in 2..52 {
            fs::write(dir.join(format!("{i:02}_newer.log")), &one_mib).unwrap();
        }

        LAST_GC_SECS.store(0, Ordering::SeqCst);
        maybe_gc_spill_logs(&dir);

        let deadline = std::time::Instant::now() + Duration::from_secs(5);
        loop {
            wait_for_gc_idle();
            if !oldest.exists() && !second_oldest.exists() {
                break;
            }
            assert!(
                std::time::Instant::now() < deadline,
                "expected asynchronous GC to evict oldest oversized logs"
            );
            // Retry if a parallel unit test calling format_axi_output raced
            // into the global LAST_GC_SECS window for a different log_dir.
            LAST_GC_SECS.store(0, Ordering::SeqCst);
            maybe_gc_spill_logs(&dir);
            std::thread::sleep(Duration::from_millis(10));
        }

        let remaining_bytes: u64 = fs::read_dir(&dir)
            .unwrap()
            .flatten()
            .filter_map(|e| e.metadata().ok().map(|m| m.len()))
            .sum();
        assert!(
            remaining_bytes <= DEFAULT_SPILL_MAX_BYTES,
            "remaining bytes {remaining_bytes} exceeded cap {DEFAULT_SPILL_MAX_BYTES}"
        );
        assert!(dir.join("51_newer.log").exists());

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn collapse_cr_and_strip_scans_right_to_left_with_identical_semantics() {
        assert_eq!(collapse_cr_and_strip(b""), "");
        assert_eq!(collapse_cr_and_strip(b"\r\r\r"), "");
        assert_eq!(collapse_cr_and_strip(b"step 1\rstep 2\rstep 3"), "step 3");
        assert_eq!(
            collapse_cr_and_strip(b"visible\r\r\x1b[32m\x1b[0m"),
            "visible"
        );
        assert_eq!(
            collapse_cr_and_strip(b"\x1b[31mold\x1b[0m\r\x1b[32mcaf\xe9\x1b[0m\r"),
            "café"
        );
        assert_eq!(collapse_cr_and_strip(b"\x1b[32m\r\x1b[0m"), "");
    }

    #[test]
    fn trailing_line_tracker_matches_clean_output_across_incremental_edge_cases() {
        const MAX_LINE: usize = 512;

        // Helper: feed chunks into TrailingLineTracker and compare against clean_output.
        let check_chunks = |name: &str, chunks: &[&[u8]]| {
            let mut tracker = TrailingLineTracker::new(MAX_LINE);
            let mut full = Vec::new();
            for chunk in chunks {
                tracker.feed_without_newlines(chunk);
                full.extend_from_slice(chunk);

                let expected_cleaned = clean_output(&full);
                let expected_non_empty = !expected_cleaned.is_empty();
                let expected_line = if expected_cleaned.len() <= MAX_LINE {
                    expected_cleaned
                } else {
                    String::new()
                };
                assert_eq!(
                    tracker.resolve_trailing(),
                    (expected_non_empty, expected_line),
                    "mismatch in case {name} after {} bytes",
                    full.len()
                );
            }
        };

        // 1. Trailing prompt following a large oversized segment after `\r`.
        let oversized = vec![b'x'; MAX_RAW_SEGMENT_BYTES * 3 + 123];
        check_chunks("oversized_then_prompt", &[&oversized, b"\r", b">>> "]);

        // 2. Trailing `\r` and ANSI-only bytes following a valid prompt.
        check_chunks(
            "prompt_then_cr_and_ansi_only",
            &[b"PS C:\\work> ", b"\r", b"\x1b[32m", b"\x1b[0m", b"\r\r"],
        );

        // 3. Split ANSI escape sequence across writes.
        check_chunks(
            "split_ansi",
            &[b"PS C:\\work> \r\x1b", b"[32m>>> ", b"\x1b[", b"0m"],
        );

        // 4. Split multi-byte UTF-8 character across writes.
        check_chunks(
            "split_utf8",
            &[b"caf\xc3", b"\xa9 \xe2", b"\x82", b"\xac>>> "],
        );

        // 5. Oversized segment followed by `\r` and ANSI-only bytes keeps non-empty + empty line.
        check_chunks(
            "oversized_then_cr_ansi_only",
            &[&oversized, b"\r\x1b[32m\x1b[0m"],
        );

        // 6. Heavy ANSI-only overhead (> MAX_RAW_SEGMENT_BYTES) followed by a short prompt.
        let mut ansi_storm = Vec::new();
        for _ in 0..800 {
            ansi_storm.extend_from_slice(b"\x1b[32m\x1b[0m");
        }
        check_chunks("ansi_storm_then_prompt", &[&ansi_storm, b">>> "]);

        // 7. CP1252 bytes preserved across compaction boundary.
        let mut cp1252_with_ansi = Vec::from(&b"caf\xe9 "[..]);
        for _ in 0..500 {
            cp1252_with_ansi.extend_from_slice(b"\x1b[33m\x1b[0m");
        }
        cp1252_with_ansi.extend_from_slice(b"\x80100");
        check_chunks("cp1252_across_compaction", &[&cp1252_with_ansi]);
    }

    #[test]
    fn trailing_line_tracker_bounds_memory_on_large_single_line() {
        const MAX_LINE: usize = 512;
        let mut tracker = TrailingLineTracker::new(MAX_LINE);
        let chunk = vec![b'a'; 64 * 1024];
        for _ in 0..32 {
            // 2 MiB single line without \r or \n
            tracker.feed_without_newlines(&chunk);
        }
        assert_eq!(tracker.resolve_trailing(), (true, String::new()));
        assert!(
            tracker.buffered_bytes() <= MAX_RAW_SEGMENT_BYTES * 2,
            "buffered bytes {} exceeded O(1) cap",
            tracker.buffered_bytes()
        );

        // A subsequent `\r` + prompt recovers cleanly.
        tracker.feed_without_newlines(b"\r>>> ");
        assert_eq!(tracker.resolve_trailing(), (true, ">>> ".to_string()));
    }

    #[test]
    #[ignore = "Before-and-after benchmark for incremental CR trailing-line updates; run with cargo test -p axish-core --release -- --ignored --exact axi::tests::bench_incremental_cr_trailing_line_updates --nocapture"]
    fn bench_incremental_cr_trailing_line_updates() {
        use std::io::{Read, Seek, SeekFrom};
        use std::time::Instant;

        fn legacy_forward_collapse_cr_and_strip(line: &[u8]) -> String {
            let mut chosen = String::new();
            for seg in line.split(|&b| b == b'\r') {
                let decoded = decode_utf8_or_win1252(seg);
                let stripped = strip_ansi_escapes::strip(decoded.as_bytes());
                let text = String::from_utf8_lossy(&stripped);
                if !text.is_empty() {
                    chosen = text.into_owned();
                }
            }
            chosen
        }

        let dir = std::env::temp_dir().join(format!("axish-cr-bench-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();

        for frames in [500usize, 2000usize] {
            let pad = "=".repeat(160);
            let frame_payloads: Vec<Vec<u8>> = (0..frames)
                .map(|i| format!("\x1b[32m[{i:04}/{frames}] {pad}\x1b[0m\r").into_bytes())
                .collect();
            let total_written: u64 = frame_payloads.iter().map(|f| f.len() as u64).sum();

            // --- BEFORE: seek to committed_offset (0), buffer full tail, forward split + strip ---
            let before_path = dir.join(format!("before_{frames}.log"));
            fs::write(&before_path, b"").unwrap();
            let t_before = Instant::now();
            let mut before_bytes_read = 0u64;
            let mut before_peak_buf = 0usize;
            let mut before_last = String::new();
            for frame in &frame_payloads {
                {
                    let mut w = fs::OpenOptions::new()
                        .append(true)
                        .open(&before_path)
                        .unwrap();
                    w.write_all(frame).unwrap();
                }
                let mut f = File::open(&before_path).unwrap();
                f.seek(SeekFrom::Start(0)).unwrap();
                let mut tail_buf = Vec::new();
                let n = f.read_to_end(&mut tail_buf).unwrap() as u64;
                before_bytes_read += n;
                before_peak_buf = before_peak_buf.max(tail_buf.capacity());
                let cleaned = legacy_forward_collapse_cr_and_strip(&tail_buf);
                before_last = if cleaned.len() <= 512 {
                    cleaned
                } else {
                    String::new()
                };
            }
            let before_ms = t_before.elapsed().as_secs_f64() * 1000.0;

            // --- AFTER: seek to scanned_len, feed delta to bounded TrailingLineTracker ---
            let after_path = dir.join(format!("after_{frames}.log"));
            fs::write(&after_path, b"").unwrap();
            let t_after = Instant::now();
            let mut scanned_len = 0u64;
            let mut after_bytes_read = 0u64;
            let mut after_peak_buf = 0usize;
            let mut tracker = TrailingLineTracker::new(512);
            let mut after_last = String::new();
            let mut read_buf = [0u8; 64 * 1024];
            for frame in &frame_payloads {
                {
                    let mut w = fs::OpenOptions::new()
                        .append(true)
                        .open(&after_path)
                        .unwrap();
                    w.write_all(frame).unwrap();
                }
                let mut f = File::open(&after_path).unwrap();
                f.seek(SeekFrom::Start(scanned_len)).unwrap();
                loop {
                    let n = f.read(&mut read_buf).unwrap();
                    if n == 0 {
                        break;
                    }
                    after_bytes_read += n as u64;
                    scanned_len += n as u64;
                    tracker.feed_without_newlines(&read_buf[..n]);
                }
                after_peak_buf = after_peak_buf.max(tracker.buffered_bytes());
                let (_, line) = tracker.resolve_trailing();
                after_last = line;
            }
            let after_ms = t_after.elapsed().as_secs_f64() * 1000.0;

            assert_eq!(after_last, before_last);
            assert_eq!(after_bytes_read, total_written);
            assert!(after_peak_buf <= 16 * 1024);

            println!(
                "K={frames} (~{} B/frame, total={} B): BEFORE={before_ms:.2} ms ({before_bytes_read} B read, peak_buf={before_peak_buf} B) | AFTER={after_ms:.2} ms ({after_bytes_read} B read, peak_buf={after_peak_buf} B) | speedup={:.1}x",
                total_written / frames as u64,
                total_written,
                before_ms / after_ms.max(0.001)
            );
        }

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn output_budget_validates_and_clamps() {
        assert!(OutputBudget::default().is_empty());
        assert!(OutputBudget::default().validate().is_ok());
        assert!(OutputBudget {
            max_lines: Some(10),
            max_bytes: Some(1024),
        }
        .validate()
        .is_ok());

        assert!(OutputBudget {
            max_lines: Some(MAX_PER_CALL_OUTPUT_LINES),
            max_bytes: Some(MAX_PER_CALL_OUTPUT_BYTES),
        }
        .validate()
        .is_ok());

        let zero_lines = OutputBudget {
            max_lines: Some(0),
            max_bytes: None,
        }
        .validate()
        .unwrap_err();
        assert!(
            zero_lines.contains("[AXI: invalid_config]"),
            "unexpected error: {zero_lines}"
        );

        let zero_bytes = OutputBudget {
            max_lines: None,
            max_bytes: Some(0),
        }
        .validate()
        .unwrap_err();
        assert!(
            zero_bytes.contains("[AXI: invalid_config]"),
            "unexpected error: {zero_bytes}"
        );

        let over_lines = OutputBudget {
            max_lines: Some(MAX_PER_CALL_OUTPUT_LINES + 1),
            max_bytes: None,
        }
        .validate()
        .unwrap_err();
        assert!(
            over_lines.contains("[AXI: invalid_config]")
                && over_lines.contains(&MAX_PER_CALL_OUTPUT_LINES.to_string()),
            "unexpected error: {over_lines}"
        );

        let over_bytes = OutputBudget {
            max_lines: None,
            max_bytes: Some(MAX_PER_CALL_OUTPUT_BYTES + 1),
        }
        .validate()
        .unwrap_err();
        assert!(
            over_bytes.contains("[AXI: invalid_config]")
                && over_bytes.contains(&MAX_PER_CALL_OUTPUT_BYTES.to_string()),
            "unexpected error: {over_bytes}"
        );

        let clamped = OutputBudget {
            max_lines: Some(usize::MAX),
            max_bytes: Some(usize::MAX),
        }
        .clamped();
        assert_eq!(clamped.max_lines, Some(MAX_PER_CALL_OUTPUT_LINES));
        assert_eq!(clamped.max_bytes, Some(MAX_PER_CALL_OUTPUT_BYTES));
    }

    #[test]
    fn rg_grouped_emits_at_least_one_file_header_under_tight_budgets() {
        let dir =
            std::env::temp_dir().join(format!("axish-rg-tight-budget-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();

        let mut raw = String::new();
        for f in 1..=6 {
            for line in 1..=4 {
                raw.push_str(&format!(
                    "src/module_{f}.rs:{line}:let value_{line} = compute_something_long({f}, {line});\n"
                ));
            }
        }

        // Tight byte budget (200 bytes): header is accounted separately so matching files still appear.
        let tight_bytes = AxiPolicy {
            max_lines: 180,
            head_lines: 60,
            tail_lines: 100,
            max_bytes: 200,
            log_dir: dir.clone(),
        };
        let res_bytes =
            format_rg_axi_output_reader(&mut raw.as_bytes(), &tight_bytes, CallerInterface::Mcp)
                .unwrap();
        assert!(res_bytes.truncated);
        assert!(res_bytes.run_id.is_some());
        assert!(
            res_bytes.text.contains("src/module_1.rs (4 matches):"),
            "expected first file header under 200-byte budget:\n{}",
            res_bytes.text
        );
        assert!(
            res_bytes.text.contains("more files omitted -> inspect:")
                && res_bytes.text.contains("read_log("),
            "expected omitted-files footer and spill-log hint:\n{}",
            res_bytes.text
        );

        // Tight line budget (4 lines): file headers are decoupled from sample lines.
        let tight_lines = AxiPolicy {
            max_lines: 4,
            head_lines: 2,
            tail_lines: 2,
            max_bytes: 16 * 1024,
            log_dir: dir.clone(),
        };
        let res_lines =
            format_rg_axi_output_reader(&mut raw.as_bytes(), &tight_lines, CallerInterface::Mcp)
                .unwrap();
        assert!(res_lines.truncated);
        assert!(
            res_lines.text.contains("src/module_1.rs (4 matches):"),
            "expected first file header under 4-line budget:\n{}",
            res_lines.text
        );
        assert!(
            res_lines.text.contains("src/module_2.rs (4 matches):"),
            "expected second file header (with samples trimmed) under 4-line budget:\n{}",
            res_lines.text
        );
        assert!(
            res_lines.text.contains("4 more files omitted -> inspect:"),
            "expected omitted-files footer:\n{}",
            res_lines.text
        );

        // Extreme minimum budgets (1 line / 10 bytes): still emit first file header + omitted footer.
        for extreme in [
            AxiPolicy {
                max_lines: 1,
                head_lines: 1,
                tail_lines: 0,
                max_bytes: 16 * 1024,
                log_dir: dir.clone(),
            },
            AxiPolicy {
                max_lines: 180,
                head_lines: 60,
                tail_lines: 100,
                max_bytes: 10,
                log_dir: dir.clone(),
            },
        ] {
            let res =
                format_rg_axi_output_reader(&mut raw.as_bytes(), &extreme, CallerInterface::Mcp)
                    .unwrap();
            assert!(res.truncated);
            assert!(
                res.text.contains("src/module_1.rs (4 matches):"),
                "expected first file header under extreme budget:\n{}",
                res.text
            );
            assert!(
                !res.text.contains("let value_1"),
                "expected sample lines to be trimmed under extreme budget:\n{}",
                res.text
            );
            assert!(
                res.text.contains("5 more files omitted -> inspect:")
                    && res.text.contains("read_log("),
                "expected omitted-files footer and read_log hint:\n{}",
                res.text
            );
        }

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn with_budget_overrides_scales_head_and_tail_proportionally() {
        let base = AxiPolicy::default();

        // None and empty budget preserve base policy exactly.
        let same_none = base.with_budget_overrides(None);
        assert_eq!(same_none.max_lines, base.max_lines);
        assert_eq!(same_none.head_lines, base.head_lines);
        assert_eq!(same_none.tail_lines, base.tail_lines);
        assert_eq!(same_none.max_bytes, base.max_bytes);

        let same_empty = base.with_budget_overrides(Some(OutputBudget::default()));
        assert_eq!(same_empty.max_lines, base.max_lines);
        assert_eq!(same_empty.head_lines, base.head_lines);
        assert_eq!(same_empty.tail_lines, base.tail_lines);
        assert_eq!(same_empty.max_bytes, base.max_bytes);

        // Smaller cap scales proportionally: 180 -> 90 gives head 30, tail 50.
        let smaller = base.with_budget_overrides(Some(OutputBudget {
            max_lines: Some(90),
            max_bytes: Some(4096),
        }));
        assert_eq!(smaller.max_lines, 90);
        assert_eq!(smaller.head_lines, 30);
        assert_eq!(smaller.tail_lines, 50);
        assert_eq!(smaller.max_bytes, 4096);
        assert!(smaller.head_lines + smaller.tail_lines <= smaller.max_lines);

        // Larger cap scales proportionally: 180 -> 360 gives head 120, tail 200.
        let larger = base.with_budget_overrides(Some(OutputBudget {
            max_lines: Some(360),
            max_bytes: None,
        }));
        assert_eq!(larger.max_lines, 360);
        assert_eq!(larger.head_lines, 120);
        assert_eq!(larger.tail_lines, 200);
        assert_eq!(larger.max_bytes, base.max_bytes);
        assert!(larger.head_lines + larger.tail_lines <= larger.max_lines);

        // Extreme minimum max_lines = 1 keeps at least 1 line and maintains invariant.
        let tiny = base.with_budget_overrides(Some(OutputBudget {
            max_lines: Some(1),
            max_bytes: Some(64),
        }));
        assert_eq!(tiny.max_lines, 1);
        assert_eq!(tiny.head_lines + tiny.tail_lines, 1);
        assert_eq!(tiny.max_bytes, 64);

        // Ceiling clamping applies to huge values.
        let huge = base.with_budget_overrides(Some(OutputBudget {
            max_lines: Some(999_999),
            max_bytes: Some(999_999_999),
        }));
        assert_eq!(huge.max_lines, MAX_PER_CALL_OUTPUT_LINES);
        assert_eq!(huge.max_bytes, MAX_PER_CALL_OUTPUT_BYTES);
        assert!(huge.head_lines + huge.tail_lines <= huge.max_lines);
    }

    #[test]
    fn budget_overrides_control_truncation_and_preserve_ansi_cleaning_and_spill_log() {
        let dir =
            std::env::temp_dir().join(format!("axish-budget-override-test-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();

        let base = AxiPolicy {
            log_dir: dir.clone(),
            ..AxiPolicy::default()
        };
        let mut raw = String::new();
        for i in 1..=25 {
            raw.push_str(&format!("\x1b[32mline-{i:02}\x1b[0m\n"));
        }

        // Smaller per-call line budget triggers truncation + spill log while stripping ANSI.
        let tight = base.with_budget_overrides(Some(OutputBudget {
            max_lines: Some(10),
            max_bytes: None,
        }));
        let res =
            format_axi_output_reader(&mut raw.as_bytes(), &tight, CallerInterface::Mcp).unwrap();
        assert!(res.truncated);
        assert!(res.run_id.is_some());
        assert!(!res.text.contains("\x1b["));
        assert!(res.text.contains("line-01"));
        assert!(res.text.contains("line-25"));
        assert!(res.text.contains("read_log"));

        // Larger per-call budget than default (e.g. 250 lines) returns all 220 lines untruncated.
        let mut big = String::new();
        for i in 1..=220 {
            big.push_str(&format!("row-{i:03}\n"));
        }
        let expanded = base.with_budget_overrides(Some(OutputBudget {
            max_lines: Some(250),
            max_bytes: Some(64 * 1024),
        }));
        let res_big =
            format_axi_output_reader(&mut big.as_bytes(), &expanded, CallerInterface::Mcp).unwrap();
        assert!(!res_big.truncated);
        assert!(res_big.run_id.is_none());
        assert!(res_big.text.contains("row-001"));
        assert!(res_big.text.contains("row-220"));

        let _ = fs::remove_dir_all(&dir);
    }

    static FORMATTED_TEST_LOCK: Mutex<()> = Mutex::new(());

    fn make_truncating_output(tag: &str, lines: usize) -> Vec<u8> {
        let mut out = String::new();
        for i in 1..=lines {
            let _ = writeln!(&mut out, "{tag}-line-{i:04}");
        }
        out.into_bytes()
    }

    fn count_log_files(dir: &Path) -> usize {
        fs::read_dir(dir)
            .unwrap()
            .filter_map(Result::ok)
            .filter(|entry| entry.path().extension().and_then(|s| s.to_str()) == Some("log"))
            .count()
    }

    #[test]
    fn format_axi_output_again_hits_cache_and_distinguishes_misses() {
        let _guard = FORMATTED_TEST_LOCK
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        release_formatted();

        let dir1 =
            std::env::temp_dir().join(format!("axish-fmt-cache-hit-1-{}", std::process::id()));
        let dir2 =
            std::env::temp_dir().join(format!("axish-fmt-cache-hit-2-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir1);
        let _ = fs::remove_dir_all(&dir2);
        fs::create_dir_all(&dir1).unwrap();
        fs::create_dir_all(&dir2).unwrap();

        let policy = AxiPolicy {
            max_lines: 10,
            head_lines: 4,
            tail_lines: 4,
            max_bytes: 16 * 1024,
            log_dir: dir1.clone(),
        };
        let payload = make_truncating_output("alpha", 30);

        // First call is a miss and writes one log file.
        let first = format_axi_output_again(
            Cow::Borrowed(payload.as_slice()),
            None,
            &policy,
            CallerInterface::Mcp,
        )
        .unwrap();
        assert!(first.truncated);
        assert!(first.run_id.is_some());
        assert_eq!(count_log_files(&dir1), 1);

        // Second call with borrowed bytes hits the cache without creating a new log file.
        let second = format_axi_output_again(
            Cow::Borrowed(payload.as_slice()),
            None,
            &policy,
            CallerInterface::Mcp,
        )
        .unwrap();
        assert_eq!(second, first);
        assert_eq!(count_log_files(&dir1), 1);

        // Calling with owned bytes also hits the same cached entry.
        let third = format_axi_output_again(
            Cow::Owned(payload.clone()),
            None,
            &policy,
            CallerInterface::Mcp,
        )
        .unwrap();
        assert_eq!(third, first);
        assert_eq!(count_log_files(&dir1), 1);

        // Different content misses.
        let other_payload = make_truncating_output("bravo", 30);
        let diff_content = format_axi_output_again(
            Cow::Owned(other_payload),
            None,
            &policy,
            CallerInterface::Mcp,
        )
        .unwrap();
        assert_ne!(diff_content.run_id, first.run_id);

        // Different caller misses.
        let diff_caller = format_axi_output_again(
            Cow::Borrowed(payload.as_slice()),
            None,
            &policy,
            CallerInterface::Cli,
        )
        .unwrap();
        assert_ne!(diff_caller.run_id, first.run_id);

        // Different rg_mode misses across None, Content, Files, and Count.
        let diff_rg_content = format_axi_output_again(
            Cow::Borrowed(payload.as_slice()),
            Some(RgOutputMode::Content),
            &policy,
            CallerInterface::Mcp,
        )
        .unwrap();
        assert_ne!(diff_rg_content.run_id, first.run_id);

        let diff_rg_files = format_axi_output_again(
            Cow::Borrowed(payload.as_slice()),
            Some(RgOutputMode::Files),
            &policy,
            CallerInterface::Mcp,
        )
        .unwrap();
        assert_ne!(diff_rg_files.run_id, diff_rg_content.run_id);
        assert!(diff_rg_files.text.contains("rg listed "));
        assert!(!diff_rg_files.text.contains("matches):"));

        let diff_rg_count = format_axi_output_again(
            Cow::Borrowed(payload.as_slice()),
            Some(RgOutputMode::Count),
            &policy,
            CallerInterface::Mcp,
        )
        .unwrap();
        assert_ne!(diff_rg_count.run_id, diff_rg_files.run_id);
        assert_ne!(diff_rg_count.run_id, diff_rg_content.run_id);
        assert!(diff_rg_count.text.contains("rg counted "));

        // Repeating the same rg_mode hits the cache.
        let hit_rg_files = format_axi_output_again(
            Cow::Borrowed(payload.as_slice()),
            Some(RgOutputMode::Files),
            &policy,
            CallerInterface::Mcp,
        )
        .unwrap();
        assert_eq!(hit_rg_files, diff_rg_files);

        // Different policy limits miss.
        let tighter = AxiPolicy {
            max_lines: 8,
            head_lines: 3,
            tail_lines: 3,
            ..policy.clone()
        };
        let diff_limits = format_axi_output_again(
            Cow::Borrowed(payload.as_slice()),
            None,
            &tighter,
            CallerInterface::Mcp,
        )
        .unwrap();
        assert_ne!(diff_limits.run_id, first.run_id);

        // Different log_dir misses.
        let other_dir_policy = AxiPolicy {
            log_dir: dir2.clone(),
            ..policy.clone()
        };
        let diff_dir = format_axi_output_again(
            Cow::Borrowed(payload.as_slice()),
            None,
            &other_dir_policy,
            CallerInterface::Mcp,
        )
        .unwrap();
        assert_ne!(diff_dir.run_id, first.run_id);
        assert_eq!(count_log_files(&dir2), 1);

        // Non-truncated output is never cached.
        release_formatted();
        let small = b"short output\n".to_vec();
        let small_res = format_axi_output_again(
            Cow::Borrowed(small.as_slice()),
            None,
            &policy,
            CallerInterface::Mcp,
        )
        .unwrap();
        assert!(!small_res.truncated);
        assert!(small_res.run_id.is_none());
        assert!(FORMATTED
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .is_empty());

        release_formatted();
        let _ = fs::remove_dir_all(&dir1);
        let _ = fs::remove_dir_all(&dir2);
    }

    #[test]
    fn format_axi_output_again_expires_entries_after_ttl() {
        let _guard = FORMATTED_TEST_LOCK
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        release_formatted();

        let dir = std::env::temp_dir().join(format!("axish-fmt-cache-ttl-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();

        let policy = AxiPolicy {
            max_lines: 10,
            head_lines: 4,
            tail_lines: 4,
            max_bytes: 16 * 1024,
            log_dir: dir.clone(),
        };
        let payload = make_truncating_output("ttl", 30);

        let first = format_axi_output_again_with_ttl(
            Cow::Borrowed(payload.as_slice()),
            None,
            &policy,
            CallerInterface::Mcp,
            Duration::from_secs(60),
        )
        .unwrap();
        let first_id = first.run_id.clone().unwrap();

        // Zero TTL forces the existing entry to be treated as expired.
        let expired = format_axi_output_again_with_ttl(
            Cow::Borrowed(payload.as_slice()),
            None,
            &policy,
            CallerInterface::Mcp,
            Duration::ZERO,
        )
        .unwrap();
        assert_ne!(expired.run_id.as_deref(), Some(first_id.as_str()));
        assert_eq!(count_log_files(&dir), 2);

        release_formatted();
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn format_axi_output_again_invalidates_deleted_log_file() {
        let _guard = FORMATTED_TEST_LOCK
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        release_formatted();

        let dir = std::env::temp_dir().join(format!("axish-fmt-cache-del-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();

        let policy = AxiPolicy {
            max_lines: 10,
            head_lines: 4,
            tail_lines: 4,
            max_bytes: 16 * 1024,
            log_dir: dir.clone(),
        };
        let payload = make_truncating_output("deleted-log", 30);

        let first = format_axi_output_again(
            Cow::Borrowed(payload.as_slice()),
            None,
            &policy,
            CallerInterface::Mcp,
        )
        .unwrap();
        let first_id = first.run_id.clone().unwrap();
        let first_log = dir.join(format!("{first_id}.log"));
        assert!(first_log.exists());

        // Remove the spill log on disk; the next call must not hand back the stale run_id.
        fs::remove_file(&first_log).unwrap();

        let second = format_axi_output_again(
            Cow::Borrowed(payload.as_slice()),
            None,
            &policy,
            CallerInterface::Mcp,
        )
        .unwrap();
        let second_id = second.run_id.clone().unwrap();
        assert_ne!(second_id, first_id);
        assert!(dir.join(format!("{second_id}.log")).exists());

        release_formatted();
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn format_axi_output_again_verifies_exact_bytes_on_hash_collision() {
        let _guard = FORMATTED_TEST_LOCK
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        release_formatted();

        let dir =
            std::env::temp_dir().join(format!("axish-fmt-cache-collide-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();

        let policy = AxiPolicy {
            max_lines: 10,
            head_lines: 4,
            tail_lines: 4,
            max_bytes: 16 * 1024,
            log_dir: dir.clone(),
        };
        let input_a = make_truncating_output("aaaaa", 30);
        let input_b = make_truncating_output("bbbbb", 30);
        assert_eq!(input_a.len(), input_b.len());
        assert_ne!(input_a, input_b);

        // Format input_a to get a valid log file and AxiFormatted result.
        let res_a = format_axi_output_again(
            Cow::Borrowed(input_a.as_slice()),
            None,
            &policy,
            CallerInterface::Mcp,
        )
        .unwrap();
        let run_a = res_a.run_id.clone().unwrap();

        // Spoof the cached entry's hash to collide with input_b while keeping input_a's bytes.
        let hash_b = hash_raw_output(&input_b);
        {
            let mut kept = FORMATTED.lock().unwrap_or_else(PoisonError::into_inner);
            assert_eq!(kept.len(), 1);
            kept[0].hash = hash_b;
        }

        // Lookup for input_b must reject the colliding entry and format input_b freshly.
        let res_b = format_axi_output_again(
            Cow::Borrowed(input_b.as_slice()),
            None,
            &policy,
            CallerInterface::Mcp,
        )
        .unwrap();
        assert_ne!(res_b.run_id, res_a.run_id);
        assert!(res_b.text.contains("bbbbb-line-0001"));
        assert!(!res_b.text.contains("aaaaa-line-0001"));

        // Re-insert the colliding entry ahead of the genuine input_b entry and verify lookup
        // skips the collision and still hits the genuine entry.
        {
            let mut kept = FORMATTED.lock().unwrap_or_else(PoisonError::into_inner);
            kept.push_front(Formatted {
                hash: hash_b,
                raw_len: input_b.len(),
                raw: Arc::from(input_a.as_slice()),
                rg_mode: None,
                caller: CallerInterface::Mcp,
                limits: [
                    policy.max_lines,
                    policy.head_lines,
                    policy.tail_lines,
                    policy.max_bytes,
                ],
                log: dir.join(format!("{run_a}.log")),
                made: Instant::now(),
                result: res_a.clone(),
            });
        }
        let hit_b = format_axi_output_again(
            Cow::Borrowed(input_b.as_slice()),
            None,
            &policy,
            CallerInterface::Mcp,
        )
        .unwrap();
        assert_eq!(hit_b, res_b);

        release_formatted();
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn release_formatted_clears_cached_entries() {
        let _guard = FORMATTED_TEST_LOCK
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        release_formatted();

        let dir = std::env::temp_dir().join(format!("axish-fmt-cache-rel-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();

        let policy = AxiPolicy {
            max_lines: 10,
            head_lines: 4,
            tail_lines: 4,
            max_bytes: 16 * 1024,
            log_dir: dir.clone(),
        };
        let payload = make_truncating_output("release", 30);

        let first = format_axi_output_again(
            Cow::Borrowed(payload.as_slice()),
            None,
            &policy,
            CallerInterface::Mcp,
        )
        .unwrap();
        assert_eq!(
            FORMATTED
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .len(),
            1
        );

        release_formatted();
        assert!(FORMATTED
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .is_empty());

        let second = format_axi_output_again(
            Cow::Borrowed(payload.as_slice()),
            None,
            &policy,
            CallerInterface::Mcp,
        )
        .unwrap();
        assert_ne!(second.run_id, first.run_id);

        release_formatted();
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn rg_axi_stream_writer_matches_reader_across_chunk_splits_utf8_crlf_ansi_and_no_trailing_nl() {
        let dir = std::env::temp_dir().join(format!("axish-rg-stream-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);

        let normalize = |res: &AxiFormatted| -> String {
            match &res.run_id {
                Some(id) => res.text.replace(id, "<RUN_ID>"),
                None => res.text.clone(),
            }
        };

        // 1. Empty input
        let small_policy = AxiPolicy {
            max_lines: 10,
            head_lines: 4,
            tail_lines: 4,
            max_bytes: 2048,
            log_dir: dir.clone(),
        };
        let empty_expected = format_rg_axi_output_reader(
            &mut io::Cursor::new(b""),
            &small_policy,
            CallerInterface::Mcp,
        )
        .unwrap();
        let empty_writer = RgAxiStreamWriter::new(small_policy.clone(), CallerInterface::Mcp);
        let empty_actual = empty_writer.finish().unwrap();
        assert_eq!(empty_actual, empty_expected);

        // 2. Below-limit payload with UTF-8, ANSI, CRLF, standalone CR overwrite, and no trailing newline
        let small_payload = concat!(
            "\x1b[32msrc/café.rs\x1b[0m:1:let msg = \"日本語 🦀\";\r\n",
            "progress 50%\rsrc/café.rs:2:final_line_after_cr\r\n",
            "src/no_nl.rs:3:unterminated_line_é"
        )
        .as_bytes()
        .to_vec();

        // 3. Above-limit payload triggering spill log + grouping, also with UTF-8, ANSI, CRLF, no trailing NL
        let mut large_payload = Vec::new();
        for f in 1..=4 {
            for line in 1..=8 {
                let row = format!(
                    "\x1b[35msrc/mod_{f}.rs\x1b[0m:{line}:let café_{line} = \"🦀_{f}\";\r\n"
                );
                large_payload.extend_from_slice(row.as_bytes());
            }
        }
        large_payload.extend_from_slice(b"junk\rsrc/tail.rs:99:last_unterminated_\xc3\xa9");

        for (payload, caller) in [
            (&small_payload, CallerInterface::Cli),
            (&small_payload, CallerInterface::Mcp),
            (&large_payload, CallerInterface::Cli),
            (&large_payload, CallerInterface::Mcp),
        ] {
            let expected = format_rg_axi_output_reader(
                &mut io::Cursor::new(payload.as_slice()),
                &small_policy,
                caller,
            )
            .unwrap();
            let expected_log = expected
                .run_id
                .as_ref()
                .map(|id| fs::read_to_string(dir.join(format!("{id}.log"))).unwrap());

            for chunk_size in [1usize, 2, 3, 5, 7, 13, 64, payload.len()] {
                let mut writer = RgAxiStreamWriter::new(small_policy.clone(), caller);
                for chunk in payload.chunks(chunk_size) {
                    let written = writer.write(chunk).unwrap();
                    assert_eq!(written, chunk.len());
                }
                let actual = writer.finish().unwrap();

                assert_eq!(
                    actual.truncated, expected.truncated,
                    "chunk_size={chunk_size}"
                );
                assert_eq!(
                    actual.raw_bytes, expected.raw_bytes,
                    "chunk_size={chunk_size}"
                );
                assert_eq!(
                    normalize(&actual),
                    normalize(&expected),
                    "chunk_size={chunk_size}"
                );
                let actual_log = actual
                    .run_id
                    .as_ref()
                    .map(|id| fs::read_to_string(dir.join(format!("{id}.log"))).unwrap());
                assert_eq!(actual_log, expected_log, "chunk_size={chunk_size}");
            }
        }

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn rg_axi_stream_writer_preserves_preview_and_raw_bytes_on_spill_errors() {
        let dir = std::env::temp_dir().join(format!("axish-rg-spill-err-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();

        // Case 1: log_dir points to an existing regular file so open_spill_log fails.
        let blocking_file = dir.join("not-a-dir");
        fs::write(&blocking_file, b"blocker").unwrap();
        let bad_policy = AxiPolicy {
            max_lines: 3,
            head_lines: 1,
            tail_lines: 1,
            max_bytes: 120,
            log_dir: blocking_file.clone(),
        };

        let mut payload = String::new();
        for i in 1..=20 {
            payload.push_str(&format!("src/file.rs:{i}:match_content_{i:02}\n"));
        }

        let mut w_err = RgAxiStreamWriter::new(bad_policy.clone(), CallerInterface::Mcp);
        for chunk in payload.as_bytes().chunks(17) {
            // Must return Ok(chunk.len()) even after spill error so rg exits with its real code.
            assert_eq!(w_err.write(chunk).unwrap(), chunk.len());
        }
        assert!(w_err.finish().is_err());

        let mut w_fallback = RgAxiStreamWriter::new(bad_policy.clone(), CallerInterface::Mcp);
        for chunk in payload.as_bytes().chunks(17) {
            assert_eq!(w_fallback.write(chunk).unwrap(), chunk.len());
        }
        let fallback = w_fallback.finish_or_fallback();
        assert!(fallback.truncated);
        assert!(fallback.run_id.is_none());
        assert_eq!(fallback.raw_bytes, payload.len());
        assert!(
            fallback.text.contains("[AXI: spill_format_error"),
            "{}",
            fallback.text
        );
        assert!(
            fallback.text.contains("src/file.rs:1:match_content_01"),
            "{}",
            fallback.text
        );
        assert!(
            fallback.text.contains(&format!(
                "({} bytes total; output capped at 120 bytes)",
                payload.len()
            )),
            "{}",
            fallback.text
        );

        // Case 2: mid-stream write failure after spill opened and small_buf was cleared.
        let ro_path = dir.join("readonly.log");
        fs::write(&ro_path, b"").unwrap();
        let ro_file = File::open(&ro_path).unwrap();
        let mut w_mid = RgAxiStreamWriter::new(
            AxiPolicy {
                max_lines: 3,
                head_lines: 1,
                tail_lines: 1,
                max_bytes: 120,
                log_dir: dir.join("logs"),
            },
            CallerInterface::Mcp,
        );
        let first_line = b"src/first.rs:1:preview_preserved_across_midstream_error\n";
        assert_eq!(w_mid.write(first_line).unwrap(), first_line.len());
        // Simulate spill already open with a failing underlying File handle.
        w_mid.small_buf.clear();
        w_mid.spill = Some(("ro-run".to_string(), BufWriter::new(ro_file)));

        let extra_line =
            b"src/more.rs:2:xxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxx\n";
        let mut total = first_line.len();
        for _ in 0..400 {
            assert_eq!(w_mid.write(extra_line).unwrap(), extra_line.len());
            total += extra_line.len();
        }
        let mid_fallback = w_mid.finish_or_fallback();
        assert!(mid_fallback.truncated);
        assert!(mid_fallback.run_id.is_none());
        assert_eq!(mid_fallback.raw_bytes, total);
        assert!(
            mid_fallback.text.contains("[AXI: spill_format_error"),
            "{}",
            mid_fallback.text
        );
        assert!(
            mid_fallback
                .text
                .contains("src/first.rs:1:preview_preserved_across_midstream_error"),
            "{}",
            mid_fallback.text
        );

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    #[ignore = "Release benchmark comparing buffered+temp-spill vs direct RgAxiStreamWriter on ~8 MiB fixture; run with cargo test -p axish-core --release -- --ignored --exact axi::tests::bench_8mib_rg_axi_streaming_vs_buffered_spill --nocapture"]
    fn bench_8mib_rg_axi_streaming_vs_buffered_spill() {
        let dir =
            std::env::temp_dir().join(format!("axish-bench-rg-stream-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();

        let policy = AxiPolicy {
            log_dir: dir.join("logs"),
            ..AxiPolicy::default()
        };

        // ~8.2 MiB of synthetic rg matches across 100 files (100,000 lines).
        let files = 100usize;
        let lines_per_file = 1_000usize;
        let runs = 15usize;

        let write_fixture_to = |sink: &mut dyn io::Write| -> usize {
            let mut total = 0usize;
            let mut buf = Vec::with_capacity(8 * 1024);
            for f in 0..files {
                for line in 1..=lines_per_file {
                    use std::io::Write as _;
                    let _ = writeln!(
                        buf,
                        "crates/mod_{f:03}/src/lib.rs:{line}:pub fn matched_symbol_{f:03}(x: usize) -> usize {{ x + 1 }}"
                    );
                    if buf.len() >= 8 * 1024 {
                        sink.write_all(&buf).unwrap();
                        total += buf.len();
                        buf.clear();
                    }
                }
            }
            if !buf.is_empty() {
                sink.write_all(&buf).unwrap();
                total += buf.len();
            }
            total
        };

        let percentile = |samples: &mut [f64], p: f64| -> f64 {
            samples.sort_by(|a, b| a.total_cmp(b));
            let idx = ((samples.len() as f64 * p).ceil() as usize)
                .saturating_sub(1)
                .min(samples.len() - 1);
            samples[idx]
        };

        // 1. Streaming path (post-fix): stream directly into RgAxiStreamWriter.
        let hwm_before_stream = linux_vm_hwm_kib();
        let mut stream_ms = Vec::with_capacity(runs);
        let mut stream_disk_bytes = 0u64;
        let mut payload_bytes = 0usize;
        for _ in 0..runs {
            let t0 = Instant::now();
            let mut writer = RgAxiStreamWriter::new(policy.clone(), CallerInterface::Mcp);
            payload_bytes = write_fixture_to(&mut writer);
            let res = writer.finish().unwrap();
            stream_ms.push(t0.elapsed().as_secs_f64() * 1000.0);
            let run_id = res.run_id.expect("spilled");
            let log_path = policy.log_dir.join(format!("{run_id}.log"));
            stream_disk_bytes = fs::metadata(&log_path).unwrap().len();
            let _ = fs::remove_file(&log_path);
        }
        let hwm_after_stream = linux_vm_hwm_kib();

        // 2. Baseline path (pre-fix): collect Vec<u8> -> write axish-spill temp file -> read back -> format_rg_axi_output_reader.
        let hwm_before_base = linux_vm_hwm_kib();
        let mut base_ms = Vec::with_capacity(runs);
        let mut base_disk_bytes = 0u64;
        let spill_tmp_path = dir.join("axish-spill-sim.tmp");
        for _ in 0..runs {
            let t0 = Instant::now();
            let mut raw = Vec::new();
            write_fixture_to(&mut raw);
            // Simulate SpillBuffer::from_vec writing > 64 KiB to temp file
            {
                let f = File::create(&spill_tmp_path).unwrap();
                let mut bw = BufWriter::with_capacity(64 * 1024, f);
                bw.write_all(&raw).unwrap();
                bw.flush().unwrap();
            }
            let spill_len = fs::metadata(&spill_tmp_path).unwrap().len();
            drop(raw);
            let f = File::open(&spill_tmp_path).unwrap();
            let mut reader = io::BufReader::new(f);
            let res =
                format_rg_axi_output_reader(&mut reader, &policy, CallerInterface::Mcp).unwrap();
            base_ms.push(t0.elapsed().as_secs_f64() * 1000.0);
            let run_id = res.run_id.expect("spilled");
            let log_path = policy.log_dir.join(format!("{run_id}.log"));
            let log_len = fs::metadata(&log_path).unwrap().len();
            base_disk_bytes = spill_len + log_len;
            let _ = fs::remove_file(&log_path);
            let _ = fs::remove_file(&spill_tmp_path);
        }
        let hwm_after_base = linux_vm_hwm_kib();

        let stream_p50 = percentile(&mut stream_ms, 0.50);
        let stream_p95 = percentile(&mut stream_ms, 0.95);
        let base_p50 = percentile(&mut base_ms, 0.50);
        let base_p95 = percentile(&mut base_ms, 0.95);

        eprintln!(
            "[bench_8mib_rg_axi] payload={} bytes (~{:.2} MiB) runs={runs}",
            payload_bytes,
            payload_bytes as f64 / (1024.0 * 1024.0)
        );
        eprintln!(
            "  baseline (Vec + temp spill + readback + format): p50={base_p50:.2} ms p95={base_p95:.2} ms disk_writes={base_disk_bytes} B VmHWM={hwm_before_base:?}->{hwm_after_base:?} KiB"
        );
        eprintln!(
            "  streaming (RgAxiStreamWriter):                   p50={stream_p50:.2} ms p95={stream_p95:.2} ms disk_writes={stream_disk_bytes} B VmHWM={hwm_before_stream:?}->{hwm_after_stream:?} KiB"
        );

        assert!(payload_bytes >= 5 * 1024 * 1024);
        assert_eq!(base_disk_bytes, stream_disk_bytes * 2);

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn format_rg_files_mode_truncates_as_bare_paths_with_read_log_hints() {
        let dir = std::env::temp_dir().join(format!("axish-rg-files-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();

        let policy = AxiPolicy {
            max_lines: 6,
            head_lines: 2,
            tail_lines: 2,
            max_bytes: 16 * 1024,
            log_dir: dir.clone(),
        };
        let input: String = (1..=12)
            .map(|i| format!(r"C:\repo\src\file_{i:02}.rs\n"))
            .collect::<String>()
            .replace(r"\n", "\n");
        let mut cursor = std::io::Cursor::new(input.as_bytes());
        let res = format_rg_axi_output_reader_with_mode(
            &mut cursor,
            RgOutputMode::Files,
            &policy,
            CallerInterface::Mcp,
        )
        .unwrap();

        assert!(res.truncated);
        assert!(res.run_id.is_some());
        assert!(
            res.text.contains("[AXI: rg listed 12 files ("),
            "{}",
            res.text
        );
        assert!(res.text.contains("read_log(run_id="), "{}", res.text);
        assert!(res.text.contains(r"C:\repo\src\file_01.rs"), "{}", res.text);
        assert!(
            !res.text.contains("matches):"),
            "files mode should not emit match headers: {}",
            res.text
        );
        assert!(res.text.contains("more files omitted"), "{}", res.text);

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn format_rg_count_mode_sums_matches_and_preserves_windows_drive_letters() {
        let dir = std::env::temp_dir().join(format!("axish-rg-count-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();

        let policy = AxiPolicy {
            max_lines: 6,
            head_lines: 2,
            tail_lines: 2,
            max_bytes: 16 * 1024,
            log_dir: dir.clone(),
        };
        // Mix Windows drive-letter paths, relative paths, and a single-file count-only line.
        let lines = [
            r"C:\repo\src\alpha.rs:10",
            r"C:\repo\src\beta.rs:5",
            "src/gamma.rs:3",
            "src/delta.rs:2",
            "src/epsilon.rs:1",
            "src/zeta.rs:4",
            "7",
        ];
        let input = format!("{}\n", lines.join("\n"));
        let mut cursor = std::io::Cursor::new(input.as_bytes());
        let res = format_rg_axi_output_reader_with_mode(
            &mut cursor,
            RgOutputMode::Count,
            &policy,
            CallerInterface::Mcp,
        )
        .unwrap();

        assert!(res.truncated);
        assert!(res.run_id.is_some());
        // Total matches = 10 + 5 + 3 + 2 + 1 + 4 + 7 = 32 across 7 entries.
        assert!(
            res.text
                .contains("[AXI: rg counted 32 matches across 7 files ("),
            "{}",
            res.text
        );
        assert!(res.text.contains("read_log(run_id="), "{}", res.text);
        assert!(
            res.text.contains(r"C:\repo\src\alpha.rs:10"),
            "{}",
            res.text
        );
        assert!(res.text.contains(r"C:\repo\src\beta.rs:5"), "{}", res.text);
        assert!(
            !res.text.contains("(1 matches):"),
            "count mode should not emit grouped content headers: {}",
            res.text
        );
        assert!(res.text.contains("more files omitted"), "{}", res.text);

        // Verify parse_rg_count_line handles drive-letter paths, count-only lines, and non-count lines.
        assert_eq!(
            parse_rg_count_line(r"C:\repo\src\main.rs:42"),
            (42, r"C:\repo\src\main.rs:42".to_string())
        );
        assert_eq!(parse_rg_count_line("19"), (19, "19".to_string()));
        assert_eq!(
            parse_rg_count_line(r"C:\repo\no_count.rs"),
            (0, r"C:\repo\no_count.rs".to_string())
        );

        let _ = fs::remove_dir_all(&dir);
    }
}
