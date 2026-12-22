use std::collections::BTreeSet;
use std::path::{Path, PathBuf};
use std::sync::mpsc;

use axish_core::config::RuntimeConfig;
use grep_printer::StandardBuilder;
use grep_regex::{RegexMatcher, RegexMatcherBuilder};
use grep_searcher::sinks::UTF8;
use grep_searcher::{BinaryDetection, Searcher, SearcherBuilder, Sink};
use ignore::overrides::OverrideBuilder;
use ignore::types::TypesBuilder;
use ignore::{WalkBuilder, WalkState};

use crate::{blocked_outcome, msys_to_windows, BuiltinOutcome};

#[derive(Debug, Default)]
struct RgOpts {
    patterns: Vec<String>,
    paths: Vec<PathBuf>,
    explicit_dot: bool,
    line_number: Option<bool>,
    with_filename: Option<bool>,
    ignore_case: bool,
    smart_case: bool,
    fixed_strings: bool,
    word_regexp: bool,
    files_with_matches: bool,
    count: bool,
    files_only: bool,
    quiet: bool,
    hidden: bool,
    no_ignore: bool,
    before_context: usize,
    after_context: usize,
    max_count: Option<u64>,
    globs: Vec<String>,
    types: Vec<String>,
    types_not: Vec<String>,
}

