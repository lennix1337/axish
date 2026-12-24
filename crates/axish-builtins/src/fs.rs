use std::collections::{BTreeMap, VecDeque};
use std::fs::{self, File};
use std::io::{self, BufRead, BufReader, Cursor, Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{mpsc, Arc};

use axish_win32::lock::describe_file_locks;
use axish_win32::runner::resolve_program;
use axish_win32::time::modified;
use ignore::{WalkBuilder, WalkState};

use crate::{msys_to_windows, write_all_checked, BuiltinOutcome, StreamBuiltinOutcome};

const STREAM_CHUNK_SIZE: usize = 64 * 1024;

fn resolve_path(cwd: &Path, raw: &str) -> PathBuf {
    let normalized = msys_to_windows(raw).replace('/', "\\");
    let p = Path::new(&normalized);
    if p.is_absolute() {
        p.to_path_buf()
    } else {
        cwd.join(p)
    }
}

fn handled(code: i32, stdout: Vec<u8>, stderr: Vec<u8>) -> BuiltinOutcome {
    BuiltinOutcome::Handled {
        exit_code: code,
        stdout,
        stderr,
        route: "builtin",
    }
}

fn stream_handled(code: i32) -> StreamBuiltinOutcome {
    StreamBuiltinOutcome::Handled {
        exit_code: code,
        route: "builtin",
    }
}

fn emit_outcome(
    outcome: BuiltinOutcome,
    stdout: &mut dyn Write,
    stderr: &mut dyn Write,
) -> StreamBuiltinOutcome {
    match outcome {
        BuiltinOutcome::Handled {
            exit_code,
            stdout: out,
            stderr: err,
            route,
        } => {
            let _ = write_all_checked(stdout, &out);
            if !err.is_empty() {
                let _ = stderr.write_all(&err);
            }
            StreamBuiltinOutcome::Handled { exit_code, route }
        }
        BuiltinOutcome::Fallback => StreamBuiltinOutcome::Fallback,
    }
}

fn err_with_lock_hint(op: &str, path: &Path, err: &std::io::Error) -> String {
    if err.raw_os_error() == Some(32) {
        if let Some(locks) = describe_file_locks(path) {
            return format!("{op}: {}: {err} [locked by: {locks}]\n", path.display());
        }
    }
    format!("{op}: {}: {err}\n", path.display())
}

pub fn run_fs_builtin(
    cmd: &str,
    args: &[String],
    cwd: &Path,
    env: &BTreeMap<String, String>,
    stdin: &[u8],
) -> BuiltinOutcome {
    match cmd {
        "head" => return cmd_head(args, cwd, stdin),
        "tail" => return cmd_tail(args, cwd, stdin),
        "wc" => return cmd_wc(args, cwd, stdin),
        _ => {}
    }
    let mut cursor = Cursor::new(stdin);
    let mut out = Vec::new();
    let mut err = Vec::new();
    let never_stop = || false;
    match run_fs_builtin_stream(
        cmd,
        args,
        cwd,
        env,
        Some(&mut cursor),
        &mut out,
        &mut err,
        &never_stop,
    ) {
        StreamBuiltinOutcome::Handled { exit_code, route } => BuiltinOutcome::Handled {
            exit_code,
            stdout: out,
            stderr: err,
            route,
        },
        StreamBuiltinOutcome::Fallback => BuiltinOutcome::Fallback,
    }
}

#[allow(clippy::too_many_arguments)]
pub fn run_fs_builtin_stream(
    cmd: &str,
    args: &[String],
    cwd: &Path,
    env: &BTreeMap<String, String>,
    stdin: Option<&mut dyn Read>,
    stdout: &mut dyn Write,
    stderr: &mut dyn Write,
    stop: &(dyn Fn() -> bool + Sync),
) -> StreamBuiltinOutcome {
    match cmd {
        "true" => stream_handled(0),
        "false" => stream_handled(1),
        "pwd" => {
            let _ = write_all_checked(stdout, format!("{}\n", cwd.display()).as_bytes());
            stream_handled(0)
        }
        "echo" => emit_outcome(cmd_echo(args), stdout, stderr),
        "env" => {
            if !args.is_empty() {
                return StreamBuiltinOutcome::Fallback;
            }
            for (k, v) in env {
                if stop() || !write_all_checked(stdout, format!("{k}={v}\n").as_bytes()) {
                    break;
                }
            }
            stream_handled(0)
        }
        "which" | "where" => emit_outcome(cmd_which(args, cwd, env), stdout, stderr),
        "cat" => cmd_cat_stream(args, cwd, stdin, stdout, stderr, stop),
        "head" => cmd_head_stream(args, cwd, stdin, stdout, stderr, stop),
        "tail" => cmd_tail_stream(args, cwd, stdin, stdout, stderr, stop),
        "wc" => cmd_wc_stream(args, cwd, stdin, stdout, stderr, stop),
        "ls" | "dir" => cmd_ls_stream(args, cwd, stdout, stderr, stop),
        "fd" => cmd_fd_stream(args, cwd, stdout, stderr, stop),
        "stat" => emit_outcome(cmd_stat(args, cwd), stdout, stderr),
        "mkdir" => emit_outcome(cmd_mkdir(args, cwd), stdout, stderr),
        "touch" => emit_outcome(cmd_touch(args, cwd), stdout, stderr),
        "rm" => emit_outcome(cmd_rm(args, cwd), stdout, stderr),
        "cp" => emit_outcome(cmd_cp(args, cwd), stdout, stderr),
        "mv" => emit_outcome(cmd_mv(args, cwd), stdout, stderr),
        _ => StreamBuiltinOutcome::Fallback,
    }
}

fn cmd_echo(args: &[String]) -> BuiltinOutcome {
    if matches!(
        args.first().map(String::as_str),
        Some("-e" | "-E" | "-ne" | "-en")
    ) {
        return BuiltinOutcome::Fallback;
    }
    let mut no_newline = false;
    let mut start = 0;
    if args.first().map(String::as_str) == Some("-n") {
        no_newline = true;
        start = 1;
    }
    let mut out = args[start..].join(" ").into_bytes();
    if !no_newline {
        out.push(b'\n');
    }
    handled(0, out, Vec::new())
}

fn cmd_which(args: &[String], cwd: &Path, env: &BTreeMap<String, String>) -> BuiltinOutcome {
    if args.is_empty() {
        return handled(1, Vec::new(), b"which: missing operand\n".to_vec());
    }
    let mut out = Vec::new();
    let mut err = Vec::new();
    let mut code = 0;
    for a in args {
        if a.starts_with('-') {
            return BuiltinOutcome::Fallback;
        }
        if let Some(p) = resolve_program(a, Some(cwd), Some(env)) {
            out.extend_from_slice(p.to_string_lossy().as_bytes());
            out.push(b'\n');
        } else {
            err.extend_from_slice(format!("which: {a}: not found\n").as_bytes());
            code = 1;
        }
    }
    handled(code, out, err)
}

const STREAM_BUF_SIZE: usize = 64 * 1024;

enum BufferedInputSource<'a> {
    Stdin(&'a [u8]),
    File { file: fs::File, path: PathBuf },
}

struct OpenedInput<'a> {
    name: String,
    source: BufferedInputSource<'a>,
}

fn open_inputs<'a>(
    files: &[String],
    cwd: &Path,
    stdin: &'a [u8],
    cmd: &str,
) -> (Vec<OpenedInput<'a>>, String) {
    if files.is_empty() || (files.len() == 1 && files[0] == "-") {
        return (
            vec![OpenedInput {
                name: "-".to_string(),
                source: BufferedInputSource::Stdin(stdin),
            }],
            String::new(),
        );
    }
    let mut items = Vec::new();
    let mut errs = String::new();
    for f in files {
        if f == "-" {
            items.push(OpenedInput {
                name: "-".to_string(),
                source: BufferedInputSource::Stdin(stdin),
            });
            continue;
        }
        let p = resolve_path(cwd, f);
        match fs::File::open(&p) {
            Ok(file) => items.push(OpenedInput {
                name: f.clone(),
                source: BufferedInputSource::File { file, path: p },
            }),
            Err(e) => errs.push_str(&err_with_lock_hint(cmd, &p, &e)),
        }
    }
    (items, errs)
}

fn head_slice(bytes: &[u8], n: usize, out: &mut Vec<u8>) {
    if n == 0 || bytes.is_empty() {
        return;
    }
    let mut lines_left = n;
    let mut take = bytes.len();
    for (i, &b) in bytes.iter().enumerate() {
        if b == b'\n' {
            lines_left -= 1;
            if lines_left == 0 {
                take = i + 1;
                break;
            }
        }
    }
    out.extend_from_slice(&bytes[..take]);
}

