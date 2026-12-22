use std::borrow::Cow;
use std::collections::BTreeMap;
use std::fmt::Write as _;
use std::fs;
use std::io::{self, BufRead as _};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use crate::ipc::CallerInterface;

static RUN_SEQ: AtomicU64 = AtomicU64::new(1);
static LAST_GC_SECS: AtomicU64 = AtomicU64::new(0);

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

#[inline]
fn is_plain_text_bytes(bytes: &[u8]) -> bool {
    !bytes
        .iter()
        .any(|&b| (b < 0x20 && b != b'\n') || b == 0x7f || b == 0xc2)
}

#[inline]
fn is_plain_line_bytes(line: &[u8]) -> bool {
    !line.iter().any(|&b| b < 0x20 || b == 0x7f || b == 0xc2)
}

/// Remove códigos ANSI e colapsa sobrescritas de progresso feitas com '\r'.
pub fn clean_output(raw: &[u8]) -> String {
    if is_plain_text_bytes(raw) {
        if let Ok(s) = std::str::from_utf8(raw) {
            return s.to_owned();
        }
    }

    let mut out = String::with_capacity(raw.len());
    let mut rest = raw;
    while let Some(nl) = rest.iter().position(|&b| b == b'\n') {
        let mut line = &rest[..nl];
        if let Some(stripped) = line.strip_suffix(b"\r") {
            line = stripped;
        }
        collapse_cr_and_strip(line, &mut out);
        out.push('\n');
        rest = &rest[nl + 1..];
    }
    if !rest.is_empty() {
        collapse_cr_and_strip(rest, &mut out);
    }

    out
}

fn decode_utf8_or_win1252(bytes: &[u8]) -> Cow<'_, str> {
    if let Ok(s) = std::str::from_utf8(bytes) {
        return Cow::Borrowed(s);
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
    Cow::Owned(out)
}

fn append_stripped(bytes: &[u8], out: &mut String) {
    if bytes.is_empty() {
        return;
    }
    if is_plain_line_bytes(bytes) {
        out.push_str(&decode_utf8_or_win1252(bytes));
        return;
    }
    // Decode legacy CP1252 before ANSI stripping so `vte` does not replace 0x80..0xFF with U+FFFD
    let decoded = decode_utf8_or_win1252(bytes);
    let stripped = strip_ansi_escapes::strip(decoded.as_bytes());
    out.push_str(&String::from_utf8_lossy(&stripped));
}