fn parse_rg_args(args: &[String]) -> Option<Result<RgOpts, String>> {
    let mut opts = RgOpts::default();
    let mut positional = Vec::new();
    let mut after_double_dash = false;
    let mut i = 0;

    while i < args.len() {
        let a = &args[i];
        if !after_double_dash && a == "--" {
            after_double_dash = true;
            i += 1;
            continue;
        }
        if !after_double_dash && a.starts_with('-') && a.len() > 1 {
            // Check explicit long flags first
            if a.starts_with("--") {
                let (flag, val) = match a.split_once('=') {
                    Some((f, v)) => (f, Some(v)),
                    None => (a.as_str(), None),
                };
                match flag {
                    "--line-number" => opts.line_number = Some(true),
                    "--no-line-number" => opts.line_number = Some(false),
                    "--with-filename" => opts.with_filename = Some(true),
                    "--no-filename" => opts.with_filename = Some(false),
                    "--ignore-case" => opts.ignore_case = true,
                    "--case-sensitive" => {
                        opts.ignore_case = false;
                        opts.smart_case = false;
                    }
                    "--smart-case" => opts.smart_case = true,
                    "--fixed-strings" => opts.fixed_strings = true,
                    "--word-regexp" => opts.word_regexp = true,
                    "--files-with-matches" => opts.files_with_matches = true,
                    "--count" => opts.count = true,
                    "--files" => opts.files_only = true,
                    "--quiet" => opts.quiet = true,
                    "--hidden" => opts.hidden = true,
                    "--no-ignore" => opts.no_ignore = true,
                    "--no-heading" => {}
                    "--color" => {
                        let v = match val {
                            Some(v) => v,
                            None => {
                                i += 1;
                                args.get(i)?.as_str()
                            }
                        };
                        if v != "never" && v != "auto" {
                            return None;
                        }
                    }
                    "--context" | "--after-context" | "--before-context" | "--max-count"
                    | "--glob" | "--type" | "--type-not" | "--regexp" => {
                        let v = match val {
                            Some(v) => v.to_string(),
                            None => {
                                i += 1;
                                args.get(i)?.clone()
                            }
                        };
                        match flag {
                            "--context" => {
                                let n = match v.parse::<usize>() {
                                    Ok(n) => n,
                                    Err(_) => {
                                        return Some(Err(format!("invalid --context value: {v}")))
                                    }
                                };
                                opts.before_context = n;
                                opts.after_context = n;
                            }
                            "--after-context" => {
                                opts.after_context = match v.parse() {
                                    Ok(n) => n,
                                    Err(_) => {
                                        return Some(Err(format!(
                                            "invalid --after-context value: {v}"
                                        )))
                                    }
                                };
                            }
                            "--before-context" => {
                                opts.before_context = match v.parse() {
                                    Ok(n) => n,
                                    Err(_) => {
                                        return Some(Err(format!(
                                            "invalid --before-context value: {v}"
                                        )))
                                    }
                                };
                            }
                            "--max-count" => {
                                opts.max_count = match v.parse() {
                                    Ok(n) => Some(n),
                                    Err(_) => {
                                        return Some(Err(format!("invalid --max-count value: {v}")))
                                    }
                                };
                            }
                            "--glob" => opts.globs.push(v),
                            "--type" => opts.types.push(v),
                            "--type-not" => opts.types_not.push(v),
                            "--regexp" => opts.patterns.push(v),
                            _ => unreachable!(),
                        }
                    }
                    _ => return None, // Unsupported long flag -> transparent fallback to real rg.exe
                }
                i += 1;
                continue;
            }

            // Short flags (can be bundled, e.g., -ni, or take a value like -g, -C, -n)
            let bytes = a.as_bytes();
            let mut j = 1;
            while j < bytes.len() {
                match bytes[j] {
                    b'n' => opts.line_number = Some(true),
                    b'N' => opts.line_number = Some(false),
                    b'H' => opts.with_filename = Some(true),
                    b'h' => opts.with_filename = Some(false),
                    b'i' => opts.ignore_case = true,
                    b's' => {
                        opts.ignore_case = false;
                        opts.smart_case = false;
                    }
                    b'S' => opts.smart_case = true,
                    b'F' => opts.fixed_strings = true,
                    b'w' => opts.word_regexp = true,
                    b'l' => opts.files_with_matches = true,
                    b'c' => opts.count = true,
                    b'q' => opts.quiet = true,
                    b'.' => opts.hidden = true,
                    b'u' => opts.no_ignore = true,
                    b'C' | b'A' | b'B' | b'm' | b'g' | b't' | b'T' | b'e' => {
                        let ch = bytes[j];
                        let val = if j + 1 < bytes.len() {
                            a[j + 1..].to_string()
                        } else {
                            i += 1;
                            args.get(i)?.clone()
                        };
                        match ch {
                            b'C' => {
                                let n = match val.parse::<usize>() {
                                    Ok(n) => n,
                                    Err(_) => return Some(Err(format!("invalid -C value: {val}"))),
                                };
                                opts.before_context = n;
                                opts.after_context = n;
                            }
                            b'A' => {
                                opts.after_context = match val.parse() {
                                    Ok(n) => n,
                                    Err(_) => return Some(Err(format!("invalid -A value: {val}"))),
                                };
                            }
                            b'B' => {
                                opts.before_context = match val.parse() {
                                    Ok(n) => n,
                                    Err(_) => return Some(Err(format!("invalid -B value: {val}"))),
                                };
                            }
                            b'm' => {
                                opts.max_count = match val.parse() {
                                    Ok(n) => Some(n),
                                    Err(_) => return Some(Err(format!("invalid -m value: {val}"))),
                                };
                            }
                            b'g' => opts.globs.push(val),
                            b't' => opts.types.push(val),
                            b'T' => opts.types_not.push(val),
                            b'e' => opts.patterns.push(val),
                            _ => unreachable!(),
                        }
                        break;
                    }
                    _ => return None, // Unsupported short flag -> fallback
                }
                j += 1;
            }
            i += 1;
            continue;
        }

        positional.push(a.clone());
        i += 1;
    }

    if opts.files_only {
        for p in positional {
            opts.paths.push(PathBuf::from(p));
        }
    } else if opts.patterns.is_empty() {
        if positional.is_empty() {
            return None; // Let real rg print help or read stdin
        }
        opts.patterns.push(positional.remove(0));
        for p in positional {
            opts.paths.push(PathBuf::from(p));
        }
    } else {
        for p in positional {
            opts.paths.push(PathBuf::from(p));
        }
    }

    opts.explicit_dot = opts.paths.len() == 1 && opts.paths[0] == Path::new(".");

    // Standard ripgrep default: `-n` is not forced when piped unless requested; we preserve explicit choice,
    // and default `with_filename` to true if searching multiple paths or a directory.
    Some(Ok(opts))
}

