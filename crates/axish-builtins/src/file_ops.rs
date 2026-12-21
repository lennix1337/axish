use std::fmt::Write as _;
use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use ignore::WalkBuilder;

use crate::fs::{err_with_lock_hint, resolve_path};

static WRITE_SEQ: AtomicU64 = AtomicU64::new(1);

const BINARY_SNIFF_LEN: usize = 8192;
const DIFF_CONTEXT_LINES: usize = 3;
const FUZZY_MIN_SIMILARITY: f64 = 0.40;
const FUZZY_MAX_SCAN_LINES: usize = 10_000;
const LEVENSHTEIN_MAX_CHARS: usize = 2_000;

#[derive(Debug, Clone, Default)]
pub struct ReadFileOptions {
    pub offset: Option<usize>,
    pub limit: Option<usize>,
    pub head: Option<usize>,
    pub tail: Option<usize>,
}

#[derive(Debug, Clone, Default)]
pub struct WriteFileOptions {
    pub content: String,
    pub append: bool,
    pub create_dirs: bool,
}

#[derive(Debug, Clone)]
pub struct EditFileOptions {
    pub old_text: String,
    pub new_text: String,
    pub expected_replacements: usize,
    pub dry_run: bool,
}

#[derive(Debug, Clone)]
pub struct ListDirOptions {
    pub depth: usize,
    pub respect_gitignore: bool,
    pub include_hidden: bool,
}

impl Default for ListDirOptions {
    fn default() -> Self {
        Self {
            depth: 1,
            respect_gitignore: true,
            include_hidden: false,
        }
    }
}

/// Resolves a tool target path relative to `cwd`.
pub fn resolve_target_path(cwd: &Path, raw: &str) -> PathBuf {
    resolve_path(cwd, raw)
}

/// Atomically writes `data` to `path` via a sibling temp file and rename.
pub fn atomic_write_bytes(path: &Path, data: &[u8]) -> io::Result<()> {
    let seq = WRITE_SEQ.fetch_add(1, Ordering::Relaxed);
    let file_name = path.file_name().and_then(|n| n.to_str()).unwrap_or("file");
    let tmp = path.with_file_name(format!(
        ".{file_name}.axish.tmp.{}.{seq}",
        std::process::id()
    ));
    fs::write(&tmp, data)?;
    if let Err(err) = fs::rename(&tmp, path) {
        let _ = fs::remove_file(&tmp);
        return Err(err);
    }
    Ok(())
}

/// Detects binary files by sniffing up to the first 8 KiB for NUL bytes or a high ratio of
/// non-printable control bytes in non-UTF-8 content.
pub fn is_binary_content(bytes: &[u8]) -> bool {
    let sample = &bytes[..bytes.len().min(BINARY_SNIFF_LEN)];
    if sample.is_empty() {
        return false;
    }
    if sample.contains(&0) {
        return true;
    }
    if std::str::from_utf8(sample).is_ok() {
        return false;
    }
    let suspicious = sample
        .iter()
        .filter(|&&b| b < 0x08 || (b > 0x0D && b < 0x20 && b != 0x1B))
        .count();
    suspicious * 10 > sample.len() * 3
}

