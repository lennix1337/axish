use std::collections::{BTreeMap, VecDeque};
use std::fmt::Write as _;
use std::fs::{self, File};
use std::io::{self, BufRead, BufWriter, Write as _};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use crate::ipc::CallerInterface;

static RUN_SEQ: AtomicU64 = AtomicU64::new(1);
static LAST_GC_SECS: AtomicU64 = AtomicU64::new(0);

pub const DEFAULT_SPILL_MAX_AGE: Duration = Duration::from_secs(24 * 60 * 60);
pub const DEFAULT_SPILL_MAX_BYTES: u64 = 50 * 1024 * 1024;
pub const DEFAULT_LOG_PAGE_LINES: usize = 200;
pub const DEFAULT_LOG_READ_MAX_BYTES: usize = 32 * 1024;
const LINE_CLIP_MARKER: &str = " ... [clipped]";

#[derive(Debug, Clone)]
pub struct AxiPolicy {
    pub max_lines: usize,
    pub head_lines: usize,
    pub tail_lines: usize,
    pub max_bytes: usize,
    pub log_dir: PathBuf,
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

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AxiFormatted {
    pub text: String,
    pub truncated: bool,
    pub run_id: Option<String>,
    pub raw_bytes: usize,
    pub emitted_bytes: usize,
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

fn collapse_cr_and_strip(line: &[u8]) -> String {
    if !line.contains(&b'\r') {
        // Decode legacy CP1252 before ANSI stripping so `vte` does not replace 0x80..0xFF with U+FFFD
        let decoded = decode_utf8_or_win1252(line);
        let stripped = strip_ansi_escapes::strip(decoded.as_bytes());
        return String::from_utf8_lossy(&stripped).into_owned();
    }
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

fn write_spill_log(log_dir: &Path, cleaned: &str) -> io::Result<(String, PathBuf)> {
    fs::create_dir_all(log_dir)?;
    let run_id = next_run_id();
    let log_path = log_dir.join(format!("{run_id}.log"));
    fs::write(&log_path, cleaned.as_bytes())?;
    maybe_gc_spill_logs(log_dir);
    Ok((run_id, log_path))
}

/// Runs spill log GC at most once every 60 seconds when spills occur.
pub fn maybe_gc_spill_logs(log_dir: &Path) {
    let now_secs = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs();
    let prev = LAST_GC_SECS.load(Ordering::Relaxed);
    if now_secs.saturating_sub(prev) < 60 {
        return;
    }
    if LAST_GC_SECS
        .compare_exchange(prev, now_secs, Ordering::SeqCst, Ordering::Relaxed)
        .is_ok()
    {
        let _ = cleanup_spill_logs(log_dir, DEFAULT_SPILL_MAX_AGE, DEFAULT_SPILL_MAX_BYTES);
    }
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

/// Returns the largest byte index `<= max_bytes` that lies on a UTF-8 character boundary in `s`.
pub fn floor_char_boundary(s: &str, max_bytes: usize) -> usize {
    let mut end = max_bytes.min(s.len());
    while end > 0 && !s.is_char_boundary(end) {
        end -= 1;
    }
    end
}

/// Clips `line` to at most `max_bytes` UTF-8 bytes, appending an inline clipping marker when
/// shortened and space permits.
pub fn clip_line_to_bytes(line: &str, max_bytes: usize) -> String {
    if line.len() <= max_bytes {
        return line.to_string();
    }
    if max_bytes <= LINE_CLIP_MARKER.len() {
        let end = floor_char_boundary(line, max_bytes);
        return line[..end].to_string();
    }
    let keep = max_bytes - LINE_CLIP_MARKER.len();
    let end = floor_char_boundary(line, keep);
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
    let byte_end = floor_char_boundary(&cleaned, policy.max_bytes);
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
    let byte_end = floor_char_boundary(byte_prefix, prefix_budget);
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

/// Aplica truncamento determinístico e grava spill log quando exceder o orçamento.
pub fn format_axi_output(
    raw: &[u8],
    policy: &AxiPolicy,
    caller: CallerInterface,
) -> io::Result<AxiFormatted> {
    let cleaned = clean_output(raw);
    let raw_bytes = cleaned.len();
    let lines: Vec<&str> = cleaned.lines().collect();

    let needs_truncation = lines.len() > policy.max_lines || raw_bytes > policy.max_bytes;
    if !needs_truncation {
        return Ok(AxiFormatted {
            emitted_bytes: cleaned.len(),
            text: cleaned,
            truncated: false,
            run_id: None,
            raw_bytes,
        });
    }

    let (run_id, _) = write_spill_log(&policy.log_dir, &cleaned)?;

    let out = if lines.len() > policy.head_lines + policy.tail_lines {
        let head_refs: Vec<LineRef<'_>> = lines[..policy.head_lines]
            .iter()
            .map(|l| LineRef {
                text: l,
                orig_len: l.len(),
            })
            .collect();
        let tail_refs: Vec<LineRef<'_>> = lines[lines.len() - policy.tail_lines..]
            .iter()
            .map(|l| LineRef {
                text: l,
                orig_len: l.len(),
            })
            .collect();
        let omitted_slice = &lines[policy.head_lines..lines.len() - policy.tail_lines];
        let mut salient_hits: Vec<(usize, String)> = Vec::new();
        let mut salient_total = 0usize;
        for (idx, line) in omitted_slice.iter().enumerate() {
            if is_salient_line(line) {
                salient_total += 1;
                if salient_hits.len() < MAX_SALIENT_LINES {
                    let clipped: String = line.chars().take(MAX_SALIENT_CHARS).collect();
                    salient_hits.push((policy.head_lines + 1 + idx, clipped));
                }
            }
        }
        render_line_truncated(
            &head_refs,
            &tail_refs,
            lines.len(),
            raw_bytes,
            cleaned.ends_with('\n'),
            &salient_hits,
            salient_total,
            &run_id,
            policy,
            caller,
        )
    } else {
        let mut byte_branch_salient: Vec<(usize, usize, String)> = Vec::new();
        let mut cursor = 0usize;
        for (idx, line) in lines.iter().enumerate() {
            let is_last = idx + 1 == lines.len();
            let has_nl = !is_last || cleaned.ends_with('\n');
            cursor += line.len() + usize::from(has_nl);
            if is_salient_line(line) {
                let clipped: String = line.chars().take(MAX_SALIENT_CHARS).collect();
                byte_branch_salient.push((idx + 1, cursor, clipped));
            }
        }
        let prefix_end = floor_char_boundary(&cleaned, policy.max_bytes);
        render_byte_truncated(
            &cleaned[..prefix_end],
            &byte_branch_salient,
            lines.len(),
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
    let lower = line.to_ascii_lowercase();
    MARKERS.iter().any(|m| lower.contains(m)) && !BENIGN.iter().any(|b| lower.contains(b))
}

/// Compacta saídas grandes de `rg` agrupando por arquivo (contagem + amostra inicial)
/// enquanto preserva a saída completa no spill log.
pub fn format_rg_axi_output(
    raw: &[u8],
    policy: &AxiPolicy,
    caller: CallerInterface,
) -> io::Result<AxiFormatted> {
    let cleaned = clean_output(raw);
    let raw_bytes = cleaned.len();
    let all_lines: Vec<&str> = cleaned.lines().collect();
    let physical_lines = all_lines.len();
    let lines: Vec<&str> = all_lines.into_iter().filter(|l| !l.is_empty()).collect();

    let needs_truncation = lines.len() > policy.max_lines || raw_bytes > policy.max_bytes;
    if !needs_truncation {
        return Ok(AxiFormatted {
            emitted_bytes: cleaned.len(),
            text: cleaned,
            truncated: false,
            run_id: None,
            raw_bytes,
        });
    }

    let (run_id, _) = write_spill_log(&policy.log_dir, &cleaned)?;

    // Parse lines grouped by file path (skipping Windows drive letter colon like `C:\`)
    let mut grouped: BTreeMap<String, (usize, Vec<String>)> = BTreeMap::new();
    for line in &lines {
        push_rg_line(&mut grouped, line);
    }

    let out = render_rg_grouped(
        &grouped,
        lines.len(),
        physical_lines,
        raw_bytes,
        &run_id,
        policy,
        caller,
    );

    let emitted_bytes = out.len();
    Ok(AxiFormatted {
        text: out,
        truncated: true,
        run_id: Some(run_id),
        raw_bytes,
        emitted_bytes,
    })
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
        let mut end = remaining;
        while end > 0 && !src.is_char_boundary(end) {
            end -= 1;
        }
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
            let end = floor_char_boundary(&cleaned, max_bytes);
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
///
/// Produces output and spill-log contents byte-for-byte identical to [`format_axi_output`].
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

    let mut emitted_lines = 1usize;
    let mut shown_files = 0usize;
    for (file, (count, samples)) in grouped {
        let header_line = format!("{file} ({count} matches):\n");
        let extra_lines = 1 + samples.len();
        if emitted_lines + extra_lines + 2 > policy.max_lines
            || out.len() + header_line.len() + 256 > policy.max_bytes
        {
            break;
        }
        out.push_str(&header_line);
        emitted_lines += 1;
        for sample in samples {
            let sample_line = format!("  {sample}\n");
            if out.len() + sample_line.len() + 128 > policy.max_bytes {
                break;
            }
            out.push_str(&sample_line);
            emitted_lines += 1;
        }
        shown_files += 1;
    }

    if shown_files < total_files {
        let omitted_files = total_files - shown_files;
        out.push_str(&format!(
            "[AXI: {omitted_files} more files omitted -> inspect: {range_hint} or {pattern_hint}]\n"
        ));
    }

    out
}

/// Streaming equivalent of [`format_rg_axi_output`], reading line by line from `reader` and
/// writing directly to `<run_id>.log` once `policy` is exceeded.
pub fn format_rg_axi_output_reader<R: BufRead>(
    reader: &mut R,
    policy: &AxiPolicy,
    caller: CallerInterface,
) -> io::Result<AxiFormatted> {
    let mut raw_line = Vec::with_capacity(256);
    let mut small_buf = String::new();
    let mut spill: Option<(String, BufWriter<File>)> = None;
    let mut grouped: BTreeMap<String, (usize, Vec<String>)> = BTreeMap::new();

    let mut physical_lines = 0usize;
    let mut non_empty_lines = 0usize;
    let mut raw_bytes = 0usize;

    while let Some((cleaned, had_newline)) = read_cleaned_line(reader, &mut raw_line)? {
        physical_lines += 1;
        raw_bytes += cleaned.len() + usize::from(had_newline);
        if !cleaned.is_empty() {
            non_empty_lines += 1;
        }

        if spill.is_none() && (non_empty_lines > policy.max_lines || raw_bytes > policy.max_bytes) {
            let (run_id, mut writer) = open_spill_log(&policy.log_dir)?;
            if !small_buf.is_empty() {
                writer.write_all(small_buf.as_bytes())?;
                for prev in small_buf.lines() {
                    push_rg_line(&mut grouped, prev);
                }
                small_buf = String::new();
            }
            spill = Some((run_id, writer));
        }

        if let Some((_, ref mut writer)) = spill {
            writer.write_all(cleaned.as_bytes())?;
            if had_newline {
                writer.write_all(b"\n")?;
            }
            push_rg_line(&mut grouped, &cleaned);
        } else {
            small_buf.push_str(&cleaned);
            if had_newline {
                small_buf.push('\n');
            }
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

    let out = render_rg_grouped(
        &grouped,
        non_empty_lines,
        physical_lines,
        raw_bytes,
        &run_id,
        policy,
        caller,
    );

    let emitted_bytes = out.len();
    Ok(AxiFormatted {
        text: out,
        truncated: true,
        run_id: Some(run_id),
        raw_bytes,
        emitted_bytes,
    })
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

/// Streams lines in the 1-based inclusive range `[start.max(1), end]` from `{run_id}.log`,
/// reusing a single line buffer and stopping as soon as `end` is reached.
pub fn visit_log_range<F>(
    log_dir: &Path,
    run_id: &str,
    start: usize,
    end: usize,
    mut on_line: F,
) -> io::Result<()>
where
    F: FnMut(usize, &str),
{
    visit_log_range_while(log_dir, run_id, start, end, |line_no, line| {
        on_line(line_no, line);
        std::ops::ControlFlow::Continue(())
    })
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
        if next_line <= end {
            let next_end = bounded_page_end(next_line, end);
            let next_hint = format_log_range_hint(run_id, next_line, next_end, caller);
            let _ = writeln!(
                out,
                "[AXI: log read capped at {max_bytes} bytes -> continue: {next_hint} or {pattern_hint}]"
            );
        } else if let Some(clipped_no) = clipped_line_no {
            let _ = writeln!(
                out,
                "[AXI: log read capped at {max_bytes} bytes (line {clipped_no} clipped) -> narrow with {pattern_hint}]"
            );
        }
    }

    Ok(out)
}

pub fn read_log_range(
    log_dir: &Path,
    run_id: &str,
    start: usize,
    end: usize,
) -> io::Result<String> {
    read_log_range_capped(
        log_dir,
        run_id,
        start,
        end,
        DEFAULT_LOG_READ_MAX_BYTES,
        CallerInterface::Cli,
    )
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
        let res = format_axi_output(raw.as_bytes(), &policy, CallerInterface::Cli).unwrap();
        assert!(res.truncated);
        let run_id = res.run_id.expect("run_id present");
        assert!(res.text.contains("truncated 14 lines"));
        assert!(res
            .text
            .contains(&format!("axish log {run_id} --lines 4..17")));
        assert!(!res.text.contains("read_log"));
        assert!(res.text.contains("line 1\nline 2\nline 3"));
        assert!(res.text.contains("line 18\nline 19\nline 20"));

        let slice = read_log_range(&dir, &run_id, 4, 6).unwrap();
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
        let res = format_axi_output(raw.as_bytes(), &policy, CallerInterface::Cli).unwrap();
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
        let err = read_log_range(&dir, "../secret", 1, 10).unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::InvalidInput);
        let err = visit_log_range(&dir, "", 1, 10, |_, _| {}).unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::InvalidInput);
    }

    #[test]
    fn read_log_range_handles_edge_cases_and_line_endings() {
        let dir = std::env::temp_dir().join(format!("axish-range-edge-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();

        // Missing file returns NotFound even when end < start or end == 0
        let err = read_log_range(&dir, "missing", 1, 10).unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::NotFound);
        let err = read_log_range(&dir, "missing", 5, 2).unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::NotFound);
        let err = read_log_range(&dir, "missing", 0, 0).unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::NotFound);

        // Mixed \r\n, \n, empty line, and final line without trailing newline
        fs::write(dir.join("crlf.log"), "first\r\nsecond\n\r\nfourth").unwrap();

        // start == 0 is treated as line 1
        assert_eq!(
            read_log_range(&dir, "crlf", 0, 2).unwrap(),
            "1: first\n2: second\n"
        );
        // Full read including empty CRLF line and final line without trailing newline
        assert_eq!(
            read_log_range(&dir, "crlf", 1, usize::MAX).unwrap(),
            "1: first\n2: second\n3: \n4: fourth\n"
        );
        // end < start and start == 0, end == 0 return empty string on existing file
        assert_eq!(read_log_range(&dir, "crlf", 4, 2).unwrap(), "");
        assert_eq!(read_log_range(&dir, "crlf", 0, 0).unwrap(), "");
        // start past EOF returns empty string
        assert_eq!(read_log_range(&dir, "crlf", 10, 20).unwrap(), "");

        // visit_log_range stops at end (invalid UTF-8 after end is never read)
        fs::write(dir.join("early.log"), b"line1\nline2\n\xff\xfe\n").unwrap();
        let mut seen = Vec::new();
        visit_log_range(&dir, "early", 1, 2, |no, line| {
            seen.push((no, line.to_string()));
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
        let res = format_rg_axi_output(raw.as_bytes(), &policy, CallerInterface::Cli).unwrap();
        assert!(res.truncated);
        let run_id = res.run_id.expect("spill log created");
        assert!(res.text.contains("24 lines across 3 files"));
        assert!(res
            .text
            .contains(&format!("axish log {run_id} --lines 1..24")));
        assert!(!res.text.contains("read_log"));
        assert!(res.text.contains("src\\mod_1.rs (8 matches):"));
        assert!(res.text.contains("1:let x_1 = target();"));

        let full = read_log_range(&dir, &run_id, 1, 24).unwrap();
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

        let cli_res = format_axi_output(raw.as_bytes(), &policy, CallerInterface::Cli).unwrap();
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

        let mcp_res = format_axi_output(raw.as_bytes(), &policy, CallerInterface::Mcp).unwrap();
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
        let cli_byte =
            format_axi_output(long_line.as_bytes(), &byte_policy, CallerInterface::Cli).unwrap();
        let cli_byte_id = cli_byte.run_id.as_deref().unwrap();
        assert!(
            cli_byte
                .text
                .contains(&format!("axish log {cli_byte_id} --lines 1..2")),
            "{}",
            cli_byte.text
        );
        assert!(!cli_byte.text.contains("read_log"), "{}", cli_byte.text);

        let mcp_byte =
            format_axi_output(long_line.as_bytes(), &byte_policy, CallerInterface::Mcp).unwrap();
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
        let mcp_res = format_rg_axi_output(raw.as_bytes(), &policy, CallerInterface::Mcp).unwrap();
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

    fn normalize_run_id(text: &str, run_id: Option<&str>) -> String {
        match run_id {
            Some(id) => text.replace(id, "<RUN_ID>"),
            None => text.to_string(),
        }
    }

    fn assert_axi_reader_matches_slice(
        raw: &[u8],
        policy: &AxiPolicy,
        caller: CallerInterface,
        label: &str,
    ) {
        let expected = format_axi_output(raw, policy, caller).unwrap();
        let mut cursor = io::Cursor::new(raw);
        let actual = format_axi_output_reader(&mut cursor, policy, caller).unwrap();

        assert_eq!(
            actual.truncated, expected.truncated,
            "truncated mismatch ({label})"
        );
        assert_eq!(
            actual.raw_bytes, expected.raw_bytes,
            "raw_bytes mismatch ({label})"
        );
        assert_eq!(
            actual.run_id.is_some(),
            expected.run_id.is_some(),
            "run_id presence mismatch ({label})"
        );
        assert_eq!(
            normalize_run_id(&actual.text, actual.run_id.as_deref()),
            normalize_run_id(&expected.text, expected.run_id.as_deref()),
            "formatted text mismatch ({label})"
        );
        assert_eq!(
            actual.emitted_bytes,
            actual.text.len(),
            "emitted_bytes invariant ({label})"
        );
        if let (Some(exp_id), Some(act_id)) = (&expected.run_id, &actual.run_id) {
            let exp_log = fs::read(policy.log_dir.join(format!("{exp_id}.log"))).unwrap();
            let act_log = fs::read(policy.log_dir.join(format!("{act_id}.log"))).unwrap();
            assert_eq!(act_log, exp_log, "spill log content mismatch ({label})");
        }
    }

    #[test]
    fn format_axi_output_reader_matches_slice_across_all_edge_cases() {
        let dir = std::env::temp_dir().join(format!("axish-eq-{}", std::process::id()));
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
        assert_axi_reader_matches_slice(b"", &line_policy, CallerInterface::Cli, "empty");
        assert_axi_reader_matches_slice(b"\n", &line_policy, CallerInterface::Cli, "single-lf");
        assert_axi_reader_matches_slice(
            b"hello\nworld",
            &line_policy,
            CallerInterface::Cli,
            "small-no-trailing-lf",
        );
        assert_axi_reader_matches_slice(
            b"\x1b[32m10%\r100%\x1b[0m\r\nConfigura\xe7\xe3o \x80\r\n",
            &line_policy,
            CallerInterface::Mcp,
            "small-ansi-cr-cp1252",
        );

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
        assert_axi_reader_matches_slice(&large, &line_policy, CallerInterface::Cli, "large-cli");
        assert_axi_reader_matches_slice(&large, &line_policy, CallerInterface::Mcp, "large-mcp");
        assert_axi_reader_matches_slice(
            &large,
            &zero_tail_policy,
            CallerInterface::Cli,
            "large-zero-tail",
        );

        // Large without trailing newline
        let mut no_trail = large.clone();
        no_trail.extend_from_slice(b"final-no-newline");
        assert_axi_reader_matches_slice(
            &no_trail,
            &line_policy,
            CallerInterface::Cli,
            "large-no-trailing-newline",
        );

        // Byte-based truncation with multi-byte UTF-8 boundary spanning max_bytes
        let utf8_boundary = format!("{}€€€\nsecond line\n", "a".repeat(35));
        assert_axi_reader_matches_slice(
            utf8_boundary.as_bytes(),
            &byte_policy,
            CallerInterface::Cli,
            "byte-trunc-utf8-boundary",
        );
        assert_axi_reader_matches_slice(
            utf8_boundary.as_bytes(),
            &byte_policy,
            CallerInterface::Mcp,
            "byte-trunc-utf8-boundary-mcp",
        );

        // Rg compaction equivalence (small and large, with empty lines, `--`, Windows drive paths)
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
            let exp = format_rg_axi_output(rg_raw.as_bytes(), &line_policy, caller).unwrap();
            let mut cursor = io::Cursor::new(rg_raw.as_bytes());
            let act = format_rg_axi_output_reader(&mut cursor, &line_policy, caller).unwrap();
            assert_eq!(act.truncated, exp.truncated);
            assert_eq!(act.raw_bytes, exp.raw_bytes);
            assert_eq!(
                normalize_run_id(&act.text, act.run_id.as_deref()),
                normalize_run_id(&exp.text, exp.run_id.as_deref())
            );
            let exp_log = fs::read(dir.join(format!("{}.log", exp.run_id.unwrap()))).unwrap();
            let act_log = fs::read(dir.join(format!("{}.log", act.run_id.unwrap()))).unwrap();
            assert_eq!(act_log, exp_log);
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

        assert_axi_reader_matches_slice(&raw, &policy, CallerInterface::Cli, "1mib-lines-cli");
        assert_axi_reader_matches_slice(&raw, &policy, CallerInterface::Mcp, "1mib-lines-mcp");

        let mut cursor = io::Cursor::new(&raw);
        let res = format_axi_output_reader(&mut cursor, &policy, CallerInterface::Cli).unwrap();
        assert!(res.truncated);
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

        assert_axi_reader_matches_slice(
            raw.as_bytes(),
            &policy,
            CallerInterface::Cli,
            "byte-salient-cli",
        );
        assert_axi_reader_matches_slice(
            raw.as_bytes(),
            &policy,
            CallerInterface::Mcp,
            "byte-salient-mcp",
        );

        let mut cursor = io::Cursor::new(raw.as_bytes());
        let res = format_axi_output_reader(&mut cursor, &policy, CallerInterface::Mcp).unwrap();
        let run_id = res.run_id.as_deref().unwrap();
        assert!(res.truncated);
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
        // Combined prefix + salient payload stays within policy.max_bytes (only banner is overhead).
        assert!(
            res.emitted_bytes <= policy.max_bytes + 512,
            "emitted_bytes={} exceeded max_bytes+overhead",
            res.emitted_bytes
        );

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
        let slice_res =
            format_rg_axi_output(with_blanks.as_bytes(), &policy, CallerInterface::Cli).unwrap();
        assert_eq!(
            normalize_run_id(&res.text, res.run_id.as_deref()),
            normalize_run_id(&slice_res.text, slice_res.run_id.as_deref())
        );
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

        // Default read_log_range stops at DEFAULT_LOG_READ_MAX_BYTES and emits a continuation hint.
        let capped = read_log_range(&dir, "big", 1, 10).unwrap();
        assert!(
            capped.len() <= DEFAULT_LOG_READ_MAX_BYTES + 512,
            "capped len {} exceeded default cap + banner",
            capped.len()
        );
        assert!(capped.contains(LINE_CLIP_MARKER), "{capped}");
        assert!(
            capped.contains("axish log big --lines 2..10"),
            "missing next-line continuation hint: {capped}"
        );
        assert!(
            capped.contains("axish log big --pattern <regex>"),
            "missing pattern hint: {capped}"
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
    #[ignore = "50 MiB baseline RSS/latency benchmark; run with cargo test -p axish-core --release -- --ignored --exact axi::tests::bench_50mib_baseline_format_axi_output --nocapture"]
    fn bench_50mib_baseline_format_axi_output() {
        let dir = std::env::temp_dir().join(format!("axish-bench-base-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        let policy = AxiPolicy {
            log_dir: dir.clone(),
            ..AxiPolicy::default()
        };

        // ~520_000 lines * ~103 bytes ~= 51.1 MiB (> 50 MiB)
        let mut raw = Vec::with_capacity(54 * 1024 * 1024);
        let mut gen = SyntheticLogReader::new(520_000);
        io::Read::read_to_end(&mut gen, &mut raw).unwrap();

        let t0 = std::time::Instant::now();
        let res = format_axi_output(&raw, &policy, CallerInterface::Cli).unwrap();
        let elapsed = t0.elapsed();
        let hwm_kib = linux_vm_hwm_kib();
        eprintln!(
            "[baseline format_axi_output] raw_bytes={} emitted_bytes={} elapsed={:?} VmHWM={:?} KiB",
            res.raw_bytes, res.emitted_bytes, elapsed, hwm_kib
        );
        assert!(res.truncated);
        assert!(res.raw_bytes >= 50 * 1024 * 1024);
        assert!(res
            .text
            .contains("error[E0308]: synthetic failure at line 250000"));
        let _ = fs::remove_dir_all(&dir);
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
}