fn collapse_cr_and_strip(line: &[u8], out: &mut String) {
    if line.is_empty() {
        return;
    }
    if is_plain_line_bytes(line) {
        out.push_str(&decode_utf8_or_win1252(line));
        return;
    }
    if !line.contains(&b'\r') {
        append_stripped(line, out);
        return;
    }
    for seg in line.rsplit(|&b| b == b'\r') {
        let before = out.len();
        append_stripped(seg, out);
        if out.len() > before {
            break;
        }
    }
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
    fn clean_output_handles_empty_newlines_crlf_utf8_ansi_cr_and_cp1252() {
        // Empty input and newline-only edge cases
        assert_eq!(clean_output(b""), "");
        assert_eq!(clean_output(b"\n"), "\n");
        assert_eq!(clean_output(b"\r\n"), "\n");
        assert_eq!(clean_output(b"\n\r\n\n"), "\n\n\n");

        // Plain UTF-8 fast path (ASCII + multibyte UTF-8, with and without trailing LF)
        let utf8_lf = "hello world\nConfiguração: ação & café € 🚀\n";
        assert_eq!(clean_output(utf8_lf.as_bytes()), utf8_lf);
        let utf8_no_lf = "line 1\nline 2 without newline";
        assert_eq!(clean_output(utf8_no_lf.as_bytes()), utf8_no_lf);

        // CRLF normalization and double-CR before LF
        assert_eq!(clean_output(b"one\r\ntwo\r\nthree"), "one\ntwo\nthree");
        assert_eq!(clean_output(b"one\r\ntwo\r\n"), "one\ntwo\n");
        assert_eq!(clean_output(b"keep\r\r\nnext"), "keep\nnext");

        // Mixed plain UTF-8 lines and ANSI lines
        let mixed = b"plain line 1\n\x1b[32mgreen line\x1b[0m\nplain UTF-8 caf\xc3\xa9\n\x1b[31m\x1b[0m\nend";
        assert_eq!(
            clean_output(mixed),
            "plain line 1\ngreen line\nplain UTF-8 café\n\nend"
        );

        // Inline bare CR overwrites, trailing CR, ANSI-only trailing CR segment, and only-CR
        assert_eq!(
            clean_output(b"step 1\rstep 2\rstep 3\nprog 10%\rprog 90%\r\npartial 1\rpartial 2"),
            "step 3\nprog 90%\npartial 2"
        );
        assert_eq!(clean_output(b"keep\r\x1b[0m\r\n"), "keep\n");
        assert_eq!(clean_output(b"line1\n\r\r\r"), "line1\n");
        assert_eq!(clean_output(b"\r\r"), "");
        assert_eq!(clean_output(b"\x1b[32m\x1b[0m"), "");

        // CP1252 without ANSI codes and with inline CR + ANSI codes
        assert_eq!(
            clean_output(b"caf\xe9\n\x80100\n\x93quoted\x94"),
            "café\n€100\n\u{201C}quoted\u{201D}"
        );
        assert_eq!(
            clean_output(b"caf\xe9\r\n\x80100\n\x93quoted\x94"),
            "café\n€100\n\u{201C}quoted\u{201D}"
        );
        assert_eq!(
            clean_output(b"\x1b[32ma\xe7\xe3o 10%\r\x1b[33ma\xe7\xe3o 100%\x1b[0m\r\n"),
            "ação 100%\n"
        );
    }

    #[test]
    fn clean_output_matches_reference_implementation_across_all_edge_cases() {
        fn reference_clean_output(raw: &[u8]) -> String {
            fn ref_collapse(line: &[u8]) -> String {
                if !line.contains(&b'\r') {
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

            let mut lines_out = Vec::new();
            let mut i = 0;
            let mut current_line = Vec::new();
            while i < raw.len() {
                if raw[i] == b'\r' && i + 1 < raw.len() && raw[i + 1] == b'\n' {
                    lines_out.push(ref_collapse(&current_line));
                    current_line.clear();
                    i += 2;
                } else if raw[i] == b'\n' {
                    lines_out.push(ref_collapse(&current_line));
                    current_line.clear();
                    i += 1;
                } else {
                    current_line.push(raw[i]);
                    i += 1;
                }
            }
            if !current_line.is_empty() || raw.ends_with(b"\n") {
                lines_out.push(ref_collapse(&current_line));
            }
            lines_out.join("\n")
        }

        let cases: &[&[u8]] = &[
            b"",
            b"\n",
            b"\r\n",
            b"\n\r\n\n",
            b"plain ascii\nsecond line\n",
            b"plain ascii no newline",
            "UTF-8 café 🚀\nsegunda linha".as_bytes(),
            b"one\ntwo\r\nthree\nfour",
            b"a\r\r\nb\r",
            b"\r\r",
            b"step 1\rstep 2\rstep 3\nprog 10%\rprog 90%\r\npartial 1\rpartial 2",
            b"line1\n\r\r\r",
            b"\x1b[32mgreen\x1b[0m\n\x1b[31m\n\x1b[1mbold tail\x1b[0m",
            b"visible\n\x1b[32m\x1b[0m",
            b"\x1b[32m\x1b[0m",
            b"plain\n\x1b[33mcolored\x1b[0m\nplain again\n",
            b"caf\xe9\r\n\x80100\n\x93quoted\x94",
            b"\x1b[33mConfigura\xe7\xe3o: a\xe7\xe3o & caf\xe9 \x80\x1b[0m\r\n",
            b"col1\tcol2\nwith\x07bell\x7fdel\n",
            b"utf8-c1: \xc2\x9b32mnot-csi\n",
        ];

        for case in cases {
            assert_eq!(
                clean_output(case),
                reference_clean_output(case),
                "mismatch for input: {case:?}"
            );
        }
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
}
