use std::collections::BTreeMap;
use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::mpsc;

use axish_core::config::{is_null_device, RuntimeConfig};
use axish_win32::lock::describe_file_locks;
use axish_win32::runner::resolve_program;
use axish_win32::time::modified;
use ignore::{WalkBuilder, WalkState};

use crate::{blocked_outcome, msys_to_windows, BuiltinOutcome};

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

fn err_with_lock_hint(op: &str, path: &Path, err: &std::io::Error) -> String {
    if err.raw_os_error() == Some(32) {
        if let Some(locks) = describe_file_locks(path) {
            return format!("{op}: {}: {err} [locked by: {locks}]\n", path.display());
        }
    }
    format!("{op}: {}: {err}\n", path.display())
}

fn check_allowed_fs_path(raw: &str, path: &Path, config: &RuntimeConfig) -> Result<(), String> {
    if is_null_device(raw) {
        return Ok(());
    }
    config.check_allowed_path(path)
}

fn check_fallback_fs_args(
    args: &[String],
    cwd: &Path,
    config: &RuntimeConfig,
) -> Result<(), String> {
    if config.allowed_directories.is_empty() {
        return Ok(());
    }
    let mut after_double_dash = false;
    for arg in args {
        if !after_double_dash && arg == "--" {
            after_double_dash = true;
            continue;
        }
        if !after_double_dash && (arg == "-" || arg.starts_with('-')) {
            continue;
        }
        let resolved = resolve_path(cwd, arg);
        check_allowed_fs_path(arg, &resolved, config)?;
    }
    Ok(())
}