/// Reads a text file with 1-based line numbering and `offset`/`limit`, `head`, or `tail` slicing.
pub fn read_file(path: &Path, opts: &ReadFileOptions) -> Result<String, String> {
    if opts.head.is_some() && opts.tail.is_some() {
        return Err("read_file: cannot specify both 'head' and 'tail'\n".to_string());
    }
    if (opts.head.is_some() || opts.tail.is_some())
        && (opts.offset.is_some() || opts.limit.is_some())
    {
        return Err(
            "read_file: 'head'/'tail' cannot be combined with 'offset'/'limit'\n".to_string(),
        );
    }
    if opts.offset == Some(0) {
        return Err("read_file: 'offset' is 1-based and must be >= 1\n".to_string());
    }

    let bytes = fs::read(path).map_err(|e| err_with_lock_hint("read_file", path, &e))?;
    if is_binary_content(&bytes) {
        return Err(format!(
            "[AXI: binary_file] {} appears to be a binary file ({} bytes)\n",
            path.display(),
            bytes.len()
        ));
    }

    let text = String::from_utf8_lossy(&bytes);
    let lines: Vec<&str> = text.lines().collect();
    let total = lines.len();
    if total == 0 {
        return Ok("(empty file)\n".to_string());
    }

    let (start_idx, end_idx) = if let Some(h) = opts.head {
        (0, h.min(total))
    } else if let Some(t) = opts.tail {
        (total.saturating_sub(t), total)
    } else {
        let start_line = opts.offset.unwrap_or(1);
        let start_idx = (start_line - 1).min(total);
        let end_idx = match opts.limit {
            Some(lim) => start_idx.saturating_add(lim).min(total),
            None => total,
        };
        (start_idx, end_idx)
    };

    if start_idx >= total && opts.tail.is_none() {
        return Ok(format!(
            "(offset {} exceeds file length of {total} lines)\n",
            opts.offset.unwrap_or(1)
        ));
    }
    if start_idx == end_idx {
        return Ok(format!("(0 lines selected; file has {total} lines)\n"));
    }

    let mut out = String::new();
    for (idx, line) in lines[start_idx..end_idx].iter().enumerate() {
        let line_no = start_idx + idx + 1;
        let _ = writeln!(out, "{line_no}: {line}");
    }
    if start_idx > 0 || end_idx < total {
        let _ = writeln!(
            out,
            "[showing lines {}-{end_idx} of {total}]",
            start_idx + 1
        );
    }
    Ok(out)
}

/// Writes or appends to a file atomically, optionally creating missing parent directories.
pub fn write_file(path: &Path, opts: &WriteFileOptions) -> Result<String, String> {
    if opts.create_dirs {
        if let Some(parent) = path.parent() {
            if !parent.as_os_str().is_empty() {
                fs::create_dir_all(parent)
                    .map_err(|e| err_with_lock_hint("write_file", parent, &e))?;
            }
        }
    }

    if opts.append {
        let mut combined = match fs::read(path) {
            Ok(existing) => existing,
            Err(e) if e.kind() == io::ErrorKind::NotFound => Vec::new(),
            Err(e) => return Err(err_with_lock_hint("write_file", path, &e)),
        };
        combined.extend_from_slice(opts.content.as_bytes());
        atomic_write_bytes(path, &combined)
            .map_err(|e| err_with_lock_hint("write_file", path, &e))?;
    } else {
        atomic_write_bytes(path, opts.content.as_bytes())
            .map_err(|e| err_with_lock_hint("write_file", path, &e))?;
    }

    let mode = if opts.append { "append" } else { "overwrite" };
    let bytes_written = opts.content.len();
    let lines_written = opts.content.lines().count();
    Ok(format!(
        "Wrote {bytes_written} bytes ({lines_written} lines) to {} (mode: {mode})\n",
        path.display()
    ))
}