fn head_reader<R: Read>(
    reader: R,
    n: usize,
    out: &mut Vec<u8>,
    buf_size: usize,
) -> std::io::Result<()> {
    if n == 0 {
        return Ok(());
    }
    let mut reader = BufReader::with_capacity(buf_size, reader);
    let mut lines_left = n;
    while lines_left > 0 {
        let chunk = reader.fill_buf()?;
        if chunk.is_empty() {
            break;
        }
        let mut take = chunk.len();
        for (i, &b) in chunk.iter().enumerate() {
            if b == b'\n' {
                lines_left -= 1;
                if lines_left == 0 {
                    take = i + 1;
                    break;
                }
            }
        }
        out.extend_from_slice(&chunk[..take]);
        reader.consume(take);
    }
    Ok(())
}

fn cmd_head(args: &[String], cwd: &Path, stdin: &[u8]) -> BuiltinOutcome {
    let Some((n, files)) = parse_count_flag(args, 10) else {
        return BuiltinOutcome::Fallback;
    };
    let (items, mut errs) = open_inputs(&files, cwd, stdin, "head");
    let multi = items.len() > 1;
    let mut out = Vec::new();
    for (idx, item) in items.into_iter().enumerate() {
        if multi {
            if idx > 0 {
                out.push(b'\n');
            }
            let _ = writeln!(out, "==> {} <==", item.name);
        }
        match item.source {
            BufferedInputSource::Stdin(bytes) => head_slice(bytes, n, &mut out),
            BufferedInputSource::File { file, path } => {
                if let Err(e) = head_reader(file, n, &mut out, STREAM_BUF_SIZE) {
                    errs.push_str(&err_with_lock_hint("head", &path, &e));
                }
            }
        }
    }
    handled(if errs.is_empty() { 0 } else { 1 }, out, errs.into_bytes())
}

fn tail_slice(bytes: &[u8], n: usize, out: &mut Vec<u8>) {
    if n == 0 || bytes.is_empty() {
        return;
    }
    let scan_end = if bytes.last() == Some(&b'\n') {
        bytes.len() - 1
    } else {
        bytes.len()
    };
    let mut found = 0usize;
    let mut start = 0usize;
    for i in (0..scan_end).rev() {
        if bytes[i] == b'\n' {
            found += 1;
            if found == n {
                start = i + 1;
                break;
            }
        }
    }
    out.extend_from_slice(&bytes[start..]);
}

fn tail_non_seekable<R: Read>(
    mut reader: R,
    n: usize,
    out: &mut Vec<u8>,
    buf_size: usize,
) -> std::io::Result<()> {
    if n == 0 {
        return Ok(());
    }
    let mut ring: VecDeque<Vec<u8>> = VecDeque::with_capacity(n.min(1024));
    let mut current = Vec::new();
    let mut buf = vec![0u8; buf_size];
    loop {
        let read = reader.read(&mut buf)?;
        if read == 0 {
            break;
        }
        for part in buf[..read].split_inclusive(|&b| b == b'\n') {
            current.extend_from_slice(part);
            if part.last() == Some(&b'\n') {
                if ring.len() == n {
                    ring.pop_front();
                }
                ring.push_back(std::mem::take(&mut current));
            }
        }
    }
    if !current.is_empty() {
        if ring.len() == n {
            ring.pop_front();
        }
        ring.push_back(current);
    }
    for line in ring {
        out.extend_from_slice(&line);
    }
    Ok(())
}

fn tail_file(
    file: &mut fs::File,
    n: usize,
    out: &mut Vec<u8>,
    chunk_size: usize,
) -> std::io::Result<()> {
    if n == 0 {
        return Ok(());
    }
    let Ok(file_len) = file.seek(SeekFrom::End(0)) else {
        return tail_non_seekable(file, n, out, chunk_size);
    };
    if file_len == 0 {
        return Ok(());
    }

    let mut buf = vec![0u8; chunk_size];
    let mut pos = file_len;
    let mut found = 0usize;
    let mut start = 0u64;
    let mut is_last_chunk = true;

    'scan: while pos > 0 {
        let to_read = pos.min(chunk_size as u64) as usize;
        pos -= to_read as u64;
        file.seek(SeekFrom::Start(pos))?;
        file.read_exact(&mut buf[..to_read])?;

        let scan_end = if is_last_chunk && buf[to_read - 1] == b'\n' {
            to_read - 1
        } else {
            to_read
        };
        is_last_chunk = false;

        for i in (0..scan_end).rev() {
            if buf[i] == b'\n' {
                found += 1;
                if found == n {
                    start = pos + i as u64 + 1;
                    break 'scan;
                }
            }
        }
    }

    file.seek(SeekFrom::Start(start))?;
    loop {
        let read = file.read(&mut buf)?;
        if read == 0 {
            break;
        }
        out.extend_from_slice(&buf[..read]);
    }
    Ok(())
}

fn cmd_tail(args: &[String], cwd: &Path, stdin: &[u8]) -> BuiltinOutcome {
    let Some((n, files)) = parse_count_flag(args, 10) else {
        return BuiltinOutcome::Fallback;
    };
    let (items, mut errs) = open_inputs(&files, cwd, stdin, "tail");
    let multi = items.len() > 1;
    let mut out = Vec::new();
    for (idx, item) in items.into_iter().enumerate() {
        if multi {
            if idx > 0 {
                out.push(b'\n');
            }
            let _ = writeln!(out, "==> {} <==", item.name);
        }
        match item.source {
            BufferedInputSource::Stdin(bytes) => tail_slice(bytes, n, &mut out),
            BufferedInputSource::File { mut file, path } => {
                if let Err(e) = tail_file(&mut file, n, &mut out, STREAM_BUF_SIZE) {
                    errs.push_str(&err_with_lock_hint("tail", &path, &e));
                }
            }
        }
    }
    handled(if errs.is_empty() { 0 } else { 1 }, out, errs.into_bytes())
}

#[derive(Default)]
struct WordCounter {
    words: usize,
    in_word: bool,
    pending: [u8; 4],
    pending_len: usize,
}

impl WordCounter {
    fn feed(&mut self, mut chunk: &[u8]) {
        while self.pending_len > 0 && !chunk.is_empty() {
            let orig_pending = self.pending_len;
            let take = (4 - orig_pending).min(chunk.len());
            let mut tmp = [0u8; 4];
            tmp[..orig_pending].copy_from_slice(&self.pending[..orig_pending]);
            tmp[orig_pending..orig_pending + take].copy_from_slice(&chunk[..take]);
            let combined_len = orig_pending + take;

            match std::str::from_utf8(&tmp[..combined_len]) {
                Ok(valid) => {
                    self.process_str(valid);
                    self.pending_len = 0;
                    chunk = &chunk[take..];
                }
                Err(err) => {
                    let valid_up_to = err.valid_up_to();
                    if valid_up_to > 0 {
                        let valid = std::str::from_utf8(&tmp[..valid_up_to]).unwrap();
                        self.process_str(valid);
                        self.pending_len = 0;
                        chunk = &chunk[valid_up_to - orig_pending..];
                    } else if let Some(err_len) = err.error_len() {
                        self.push_non_whitespace();
                        if err_len >= orig_pending {
                            self.pending_len = 0;
                            chunk = &chunk[err_len - orig_pending..];
                        } else {
                            self.pending.copy_within(err_len..orig_pending, 0);
                            self.pending_len = orig_pending - err_len;
                        }
                    } else {
                        self.pending[..combined_len].copy_from_slice(&tmp[..combined_len]);
                        self.pending_len = combined_len;
                        chunk = &chunk[take..];
                    }
                }
            }
        }

        while !chunk.is_empty() {
            match std::str::from_utf8(chunk) {
                Ok(valid) => {
                    self.process_str(valid);
                    break;
                }
                Err(err) => {
                    let valid_up_to = err.valid_up_to();
                    if valid_up_to > 0 {
                        let valid = std::str::from_utf8(&chunk[..valid_up_to]).unwrap();
                        self.process_str(valid);
                    }
                    chunk = &chunk[valid_up_to..];
                    match err.error_len() {
                        Some(invalid_len) => {
                            self.push_non_whitespace();
                            chunk = &chunk[invalid_len..];
                        }
                        None => {
                            self.pending[..chunk.len()].copy_from_slice(chunk);
                            self.pending_len = chunk.len();
                            break;
                        }
                    }
                }
            }
        }
    }

    fn push_non_whitespace(&mut self) {
        if !self.in_word {
            self.words += 1;
            self.in_word = true;
        }
    }

    fn process_str(&mut self, s: &str) {
        if s.is_ascii() {
            for &b in s.as_bytes() {
                if matches!(b, b' ' | b'\t' | b'\n' | 0x0B | 0x0C | b'\r') {
                    self.in_word = false;
                } else if !self.in_word {
                    self.words += 1;
                    self.in_word = true;
                }
            }
        } else {
            for ch in s.chars() {
                if ch.is_whitespace() {
                    self.in_word = false;
                } else if !self.in_word {
                    self.words += 1;
                    self.in_word = true;
                }
            }
        }
    }