pub fn run_fs_builtin(
    cmd: &str,
    args: &[String],
    cwd: &Path,
    env: &BTreeMap<String, String>,
    stdin: &[u8],
    config: &RuntimeConfig,
) -> BuiltinOutcome {
    let outcome = match cmd {
        "true" => handled(0, Vec::new(), Vec::new()),
        "false" => handled(1, Vec::new(), Vec::new()),
        "pwd" => handled(0, format!("{}\n", cwd.display()).into_bytes(), Vec::new()),
        "echo" => cmd_echo(args),
        "env" => {
            if !args.is_empty() {
                return BuiltinOutcome::Fallback;
            }
            let mut out = String::new();
            for (k, v) in env {
                out.push_str(&format!("{k}={v}\n"));
            }
            handled(0, out.into_bytes(), Vec::new())
        }
        "which" | "where" => cmd_which(args, cwd, env),
        "cat" => cmd_cat(args, cwd, stdin, config),
        "head" => cmd_head(args, cwd, stdin, config),
        "tail" => cmd_tail(args, cwd, stdin, config),
        "wc" => cmd_wc(args, cwd, stdin, config),
        "ls" | "dir" => cmd_ls(args, cwd, config),
        "fd" => cmd_fd(args, cwd, config),
        "stat" => cmd_stat(args, cwd, config),
        "mkdir" => cmd_mkdir(args, cwd, config),
        "touch" => cmd_touch(args, cwd, config),
        "rm" => cmd_rm(args, cwd, config),
        "cp" => cmd_cp(args, cwd, config),
        "mv" => cmd_mv(args, cwd, config),
        _ => BuiltinOutcome::Fallback,
    };
    if matches!(outcome, BuiltinOutcome::Fallback)
        && matches!(
            cmd,
            "cat"
                | "head"
                | "tail"
                | "wc"
                | "ls"
                | "dir"
                | "fd"
                | "stat"
                | "mkdir"
                | "touch"
                | "rm"
                | "cp"
                | "mv"
        )
    {
        if let Err(msg) = check_fallback_fs_args(args, cwd, config) {
            return blocked_outcome(msg);
        }
    }
    outcome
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

type NamedInputs = Vec<(String, Vec<u8>)>;

fn read_inputs(
    files: &[String],
    cwd: &Path,
    stdin: &[u8],
    cmd: &str,
    config: &RuntimeConfig,
) -> Result<(NamedInputs, String), String> {
    if files.is_empty() || (files.len() == 1 && files[0] == "-") {
        return Ok((vec![("-".to_string(), stdin.to_vec())], String::new()));
    }
    let mut resolved = Vec::with_capacity(files.len());
    for f in files {
        if f == "-" {
            resolved.push(None);
            continue;
        }
        let p = resolve_path(cwd, f);
        check_allowed_fs_path(f, &p, config)?;
        resolved.push(Some(p));
    }
    let mut items = Vec::new();
    let mut errs = String::new();
    for (f, p) in files.iter().zip(resolved) {
        let Some(p) = p else {
            items.push(("-".to_string(), stdin.to_vec()));
            continue;
        };
        match fs::read(&p) {
            Ok(bytes) => items.push((f.clone(), bytes)),
            Err(e) => errs.push_str(&err_with_lock_hint(cmd, &p, &e)),
        }
    }
    Ok((items, errs))
}

fn cmd_cat(args: &[String], cwd: &Path, stdin: &[u8], config: &RuntimeConfig) -> BuiltinOutcome {
    let mut number = false;
    let mut files = Vec::new();
    for a in args {
        match a.as_str() {
            "-n" => number = true,
            _ if a.starts_with('-') && a.len() > 1 => return BuiltinOutcome::Fallback,
            _ => files.push(a.clone()),
        }
    }

    let (items, errs) = match read_inputs(&files, cwd, stdin, "cat", config) {
        Ok(res) => res,
        Err(msg) => return blocked_outcome(msg),
    };

    let mut out = Vec::new();
    let mut line_no = 1usize;
    for (_, bytes) in items {
        if !number {
            out.extend_from_slice(&bytes);
        } else {
            let text = String::from_utf8_lossy(&bytes);
            for line in text.split_inclusive('\n') {
                let _ = write!(out, "{line_no:6}\t{line}");
                line_no += 1;
            }
        }
    }
    let code = if errs.is_empty() { 0 } else { 1 };
    handled(code, out, errs.into_bytes())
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

fn cmd_head(args: &[String], cwd: &Path, stdin: &[u8], config: &RuntimeConfig) -> BuiltinOutcome {
    let Some((n, files)) = parse_count_flag(args, 10) else {
        return BuiltinOutcome::Fallback;
    };
    let (items, errs) = match read_inputs(&files, cwd, stdin, "head", config) {
        Ok(res) => res,
        Err(msg) => return blocked_outcome(msg),
    };
    let multi = items.len() > 1;
    let mut out = Vec::new();
    for (idx, (name, bytes)) in items.iter().enumerate() {
        if multi {
            if idx > 0 {
                out.push(b'\n');
            }
            let _ = writeln!(out, "==> {name} <==");
        }
        for line in bytes.split_inclusive(|&b| b == b'\n').take(n) {
            out.extend_from_slice(line);
        }
    }
    handled(if errs.is_empty() { 0 } else { 1 }, out, errs.into_bytes())
}

fn cmd_tail(args: &[String], cwd: &Path, stdin: &[u8], config: &RuntimeConfig) -> BuiltinOutcome {
    let Some((n, files)) = parse_count_flag(args, 10) else {
        return BuiltinOutcome::Fallback;
    };
    let (items, errs) = match read_inputs(&files, cwd, stdin, "tail", config) {
        Ok(res) => res,
        Err(msg) => return blocked_outcome(msg),
    };
    let multi = items.len() > 1;
    let mut out = Vec::new();
    for (idx, (name, bytes)) in items.iter().enumerate() {
        if multi {
            if idx > 0 {
                out.push(b'\n');
            }
            let _ = writeln!(out, "==> {name} <==");
        }
        let lines: Vec<&[u8]> = bytes.split_inclusive(|&b| b == b'\n').collect();
        let skip = lines.len().saturating_sub(n);
        for line in &lines[skip..] {
            out.extend_from_slice(line);
        }
    }
    handled(if errs.is_empty() { 0 } else { 1 }, out, errs.into_bytes())
}

fn cmd_wc(args: &[String], cwd: &Path, stdin: &[u8], config: &RuntimeConfig) -> BuiltinOutcome {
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

    let (items, errs) = match read_inputs(&files, cwd, stdin, "wc", config) {
        Ok(res) => res,
        Err(msg) => return blocked_outcome(msg),
    };

    let flags = WcFlags {
        lines: show_l,
        words: show_w,
        bytes: show_c,
    };
    let mut out = Vec::new();
    let (mut tot_l, mut tot_w, mut tot_c) = (0usize, 0usize, 0usize);
    for (name, bytes) in &items {
        let l = bytes.iter().filter(|&&b| b == b'\n').count();
        let w = String::from_utf8_lossy(bytes).split_whitespace().count();
        let c = bytes.len();
        tot_l += l;
        tot_w += w;
        tot_c += c;
        format_wc_line(
            &mut out,
            flags,
            (l, w, c),
            if name == "-" && items.len() == 1 {
                None
            } else {
                Some(name.as_str())
            },
        );
    }
    if files.len() > 1 {
        format_wc_line(&mut out, flags, (tot_l, tot_w, tot_c), Some("total"));
    }
    handled(if errs.is_empty() { 0 } else { 1 }, out, errs.into_bytes())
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
fn cmd_ls(args: &[String], cwd: &Path, config: &RuntimeConfig) -> BuiltinOutcome {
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
                    _ => return BuiltinOutcome::Fallback,
                }
            }
        } else {
            targets.push(a.clone());
        }
    }
    if targets.is_empty() {
        targets.push(".".to_string());
    }

    for t in &targets {
        let p = resolve_path(cwd, t);
        if let Err(msg) = check_allowed_fs_path(t, &p, config) {
            return blocked_outcome(msg);
        }
    }

    let mut out = Vec::new();
    let mut err = Vec::new();
    let mut code = 0;

    // Like GNU ls: files first, then the folders, each group sorted.
    targets.sort();
    let (files, folders): (Vec<_>, Vec<_>) =
        targets.iter().partition(|t| resolve_path(cwd, t).is_file());
    for t in files.into_iter().chain(folders) {
        let p = resolve_path(cwd, t);
        if p.is_file() {
            if long {
                if let Ok(meta) = p.metadata() {
                    let _ = writeln!(out, "{:>10}  {}  {t}", meta.len(), modified(&meta));
                }
            } else {
                let _ = writeln!(out, "{t}");
            }
            continue;
        }
        match fs::read_dir(&p) {
            Ok(rd) => {
                if targets.len() > 1 {
                    if !out.is_empty() {
                        out.push(b'\n');
                    }
                    let _ = writeln!(out, "{t}:");
                }
                let mut entries: Vec<_> = rd.filter_map(Result::ok).collect();
                entries.sort_by_key(|e| e.file_name());
                for entry in entries {
                    let name = entry.file_name().to_string_lossy().into_owned();
                    if !all && name.starts_with('.') {
                        continue;
                    }
                    let is_dir = entry.file_type().map(|ft| ft.is_dir()).unwrap_or(false);
                    let mark = if is_dir && mark_folders { "/" } else { "" };
                    if long {
                        let (size, time) = entry
                            .metadata()
                            .map(|m| (m.len(), modified(&m)))
                            .unwrap_or_default();
                        let kind = if is_dir { "DIR " } else { "FILE" };
                        let _ = writeln!(out, "{kind}  {size:>10}  {time}  {name}{mark}");
                    } else {
                        let _ = writeln!(out, "{name}{mark}");
                    }
                }
            }
            Err(e) => {
                code = 2;
                err.extend_from_slice(format!("ls: {t}: {e}\n").as_bytes());
            }
        }
    }

    handled(code, out, err)
}