/// What one search reads.
#[derive(Clone, Copy)]
enum Source<'a> {
    File(&'a Path),
    Text(&'a [u8]),
}

fn search<S: Sink>(searcher: &mut Searcher, matcher: &RegexMatcher, source: Source, sink: S) {
    // Like rg without messages: a file that cannot be read has no matches.
    let _ = match source {
        Source::File(path) => searcher.search_path(matcher, path, sink),
        Source::Text(text) => searcher.search_slice(matcher, text, sink),
    };
}

/// Output and number of matches of one file, or `None` without a match. With `-c`, `-l` and `-q`
/// the output is empty.
fn search_one(
    searcher: &mut Searcher,
    matcher: &RegexMatcher,
    opts: &RgOpts,
    source: Source,
    label: Option<&Path>,
) -> Option<(Vec<u8>, u64)> {
    let mut out = Vec::new();
    let mut count = 0;
    if opts.count || opts.files_with_matches || opts.quiet {
        let limit = if opts.count { opts.max_count } else { Some(1) };
        let sink = UTF8(|_, _| {
            count += 1;
            Ok(limit.is_none_or(|limit| count < limit))
        });
        search(searcher, matcher, source, sink);
    } else {
        let mut printer = StandardBuilder::new()
            .path(label.is_some())
            .build_no_color(&mut out);
        match label {
            Some(label) => {
                let sink = printer.sink_with_path(matcher, label);
                search(searcher, matcher, source, sink);
            }
            None => {
                let sink = printer.sink(matcher);
                search(searcher, matcher, source, sink);
            }
        }
    }
    (count > 0 || !out.is_empty()).then_some((out, count))
}

fn resolve_rg_path(cwd: &Path, raw: &Path) -> PathBuf {
    let normalized = msys_to_windows(&raw.to_string_lossy());
    let p = Path::new(&normalized);
    if p.is_absolute() {
        p.to_path_buf()
    } else {
        cwd.join(p)
    }
}

/// Validates that `cwd` and every target path referenced in `args` stay inside
/// `config.allowed_directories`. Used by both `run_rg` and daemon/shim `ExecRg`
/// before falling back to external `rg`.
pub fn validate_rg_args_paths(
    args: &[String],
    cwd: &Path,
    config: &RuntimeConfig,
) -> Result<(), String> {
    if config.allowed_directories.is_empty() {
        return Ok(());
    }
    config.check_allowed_path(cwd)?;
    match parse_rg_args(args) {
        Some(Ok(opts)) => {
            for p in &opts.paths {
                if p == Path::new("-") {
                    continue;
                }
                let resolved = resolve_rg_path(cwd, p);
                config.check_allowed_path(&resolved)?;
            }
            Ok(())
        }
        Some(Err(_)) => Ok(()),
        None => validate_rg_fallback_args_paths(args, cwd, config),
    }
}

/// Conservative path validation for `rg` invocations containing flags not handled by the
/// in-process parser, preventing fallback to external `rg` from escaping `allowed_directories`.
fn validate_rg_fallback_args_paths(
    args: &[String],
    cwd: &Path,
    config: &RuntimeConfig,
) -> Result<(), String> {
    let mut after_double_dash = false;
    let mut has_explicit_pattern = false;
    let mut seen_pattern = false;
    let mut i = 0;

    while i < args.len() {
        let a = &args[i];
        if !after_double_dash && a == "--" {
            after_double_dash = true;
            i += 1;
            continue;
        }
        if !after_double_dash && a.starts_with('-') && a.len() > 1 {
            if a.starts_with("--") {
                let (flag, val) = match a.split_once('=') {
                    Some((f, v)) => (f, Some(v)),
                    None => (a.as_str(), None),
                };
                match flag {
                    "--files" => has_explicit_pattern = true,
                    "--regexp" => {
                        has_explicit_pattern = true;
                        if val.is_none() {
                            i += 1;
                        }
                    }
                    "--file" | "--ignore-file" => {
                        if flag == "--file" {
                            has_explicit_pattern = true;
                        }
                        let path_val = match val {
                            Some(v) => Some(v),
                            None => {
                                i += 1;
                                args.get(i).map(String::as_str)
                            }
                        };
                        if let Some(p) = path_val {
                            if p != "-" {
                                config.check_allowed_path(&resolve_rg_path(cwd, Path::new(p)))?;
                            }
                        }
                    }
                    "--context" | "--after-context" | "--before-context" | "--max-count"
                    | "--glob" | "--iglob" | "--type" | "--type-not" | "--type-add" | "--color"
                    | "--colors" | "--encoding" | "--engine" | "--max-columns" | "--max-depth"
                    | "--max-filesize" | "--replace" | "--threads" | "--path-separator"
                    | "--sort" | "--sortr"
                        if val.is_none() =>
                    {
                        i += 1;
                    }
                    _ => {}
                }
            } else {
                let bytes = a.as_bytes();
                let mut j = 1;
                while j < bytes.len() {
                    match bytes[j] {
                        b'e' => {
                            has_explicit_pattern = true;
                            if j + 1 >= bytes.len() {
                                i += 1;
                            }
                            break;
                        }
                        b'f' => {
                            has_explicit_pattern = true;
                            let path_val = if j + 1 < bytes.len() {
                                Some(&a[j + 1..])
                            } else {
                                i += 1;
                                args.get(i).map(String::as_str)
                            };
                            if let Some(p) = path_val {
                                if p != "-" {
                                    config
                                        .check_allowed_path(&resolve_rg_path(cwd, Path::new(p)))?;
                                }
                            }
                            break;
                        }
                        b'C' | b'A' | b'B' | b'm' | b'g' | b't' | b'T' | b'E' | b'M' | b'r'
                        | b'j' => {
                            if j + 1 >= bytes.len() {
                                i += 1;
                            }
                            break;
                        }
                        _ => {}
                    }
                    j += 1;
                }
            }
            i += 1;
            continue;
        }

        if !has_explicit_pattern && !seen_pattern {
            seen_pattern = true;
        } else if a != "-" {
            config.check_allowed_path(&resolve_rg_path(cwd, Path::new(a)))?;
        }
        i += 1;
    }

    Ok(())
}

/// `stdin` is what a pipe or a file gives to the command. Like rg, it is what a search without
/// paths reads.
pub fn run_rg(
    args: &[String],
    cwd: &Path,
    stdin: Option<&[u8]>,
    config: &RuntimeConfig,
) -> BuiltinOutcome {
    if let Err(msg) = validate_rg_args_paths(args, cwd, config) {
        return blocked_outcome(msg);
    }
    let mut opts = match parse_rg_args(args) {
        None => return BuiltinOutcome::Fallback,
        Some(Err(msg)) => {
            return BuiltinOutcome::Handled {
                exit_code: 2,
                stdout: Vec::new(),
                stderr: format!("rg: {msg}\n").into_bytes(),
                route: "rg-inproc",
            }
        }
        Some(Ok(o)) => o,
    };
    let piped = match (opts.paths.as_slice(), stdin) {
        ([], Some(text)) if !opts.files_only => Some(text),
        ([dash], text) if dash == Path::new("-") => Some(text.unwrap_or_default()),
        _ => None,
    };
    if opts.paths.is_empty() {
        opts.paths.push(PathBuf::from("."));
    }

    let resolved_paths: Vec<PathBuf> = opts.paths.iter().map(|p| resolve_rg_path(cwd, p)).collect();

    // Like rg: report the missing paths and search the others.
    let (resolved_paths, missing): (Vec<PathBuf>, Vec<PathBuf>) = resolved_paths
        .into_iter()
        .partition(|p| piped.is_some() || p.exists());
    let errors: String = missing
        .iter()
        .map(|p| format!("rg: {}: No such file or directory\n", p.display()))
        .collect();
    if resolved_paths.is_empty() {
        return BuiltinOutcome::Handled {
            exit_code: 2,
            stdout: Vec::new(),
            stderr: errors.into_bytes(),
            route: "rg-inproc",
        };
    }

    let multiple_targets = opts.paths.len() > 1 || resolved_paths.iter().any(|p| p.is_dir());
    let show_path = opts.with_filename.unwrap_or(multiple_targets);

    let mut walk_builder = WalkBuilder::new(&resolved_paths[0]);
    for extra in &resolved_paths[1..] {
        walk_builder.add(extra);
    }
    walk_builder.hidden(!opts.hidden);
    if opts.no_ignore {
        walk_builder
            .ignore(false)
            .git_ignore(false)
            .git_global(false)
            .git_exclude(false);
    }

    if !opts.globs.is_empty() {
        let mut ov = OverrideBuilder::new(cwd);
        for g in &opts.globs {
            if let Err(e) = ov.add(g) {
                return BuiltinOutcome::Handled {
                    exit_code: 2,
                    stdout: Vec::new(),
                    stderr: format!("rg: invalid glob '{g}': {e}\n").into_bytes(),
                    route: "rg-inproc",
                };
            }
        }
        match ov.build() {
            Ok(built) => {
                walk_builder.overrides(built);
            }
            Err(e) => {
                return BuiltinOutcome::Handled {
                    exit_code: 2,
                    stdout: Vec::new(),
                    stderr: format!("rg: glob build error: {e}\n").into_bytes(),
                    route: "rg-inproc",
                };
            }
        }
    }

    if !opts.types.is_empty() || !opts.types_not.is_empty() {
        let mut tb = TypesBuilder::new();
        tb.add_defaults();
        for t in &opts.types {
            tb.select(t);
        }
        for t in &opts.types_not {
            tb.negate(t);
        }
        match tb.build() {
            Ok(types) => {
                walk_builder.types(types);
            }
            Err(e) => {
                return BuiltinOutcome::Handled {
                    exit_code: 2,
                    stdout: Vec::new(),
                    stderr: format!("rg: type error: {e}\n").into_bytes(),
                    route: "rg-inproc",
                };
            }
        }
    }

    if opts.files_only {
        return run_files_only(walk_builder, cwd, opts.explicit_dot, errors);
    }

    let mut regex_builder = RegexMatcherBuilder::new();
    regex_builder
        .case_insensitive(opts.ignore_case)
        .case_smart(opts.smart_case)
        .fixed_strings(opts.fixed_strings)
        .word(opts.word_regexp);

    let matcher = match regex_builder.build_many(&opts.patterns) {
        Ok(m) => m,
        Err(e) => {
            return BuiltinOutcome::Handled {
                exit_code: 2,
                stdout: Vec::new(),
                stderr: format!("rg: regex error: {e}\n").into_bytes(),
                route: "rg-inproc",
            };
        }
    };

    let mut searcher_builder = SearcherBuilder::new();
    searcher_builder
        .binary_detection(BinaryDetection::quit(b'\x00'))
        // The UTF8 sink used by -c/-l/-q errors out unless line numbers are enabled.
        .line_number(
            opts.line_number.unwrap_or(false)
                || opts.before_context > 0
                || opts.after_context > 0
                || opts.count
                || opts.files_with_matches
                || opts.quiet,
        )
        .before_context(opts.before_context)
        .after_context(opts.after_context)
        .max_matches(opts.max_count);

    if let Some(text) = piped {
        let label = Path::new("<stdin>");
        let shown = (opts.with_filename == Some(true)).then_some(label);
        let mut searcher = searcher_builder.build();
        let found = search_one(&mut searcher, &matcher, &opts, Source::Text(text), shown);
        let stdout = match &found {
            Some(_) if opts.quiet => Vec::new(),
            Some(_) if opts.files_with_matches => b"<stdin>\n".to_vec(),
            Some((_, count)) if opts.count => match shown {
                Some(_) => format!("<stdin>:{count}\n").into_bytes(),
                None => format!("{count}\n").into_bytes(),
            },
            Some((out, _)) => out.clone(),
            None => Vec::new(),
        };
        return BuiltinOutcome::Handled {
            exit_code: i32::from(found.is_none()),
            stdout,
            stderr: Vec::new(),
            route: "rg-inproc",
        };
    }

    let (tx, rx) = mpsc::channel::<(PathBuf, Vec<u8>, u64)>();
    walk_builder.build_parallel().run(|| {
        let tx = tx.clone();
        let matcher = matcher.clone();
        let mut searcher = searcher_builder.build();
        let opts = &opts;

        Box::new(move |entry| {
            let Ok(dent) = entry else {
                return WalkState::Continue;
            };
            if !dent.file_type().is_some_and(|ft| ft.is_file()) {
                return WalkState::Continue;
            }
            let path = dent.path();
            let label = show_path.then(|| display_path(path, cwd, opts.explicit_dot));
            let source = Source::File(path);
            if let Some((out, count)) =
                search_one(&mut searcher, &matcher, opts, source, label.as_deref())
            {
                let _ = tx.send((path.to_path_buf(), out, count));
                if opts.quiet {
                    return WalkState::Quit;
                }
            }
            WalkState::Continue
        })
    });
    drop(tx);

    let mut results: Vec<(PathBuf, Vec<u8>, u64)> = rx.into_iter().collect();
    if results.is_empty() {
        return BuiltinOutcome::Handled {
            exit_code: if errors.is_empty() { 1 } else { 2 },
            stdout: Vec::new(),
            stderr: errors.into_bytes(),
            route: "rg-inproc",
        };
    }

    if opts.quiet {
        return BuiltinOutcome::Handled {
            exit_code: 0,
            stdout: Vec::new(),
            stderr: Vec::new(),
            route: "rg-inproc",
        };
    }

    results.sort_by(|a, b| a.0.cmp(&b.0));

    let mut stdout = Vec::new();
    let mut seen = BTreeSet::new();
    for (path, buf, count) in results {
        let rel = display_path(&path, cwd, opts.explicit_dot);
        if opts.files_with_matches {
            if seen.insert(rel.clone()) {
                stdout.extend_from_slice(rel.to_string_lossy().as_bytes());
                stdout.push(b'\n');
            }
        } else if opts.count {
            if show_path {
                stdout.extend_from_slice(rel.to_string_lossy().as_bytes());
                stdout.push(b':');
            }
            stdout.extend_from_slice(count.to_string().as_bytes());
            stdout.push(b'\n');
        } else {
            stdout.extend_from_slice(&buf);
        }
    }

    BuiltinOutcome::Handled {
        exit_code: if errors.is_empty() { 0 } else { 2 },
        stdout,
        stderr: errors.into_bytes(),
        route: "rg-inproc",
    }
}

fn run_files_only(
    walk_builder: WalkBuilder,
    cwd: &Path,
    explicit_dot: bool,
    errors: String,
) -> BuiltinOutcome {
    let (tx, rx) = mpsc::channel::<PathBuf>();
    walk_builder.build_parallel().run(|| {
        let tx = tx.clone();
        Box::new(move |entry| {
            if let Ok(dent) = entry {
                if dent.file_type().is_some_and(|ft| ft.is_file()) {
                    let _ = tx.send(dent.path().to_path_buf());
                }
            }
            WalkState::Continue
        })
    });
    drop(tx);

    let mut files: Vec<PathBuf> = rx.into_iter().collect();
    files.sort();
    let mut stdout = Vec::new();
    for f in &files {
        let rel = display_path(f, cwd, explicit_dot);
        stdout.extend_from_slice(rel.to_string_lossy().as_bytes());
        stdout.push(b'\n');
    }

    BuiltinOutcome::Handled {
        exit_code: match (errors.is_empty(), files.is_empty()) {
            (false, _) => 2,
            (true, true) => 1,
            (true, false) => 0,
        },
        stdout,
        stderr: errors.into_bytes(),
        route: "rg-inproc",
    }
}

fn display_path(path: &Path, cwd: &Path, explicit_dot: bool) -> PathBuf {
    let rel = path.strip_prefix(cwd).unwrap_or(path);
    if explicit_dot && rel.is_relative() {
        Path::new(".").join(rel)
    } else {
        rel.to_path_buf()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use axish_win32::runner::{resolve_real_binary, run_command};
    use std::time::Duration;

    #[test]
    fn rg_parity_with_real_rg_on_alternation_gitignore_and_utf8() {
        let Some(real_rg) = resolve_real_binary("rg") else {
            return;
        };

        let dir = std::env::temp_dir().join(format!("axish-rg-parity-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join(".git")).unwrap();
        std::fs::create_dir_all(dir.join("sub")).unwrap();
        std::fs::write(dir.join(".gitignore"), "ignored.txt\n").unwrap();
        std::fs::write(dir.join("ignored.txt"), "ação ignored_match\n").unwrap();
        std::fs::write(
            dir.join("a.txt"),
            "primeira linha\nsegunda ação importante\nterceira linha sem match\n",
        )
        .unwrap();
        std::fs::write(
            dir.join("sub").join("b.txt"),
            "coração bate aqui\noutra linha\n",
        )
        .unwrap();

        let args: Vec<String> = vec!["-n".into(), "ação|coração".into(), ".".into()];

        let cfg = RuntimeConfig::default();
        let BuiltinOutcome::Handled {
            exit_code: our_code,
            stdout: our_out,
            ..
        } = run_rg(&args, &dir, None, &cfg)
        else {
            panic!("expected in-process rg to handle args");
        };

        let real = run_command(
            &real_rg.to_string_lossy(),
            &args,
            Some(&dir),
            None,
            None,
            Duration::from_secs(5),
        )
        .unwrap();

        // Compare sorted lines since parallel rg.exe output order across files is non-deterministic
        let mut our_lines: Vec<String> = String::from_utf8_lossy(&our_out)
            .replace("\r\n", "\n")
            .lines()
            .map(str::to_string)
            .collect();
        let mut real_lines: Vec<String> = String::from_utf8_lossy(&real.stdout)
            .replace("\r\n", "\n")
            .lines()
            .map(str::to_string)
            .collect();
        our_lines.sort();
        real_lines.sort();

        assert_eq!(our_code, real.exit_code);
        assert_eq!(our_lines, real_lines);
        assert!(our_lines.iter().all(|l| !l.contains("ignored.txt")));

        // Verify no-match exit code 1 parity
        let nomatch_args: Vec<String> = vec!["-n".into(), "inexistente_xyz_123".into(), ".".into()];
        let BuiltinOutcome::Handled {
            exit_code: our_nm_code,
            stdout: our_nm_out,
            ..
        } = run_rg(&nomatch_args, &dir, None, &cfg)
        else {
            panic!("expected in-process rg");
        };
        let real_nm = run_command(
            &real_rg.to_string_lossy(),
            &nomatch_args,
            Some(&dir),
            None,
            None,
            Duration::from_secs(5),
        )
        .unwrap();

        let _ = std::fs::remove_dir_all(&dir);
        assert_eq!(our_nm_code, real_nm.exit_code);
        assert_eq!(our_nm_out, real_nm.stdout);
    }

    #[test]
    fn count_files_and_quiet_modes_work_without_line_numbers() {
        let dir = std::env::temp_dir().join(format!("axish-rg-modes-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("a.txt"), "hit\nmiss\nhit\n").unwrap();

        let cfg = RuntimeConfig::default();
        let run = |flag: &str| match run_rg(
            &[flag.into(), "hit".into(), "a.txt".into()],
            &dir,
            None,
            &cfg,
        ) {
            BuiltinOutcome::Handled {
                exit_code, stdout, ..
            } => (exit_code, String::from_utf8(stdout).unwrap()),
            BuiltinOutcome::Fallback => panic!("expected in-process rg for {flag}"),
        };
        let results = [run("-c"), run("-l"), run("-q")];
        let _ = std::fs::remove_dir_all(&dir);
        assert_eq!(
            results,
            [
                (0, "2\n".to_string()),
                (0, "a.txt\n".to_string()),
                (0, String::new())
            ]
        );
    }

    #[test]
    fn run_rg_enforces_allowed_directories_on_target_paths() {
        let root = std::env::temp_dir().join(format!("axish-rg-allow-{}", std::process::id()));
        let work = root.join("work");
        let sibling = root.join("other");
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&work).unwrap();
        std::fs::create_dir_all(&sibling).unwrap();
        std::fs::write(work.join("ok.txt"), "needle inside\n").unwrap();
        std::fs::write(sibling.join("secret.txt"), "needle outside\n").unwrap();

        let cfg = RuntimeConfig {
            allowed_directories: vec![work.to_string_lossy().into_owned()],
            ..Default::default()
        };

        // Searching inside allowed workspace succeeds.
        let BuiltinOutcome::Handled {
            exit_code, stdout, ..
        } = run_rg(
            &["-n".into(), "needle".into(), ".".into()],
            &work,
            None,
            &cfg,
        )
        else {
            panic!("expected handled outcome");
        };
        assert_eq!(exit_code, 0);
        assert!(String::from_utf8_lossy(&stdout).contains("needle inside"));

        // Relative traversal, absolute sibling path, non-existent outside path, and
        // unsupported-flag fallback paths must all be blocked with exit code 126.
        for args in [
            vec!["-n".into(), "needle".into(), "../other".into()],
            vec![
                "-n".into(),
                "needle".into(),
                sibling.to_string_lossy().into_owned(),
            ],
            vec![
                "-n".into(),
                "-e".into(),
                "needle".into(),
                "--".into(),
                "../other/missing.txt".into(),
            ],
            vec!["--pcre2".into(), "needle".into(), "../other".into()],
        ] {
            let BuiltinOutcome::Handled {
                exit_code,
                stdout,
                stderr,
                route,
            } = run_rg(&args, &work, None, &cfg)
            else {
                panic!("expected blocked handled outcome for {args:?}, not Fallback");
            };
            assert_eq!(exit_code, axish_core::config::BLOCKED_EXIT_CODE, "{args:?}");
            assert_eq!(route, "blocked", "{args:?}");
            assert!(stdout.is_empty(), "{args:?}");
            assert!(
                String::from_utf8_lossy(&stderr).contains("[AXI: blocked_directory]"),
                "{args:?}"
            );
        }

        let _ = std::fs::remove_dir_all(&root);
    }
}
