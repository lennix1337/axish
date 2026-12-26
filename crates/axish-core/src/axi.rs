use std::collections::{BTreeMap, VecDeque};
use std::fmt::Write as _;
use std::fs::{self, File};
use std::io::{self, BufRead, BufWriter, Write as _};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::thread;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use crate::ipc::CallerInterface;

static RUN_SEQ: AtomicU64 = AtomicU64::new(1);
static LAST_GC_SECS: AtomicU64 = AtomicU64::new(0);
static GC_IN_FLIGHT: AtomicBool = AtomicBool::new(false);

pub const DEFAULT_SPILL_MAX_AGE: Duration = Duration::from_secs(24 * 60 * 60);
pub const DEFAULT_SPILL_MAX_BYTES: u64 = 50 * 1024 * 1024;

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

    let mut out = String::new();
    if lines.len() > policy.head_lines + policy.tail_lines {
        let head = &lines[..policy.head_lines];
        let tail = &lines[lines.len() - policy.tail_lines..];
        let omitted = lines.len() - head.len() - tail.len();
        let start_line = policy.head_lines + 1;
        let end_line = lines.len() - policy.tail_lines;
        let range_hint = format_log_range_hint(&run_id, start_line, end_line, caller);

        out.push_str(&head.join("\n"));
        out.push_str(&format!(
            "\n\n[AXI: truncated {omitted} lines ({raw_bytes} bytes total) -> full output: {range_hint}]\n"
        ));
        out.push_str(&salient_excerpt(
            &lines[policy.head_lines..lines.len() - policy.tail_lines],
            start_line,
            &run_id,
            caller,
        ));
        out.push('\n');
        out.push_str(&tail.join("\n"));
        if cleaned.ends_with('\n') {
            out.push('\n');
        }
    } else {
        let mut byte_end = policy.max_bytes.min(cleaned.len());
        while byte_end > 0 && !cleaned.is_char_boundary(byte_end) {
            byte_end -= 1;
        }
        let end_line = lines.len().max(1);
        let range_hint = format_log_range_hint(&run_id, 1, end_line, caller);
        out.push_str(&cleaned[..byte_end]);
        out.push_str(&format!(
            "\n[AXI: truncated long output ({raw_bytes} bytes total) -> inspect: {range_hint}]\n"
        ));
    }

    let emitted_bytes = out.len();
    Ok(AxiFormatted {
        text: out,
        truncated: true,
        run_id: Some(run_id),
        raw_bytes,
        emitted_bytes,
    })
}