fn cmd_fd(args: &[String], cwd: &Path, config: &RuntimeConfig) -> BuiltinOutcome {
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
                    return BuiltinOutcome::Fallback;
                };
                ext_filter = Some(e.trim_start_matches('.').to_ascii_lowercase());
            }
            "-t" | "--type" => {
                i += 1;
                let Some(t) = args.get(i).and_then(|s| s.chars().next()) else {
                    return BuiltinOutcome::Fallback;
                };
                if t != 'f' && t != 'd' {
                    return BuiltinOutcome::Fallback;
                }
                type_filter = Some(t);
            }
            a if a.starts_with('-') => return BuiltinOutcome::Fallback,
            _ => positional.push(args[i].clone()),
        }
        i += 1;
    }

    let pattern = positional.first().map(|s| s.to_ascii_lowercase());
    let root = positional
        .get(1)
        .map(|p| resolve_path(cwd, p))
        .unwrap_or_else(|| cwd.to_path_buf());

    if let Err(msg) = config.check_allowed_path(&root) {
        return blocked_outcome(msg);
    }

    if !root.exists() {
        return handled(
            1,
            Vec::new(),
            format!("fd: {}: No such file or directory\n", root.display()).into_bytes(),
        );
    }

    let mut wb = WalkBuilder::new(&root);
    wb.hidden(!hidden);
    if no_ignore {
        wb.ignore(false)
            .git_ignore(false)
            .git_global(false)
            .git_exclude(false);
    }

    let (tx, rx) = mpsc::channel::<PathBuf>();
    wb.build_parallel().run(|| {
        let tx = tx.clone();
        let pattern = pattern.clone();
        let ext_filter = ext_filter.clone();
        let root_ref = root.clone();
        Box::new(move |entry| {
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
            let _ = tx.send(dent.path().to_path_buf());
            WalkState::Continue
        })
    });
    drop(tx);

    let mut items: Vec<PathBuf> = rx.into_iter().collect();
    items.sort();
    let mut out = Vec::new();
    for p in items {
        let rel = p.strip_prefix(cwd).unwrap_or(&p);
        out.extend_from_slice(rel.to_string_lossy().as_bytes());
        out.push(b'\n');
    }
    handled(0, out, Vec::new())
}

