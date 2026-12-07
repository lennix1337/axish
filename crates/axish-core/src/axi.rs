use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

static RUN_SEQ: AtomicU64 = AtomicU64::new(1);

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

    // Normaliza \r\n -> \n preservando \r isolado para colapso de linha por segmento.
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

fn collapse_cr_and_strip(line: &[u8]) -> String {
    if !line.contains(&b'\r') {
        let stripped = strip_ansi_escapes::strip(line);
        return String::from_utf8_lossy(&stripped).into_owned();
    }
    // Em barras de progresso, o segmento final após o último '\r' com texto útil vence.
    let mut chosen = String::new();
    for seg in line.split(|&b| b == b'\r') {
        let stripped = strip_ansi_escapes::strip(seg);
        let text = String::from_utf8_lossy(&stripped);
        if !text.is_empty() {
            chosen = text.into_owned();
        }
    }
    chosen
}

/// Aplica truncamento determinístico e grava spill log quando exceder o orçamento.
pub fn format_axi_output(raw: &[u8], policy: &AxiPolicy) -> io::Result<AxiFormatted> {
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

    fs::create_dir_all(&policy.log_dir)?;
    let run_id = next_run_id();
    let log_path = policy.log_dir.join(format!("{run_id}.log"));
    fs::write(&log_path, cleaned.as_bytes())?;

    let mut out = String::new();
    if lines.len() > policy.head_lines + policy.tail_lines {
        let head = &lines[..policy.head_lines];
        let tail = &lines[lines.len() - policy.tail_lines..];
        let omitted = lines.len() - head.len() - tail.len();

        out.push_str(&head.join("\n"));
        out.push_str(&format!(
            "\n\n[AXI: truncated {omitted} lines ({raw_bytes} bytes total) -> full output: axish log {run_id} --lines {}..{}]\n\n",
            policy.head_lines + 1,
            lines.len() - policy.tail_lines
        ));
        out.push_str(&tail.join("\n"));
        if cleaned.ends_with('\n') {
            out.push('\n');
        }
    } else {
        // Caso poucas linhas muito longas (ex: JSON minificado)
        let mut byte_end = policy.max_bytes.min(cleaned.len());
        while byte_end > 0 && !cleaned.is_char_boundary(byte_end) {
            byte_end -= 1;
        }
        out.push_str(&cleaned[..byte_end]);
        out.push_str(&format!(
            "\n[AXI: truncated long output ({raw_bytes} bytes total) -> inspect: axish log {run_id} --lines 1..{}]\n",
            lines.len().max(1)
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

pub fn read_log_range(
    log_dir: &Path,
    run_id: &str,
    start: usize,
    end: usize,
) -> io::Result<String> {
    if !is_valid_run_id(run_id) {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            format!("invalid run_id: {run_id}"),
        ));
    }

    let path = log_dir.join(format!("{run_id}.log"));
    let content = fs::read_to_string(path)?;
    let lines: Vec<&str> = content.lines().collect();

    let s = start.saturating_sub(1).min(lines.len());
    let e = end.min(lines.len());
    if e <= s {
        return Ok(String::new());
    }

    let mut out = String::new();
    for (idx, line) in lines[s..e].iter().enumerate() {
        out.push_str(&format!("{}: {}\n", s + idx + 1, line));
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
        let res = format_axi_output(raw.as_bytes(), &policy).unwrap();
        assert!(res.truncated);
        let run_id = res.run_id.expect("run_id present");
        assert!(res.text.contains("truncated 14 lines"));
        assert!(res.text.contains("line 1\nline 2\nline 3"));
        assert!(res.text.contains("line 18\nline 19\nline 20"));

        let slice = read_log_range(&dir, &run_id, 4, 6).unwrap();
        assert_eq!(slice, "4: line 4\n5: line 5\n6: line 6\n");
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn read_log_range_rejects_path_traversal() {
        let dir = std::env::temp_dir();
        let err = read_log_range(&dir, "../secret", 1, 10).unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::InvalidInput);
    }
}