fn format_log_range_hint(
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

fn format_log_pattern_hint(run_id: &str, caller: CallerInterface) -> String {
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

/// Lists error-like lines from the omitted middle (numbered as in the spill log) so a failure
/// buried in a long build or test log stays visible without a `read_log` round trip.
fn salient_excerpt(
    omitted: &[&str],
    first_line_no: usize,
    run_id: &str,
    caller: CallerInterface,
) -> String {
    let hits: Vec<(usize, &str)> = omitted
        .iter()
        .enumerate()
        .filter(|(_, l)| is_salient_line(l))
        .map(|(i, l)| (first_line_no + i, *l))
        .collect();
    if hits.is_empty() {
        return String::new();
    }
    let mut out = format!(
        "[AXI: {} error-like lines in the truncated part:]\n",
        hits.len()
    );
    for (no, line) in hits.iter().take(MAX_SALIENT_LINES) {
        let clipped: String = line.chars().take(MAX_SALIENT_CHARS).collect();
        out.push_str(&format!("{no}: {clipped}\n"));
    }
    if hits.len() > MAX_SALIENT_LINES {
        let pattern_hint = format_log_pattern_hint(run_id, caller);
        out.push_str(&format!(
            "[AXI: +{} more -> {pattern_hint}]\n",
            hits.len() - MAX_SALIENT_LINES
        ));
    }
    out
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
    let lines: Vec<&str> = cleaned.lines().filter(|l| !l.is_empty()).collect();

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
    let mut grouped: BTreeMap<&str, (usize, Vec<&str>)> = BTreeMap::new();
    for line in &lines {
        if *line == "--" {
            continue;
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
            (*line, None)
        };
        let entry = grouped.entry(file).or_insert_with(|| (0, Vec::new()));
        entry.0 += 1;
        if entry.1.len() < 2 {
            if let Some(sample) = rest {
                entry.1.push(sample);
            }
        }
    }

    let total_lines = lines.len();
    let total_files = grouped.len();
    let range_hint = format_log_range_hint(&run_id, 1, total_lines, caller);
    let mut out = format!(
        "[AXI: rg matched {total_lines} lines across {total_files} files ({raw_bytes} bytes) -> full output: {range_hint}]\n"
    );

    let mut emitted_lines = 1usize;
    let mut shown_files = 0usize;
    for (file, (count, samples)) in &grouped {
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
            let truncated_sample: String = sample.chars().take(160).collect();
            let sample_line = format!("  {truncated_sample}\n");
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
            "[AXI: {omitted_files} more files omitted -> inspect: {range_hint}]\n"
        ));
    }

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

    let mut head: Vec<String> = Vec::new();
    let mut tail: VecDeque<(usize, String)> = VecDeque::new();
    let mut salient_hits: Vec<(usize, String)> = Vec::new();
    let mut salient_total = 0usize;

    let mut byte_prefix = String::new();
    let mut byte_prefix_full = false;

    let mut total_lines = 0usize;
    let mut raw_bytes = 0usize;
    let mut last_had_newline = false;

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

        if total_lines <= policy.head_lines {
            head.push(cleaned);
        } else if policy.tail_lines == 0 {
            if is_salient_line(&cleaned) {
                salient_total += 1;
                if salient_hits.len() < MAX_SALIENT_LINES {
                    let clipped: String = cleaned.chars().take(MAX_SALIENT_CHARS).collect();
                    salient_hits.push((total_lines, clipped));
                }
            }
        } else {
            if tail.len() == policy.tail_lines {
                if let Some((evicted_no, evicted_line)) = tail.pop_front() {
                    if is_salient_line(&evicted_line) {
                        salient_total += 1;
                        if salient_hits.len() < MAX_SALIENT_LINES {
                            let clipped: String =
                                evicted_line.chars().take(MAX_SALIENT_CHARS).collect();
                            salient_hits.push((evicted_no, clipped));
                        }
                    }
                }
            }
            tail.push_back((total_lines, cleaned));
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

    let mut out = String::new();
    if total_lines > policy.head_lines + policy.tail_lines {
        let omitted = total_lines - head.len() - tail.len();
        let start_line = policy.head_lines + 1;
        let end_line = total_lines - policy.tail_lines;
        let range_hint = format_log_range_hint(&run_id, start_line, end_line, caller);

        out.push_str(&head.join("\n"));
        out.push_str(&format!(
            "\n\n[AXI: truncated {omitted} lines ({raw_bytes} bytes total) -> full output: {range_hint}]\n"
        ));
        out.push_str(&format_salient_hits(
            &salient_hits,
            salient_total,
            &run_id,
            caller,
        ));
        out.push('\n');
        for (idx, (_, line)) in tail.iter().enumerate() {
            if idx > 0 {
                out.push('\n');
            }
            out.push_str(line);
        }
        if last_had_newline {
            out.push('\n');
        }
    } else {
        let end_line = total_lines.max(1);
        let range_hint = format_log_range_hint(&run_id, 1, end_line, caller);
        out.push_str(&byte_prefix);
        out.push_str(&format!(
            "\n[AXI: truncated long output ({raw_bytes} bytes total) -> inspect: {range_hint}]\n"
        ));
    }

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

    let mut non_empty_lines = 0usize;
    let mut raw_bytes = 0usize;

    while let Some((cleaned, had_newline)) = read_cleaned_line(reader, &mut raw_line)? {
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

    let total_lines = non_empty_lines;
    let total_files = grouped.len();
    let range_hint = format_log_range_hint(&run_id, 1, total_lines, caller);
    let mut out = format!(
        "[AXI: rg matched {total_lines} lines across {total_files} files ({raw_bytes} bytes) -> full output: {range_hint}]\n"
    );

    let mut emitted_lines = 1usize;
    let mut shown_files = 0usize;
    for (file, (count, samples)) in &grouped {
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
            "[AXI: {omitted_files} more files omitted -> inspect: {range_hint}]\n"
        ));
    }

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
        on_line(line_no, line);
        if line_no >= end {
            break;
        }
    }

    Ok(())
}

pub fn read_log_range(
    log_dir: &Path,
    run_id: &str,
    start: usize,
    end: usize,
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
    let mut out = String::with_capacity(estimated_lines.saturating_mul(EST_BYTES_PER_LINE));
    visit_log_range(log_dir, run_id, start, end, |line_no, line| {
        let _ = writeln!(out, "{line_no}: {line}");
    })?;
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
}