    fn finish(mut self) -> usize {
        if self.pending_len > 0 {
            self.push_non_whitespace();
        }
        self.words
    }
}

fn wc_slice(bytes: &[u8], flags: WcFlags) -> (usize, usize, usize) {
    let l = if flags.lines {
        bytes.iter().filter(|&&b| b == b'\n').count()
    } else {
        0
    };
    let w = if flags.words {
        let mut counter = WordCounter::default();
        counter.feed(bytes);
        counter.finish()
    } else {
        0
    };
    let c = if flags.bytes { bytes.len() } else { 0 };
    (l, w, c)
}

fn wc_reader<R: Read>(
    mut reader: R,
    flags: WcFlags,
    buf_size: usize,
) -> std::io::Result<(usize, usize, usize)> {
    let mut buf = vec![0u8; buf_size];
    let mut lines = 0usize;
    let mut bytes = 0usize;
    let mut words = WordCounter::default();

    loop {
        let read = reader.read(&mut buf)?;
        if read == 0 {
            break;
        }
        let chunk = &buf[..read];
        if flags.lines {
            lines += chunk.iter().filter(|&&b| b == b'\n').count();
        }
        if flags.words {
            words.feed(chunk);
        }
        if flags.bytes {
            bytes += read;
        }
    }

    let word_count = if flags.words { words.finish() } else { 0 };
    Ok((lines, word_count, bytes))
}

fn wc_file(
    file: &mut fs::File,
    flags: WcFlags,
    buf_size: usize,
) -> std::io::Result<(usize, usize, usize)> {
    if flags.bytes && !flags.lines && !flags.words {
        let meta = file.metadata()?;
        if meta.is_file() {
            let len = usize::try_from(meta.len()).unwrap_or(usize::MAX);
            return Ok((0, 0, len));
        }
    }
    wc_reader(file, flags, buf_size)
}

fn cmd_wc(args: &[String], cwd: &Path, stdin: &[u8]) -> BuiltinOutcome {
    let mut show_l = false;
    let mut show_w = false;
    let mut show_c = false;
    let mut files = Vec::new();
    for a in args {
        if a.starts_with('-') && a.len() > 1 {
            for ch in a[1..].bytes() {
                match ch {
                    b'l' => show_l = true,
                    b'w' => show_w = true,
                    b'c' => show_c = true,
                    _ => return BuiltinOutcome::Fallback,
                }
            }
        } else {
            files.push(a.clone());
        }
    }
    if !show_l && !show_w && !show_c {
        show_l = true;
        show_w = true;
        show_c = true;
    }

    let (items, mut errs) = open_inputs(&files, cwd, stdin, "wc");

    let flags = WcFlags {
        lines: show_l,
        words: show_w,
        bytes: show_c,
    };
    let mut out = Vec::new();
    let (mut tot_l, mut tot_w, mut tot_c) = (0usize, 0usize, 0usize);
    let items_len = items.len();
    for item in items {
        let counts = match item.source {
            BufferedInputSource::Stdin(bytes) => wc_slice(bytes, flags),
            BufferedInputSource::File { mut file, path } => {
                match wc_file(&mut file, flags, STREAM_BUF_SIZE) {
                    Ok(c) => c,
                    Err(e) => {
                        errs.push_str(&err_with_lock_hint("wc", &path, &e));
                        continue;
                    }
                }
            }
        };
        tot_l += counts.0;
        tot_w += counts.1;
        tot_c += counts.2;
        format_wc_line(
            &mut out,
            flags,
            counts,
            if item.name == "-" && items_len == 1 {
                None
            } else {
                Some(item.name.as_str())
            },
        );
    }
    if files.len() > 1 {
        format_wc_line(&mut out, flags, (tot_l, tot_w, tot_c), Some("total"));
    }
    handled(if errs.is_empty() { 0 } else { 1 }, out, errs.into_bytes())
}

enum InputSource<'a> {
    Stdin(&'a mut dyn Read),
    File(File),
}

impl Read for InputSource<'_> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        match self {
            InputSource::Stdin(r) => r.read(buf),
            InputSource::File(f) => f.read(buf),
        }
    }
}

struct CheckedInput<'a> {
    source: InputSource<'a>,
    error: Option<String>,
}

impl Read for CheckedInput<'_> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        let result = self.source.read(buf);
        if let Err(err) = &result {
            if err.kind() != io::ErrorKind::Interrupted {
                self.error = Some(err.to_string());
            }
        }
        result
    }
}