/// Applies an exact search-and-replace edit with CRLF/LF preservation, `expected_replacements`
/// validation, `dry_run` unified diff preview, and fuzzy mismatch hints on failure.
pub fn edit_file(path: &Path, opts: &EditFileOptions) -> Result<String, String> {
    if opts.old_text.is_empty() {
        return Err("edit_file: old_text must not be empty\n".to_string());
    }
    if opts.expected_replacements == 0 {
        return Err("edit_file: expected_replacements must be >= 1\n".to_string());
    }

    let bytes = fs::read(path).map_err(|e| err_with_lock_hint("edit_file", path, &e))?;
    if is_binary_content(&bytes) {
        return Err(format!(
            "[AXI: binary_file] {} appears to be a binary file ({} bytes)\n",
            path.display(),
            bytes.len()
        ));
    }

    let original = String::from_utf8(bytes)
        .map_err(|_| format!("edit_file: {}: file is not valid UTF-8\n", path.display()))?;

    let crlf_count = original.matches("\r\n").count();
    let lf_total = original.matches('\n').count();
    let lf_only_count = lf_total.saturating_sub(crlf_count);
    let uses_crlf = crlf_count > 0 && crlf_count >= lf_only_count;

    let norm_original = original.replace("\r\n", "\n");
    let norm_old = opts.old_text.replace("\r\n", "\n");
    let norm_new = opts.new_text.replace("\r\n", "\n");

    let matches: Vec<(usize, &str)> = norm_original.match_indices(&norm_old).collect();
    let count = matches.len();

    if count == 0 {
        let hint = build_fuzzy_mismatch_hint(&norm_original, &norm_old);
        return Err(format!(
            "edit_file: {}: old_text not found (expected {}, found 0)\n{hint}",
            path.display(),
            opts.expected_replacements
        ));
    }

    if count != opts.expected_replacements {
        let line_nums: Vec<String> = matches
            .iter()
            .map(|(pos, _)| (norm_original[..*pos].matches('\n').count() + 1).to_string())
            .collect();
        return Err(format!(
            "edit_file: {}: expected {} replacement(s), but found {} occurrence(s) at lines: {}\n",
            path.display(),
            opts.expected_replacements,
            count,
            line_nums.join(", ")
        ));
    }

    let norm_updated = norm_original.replace(&norm_old, &norm_new);
    let display_name = path.file_name().and_then(|n| n.to_str()).unwrap_or("file");
    let diff = generate_unified_diff(display_name, &norm_original, &norm_updated);

    if opts.dry_run {
        return Ok(format!(
            "[dry_run] Would apply {count} replacement(s) in {}\n{diff}",
            path.display()
        ));
    }

    let final_text = if uses_crlf {
        norm_updated.replace('\n', "\r\n")
    } else {
        norm_updated
    };
    atomic_write_bytes(path, final_text.as_bytes())
        .map_err(|e| err_with_lock_hint("edit_file", path, &e))?;

    Ok(format!(
        "Applied {count} replacement(s) in {}\n{diff}",
        path.display()
    ))
}

