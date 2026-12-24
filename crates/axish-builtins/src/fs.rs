use std::collections::{BTreeMap, VecDeque};
use std::fs::{self, File};
use std::io::{self, BufRead, BufReader, Cursor, Read, Write};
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

/// Visits each requested input (stdin or file path) as a streaming `Read` without loading the
/// entire file into memory. Returns `(had_error, stopped_early)`.
fn for_each_input<F>(
    files: &[String],
    cwd: &Path,
    mut stdin: Option<&mut dyn Read>,
    cmd: &str,
    stderr: &mut dyn Write,
    mut visit: F,
) -> bool
where
    F: FnMut(&str, &mut InputSource<'_>) -> bool,
{
    if files.is_empty() || (files.len() == 1 && files[0] == "-") {
        let mut empty = io::empty();
        let mut src = match stdin.take() {
            Some(r) => InputSource::Stdin(r),
            None => InputSource::Stdin(&mut empty),
        };
        let _ = visit("-", &mut src);
        return false;
    }
    let mut had_err = false;
    for f in files {
        if f == "-" {
            let mut empty = io::empty();
            let mut src = match stdin.take() {
                Some(r) => InputSource::Stdin(r),
                None => InputSource::Stdin(&mut empty),
            };
            if !visit("-", &mut src) {
                break;
            }
            continue;
        }
        let p = resolve_path(cwd, f);
        match File::open(&p) {
            Ok(file) => {
                let mut src = InputSource::File(file);
                if !visit(f, &mut src) {
                    break;
                }
            }
            Err(e) => {
                had_err = true;
                let _ = stderr.write_all(err_with_lock_hint(cmd, &p, &e).as_bytes());
            }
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
        let mut reader = BufReader::new(src);
        let mut line = Vec::new();
        for _ in 0..n {
            if stop() {
                return false;
            }
            line.clear();
            match reader.read_until(b'\n', &mut line) {
                Ok(0) => break,
                Ok(_) => {
                    if !write_all_checked(stdout, &line) {
                        return false;
                    }
                }
                Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
                Err(_) => break,
            }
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
        let (mut l, mut w, mut c) = (0usize, 0usize, 0usize);
        if !show_w {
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
                    }
                    Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
                    Err(_) => break,
                }
            }
        } else {
            let mut reader = BufReader::new(src);
            let mut line = Vec::new();
            loop {
                if stop() {
                    stopped = true;
                    return false;
                }
                line.clear();
                match reader.read_until(b'\n', &mut line) {
                    Ok(0) => break,
                    Ok(n) => {
                        c += n;
                        if line.ends_with(b"\n") {
                            l += 1;
                        }
                        w += String::from_utf8_lossy(&line).split_whitespace().count();
                    }
                    Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
                    Err(_) => break,
                }
            }
        }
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
    }
}