fn for_each_input<F>(
    files: &[String],
    cwd: &Path,
    mut stdin: Option<&mut dyn Read>,
    cmd: &str,
    stderr: &mut dyn Write,
    mut visit: F,
) -> bool
where
    F: FnMut(&str, &mut CheckedInput<'_>) -> bool,
{
    let mut had_err = false;
    let default_input = ["-".to_string()];
    let inputs = if files.is_empty() {
        &default_input[..]
    } else {
        files
    };
    for name in inputs {
        let mut empty = io::empty();
        let source = if name == "-" {
            InputSource::Stdin(stdin.take().unwrap_or(&mut empty))
        } else {
            let path = resolve_path(cwd, name);
            match File::open(&path) {
                Ok(file) => InputSource::File(file),
                Err(err) => {
                    had_err = true;
                    let _ = stderr.write_all(err_with_lock_hint(cmd, &path, &err).as_bytes());
                    continue;
                }
            }
        };
        let mut input = CheckedInput {
            source,
            error: None,
        };
        let keep_going = visit(name, &mut input);
        if let Some(err) = input.error {
            had_err = true;
            let _ = writeln!(stderr, "{cmd}: {name}: {err}");
        }
        if !keep_going {
            break;
        }
    }
    had_err
}

fn cmd_cat_stream(
    args: &[String],
    cwd: &Path,
    stdin: Option<&mut dyn Read>,
    stdout: &mut dyn Write,
    stderr: &mut dyn Write,
    stop: &(dyn Fn() -> bool + Sync),
) -> StreamBuiltinOutcome {
    let mut number = false;
    let mut files = Vec::new();
    for a in args {
        match a.as_str() {
            "-n" => number = true,
            _ if a.starts_with('-') && a.len() > 1 => return StreamBuiltinOutcome::Fallback,
            _ => files.push(a.clone()),
        }
    }

    let mut line_no = 1usize;
    let mut buf = vec![0u8; STREAM_CHUNK_SIZE];
    let had_err = for_each_input(&files, cwd, stdin, "cat", stderr, |_, src| {
        if !number {
            loop {
                if stop() {
                    return false;
                }
                match src.read(&mut buf) {
                    Ok(0) => return true,
                    Ok(n) => {
                        if !write_all_checked(stdout, &buf[..n]) {
                            return false;
                        }
                    }
                    Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
                    Err(_) => return true,
                }
            }
        } else {
            let mut reader = BufReader::new(src);
            let mut line = Vec::new();
            loop {
                if stop() {
                    return false;
                }
                line.clear();
                match reader.read_until(b'\n', &mut line) {
                    Ok(0) => return true,
                    Ok(_) => {
                        let prefix = format!("{line_no:6}\t");
                        if !write_all_checked(stdout, prefix.as_bytes())
                            || !write_all_checked(stdout, &line)
                        {
                            return false;
                        }
                        line_no += 1;
                    }
                    Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
                    Err(_) => return true,
                }
            }
        }
    });
    stream_handled(i32::from(had_err))
}

/// Digits only: `tail -n +3` starts at line 3, which the real tool must handle.
fn parse_count(raw: &str) -> Option<usize> {
    raw.bytes()
        .all(|b| b.is_ascii_digit())
        .then(|| raw.parse().ok())?
}

fn parse_count_flag(args: &[String], default_n: usize) -> Option<(usize, Vec<String>)> {
    let mut n = default_n;
    let mut files = Vec::new();
    let mut i = 0;
    while i < args.len() {
        let a = &args[i];
        if a == "-n" {
            i += 1;
            n = parse_count(args.get(i)?)?;
        } else if let Some(rest) = a.strip_prefix("-n") {
            n = parse_count(rest)?;
        } else if a.starts_with('-') && a.len() > 1 && a[1..].bytes().all(|b| b.is_ascii_digit()) {
            n = a[1..].parse().ok()?;
        } else if a.starts_with('-') && a.len() > 1 {
            return None;
        } else {
            files.push(a.clone());
        }
        i += 1;
    }
    Some((n, files))
}

fn cmd_head_stream(
    args: &[String],
    cwd: &Path,
    stdin: Option<&mut dyn Read>,
    stdout: &mut dyn Write,
    stderr: &mut dyn Write,
    stop: &(dyn Fn() -> bool + Sync),
) -> StreamBuiltinOutcome {
    let Some((n, files)) = parse_count_flag(args, 10) else {
        return StreamBuiltinOutcome::Fallback;
    };
    let multi = files.len() > 1;
    let mut seen = 0usize;
    let had_err = for_each_input(&files, cwd, stdin, "head", stderr, |name, src| {
        if stop() {
            return false;
        }
        if multi {
            if seen > 0 && !write_all_checked(stdout, b"\n") {
                return false;
            }
            if !write_all_checked(stdout, format!("==> {name} <==\n").as_bytes()) {
                return false;
            }
        }
        seen += 1;
        if n == 0 {
            return true;
        }
        let mut reader = BufReader::with_capacity(STREAM_CHUNK_SIZE, src);
        let mut remaining = n;
        while remaining > 0 && !stop() {
            let chunk = match reader.fill_buf() {
                Ok(chunk) if !chunk.is_empty() => chunk,
                Ok(_) => break,
                Err(err) if err.kind() == io::ErrorKind::Interrupted => continue,
                Err(_) => break,
            };
            let mut take = chunk.len();
            for (index, byte) in chunk.iter().enumerate() {
                if *byte == b'\n' {
                    remaining -= 1;
                    if remaining == 0 {
                        take = index + 1;
                        break;
                    }
                }
            }
            if !write_all_checked(stdout, &chunk[..take]) {
                return false;
            }
            reader.consume(take);
        }
        true
    });
    stream_handled(i32::from(had_err))
}

fn cmd_tail_stream(
    args: &[String],
    cwd: &Path,
    stdin: Option<&mut dyn Read>,
    stdout: &mut dyn Write,
    stderr: &mut dyn Write,
    stop: &(dyn Fn() -> bool + Sync),
) -> StreamBuiltinOutcome {
    let Some((n, files)) = parse_count_flag(args, 10) else {
        return StreamBuiltinOutcome::Fallback;
    };
    let multi = files.len() > 1;
    let mut seen = 0usize;
    let had_err = for_each_input(&files, cwd, stdin, "tail", stderr, |name, src| {
        if stop() {
            return false;
        }
        if multi {
            if seen > 0 && !write_all_checked(stdout, b"\n") {
                return false;
            }
            if !write_all_checked(stdout, format!("==> {name} <==\n").as_bytes()) {
                return false;
            }
        }
        seen += 1;
        if let InputSource::File(file) = &mut src.source {
            let mut output = Vec::new();
            if let Err(err) = tail_file(file, n, &mut output, STREAM_BUF_SIZE) {
                src.error = Some(err.to_string());
                return true;
            }
            return !stop() && write_all_checked(stdout, &output);
        }
        if n == 0 {
            return true;
        }
        let mut ring: VecDeque<Vec<u8>> = VecDeque::with_capacity(n.min(4096));
        let mut reader = BufReader::new(src);
        let mut line = Vec::new();
        loop {
            if stop() {
                return false;
            }
            line.clear();
            match reader.read_until(b'\n', &mut line) {
                Ok(0) => break,
                Ok(_) => {
                    if n > 0 {
                        if ring.len() == n {
                            ring.pop_front();
                        }
                        ring.push_back(std::mem::take(&mut line));
                    }
                }
                Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
                Err(_) => break,
            }
        }
        for saved in ring {
            if !write_all_checked(stdout, &saved) {
                return false;
            }
        }
        true
    });
    stream_handled(i32::from(had_err))
}

fn cmd_wc_stream(
    args: &[String],
    cwd: &Path,
    stdin: Option<&mut dyn Read>,
    stdout: &mut dyn Write,
    stderr: &mut dyn Write,
    stop: &(dyn Fn() -> bool + Sync),
) -> StreamBuiltinOutcome {
    let mut show_l = false;
    let mut show_w = false;
    let mut show_c = false;
    let mut files = Vec::new();
    for a in args {
        if a.starts_with('-') && a.len() > 1 {
            for ch in a[1..].bytes() {
                match ch {
                    b'l' => show_l = true,
                    b'w' => show_w = true,
                    b'c' => show_c = true,
                    _ => return StreamBuiltinOutcome::Fallback,
                }
            }
        } else {
            files.push(a.clone());
        }
    }
    if !show_l && !show_w && !show_c {
        show_l = true;
        show_w = true;
        show_c = true;
    }

    let flags = WcFlags {
        lines: show_l,
        words: show_w,
        bytes: show_c,
    };
    let single_stdin = files.is_empty() || (files.len() == 1 && files[0] == "-");
    let (mut tot_l, mut tot_w, mut tot_c) = (0usize, 0usize, 0usize);
    let mut chunk = vec![0u8; STREAM_CHUNK_SIZE];
    let mut stopped = false;

    let had_err = for_each_input(&files, cwd, stdin, "wc", stderr, |name, src| {
        let (mut l, mut c) = (0usize, 0usize);
        let mut counter = WordCounter::default();
        loop {
            if stop() {
                stopped = true;
                return false;
            }
            match src.read(&mut chunk) {
                Ok(0) => break,
                Ok(n) => {
                    c += n;
                    if show_l {
                        l += chunk[..n].iter().filter(|&&b| b == b'\n').count();
                    }
                    if show_w {
                        counter.feed(&chunk[..n]);
                    }
                }
                Err(err) if err.kind() == io::ErrorKind::Interrupted => continue,
                Err(_) => break,
            }
        }
        let w = if show_w { counter.finish() } else { 0 };
        tot_l += l;
        tot_w += w;
        tot_c += c;
        let label = if name == "-" && single_stdin {
            None
        } else {
            Some(name)
        };
        let mut line_out = Vec::new();
        format_wc_line(&mut line_out, flags, (l, w, c), label);
        write_all_checked(stdout, &line_out)
    });

    if !stopped && files.len() > 1 {
        let mut total_out = Vec::new();
        format_wc_line(&mut total_out, flags, (tot_l, tot_w, tot_c), Some("total"));
        let _ = write_all_checked(stdout, &total_out);
    }
    stream_handled(i32::from(had_err))
}

#[derive(Clone, Copy)]
struct WcFlags {
    lines: bool,
    words: bool,
    bytes: bool,
}

fn format_wc_line(
    out: &mut Vec<u8>,
    flags: WcFlags,
    counts: (usize, usize, usize),
    name: Option<&str>,
) {
    let mut parts = Vec::new();
    if flags.lines {
        parts.push(counts.0.to_string());
    }
    if flags.words {
        parts.push(counts.1.to_string());
    }
    if flags.bytes {
        parts.push(counts.2.to_string());
    }
    let _ = write!(out, "{}", parts.join(" "));
    if let Some(n) = name {
        let _ = write!(out, " {n}");
    }
    out.push(b'\n');
}

/// Marks folders with `/`, except with `-1`, which the evaluator adds when another program reads
/// the names.
fn cmd_ls_stream(
    args: &[String],
    cwd: &Path,
    stdout: &mut dyn Write,
    stderr: &mut dyn Write,
    stop: &(dyn Fn() -> bool + Sync),
) -> StreamBuiltinOutcome {
    let mut long = false;
    let mut mark_folders = true;
    let mut all = false;
    let mut targets = Vec::new();
    for a in args {
        if a.starts_with('-') && a.len() > 1 {
            for ch in a[1..].bytes() {
                match ch {
                    b'l' => long = true,
                    b'a' | b'A' => all = true,
                    b'1' => mark_folders = false,
                    _ => return StreamBuiltinOutcome::Fallback,
                }
            }
        } else {
            targets.push(a.clone());
        }
    }
    if targets.is_empty() {
        targets.push(".".to_string());
    }

    let mut wrote_any = false;
    let mut code = 0;

    // Like GNU ls: files first, then the folders, each group sorted.
    targets.sort();
    let (files, folders): (Vec<_>, Vec<_>) =
        targets.iter().partition(|t| resolve_path(cwd, t).is_file());
    'outer: for t in files.into_iter().chain(folders) {
        if stop() {
            break;
        }
        let p = resolve_path(cwd, t);
        if p.is_file() {
            let line = if long {
                if let Ok(meta) = p.metadata() {
                    format!("{:>10}  {}  {t}\n", meta.len(), modified(&meta))
                } else {
                    continue;
                }
            } else {
                format!("{t}\n")
            };
            if !write_all_checked(stdout, line.as_bytes()) {
                break;
            }
            wrote_any = true;
            continue;
        }
        match fs::read_dir(&p) {
            Ok(rd) => {
                if targets.len() > 1 {
                    if wrote_any && !write_all_checked(stdout, b"\n") {
                        break;
                    }
                    if !write_all_checked(stdout, format!("{t}:\n").as_bytes()) {
                        break;
                    }
                    wrote_any = true;
                }
                let mut entries: Vec<_> = rd.filter_map(Result::ok).collect();
                entries.sort_by_key(|e| e.file_name());
                for entry in entries {
                    if stop() {
                        break 'outer;
                    }
                    let name = entry.file_name().to_string_lossy().into_owned();
                    if !all && name.starts_with('.') {
                        continue;
                    }
                    let is_dir = entry.file_type().map(|ft| ft.is_dir()).unwrap_or(false);
                    let mark = if is_dir && mark_folders { "/" } else { "" };
                    let line = if long {
                        let (size, time) = entry
                            .metadata()
                            .map(|m| (m.len(), modified(&m)))
                            .unwrap_or_default();
                        let kind = if is_dir { "DIR " } else { "FILE" };
                        format!("{kind}  {size:>10}  {time}  {name}{mark}\n")
                    } else {
                        format!("{name}{mark}\n")
                    };
                    if !write_all_checked(stdout, line.as_bytes()) {
                        break 'outer;
                    }
                    wrote_any = true;
                }
            }
            Err(e) => {
                code = 2;
                let _ = stderr.write_all(format!("ls: {t}: {e}\n").as_bytes());
            }
        }
    }

    stream_handled(code)
}