/// Lists sorted directory entries with file type, byte size, optional recursion depth, and
/// `.gitignore` filtering.
pub fn list_directory(path: &Path, opts: &ListDirOptions) -> Result<String, String> {
    if opts.depth == 0 {
        return Err("list_directory: depth must be >= 1\n".to_string());
    }
    let meta = fs::metadata(path).map_err(|e| err_with_lock_hint("list_directory", path, &e))?;
    if !meta.is_dir() {
        return Err(format!(
            "list_directory: {}: not a directory\n",
            path.display()
        ));
    }

    let mut wb = WalkBuilder::new(path);
    wb.max_depth(Some(opts.depth))
        .hidden(!opts.include_hidden)
        .git_ignore(opts.respect_gitignore)
        .ignore(opts.respect_gitignore)
        .git_global(opts.respect_gitignore)
        .git_exclude(opts.respect_gitignore)
        .require_git(false);

    struct DirEntryRow {
        rel_sort: String,
        display_name: String,
        kind: &'static str,
        size: Option<u64>,
    }

    let mut rows = Vec::new();
    for entry in wb.build().flatten() {
        if entry.depth() == 0 {
            continue;
        }
        let rel = entry.path().strip_prefix(path).unwrap_or(entry.path());
        let rel_norm = rel.to_string_lossy().replace('\\', "/");
        let ft = entry.file_type();
        let (kind, size, display_name) = if ft.is_some_and(|t| t.is_symlink()) {
            ("LINK", None, rel_norm.clone())
        } else if ft.is_some_and(|t| t.is_dir()) {
            ("DIR", None, format!("{rel_norm}/"))
        } else if ft.is_some_and(|t| t.is_file()) {
            let sz = entry.metadata().ok().map(|m| m.len()).unwrap_or(0);
            ("FILE", Some(sz), rel_norm.clone())
        } else {
            ("OTHER", None, rel_norm.clone())
        };
        rows.push(DirEntryRow {
            rel_sort: rel_norm,
            display_name,
            kind,
            size,
        });
    }

    if rows.is_empty() {
        return Ok("(empty directory)\n".to_string());
    }

    rows.sort_by(|a, b| a.rel_sort.cmp(&b.rel_sort));

    let mut out = String::new();
    for row in rows {
        match row.size {
            Some(sz) => {
                let _ = writeln!(out, "{:<4}  {:>10}  {}", row.kind, sz, row.display_name);
            }
            None => {
                let _ = writeln!(out, "{:<4}  {:>10}  {}", row.kind, "-", row.display_name);
            }
        }
    }
    Ok(out)
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum DiffOp<'a> {
    Equal(&'a str),
    Delete(&'a str),
    Insert(&'a str),
}

/// Computes a concise unified diff between two LF-normalized strings.
fn generate_unified_diff(label: &str, before: &str, after: &str) -> String {
    if before == after {
        return "(no changes)\n".to_string();
    }
    let old_lines: Vec<&str> = before.lines().collect();
    let new_lines: Vec<&str> = after.lines().collect();
    let ops = diff_lines(&old_lines, &new_lines);
    format_unified_hunks(&format!("a/{label}"), &format!("b/{label}"), &ops, 1, 1)
}

/// Line-level diff using common prefix/suffix trimming plus Myers/DP LCS for the changed core.
fn diff_lines<'a>(old: &[&'a str], new: &[&'a str]) -> Vec<DiffOp<'a>> {
    let mut prefix = 0;
    while prefix < old.len() && prefix < new.len() && old[prefix] == new[prefix] {
        prefix += 1;
    }
    let mut suffix = 0;
    while suffix < (old.len() - prefix)
        && suffix < (new.len() - prefix)
        && old[old.len() - 1 - suffix] == new[new.len() - 1 - suffix]
    {
        suffix += 1;
    }

    let mut ops = Vec::with_capacity(old.len() + new.len());
    for line in &old[..prefix] {
        ops.push(DiffOp::Equal(line));
    }

    let mid_old = &old[prefix..old.len() - suffix];
    let mid_new = &new[prefix..new.len() - suffix];

    if mid_old.len().saturating_mul(mid_new.len()) <= 250_000 {
        let m = mid_old.len();
        let n = mid_new.len();
        let mut dp = vec![0u32; (m + 1) * (n + 1)];
        let stride = n + 1;
        for i in (0..m).rev() {
            for j in (0..n).rev() {
                dp[i * stride + j] = if mid_old[i] == mid_new[j] {
                    dp[(i + 1) * stride + (j + 1)] + 1
                } else {
                    dp[(i + 1) * stride + j].max(dp[i * stride + (j + 1)])
                };
            }
        }
        let (mut i, mut j) = (0, 0);
        while i < m && j < n {
            if mid_old[i] == mid_new[j] {
                ops.push(DiffOp::Equal(mid_old[i]));
                i += 1;
                j += 1;
            } else if dp[(i + 1) * stride + j] >= dp[i * stride + (j + 1)] {
                ops.push(DiffOp::Delete(mid_old[i]));
                i += 1;
            } else {
                ops.push(DiffOp::Insert(mid_new[j]));
                j += 1;
            }
        }
        while i < m {
            ops.push(DiffOp::Delete(mid_old[i]));
            i += 1;
        }
        while j < n {
            ops.push(DiffOp::Insert(mid_new[j]));
            j += 1;
        }
    } else {
        for line in mid_old {
            ops.push(DiffOp::Delete(line));
        }
        for line in mid_new {
            ops.push(DiffOp::Insert(line));
        }
    }

    for line in &old[old.len() - suffix..] {
        ops.push(DiffOp::Equal(line));
    }
    ops
}

fn format_unified_hunks(
    old_label: &str,
    new_label: &str,
    ops: &[DiffOp<'_>],
    base_old_line: usize,
    base_new_line: usize,
) -> String {
    let mut changed_indices = Vec::new();
    for (idx, op) in ops.iter().enumerate() {
        if !matches!(op, DiffOp::Equal(_)) {
            changed_indices.push(idx);
        }
    }
    if changed_indices.is_empty() {
        return "(no changes)\n".to_string();
    }

    // Group changed op indices into hunks with DIFF_CONTEXT_LINES of surrounding context.
    let mut hunks: Vec<(usize, usize)> = Vec::new();
    for idx in changed_indices {
        let start = idx.saturating_sub(DIFF_CONTEXT_LINES);
        let end = (idx + DIFF_CONTEXT_LINES + 1).min(ops.len());
        if let Some(last) = hunks.last_mut() {
            if start <= last.1 {
                last.1 = last.1.max(end);
                continue;
            }
        }
        hunks.push((start, end));
    }

    let mut out = String::new();
    let _ = writeln!(out, "--- {old_label}");
    let _ = writeln!(out, "+++ {new_label}");

    // Track 1-based line numbers across ops.
    let mut old_line_at = Vec::with_capacity(ops.len() + 1);
    let mut new_line_at = Vec::with_capacity(ops.len() + 1);
    let (mut ol, mut nl) = (base_old_line, base_new_line);
    for op in ops {
        old_line_at.push(ol);
        new_line_at.push(nl);
        match op {
            DiffOp::Equal(_) => {
                ol += 1;
                nl += 1;
            }
            DiffOp::Delete(_) => ol += 1,
            DiffOp::Insert(_) => nl += 1,
        }
    }
    old_line_at.push(ol);
    new_line_at.push(nl);

    for (h_start, h_end) in hunks {
        let old_start = old_line_at[h_start];
        let new_start = new_line_at[h_start];
        let old_count = old_line_at[h_end] - old_start;
        let new_count = new_line_at[h_end] - new_start;
        let _ = writeln!(
            out,
            "@@ -{old_start},{old_count} +{new_start},{new_count} @@"
        );
        for op in &ops[h_start..h_end] {
            match op {
                DiffOp::Equal(line) => {
                    let _ = writeln!(out, " {line}");
                }
                DiffOp::Delete(line) => {
                    let _ = writeln!(out, "-{line}");
                }
                DiffOp::Insert(line) => {
                    let _ = writeln!(out, "+{line}");
                }
            }
        }
    }

    out
}

/// Finds the closest matching window in `content` for `old_text` and formats a concise hint diff.
fn build_fuzzy_mismatch_hint(content: &str, old_text: &str) -> String {
    let orig_lines: Vec<&str> = content.lines().collect();
    let old_lines: Vec<&str> = old_text.lines().collect();
    if orig_lines.is_empty() || old_lines.is_empty() {
        return String::new();
    }

    let win_len = old_lines.len().min(orig_lines.len());
    let scan_limit = orig_lines.len().min(FUZZY_MAX_SCAN_LINES);
    let max_start = scan_limit.saturating_sub(win_len);

    let mut best_score = 0.0f64;
    let mut best_range = (0usize, win_len);

    for start in 0..=max_start {
        let end = start + win_len;
        let candidate = orig_lines[start..end].join("\n");
        let score = similarity_ratio(old_text, &candidate);
        if score > best_score {
            best_score = score;
            best_range = (start, end);
        }
    }

    if best_score < FUZZY_MIN_SIMILARITY {
        return String::new();
    }

    let (start, end) = best_range;
    let candidate_lines = &orig_lines[start..end];
    let ops = diff_lines(&old_lines, candidate_lines);
    let pct = (best_score * 100.0).round() as usize;
    let diff = format_unified_hunks(
        "expected (old_text)",
        &format!("actual (lines {}-{end})", start + 1),
        &ops,
        1,
        start + 1,
    );
    format!(
        "Closest match ({pct}% similar) at lines {}-{end}:\n{diff}",
        start + 1
    )
}

fn similarity_ratio(a: &str, b: &str) -> f64 {
    if a == b {
        return 1.0;
    }
    let a_chars: Vec<char> = a.chars().collect();
    let b_chars: Vec<char> = b.chars().collect();
    let max_len = a_chars.len().max(b_chars.len());
    if max_len == 0 {
        return 1.0;
    }
    if a_chars.len() <= LEVENSHTEIN_MAX_CHARS && b_chars.len() <= LEVENSHTEIN_MAX_CHARS {
        let dist = levenshtein(&a_chars, &b_chars);
        return 1.0 - (dist as f64 / max_len as f64);
    }
    // Fallback for very large blocks: trimmed-line overlap ratio.
    let a_lines: Vec<&str> = a.lines().map(str::trim).collect();
    let b_lines: Vec<&str> = b.lines().map(str::trim).collect();
    let total = a_lines.len().max(b_lines.len()).max(1);
    let matched = a_lines
        .iter()
        .zip(b_lines.iter())
        .filter(|(x, y)| x == y)
        .count();
    matched as f64 / total as f64
}

fn levenshtein(a: &[char], b: &[char]) -> usize {
    let mut prev: Vec<usize> = (0..=b.len()).collect();
    let mut curr = vec![0usize; b.len() + 1];
    for (i, &ca) in a.iter().enumerate() {
        curr[0] = i + 1;
        for (j, &cb) in b.iter().enumerate() {
            let cost = usize::from(ca != cb);
            curr[j + 1] = (prev[j + 1] + 1).min(curr[j] + 1).min(prev[j] + cost);
        }
        std::mem::swap(&mut prev, &mut curr);
    }
    prev[b.len()]
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_test_dir(tag: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("axish-fileops-{tag}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn read_file_supports_offset_limit_head_tail_and_binary_detection() {
        let dir = temp_test_dir("read");
        let file = dir.join("sample.txt");
        fs::write(&file, "one\ntwo\nthree\nfour\nfive\n").unwrap();

        let slice = read_file(
            &file,
            &ReadFileOptions {
                offset: Some(2),
                limit: Some(2),
                ..Default::default()
            },
        )
        .unwrap();
        assert_eq!(slice, "2: two\n3: three\n[showing lines 2-3 of 5]\n");

        let head = read_file(
            &file,
            &ReadFileOptions {
                head: Some(2),
                ..Default::default()
            },
        )
        .unwrap();
        assert_eq!(head, "1: one\n2: two\n[showing lines 1-2 of 5]\n");

        let tail = read_file(
            &file,
            &ReadFileOptions {
                tail: Some(2),
                ..Default::default()
            },
        )
        .unwrap();
        assert_eq!(tail, "4: four\n5: five\n[showing lines 4-5 of 5]\n");

        let bin = dir.join("data.bin");
        fs::write(&bin, [0x89, b'P', b'N', b'G', 0x00, 0x01, 0x02]).unwrap();
        let err = read_file(&bin, &ReadFileOptions::default()).unwrap_err();
        assert!(err.contains("[AXI: binary_file]"), "{err}");

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn write_file_supports_overwrite_append_and_create_dirs_atomically() {
        let dir = temp_test_dir("write");
        let nested = dir.join("a").join("b").join("out.txt");

        // Without create_dirs, missing parent fails
        let err = write_file(
            &nested,
            &WriteFileOptions {
                content: "first\n".into(),
                append: false,
                create_dirs: false,
            },
        )
        .unwrap_err();
        assert!(err.contains("write_file:"), "{err}");

        // With create_dirs, parent is created and file is written atomically
        let ok = write_file(
            &nested,
            &WriteFileOptions {
                content: "first\n".into(),
                append: false,
                create_dirs: true,
            },
        )
        .unwrap();
        assert!(ok.contains("mode: overwrite"), "{ok}");

        // Append adds content atomically without leaving temp files
        let ok2 = write_file(
            &nested,
            &WriteFileOptions {
                content: "second\n".into(),
                append: true,
                create_dirs: false,
            },
        )
        .unwrap();
        assert!(ok2.contains("mode: append"), "{ok2}");
        assert_eq!(fs::read_to_string(&nested).unwrap(), "first\nsecond\n");

        let entries: Vec<String> = fs::read_dir(nested.parent().unwrap())
            .unwrap()
            .flatten()
            .map(|e| e.file_name().to_string_lossy().into_owned())
            .collect();
        assert_eq!(entries, vec!["out.txt".to_string()]);

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn edit_file_preserves_crlf_and_lf_supports_dry_run_and_fuzzy_mismatch() {
        let dir = temp_test_dir("edit");
        let crlf_file = dir.join("win.txt");
        fs::write(&crlf_file, "alpha\r\nbeta\r\ngamma\r\n").unwrap();

        // dry_run does not mutate file
        let preview = edit_file(
            &crlf_file,
            &EditFileOptions {
                old_text: "beta".into(),
                new_text: "BETA".into(),
                expected_replacements: 1,
                dry_run: true,
            },
        )
        .unwrap();
        assert!(preview.contains("[dry_run]"), "{preview}");
        assert!(preview.contains("-beta"), "{preview}");
        assert!(preview.contains("+BETA"), "{preview}");
        assert_eq!(fs::read(&crlf_file).unwrap(), b"alpha\r\nbeta\r\ngamma\r\n");

        // Actual edit preserves CRLF even when old_text/new_text use LF
        let applied = edit_file(
            &crlf_file,
            &EditFileOptions {
                old_text: "alpha\nbeta".into(),
                new_text: "ALPHA\nBETA".into(),
                expected_replacements: 1,
                dry_run: false,
            },
        )
        .unwrap();
        assert!(applied.contains("Applied 1 replacement(s)"), "{applied}");
        assert_eq!(fs::read(&crlf_file).unwrap(), b"ALPHA\r\nBETA\r\ngamma\r\n");

        // LF file stays LF
        let lf_file = dir.join("unix.txt");
        fs::write(&lf_file, "line1\nline2\nline3\n").unwrap();
        edit_file(
            &lf_file,
            &EditFileOptions {
                old_text: "line2".into(),
                new_text: "LINE2".into(),
                expected_replacements: 1,
                dry_run: false,
            },
        )
        .unwrap();
        assert_eq!(fs::read(&lf_file).unwrap(), b"line1\nLINE2\nline3\n");

        // Mismatch returns fuzzy diff hint
        let err = edit_file(
            &lf_file,
            &EditFileOptions {
                old_text: "line1\nline_typo\nline3".into(),
                new_text: "x".into(),
                expected_replacements: 1,
                dry_run: false,
            },
        )
        .unwrap_err();
        assert!(err.contains("old_text not found"), "{err}");
        assert!(err.contains("Closest match"), "{err}");
        assert!(err.contains("-line_typo"), "{err}");
        assert!(err.contains("+LINE2"), "{err}");

        // Multiple occurrences rejected when expected_replacements=1
        let dup_file = dir.join("dup.txt");
        fs::write(&dup_file, "foo\nbar\nfoo\n").unwrap();
        let err = edit_file(
            &dup_file,
            &EditFileOptions {
                old_text: "foo".into(),
                new_text: "baz".into(),
                expected_replacements: 1,
                dry_run: false,
            },
        )
        .unwrap_err();
        assert!(
            err.contains("expected 1 replacement(s), but found 2"),
            "{err}"
        );
        assert!(err.contains("1, 3"), "{err}");

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn list_directory_sorts_entries_and_honors_depth_and_gitignore() {
        let dir = temp_test_dir("list");
        fs::write(dir.join(".gitignore"), "ignored.log\n").unwrap();
        fs::write(dir.join("ignored.log"), "secret").unwrap();
        fs::write(dir.join("b.txt"), "hello").unwrap();
        fs::write(dir.join("a.txt"), "hi").unwrap();
        fs::create_dir_all(dir.join("sub").join("deep")).unwrap();
        fs::write(dir.join("sub").join("inner.rs"), "fn main() {}").unwrap();
        fs::write(dir.join("sub").join("deep").join("leaf.txt"), "leaf").unwrap();

        let d1 = list_directory(&dir, &ListDirOptions::default()).unwrap();
        let lines: Vec<&str> = d1.lines().collect();
        assert_eq!(lines.len(), 3, "{d1}");
        assert!(
            lines[0].contains("FILE") && lines[0].ends_with("a.txt"),
            "{d1}"
        );
        assert!(
            lines[1].contains("FILE") && lines[1].ends_with("b.txt"),
            "{d1}"
        );
        assert!(
            lines[2].contains("DIR") && lines[2].ends_with("sub/"),
            "{d1}"
        );
        assert!(!d1.contains("ignored.log"), "{d1}");
        assert!(!d1.contains("inner.rs"), "{d1}");

        let d2 = list_directory(
            &dir,
            &ListDirOptions {
                depth: 2,
                respect_gitignore: false,
                include_hidden: false,
            },
        )
        .unwrap();
        assert!(d2.contains("ignored.log"), "{d2}");
        assert!(d2.contains("sub/inner.rs"), "{d2}");
        assert!(!d2.contains("leaf.txt"), "{d2}");

        let _ = fs::remove_dir_all(&dir);
    }
}