fn cmd_stat(args: &[String], cwd: &Path, config: &RuntimeConfig) -> BuiltinOutcome {
    if args.is_empty() || args.iter().any(|a| a.starts_with('-')) {
        return BuiltinOutcome::Fallback;
    }
    let resolved: Vec<(&String, PathBuf)> =
        args.iter().map(|a| (a, resolve_path(cwd, a))).collect();
    for (a, p) in &resolved {
        if let Err(msg) = check_allowed_fs_path(a, p, config) {
            return blocked_outcome(msg);
        }
    }
    let mut out = Vec::new();
    let mut err = Vec::new();
    let mut code = 0;
    for (a, p) in resolved {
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

fn cmd_mkdir(args: &[String], cwd: &Path, config: &RuntimeConfig) -> BuiltinOutcome {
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
    let resolved: Vec<(String, PathBuf)> = dirs
        .into_iter()
        .map(|d| {
            let p = resolve_path(cwd, &d);
            (d, p)
        })
        .collect();
    for (d, p) in &resolved {
        if let Err(msg) = check_allowed_fs_path(d, p, config) {
            return blocked_outcome(msg);
        }
    }
    let mut err = Vec::new();
    let mut code = 0;
    for (d, p) in resolved {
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

fn cmd_touch(args: &[String], cwd: &Path, config: &RuntimeConfig) -> BuiltinOutcome {
    if args.is_empty() || args.iter().any(|a| a.starts_with('-')) {
        return BuiltinOutcome::Fallback;
    }
    let resolved: Vec<(&String, PathBuf)> =
        args.iter().map(|f| (f, resolve_path(cwd, f))).collect();
    for (f, p) in &resolved {
        if let Err(msg) = check_allowed_fs_path(f, p, config) {
            return blocked_outcome(msg);
        }
    }
    let mut err = Vec::new();
    let mut code = 0;
    for (f, p) in resolved {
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

fn cmd_rm(args: &[String], cwd: &Path, config: &RuntimeConfig) -> BuiltinOutcome {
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
    let resolved: Vec<(String, PathBuf)> = targets
        .into_iter()
        .map(|t| {
            let p = resolve_path(cwd, &t);
            (t, p)
        })
        .collect();
    for (t, p) in &resolved {
        if let Err(msg) = check_allowed_fs_path(t, p, config) {
            return blocked_outcome(msg);
        }
    }
    let mut err = Vec::new();
    let mut code = 0;
    for (t, p) in resolved {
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

fn copy_dir_recursive(src: &Path, dst: &Path, config: &RuntimeConfig) -> Result<(), CopyError> {
    config.check_allowed_path(src).map_err(CopyError::Blocked)?;
    config.check_allowed_path(dst).map_err(CopyError::Blocked)?;
    fs::create_dir_all(dst).map_err(CopyError::Io)?;
    for entry in fs::read_dir(src).map_err(CopyError::Io)? {
        let entry = entry.map_err(CopyError::Io)?;
        let entry_path = entry.path();
        config
            .check_allowed_path(&entry_path)
            .map_err(CopyError::Blocked)?;
        let ty = entry.file_type().map_err(CopyError::Io)?;
        let dst_path = dst.join(entry.file_name());
        config
            .check_allowed_path(&dst_path)
            .map_err(CopyError::Blocked)?;
        if ty.is_dir() {
            copy_dir_recursive(&entry_path, &dst_path, config)?;
        } else {
            fs::copy(&entry_path, &dst_path).map_err(CopyError::Io)?;
        }
    }
    Ok(())
}

enum CopyError {
    Blocked(String),
    Io(std::io::Error),
}

fn cmd_cp(args: &[String], cwd: &Path, config: &RuntimeConfig) -> BuiltinOutcome {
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
    if let Err(msg) = check_allowed_fs_path(&paths[0], &src, config) {
        return blocked_outcome(msg);
    }
    if let Err(msg) = check_allowed_fs_path(&paths[1], &dst, config) {
        return blocked_outcome(msg);
    }
    if dst.is_dir() {
        if let Some(name) = src.file_name() {
            dst = dst.join(name);
            if let Err(msg) = config.check_allowed_path(&dst) {
                return blocked_outcome(msg);
            }
        }
    }
    let res = if src.is_dir() {
        if recursive {
            copy_dir_recursive(&src, &dst, config)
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
        fs::copy(&src, &dst).map(|_| ()).map_err(CopyError::Io)
    };
    match res {
        Ok(()) => handled(0, Vec::new(), Vec::new()),
        Err(CopyError::Blocked(msg)) => blocked_outcome(msg),
        Err(CopyError::Io(e)) => handled(
            1,
            Vec::new(),
            err_with_lock_hint("cp", &src, &e).into_bytes(),
        ),
    }
}

fn cmd_mv(args: &[String], cwd: &Path, config: &RuntimeConfig) -> BuiltinOutcome {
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
    if let Err(msg) = check_allowed_fs_path(&paths[0], &src, config) {
        return blocked_outcome(msg);
    }
    if let Err(msg) = check_allowed_fs_path(&paths[1], &dst, config) {
        return blocked_outcome(msg);
    }
    if dst.is_dir() {
        if let Some(name) = src.file_name() {
            dst = dst.join(name);
            if let Err(msg) = config.check_allowed_path(&dst) {
                return blocked_outcome(msg);
            }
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

        let cfg = RuntimeConfig::default();
        let BuiltinOutcome::Handled {
            exit_code, stderr, ..
        } = run_fs_builtin(
            "cat",
            &[path.to_string_lossy().into_owned()],
            &dir,
            &BTreeMap::new(),
            &[],
            &cfg,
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
    fn fs_builtins_enforce_allowed_directories_for_all_operations() {
        let root = std::env::temp_dir().join(format!("axish-fsallow-{}", std::process::id()));
        let work = root.join("work");
        let sibling = root.join("other");
        let _ = fs::remove_dir_all(&root);
        fs::create_dir_all(&work).unwrap();
        fs::create_dir_all(&sibling).unwrap();
        fs::write(work.join("inside.txt"), "hello\n").unwrap();
        let secret = sibling.join("secret.txt");
        fs::write(&secret, "top-secret\n").unwrap();

        let cfg = RuntimeConfig {
            allowed_directories: vec![work.to_string_lossy().into_owned()],
            ..Default::default()
        };
        let env = BTreeMap::new();
        let abs_secret = secret.to_string_lossy().into_owned();
        let abs_new = sibling.join("created.txt").to_string_lossy().into_owned();

        let cases: &[(&str, Vec<String>)] = &[
            ("cat", vec!["../other/secret.txt".into()]),
            ("cat", vec![abs_secret.clone()]),
            ("cat", vec!["-A".into(), "../other/secret.txt".into()]),
            (
                "head",
                vec!["-n".into(), "1".into(), "../other/secret.txt".into()],
            ),
            (
                "tail",
                vec!["-n".into(), "1".into(), "../other/secret.txt".into()],
            ),
            ("wc", vec!["-l".into(), "../other/secret.txt".into()]),
            ("ls", vec!["../other".into()]),
            ("fd", vec!["secret".into(), "../other".into()]),
            ("stat", vec!["../other/secret.txt".into()]),
            ("mkdir", vec!["../other/newdir".into()]),
            ("touch", vec![abs_new.clone()]),
            ("rm", vec!["../other/secret.txt".into()]),
            (
                "cp",
                vec!["inside.txt".into(), "../other/copied.txt".into()],
            ),
            (
                "cp",
                vec!["../other/secret.txt".into(), "stolen.txt".into()],
            ),
            ("mv", vec!["inside.txt".into(), "../other/moved.txt".into()]),
            (
                "mv",
                vec!["../other/secret.txt".into(), "stolen.txt".into()],
            ),
        ];

        for (cmd, args) in cases {
            let BuiltinOutcome::Handled {
                exit_code,
                stdout,
                stderr,
                route,
            } = run_fs_builtin(cmd, args, &work, &env, &[], &cfg)
            else {
                panic!("expected blocked outcome for {cmd} {args:?}, got Fallback");
            };
            assert_eq!(
                exit_code,
                axish_core::config::BLOCKED_EXIT_CODE,
                "{cmd} {args:?}"
            );
            assert_eq!(route, "blocked", "{cmd} {args:?}");
            assert!(stdout.is_empty(), "{cmd} {args:?}");
            assert!(
                String::from_utf8_lossy(&stderr).contains("[AXI: blocked_directory]"),
                "{cmd} {args:?}"
            );
        }

        // Verify none of the blocked operations modified or created files outside work.
        assert!(secret.exists());
        assert!(!sibling.join("newdir").exists());
        assert!(!sibling.join("created.txt").exists());
        assert!(!sibling.join("copied.txt").exists());
        assert!(!sibling.join("moved.txt").exists());
        assert!(!work.join("stolen.txt").exists());

        // Operations inside allowed_directories still succeed, including creating new files/dirs.
        for (cmd, args) in [
            ("mkdir", vec!["-p".into(), "sub/nested".into()]),
            ("touch", vec!["sub/nested/new.txt".into()]),
            (
                "cp",
                vec!["inside.txt".into(), "sub/nested/copy.txt".into()],
            ),
            ("cat", vec!["sub/nested/copy.txt".into()]),
        ] {
            let BuiltinOutcome::Handled { exit_code, .. } =
                run_fs_builtin(cmd, &args, &work, &env, &[], &cfg)
            else {
                panic!("expected handled outcome for allowed {cmd} {args:?}");
            };
            assert_eq!(exit_code, 0, "{cmd} {args:?}");
        }

        let _ = fs::remove_dir_all(&root);
    }
}