fn cmd_fd_stream(
    args: &[String],
    cwd: &Path,
    stdout: &mut dyn Write,
    stderr: &mut dyn Write,
    stop: &(dyn Fn() -> bool + Sync),
) -> StreamBuiltinOutcome {
    let mut hidden = false;
    let mut no_ignore = false;
    let mut ext_filter: Option<String> = None;
    let mut type_filter: Option<char> = None;
    let mut positional = Vec::new();
    let mut i = 0;

    while i < args.len() {
        match args[i].as_str() {
            "-H" | "--hidden" => hidden = true,
            "-I" | "--no-ignore" => no_ignore = true,
            "-e" | "--extension" => {
                i += 1;
                let Some(e) = args.get(i) else {
                    return StreamBuiltinOutcome::Fallback;
                };
                ext_filter = Some(e.trim_start_matches('.').to_ascii_lowercase());
            }
            "-t" | "--type" => {
                i += 1;
                let Some(t) = args.get(i).and_then(|s| s.chars().next()) else {
                    return StreamBuiltinOutcome::Fallback;
                };
                if t != 'f' && t != 'd' {
                    return StreamBuiltinOutcome::Fallback;
                }
                type_filter = Some(t);
            }
            a if a.starts_with('-') => return StreamBuiltinOutcome::Fallback,
            _ => positional.push(args[i].clone()),
        }
        i += 1;
    }

    let pattern = positional.first().map(|s| s.to_ascii_lowercase());
    let root = positional
        .get(1)
        .map(|p| resolve_path(cwd, p))
        .unwrap_or_else(|| cwd.to_path_buf());

    if !root.exists() {
        let _ = stderr
            .write_all(format!("fd: {}: No such file or directory\n", root.display()).as_bytes());
        return stream_handled(1);
    }

    let mut wb = WalkBuilder::new(&root);
    wb.hidden(!hidden);
    if no_ignore {
        wb.ignore(false)
            .git_ignore(false)
            .git_global(false)
            .git_exclude(false);
    }

    let quit = Arc::new(AtomicBool::new(false));
    let (tx, rx) = mpsc::sync_channel::<PathBuf>(256);
    std::thread::scope(|s| {
        let quit_walk = quit.clone();
        s.spawn(move || {
            wb.build_parallel().run(|| {
                let tx = tx.clone();
                let pattern = pattern.clone();
                let ext_filter = ext_filter.clone();
                let root_ref = root.clone();
                let quit_inner = quit_walk.clone();
                Box::new(move |entry| {
                    if quit_inner.load(Ordering::Relaxed) {
                        return WalkState::Quit;
                    }
                    let Ok(dent) = entry else {
                        return WalkState::Continue;
                    };
                    if dent.path() == root_ref {
                        return WalkState::Continue;
                    }
                    let is_dir = dent.file_type().is_some_and(|ft| ft.is_dir());
                    let is_file = dent.file_type().is_some_and(|ft| ft.is_file());
                    if let Some(tf) = type_filter {
                        if (tf == 'f' && !is_file) || (tf == 'd' && !is_dir) {
                            return WalkState::Continue;
                        }
                    }
                    if let Some(ref ext) = ext_filter {
                        let matches_ext = dent
                            .path()
                            .extension()
                            .and_then(|e| e.to_str())
                            .is_some_and(|e| e.eq_ignore_ascii_case(ext));
                        if !matches_ext {
                            return WalkState::Continue;
                        }
                    }
                    if let Some(ref pat) = pattern {
                        let rel = dent.path().strip_prefix(&root_ref).unwrap_or(dent.path());
                        if !rel.to_string_lossy().to_ascii_lowercase().contains(pat) {
                            return WalkState::Continue;
                        }
                    }
                    if tx.send(dent.path().to_path_buf()).is_err() {
                        return WalkState::Quit;
                    }
                    WalkState::Continue
                })
            });
        });

        loop {
            if stop() {
                quit.store(true, Ordering::Relaxed);
                break;
            }
            match rx.recv_timeout(std::time::Duration::from_millis(25)) {
                Ok(p) => {
                    let rel = p.strip_prefix(cwd).unwrap_or(&p);
                    if !write_all_checked(stdout, rel.to_string_lossy().as_bytes())
                        || !write_all_checked(stdout, b"\n")
                    {
                        quit.store(true, Ordering::Relaxed);
                        break;
                    }
                }
                Err(mpsc::RecvTimeoutError::Timeout) => continue,
                Err(mpsc::RecvTimeoutError::Disconnected) => break,
            }
        }
        drop(rx);
    });
    stream_handled(0)
}

fn cmd_stat(args: &[String], cwd: &Path) -> BuiltinOutcome {
    if args.is_empty() || args.iter().any(|a| a.starts_with('-')) {
        return BuiltinOutcome::Fallback;
    }
    let mut out = Vec::new();
    let mut err = Vec::new();
    let mut code = 0;
    for a in args {
        let p = resolve_path(cwd, a);
        match fs::metadata(&p) {
            Ok(meta) => {
                let kind = if meta.is_dir() {
                    "directory"
                } else if meta.is_file() {
                    "regular file"
                } else {
                    "other"
                };
                let readonly = meta.permissions().readonly();
                let _ = writeln!(
                    out,
                    "File: {}\nType: {kind}\nSize: {} bytes\nReadonly: {readonly}",
                    p.display(),
                    meta.len()
                );
            }
            Err(e) => {
                code = 1;
                err.extend_from_slice(format!("stat: {a}: {e}\n").as_bytes());
            }
        }
    }
    handled(code, out, err)
}

fn cmd_mkdir(args: &[String], cwd: &Path) -> BuiltinOutcome {
    let mut parents = false;
    let mut dirs = Vec::new();
    for a in args {
        match a.as_str() {
            "-p" | "--parents" => parents = true,
            _ if a.starts_with('-') => return BuiltinOutcome::Fallback,
            _ => dirs.push(a.clone()),
        }
    }
    if dirs.is_empty() {
        return handled(1, Vec::new(), b"mkdir: missing operand\n".to_vec());
    }
    let mut err = Vec::new();
    let mut code = 0;
    for d in dirs {
        let p = resolve_path(cwd, &d);
        let res = if parents {
            fs::create_dir_all(&p)
        } else {
            fs::create_dir(&p)
        };
        if let Err(e) = res {
            code = 1;
            err.extend_from_slice(format!("mkdir: {d}: {e}\n").as_bytes());
        }
    }
    handled(code, Vec::new(), err)
}

fn cmd_touch(args: &[String], cwd: &Path) -> BuiltinOutcome {
    if args.is_empty() || args.iter().any(|a| a.starts_with('-')) {
        return BuiltinOutcome::Fallback;
    }
    let mut err = Vec::new();
    let mut code = 0;
    for f in args {
        let p = resolve_path(cwd, f);
        if p.exists() {
            if let Ok(file) = fs::OpenOptions::new().write(true).open(&p) {
                let _ = file.set_modified(std::time::SystemTime::now());
            }
        } else if let Err(e) = fs::OpenOptions::new()
            .create(true)
            .truncate(false)
            .write(true)
            .open(&p)
        {
            code = 1;
            err.extend_from_slice(format!("touch: {f}: {e}\n").as_bytes());
        }
    }
    handled(code, Vec::new(), err)
}

/// Why GNU rm never removes this target. An empty variable makes `rm -rf "$DIR"` mean the current
/// folder and `rm -rf $DIR/` mean the root of the drive.
fn rm_refusal(raw: &str, path: &Path) -> Option<&'static str> {
    let last = raw.trim_end_matches(['/', '\\']).rsplit(['/', '\\']).next();
    if raw.is_empty() {
        Some("cannot remove '': No such file or directory")
    } else if path.parent().is_none() {
        Some("refusing to remove the root of a drive")
    } else if matches!(last, Some("." | "..")) {
        Some("refusing to remove '.' or '..'")
    } else {
        None
    }
}

fn cmd_rm(args: &[String], cwd: &Path) -> BuiltinOutcome {
    let mut recursive = false;
    let mut force = false;
    let mut targets = Vec::new();
    for a in args {
        if a.starts_with('-') && a.len() > 1 {
            for ch in a[1..].bytes() {
                match ch {
                    b'r' | b'R' => recursive = true,
                    b'f' => force = true,
                    _ => return BuiltinOutcome::Fallback,
                }
            }
        } else {
            targets.push(a.clone());
        }
    }
    if targets.is_empty() {
        return handled(1, Vec::new(), b"rm: missing operand\n".to_vec());
    }
    let mut err = Vec::new();
    let mut code = 0;
    for t in targets {
        let p = resolve_path(cwd, &t);
        if let Some(reason) = rm_refusal(&t, &p) {
            code = 1;
            err.extend_from_slice(format!("rm: {reason}\n").as_bytes());
            continue;
        }
        if !p.exists() {
            if !force {
                code = 1;
                err.extend_from_slice(format!("rm: {t}: No such file or directory\n").as_bytes());
            }
            continue;
        }
        let res = if p.is_dir() {
            if recursive {
                fs::remove_dir_all(&p)
            } else {
                Err(std::io::Error::other("is a directory"))
            }
        } else {
            fs::remove_file(&p)
        };
        if let Err(e) = res {
            code = 1;
            err.extend_from_slice(err_with_lock_hint("rm", &p, &e).as_bytes());
        }
    }
    handled(code, Vec::new(), err)
}

fn copy_dir_recursive(src: &Path, dst: &Path) -> std::io::Result<()> {
    fs::create_dir_all(dst)?;
    for entry in fs::read_dir(src)? {
        let entry = entry?;
        let ty = entry.file_type()?;
        let dst_path = dst.join(entry.file_name());
        if ty.is_dir() {
            copy_dir_recursive(&entry.path(), &dst_path)?;
        } else {
            fs::copy(entry.path(), &dst_path)?;
        }
    }
    Ok(())
}

fn cmd_cp(args: &[String], cwd: &Path) -> BuiltinOutcome {
    let mut recursive = false;
    let mut paths = Vec::new();
    for a in args {
        if a.starts_with('-') && a.len() > 1 {
            for ch in a[1..].bytes() {
                match ch {
                    b'r' | b'R' | b'a' | b'f' => recursive = recursive || ch != b'f',
                    _ => return BuiltinOutcome::Fallback,
                }
            }
        } else {
            paths.push(a.clone());
        }
    }
    if paths.len() != 2 {
        return BuiltinOutcome::Fallback;
    }
    let src = resolve_path(cwd, &paths[0]);
    let mut dst = resolve_path(cwd, &paths[1]);
    if dst.is_dir() {
        if let Some(name) = src.file_name() {
            dst = dst.join(name);
        }
    }
    let res = if src.is_dir() {
        if recursive {
            copy_dir_recursive(&src, &dst)
        } else {
            return handled(
                1,
                Vec::new(),
                format!(
                    "cp: -r not specified; omitting directory '{}'\n",
                    src.display()
                )
                .into_bytes(),
            );
        }
    } else {
        fs::copy(&src, &dst).map(|_| ())
    };
    match res {
        Ok(()) => handled(0, Vec::new(), Vec::new()),
        Err(e) => handled(
            1,
            Vec::new(),
            err_with_lock_hint("cp", &src, &e).into_bytes(),
        ),
    }
}

fn cmd_mv(args: &[String], cwd: &Path) -> BuiltinOutcome {
    let mut paths = Vec::new();
    for a in args {
        if a == "-f" {
            continue;
        }
        if a.starts_with('-') {
            return BuiltinOutcome::Fallback;
        }
        paths.push(a.clone());
    }
    if paths.len() != 2 {
        return BuiltinOutcome::Fallback;
    }
    let src = resolve_path(cwd, &paths[0]);
    let mut dst = resolve_path(cwd, &paths[1]);
    if dst.is_dir() {
        if let Some(name) = src.file_name() {
            dst = dst.join(name);
        }
    }
    match fs::rename(&src, &dst) {
        Ok(()) => handled(0, Vec::new(), Vec::new()),
        Err(e) => handled(
            1,
            Vec::new(),
            err_with_lock_hint("mv", &src, &e).into_bytes(),
        ),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::windows::fs::OpenOptionsExt;

    #[test]
    fn cat_reports_lock_holder_pid_on_sharing_violation() {
        let dir = std::env::temp_dir().join(format!("axish-fstest-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let path = dir.join("exclusive.txt");

        let _held = fs::OpenOptions::new()
            .create(true)
            .truncate(false)
            .read(true)
            .write(true)
            .share_mode(0)
            .open(&path)
            .unwrap();

        let BuiltinOutcome::Handled {
            exit_code, stderr, ..
        } = run_fs_builtin(
            "cat",
            &[path.to_string_lossy().into_owned()],
            &dir,
            &BTreeMap::new(),
            &[],
        )
        else {
            panic!("expected cat builtin to handle path");
        };

        drop(_held);
        let _ = fs::remove_dir_all(&dir);

        let err_str = String::from_utf8_lossy(&stderr);
        assert_ne!(exit_code, 0);
        assert!(
            err_str.contains(&format!("PID {}", std::process::id())),
            "expected locking PID in stderr, got: {err_str}"
        );
    }

    #[test]
    fn rm_refuses_the_drive_root_and_the_current_folder() {
        let cwd = Path::new(r"C:\work\repo");
        for raw in [
            "", "/", "\\", "/c", "/c/", "C:/", "D:\\", "C:", ".", "./", "..", "sub/..", "../",
        ] {
            assert!(
                rm_refusal(raw, &resolve_path(cwd, raw)).is_some(),
                "{raw:?}"
            );
        }
        for raw in [
            "a",
            "./a",
            "/tmp/a",
            "/c/work/a",
            "a/",
            ".git",
            "..a",
            "C:/x",
        ] {
            assert_eq!(rm_refusal(raw, &resolve_path(cwd, raw)), None, "{raw:?}");
        }
    }

    #[test]
    fn streaming_head_closes_pipe_early_and_stops_producer_before_eof() {
        use std::io::Write;
        use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
        use std::sync::Arc;

        let (r, mut w) = axish_win32::os_pipe::pipe().unwrap();
        let bytes_written = Arc::new(AtomicUsize::new(0));
        let saw_broken_pipe = Arc::new(AtomicBool::new(false));
        let bw = bytes_written.clone();
        let sbp = saw_broken_pipe.clone();

        let producer = std::thread::spawn(move || {
            let chunk = "line-payload-0123456789abcdef\n".repeat(128);
            for _ in 0..4096 {
                match w.write_all(chunk.as_bytes()) {
                    Ok(()) => {
                        bw.fetch_add(chunk.len(), Ordering::Relaxed);
                    }
                    Err(e) if crate::is_broken_pipe(&e) => {
                        sbp.store(true, Ordering::Relaxed);
                        break;
                    }
                    Err(e) => panic!("unexpected pipe write error: {e}"),
                }
            }
        });

        let mut reader = r.into_file();
        let mut out = Vec::new();
        let mut err = Vec::new();
        let outcome = run_fs_builtin_stream(
            "head",
            &["-n".into(), "5".into()],
            Path::new("."),
            &BTreeMap::new(),
            Some(&mut reader),
            &mut out,
            &mut err,
            &|| false,
        );
        // Drop the read end immediately after head finishes so the producer observes broken pipe.
        drop(reader);
        producer.join().unwrap();

        assert!(matches!(
            outcome,
            StreamBuiltinOutcome::Handled { exit_code: 0, .. }
        ));
        assert!(err.is_empty());
        assert_eq!(String::from_utf8_lossy(&out).lines().count(), 5);
        assert!(
            saw_broken_pipe.load(Ordering::Relaxed),
            "expected producer to observe broken pipe before EOF"
        );
        // Total attempted stream is ~15 MiB; bounded pipe should stop producer well under 2 MiB.
        assert!(
            bytes_written.load(Ordering::Relaxed) < 2 * 1024 * 1024,
            "producer wrote too much after head exited: {} bytes",
            bytes_written.load(Ordering::Relaxed)
        );
    }

    #[test]
    fn streaming_cat_to_wc_over_os_pipe_and_stop_callback() {
        use std::io::Write;
        use std::sync::atomic::{AtomicBool, Ordering};

        let (r1, mut w1) = axish_win32::os_pipe::pipe().unwrap();
        let (r2, w2) = axish_win32::os_pipe::pipe().unwrap();

        let line_count = 20_000usize;
        let t_feed = std::thread::spawn(move || {
            let block = "alpha beta gamma\n".repeat(100);
            for _ in 0..(line_count / 100) {
                w1.write_all(block.as_bytes()).unwrap();
            }
        });
        let t_cat = std::thread::spawn(move || {
            let mut r = r1.into_file();
            let mut w = w2.into_file();
            let mut err = Vec::new();
            let outcome = run_fs_builtin_stream(
                "cat",
                &[],
                Path::new("."),
                &BTreeMap::new(),
                Some(&mut r),
                &mut w,
                &mut err,
                &|| false,
            );
            assert!(matches!(
                outcome,
                StreamBuiltinOutcome::Handled { exit_code: 0, .. }
            ));
            assert!(err.is_empty());
        });

        let mut r = r2.into_file();
        let mut out = Vec::new();
        let mut err = Vec::new();
        let outcome = run_fs_builtin_stream(
            "wc",
            &["-l".into()],
            Path::new("."),
            &BTreeMap::new(),
            Some(&mut r),
            &mut out,
            &mut err,
            &|| false,
        );
        t_feed.join().unwrap();
        t_cat.join().unwrap();
        assert!(matches!(
            outcome,
            StreamBuiltinOutcome::Handled { exit_code: 0, .. }
        ));
        assert_eq!(String::from_utf8_lossy(&out).trim(), line_count.to_string());

        // Verify stop callback interrupts streaming cat cleanly.
        let stop_flag = AtomicBool::new(true);
        let mut big = std::io::Cursor::new(vec![b'x'; 256 * 1024]);
        let mut out = Vec::new();
        let mut err = Vec::new();
        let _ = run_fs_builtin_stream(
            "cat",
            &[],
            Path::new("."),
            &BTreeMap::new(),
            Some(&mut big),
            &mut out,
            &mut err,
            &|| stop_flag.load(Ordering::Relaxed),
        );
        assert!(out.is_empty());

        struct BrokenReader(bool);
        impl Read for BrokenReader {
            fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
                if self.0 {
                    return Err(io::Error::other("fixture read failure"));
                }
                self.0 = true;
                buf[0] = b'x';
                Ok(1)
            }
        }
        for cmd in ["cat", "head", "tail", "wc"] {
            let mut input = BrokenReader(false);
            let mut out = Vec::new();
            let mut err = Vec::new();
            let result = run_fs_builtin_stream(
                cmd,
                &[],
                Path::new("."),
                &BTreeMap::new(),
                Some(&mut input),
                &mut out,
                &mut err,
                &|| false,
            );
            assert!(
                matches!(result, StreamBuiltinOutcome::Handled { exit_code: 1, .. }),
                "{cmd}"
            );
            assert!(
                String::from_utf8_lossy(&err).contains("fixture read failure"),
                "{cmd}"
            );
        }
    }
    fn temp_test_dir(tag: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("axish-fstest-{tag}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn run_handled(cmd: &str, args: &[&str], cwd: &Path, stdin: &[u8]) -> (i32, Vec<u8>, Vec<u8>) {
        let arg_vec: Vec<String> = args.iter().map(|s| (*s).to_string()).collect();
        match run_fs_builtin(cmd, &arg_vec, cwd, &BTreeMap::new(), stdin) {
            BuiltinOutcome::Handled {
                exit_code,
                stdout,
                stderr,
                ..
            } => (exit_code, stdout, stderr),
            BuiltinOutcome::Fallback => panic!("expected {cmd} {args:?} to be handled"),
        }
    }

    #[test]
    fn head_tail_wc_edge_cases_on_files_and_stdin() {
        let dir = temp_test_dir("edge-cases");
        let empty = dir.join("empty.txt");
        let single_no_nl = dir.join("single_no_nl.txt");
        let single_nl = dir.join("single_nl.txt");
        let crlf = dir.join("crlf.txt");
        let multi = dir.join("multi.txt");

        fs::write(&empty, b"").unwrap();
        fs::write(&single_no_nl, b"hello world").unwrap();
        fs::write(&single_nl, b"hello world\n").unwrap();
        fs::write(&crlf, b"one\r\ntwo\r\nthree\r\n").unwrap();
        fs::write(&multi, b"l1\nl2\nl3\nl4\nl5").unwrap();

        // Empty file
        assert_eq!(
            run_handled("head", &["empty.txt"], &dir, &[]),
            (0, vec![], vec![])
        );
        assert_eq!(
            run_handled("tail", &["empty.txt"], &dir, &[]),
            (0, vec![], vec![])
        );
        assert_eq!(
            run_handled("wc", &["empty.txt"], &dir, &[]),
            (0, b"0 0 0 empty.txt\n".to_vec(), vec![])
        );

        // Single line without trailing newline
        assert_eq!(
            run_handled("head", &["-n", "1", "single_no_nl.txt"], &dir, &[]),
            (0, b"hello world".to_vec(), vec![])
        );
        assert_eq!(
            run_handled("tail", &["-n", "1", "single_no_nl.txt"], &dir, &[]),
            (0, b"hello world".to_vec(), vec![])
        );
        assert_eq!(
            run_handled("wc", &["single_no_nl.txt"], &dir, &[]),
            (0, b"0 2 11 single_no_nl.txt\n".to_vec(), vec![])
        );

        // Single line with trailing newline
        assert_eq!(
            run_handled("head", &["-n", "1", "single_nl.txt"], &dir, &[]),
            (0, b"hello world\n".to_vec(), vec![])
        );
        assert_eq!(
            run_handled("tail", &["-n", "1", "single_nl.txt"], &dir, &[]),
            (0, b"hello world\n".to_vec(), vec![])
        );
        assert_eq!(
            run_handled("wc", &["single_nl.txt"], &dir, &[]),
            (0, b"1 2 12 single_nl.txt\n".to_vec(), vec![])
        );

        // CRLF preservation
        assert_eq!(
            run_handled("head", &["-n", "2", "crlf.txt"], &dir, &[]),
            (0, b"one\r\ntwo\r\n".to_vec(), vec![])
        );
        assert_eq!(
            run_handled("tail", &["-n", "2", "crlf.txt"], &dir, &[]),
            (0, b"two\r\nthree\r\n".to_vec(), vec![])
        );
        assert_eq!(
            run_handled("wc", &["crlf.txt"], &dir, &[]),
            (0, b"3 3 17 crlf.txt\n".to_vec(), vec![])
        );

        // n == 0
        assert_eq!(
            run_handled("head", &["-n", "0", "multi.txt"], &dir, &[]),
            (0, vec![], vec![])
        );
        assert_eq!(
            run_handled("tail", &["-n", "0", "multi.txt"], &dir, &[]),
            (0, vec![], vec![])
        );
        assert_eq!(
            run_handled(
                "head",
                &["-n", "0", "single_nl.txt", "multi.txt"],
                &dir,
                &[]
            ),
            (
                0,
                b"==> single_nl.txt <==\n\n==> multi.txt <==\n".to_vec(),
                vec![]
            )
        );
        let (code, stdout, stderr) = run_handled("head", &["-n", "0", "missing.txt"], &dir, &[]);
        assert_eq!(code, 1);
        assert!(stdout.is_empty());
        assert!(!stderr.is_empty());

        // n larger than file line count
        assert_eq!(
            run_handled("head", &["-n", "100", "multi.txt"], &dir, &[]),
            (0, b"l1\nl2\nl3\nl4\nl5".to_vec(), vec![])
        );
        assert_eq!(
            run_handled("tail", &["-n", "100", "multi.txt"], &dir, &[]),
            (0, b"l1\nl2\nl3\nl4\nl5".to_vec(), vec![])
        );

        // stdin (implicit and explicit "-")
        let stdin = b"alpha\nbeta\ngamma\n";
        assert_eq!(
            run_handled("head", &["-n", "2"], &dir, stdin),
            (0, b"alpha\nbeta\n".to_vec(), vec![])
        );
        assert_eq!(
            run_handled("head", &["-n", "2", "-"], &dir, stdin),
            (0, b"alpha\nbeta\n".to_vec(), vec![])
        );
        assert_eq!(
            run_handled("tail", &["-n", "2", "-"], &dir, stdin),
            (0, b"beta\ngamma\n".to_vec(), vec![])
        );
        assert_eq!(
            run_handled("wc", &["-"], &dir, stdin),
            (0, b"3 3 17\n".to_vec(), vec![])
        );
        assert_eq!(
            run_handled("wc", &[], &dir, stdin),
            (0, b"3 3 17\n".to_vec(), vec![])
        );

        // wc individual flags and multi-file total
        assert_eq!(
            run_handled("wc", &["-c", "crlf.txt"], &dir, &[]),
            (0, b"17 crlf.txt\n".to_vec(), vec![])
        );
        assert_eq!(
            run_handled("wc", &["-l", "crlf.txt"], &dir, &[]),
            (0, b"3 crlf.txt\n".to_vec(), vec![])
        );
        assert_eq!(
            run_handled("wc", &["-w", "crlf.txt"], &dir, &[]),
            (0, b"3 crlf.txt\n".to_vec(), vec![])
        );
        assert_eq!(
            run_handled("wc", &["-lc", "single_nl.txt", "crlf.txt"], &dir, &[]),
            (
                0,
                b"1 12 single_nl.txt\n3 17 crlf.txt\n4 29 total\n".to_vec(),
                vec![]
            )
        );

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn head_tail_wc_multiple_files_with_missing_and_locked_file() {
        let dir = temp_test_dir("multi-errors");
        let ok1 = dir.join("ok1.txt");
        let ok2 = dir.join("ok2.txt");
        let locked = dir.join("locked.txt");

        fs::write(&ok1, b"a1\na2\na3\n").unwrap();
        fs::write(&ok2, b"b1\nb2\nb3\n").unwrap();

        let _held = fs::OpenOptions::new()
            .create(true)
            .truncate(false)
            .read(true)
            .write(true)
            .share_mode(0)
            .open(&locked)
            .unwrap();

        let expected_pid = format!("PID {}", std::process::id());

        let (code, stdout, stderr) = run_handled(
            "head",
            &["-n", "1", "ok1.txt", "missing.txt", "locked.txt", "ok2.txt"],
            &dir,
            &[],
        );
        assert_eq!(code, 1);
        assert_eq!(stdout, b"==> ok1.txt <==\na1\n\n==> ok2.txt <==\nb1\n");
        let err_str = String::from_utf8_lossy(&stderr);
        assert!(err_str.contains("missing.txt"), "got: {err_str}");
        assert!(err_str.contains(&expected_pid), "got: {err_str}");

        let (code, stdout, stderr) = run_handled(
            "tail",
            &["-n", "1", "ok1.txt", "missing.txt", "locked.txt", "ok2.txt"],
            &dir,
            &[],
        );
        assert_eq!(code, 1);
        assert_eq!(stdout, b"==> ok1.txt <==\na3\n\n==> ok2.txt <==\nb3\n");
        let err_str = String::from_utf8_lossy(&stderr);
        assert!(err_str.contains("missing.txt"), "got: {err_str}");
        assert!(err_str.contains(&expected_pid), "got: {err_str}");

        let (code, stdout, stderr) = run_handled(
            "wc",
            &["-l", "ok1.txt", "missing.txt", "locked.txt", "ok2.txt"],
            &dir,
            &[],
        );
        assert_eq!(code, 1);
        assert_eq!(stdout, b"3 ok1.txt\n3 ok2.txt\n6 total\n");
        let err_str = String::from_utf8_lossy(&stderr);
        assert!(err_str.contains("missing.txt"), "got: {err_str}");
        assert!(err_str.contains(&expected_pid), "got: {err_str}");

        drop(_held);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn unsupported_flags_still_fallback() {
        let cwd = Path::new(".");
        for (cmd, args) in [
            ("tail", vec!["-n", "+3", "a.txt"]),
            ("head", vec!["-c", "5", "a.txt"]),
            ("wc", vec!["-m", "a.txt"]),
        ] {
            let arg_vec: Vec<String> = args.into_iter().map(str::to_string).collect();
            assert!(
                matches!(
                    run_fs_builtin(cmd, &arg_vec, cwd, &BTreeMap::new(), &[]),
                    BuiltinOutcome::Fallback
                ),
                "expected fallback for {cmd}"
            );
        }
    }

    #[test]
    fn word_counter_matches_utf8_lossy_across_chunk_boundaries() {
        // Verify ASCII fast-path whitespace table matches char::is_whitespace for 0..=127.
        for b in 0u8..=127 {
            let fast = matches!(b, b' ' | b'\t' | b'\n' | 0x0B | 0x0C | b'\r');
            assert_eq!(fast, (b as char).is_whitespace(), "byte 0x{b:02X}");
        }

        let cases: &[&[u8]] = &[
            b"",
            b"   \t\r\n\x0B\x0C  ",
            // U+00A0 (NO-BREAK SPACE: C2 A0) and U+3000 (IDEOGRAPHIC SPACE: E3 80 80)
            "alpha\u{00A0}beta\u{3000}gamma\u{2003}delta".as_bytes(),
            "\u{00A0}\u{3000}lead\u{3000}trail\u{00A0}".as_bytes(),
            // Invalid UTF-8 sequences: lone continuation, truncated 2/3/4-byte, overlong, between whitespace
            b"\xFF",
            b"a\xFFb",
            b"a \xFF b",
            b"\xC2\x20\xE3\x80\x20\xF0\x90\x80\x20end",
            b"pre\xE3\x80\x80\xFF\xFE\xC2\xA0post\xF0\x90\x80",
            b"\xE0\x80\x20\xF4\x90\x80\x80\xC2\xA0word\xE3\x80",
        ];

        for &data in cases {
            let expected = String::from_utf8_lossy(data).split_whitespace().count();
            for chunk_size in 1..=16 {
                let mut counter = WordCounter::default();
                for chunk in data.chunks(chunk_size) {
                    counter.feed(chunk);
                }
                assert_eq!(
                    counter.finish(),
                    expected,
                    "chunk_size={chunk_size} data={data:?}"
                );
            }
        }

        // Also test U+00A0 and U+3000 and invalid UTF-8 directly crossing the 64 KiB boundary.
        let mut boundary_data = vec![b'a'; STREAM_BUF_SIZE - 1];
        boundary_data.extend_from_slice("\u{00A0}b".as_bytes());
        boundary_data.resize(2 * STREAM_BUF_SIZE - 2, b'c');
        boundary_data.extend_from_slice("\u{3000}d".as_bytes());
        boundary_data.resize(3 * STREAM_BUF_SIZE - 1, b' ');
        boundary_data.extend_from_slice(&[0xF0, 0x90, 0x80, b' ', b'e']);

        let expected = String::from_utf8_lossy(&boundary_data)
            .split_whitespace()
            .count();
        let flags = WcFlags {
            lines: true,
            words: true,
            bytes: true,
        };
        let (l, w, c) = wc_reader(boundary_data.as_slice(), flags, STREAM_BUF_SIZE).unwrap();
        assert_eq!(l, 0);
        assert_eq!(w, expected);
        assert_eq!(c, boundary_data.len());
    }

    #[test]
    fn tail_reverse_seek_and_ring_buffer_match_across_chunk_sizes() {
        let dir = temp_test_dir("tail-chunks");
        let path = dir.join("lines.txt");

        let cases: &[&[u8]] = &[
            b"",
            b"\n",
            b"\n\n",
            b"only_one",
            b"only_one\n",
            b"a\nb\nc\nd\ne",
            b"a\nb\nc\nd\ne\n",
            b"line1\r\nline2\r\nline3\r\nline4\r\n",
        ];

        for &data in cases {
            fs::write(&path, data).unwrap();
            let lines: Vec<&[u8]> = data.split_inclusive(|&b| b == b'\n').collect();
            for n in [0, 1, 2, 3, 5, 10] {
                let skip = lines.len().saturating_sub(n);
                let expected: Vec<u8> = lines[skip..].iter().copied().flatten().copied().collect();

                let mut slice_out = Vec::new();
                tail_slice(data, n, &mut slice_out);
                assert_eq!(slice_out, expected, "tail_slice n={n} data={data:?}");

                for chunk_size in [1, 2, 3, 7, 16, STREAM_BUF_SIZE] {
                    let mut file = fs::File::open(&path).unwrap();
                    let mut file_out = Vec::new();
                    tail_file(&mut file, n, &mut file_out, chunk_size).unwrap();
                    assert_eq!(
                        file_out, expected,
                        "tail_file n={n} chunk={chunk_size} data={data:?}"
                    );

                    let mut ring_out = Vec::new();
                    tail_non_seekable(data, n, &mut ring_out, chunk_size).unwrap();
                    assert_eq!(
                        ring_out, expected,
                        "tail_non_seekable n={n} chunk={chunk_size} data={data:?}"
                    );
                }
            }
        }

        // Verify multi-chunk (> 64 KiB) file streaming for head, tail, and wc.
        let mut big = Vec::with_capacity(200_000);
        for i in 0..5_000 {
            let _ = writeln!(big, "row-{i:05} alpha beta gamma delta epsilon");
        }
        fs::write(&path, &big).unwrap();

        let (code, head_out, err) = run_handled("head", &["-n", "3", "lines.txt"], &dir, &[]);
        assert_eq!(code, 0);
        assert!(err.is_empty());
        assert_eq!(
            head_out,
            b"row-00000 alpha beta gamma delta epsilon\nrow-00001 alpha beta gamma delta epsilon\nrow-00002 alpha beta gamma delta epsilon\n"
        );

        let (code, tail_out, err) = run_handled("tail", &["-n", "2", "lines.txt"], &dir, &[]);
        assert_eq!(code, 0);
        assert!(err.is_empty());
        assert_eq!(
            tail_out,
            b"row-04998 alpha beta gamma delta epsilon\nrow-04999 alpha beta gamma delta epsilon\n"
        );

        let expected_wc = format!("5000 30000 {} lines.txt\n", big.len());
        let (code, wc_out, err) = run_handled("wc", &["lines.txt"], &dir, &[]);
        assert_eq!(code, 0);
        assert!(err.is_empty());
        assert_eq!(String::from_utf8(wc_out).unwrap(), expected_wc);

        let _ = fs::remove_dir_all(&dir);
    }
}
