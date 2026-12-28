use std::collections::BTreeSet;
use std::io::{self, Read, Write};
use std::ops::ControlFlow;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;

use grep_printer::StandardBuilder;
use grep_regex::{RegexMatcher, RegexMatcherBuilder};
use grep_searcher::sinks::UTF8;
use grep_searcher::{BinaryDetection, Searcher, SearcherBuilder};
use ignore::overrides::OverrideBuilder;
use ignore::types::TypesBuilder;
use ignore::WalkBuilder;

use crate::ordered_pool::{self, PoolConfig, PoolOutcome};
use crate::tree_index::{self, Keep, Needles, FEW_FILES};
use crate::walk_cache::{self, Contents, Depends, Lookup};
use crate::{is_broken_pipe, write_all_checked, StreamBuiltinOutcome};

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
    only_matching: bool,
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
                    "--only-matching" => opts.only_matching = true,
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
                    b'o' => opts.only_matching = true,
                    b'I' => opts.with_filename = Some(false),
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

    // rg counts matches with `-o -c` and trims context lines; only rg.exe does that here.
    if opts.only_matching && (opts.count || opts.before_context > 0 || opts.after_context > 0) {
        return None;
    }

    opts.explicit_dot = opts.paths.len() == 1 && opts.paths[0] == Path::new(".");

    // Standard ripgrep default: `-n` is not forced when piped unless requested; we preserve explicit choice,
    // and default `with_filename` to true if searching multiple paths or a directory.
    Some(Ok(opts))
}

/// Output and number of matches of one file, or `None` without a match. With `-c`, `-l` and `-q`
/// the output is empty.
/// `search_path`, from the kept bytes when there are any.
fn search_file<S: grep_searcher::Sink>(
    searcher: &mut Searcher,
    matcher: &RegexMatcher,
    path: &Path,
    contents: Option<Contents>,
    sink: S,
) -> Result<(), S::Error> {
    match contents.and_then(|contents| contents.get(path)) {
        // The search of a slice looks for a NUL byte in other places than that of a file does.
        Some(file) if file.has_nul => searcher.search_reader(matcher, &file.bytes[..], sink),
        Some(file) => searcher.search_slice(matcher, &file.bytes, sink),
        None => searcher.search_path(matcher, path, sink),
    }
}

fn search_one(
    searcher: &mut Searcher,
    matcher: &RegexMatcher,
    opts: &RgOpts,
    path: &Path,
    label: Option<&Path>,
    contents: Option<Contents>,
) -> Option<(Vec<u8>, u64)> {
    let mut out = Vec::new();
    let mut count = 0;
    if opts.count || opts.files_with_matches || opts.quiet {
        let limit = if opts.count { opts.max_count } else { Some(1) };
        let sink = UTF8(|_, _| {
            count += 1;
            Ok(limit.is_none_or(|limit| count < limit))
        });
        let _ = search_file(searcher, matcher, path, contents, sink);
    } else {
        let mut printer = StandardBuilder::new()
            .only_matching(opts.only_matching)
            .path(label.is_some())
            .build_no_color(&mut out);
        match label {
            Some(label) => {
                let sink = printer.sink_with_path(matcher, label);
                let _ = search_file(searcher, matcher, path, contents, sink);
            }
            None => {
                let sink = printer.sink(matcher);
                let _ = search_file(searcher, matcher, path, contents, sink);
            }
        }
    }
    (count > 0 || !out.is_empty()).then_some((out, count))
}

/// Writer wrapper for `grep-printer` that stops on broken pipe or stop callback.
struct StreamingRgWriter<'a> {
    inner: &'a mut dyn Write,
    stop: &'a (dyn Fn() -> bool + Sync),
    wrote_any: bool,
    stopped: bool,
}

impl Write for StreamingRgWriter<'_> {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        if (self.stop)() {
            self.stopped = true;
            return Err(io::Error::new(io::ErrorKind::BrokenPipe, "stopped"));
        }
        match self.inner.write(buf) {
            Ok(n) => {
                if n > 0 {
                    self.wrote_any = true;
                }
                Ok(n)
            }
            Err(e) if is_broken_pipe(&e) => {
                self.stopped = true;
                Err(io::Error::new(io::ErrorKind::BrokenPipe, e))
            }
            Err(e) => Err(e),
        }
    }

    fn flush(&mut self) -> io::Result<()> {
        match self.inner.flush() {
            Ok(()) => Ok(()),
            Err(e) if is_broken_pipe(&e) => {
                self.stopped = true;
                Err(io::Error::new(io::ErrorKind::BrokenPipe, e))
            }
            Err(e) => Err(e),
        }
    }
}

/// Streaming ripgrep implementation accepting `Read`/`Write` streams and a stop callback.
pub fn run_rg_stream(
    args: &[String],
    cwd: &Path,
    stdin: Option<&mut dyn Read>,
    stdout: &mut dyn Write,
    stderr: &mut dyn Write,
    stop: &(dyn Fn() -> bool + Sync),
) -> StreamBuiltinOutcome {
    run_rg_stream_inner(args, cwd, stdin, stdout, stderr, stop, None)
}

fn run_rg_stream_inner(
    args: &[String],
    cwd: &Path,
    stdin: Option<&mut dyn Read>,
    stdout: &mut dyn Write,
    stderr: &mut dyn Write,
    stop: &(dyn Fn() -> bool + Sync),
    visited: Option<&AtomicUsize>,
) -> StreamBuiltinOutcome {
    let code = |outcome: &StreamBuiltinOutcome| match outcome {
        StreamBuiltinOutcome::Handled { exit_code, .. } => Some(*exit_code),
        StreamBuiltinOutcome::Fallback => None,
    };
    tree_index::recorded(stdout, stderr, stop, code, |stdout, stderr, keep| {
        search(args, cwd, stdin, stdout, stderr, stop, visited, keep)
    })
}

#[allow(clippy::too_many_arguments)]
fn search(
    args: &[String],
    cwd: &Path,
    stdin: Option<&mut dyn Read>,
    stdout: &mut dyn Write,
    stderr: &mut dyn Write,
    stop: &(dyn Fn() -> bool + Sync),
    visited: Option<&AtomicUsize>,
    keep: &mut Keep,
) -> StreamBuiltinOutcome {
    let mut opts = match parse_rg_args(args) {
        None => return StreamBuiltinOutcome::Fallback,
        Some(Err(msg)) => {
            let _ = stderr.write_all(format!("rg: {msg}\n").as_bytes());
            return StreamBuiltinOutcome::Handled {
                exit_code: 2,
                route: "rg-inproc",
            };
        }
        Some(Ok(o)) => o,
    };
    let use_stdin = match (opts.paths.as_slice(), stdin.is_some()) {
        ([], true) if !opts.files_only => true,
        ([dash], _) if dash == Path::new("-") => true,
        _ => false,
    };
    if opts.paths.is_empty() {
        opts.paths.push(PathBuf::from("."));
    }

    let resolved_paths: Vec<PathBuf> = opts
        .paths
        .iter()
        .map(|p| {
            if p.is_absolute() {
                p.clone()
            } else {
                cwd.join(p)
            }
        })
        .collect();

    // Like rg: report the missing paths and search the others.
    let (mut resolved_paths, missing): (Vec<PathBuf>, Vec<PathBuf>) = resolved_paths
        .into_iter()
        .partition(|p| use_stdin || p.exists());
    let errors: String = missing
        .iter()
        .map(|p| format!("rg: {}: No such file or directory\n", p.display()))
        .collect();
    if resolved_paths.is_empty() {
        let _ = stderr.write_all(errors.as_bytes());
        return StreamBuiltinOutcome::Handled {
            exit_code: 2,
            route: "rg-inproc",
        };
    }

    resolved_paths.sort();

    let multiple_targets = opts.paths.len() > 1 || resolved_paths.iter().any(|p| p.is_dir());
    let show_path = opts.with_filename.unwrap_or(multiple_targets);

    let mut walk_builder = WalkBuilder::new(&resolved_paths[0]);
    for extra in &resolved_paths[1..] {
        walk_builder.add(extra);
    }
    walk_builder.sort_by_file_path(|a, b| a.cmp(b));
    walk_builder.hidden(!opts.hidden);
    if opts.no_ignore {
        walk_builder
            .ignore(false)
            .git_ignore(false)
            .git_global(false)
            .git_exclude(false);
    } else {
        walk_builder.add_custom_ignore_filename(".rgignore");
    }

    if !opts.globs.is_empty() {
        let mut ov = OverrideBuilder::new(cwd);
        for g in &opts.globs {
            if let Err(e) = ov.add(g) {
                let _ = stderr.write_all(format!("rg: invalid glob '{g}': {e}\n").as_bytes());
                return StreamBuiltinOutcome::Handled {
                    exit_code: 2,
                    route: "rg-inproc",
                };
            }
        }
        match ov.build() {
            Ok(built) => {
                walk_builder.overrides(built);
            }
            Err(e) => {
                let _ = stderr.write_all(format!("rg: glob build error: {e}\n").as_bytes());
                return StreamBuiltinOutcome::Handled {
                    exit_code: 2,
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
                let _ = stderr.write_all(format!("rg: type error: {e}\n").as_bytes());
                return StreamBuiltinOutcome::Handled {
                    exit_code: 2,
                    route: "rg-inproc",
                };
            }
        }
    }

    // The list of one folder is the same until a name, an ignore rule or these options change.
    let cached_root = match resolved_paths.as_slice() {
        [root] if !use_stdin && root.is_dir() => Some(root.clone()),
        _ => None,
    };
    let searched_root = cached_root.clone();
    let walk_key = format!(
        "rg|{}|{}|{:?}|{:?}|{:?}|{}",
        opts.hidden,
        opts.no_ignore,
        opts.globs,
        opts.types,
        opts.types_not,
        cwd.display()
    );
    let depends_hidden = opts.hidden || !opts.globs.is_empty();
    let outside_wanted = !opts.no_ignore;
    let contents = (!opts.files_only && !use_stdin)
        .then_some(searched_root.as_deref())
        .flatten()
        .and_then(walk_cache::contents);
    let mut lookup = match &cached_root {
        Some(root) => walk_cache::lookup_with(
            root,
            walk_key,
            Depends {
                hidden: depends_hidden,
                outside: if outside_wanted {
                    walk_cache::outside_rules(root, ".rgignore")
                } else {
                    Vec::new()
                },
            },
            contents,
        ),
        None => Lookup::Miss(None),
    };

    // Threads cost more to start than a few files cost to search.
    let mut few = false;
    // A kept list can be answered from an earlier run, or searched only where a match can be.
    if let Lookup::Hit(list) = &lookup {
        let kept: tree_index::List = list.clone();
        let removed = match (opts.files_only, contents) {
            (true, _) => Some(0),
            (false, Some(contents)) => Some(contents.version().0),
            (false, None) => None,
        };
        let key = format!("rg\0{args:?}\0{}", cwd.display());
        if let Some(removed) = removed {
            if let Some((output, exit_code)) = tree_index::recall(&key, &kept, removed) {
                write_all_checked(stdout, &output);
                return StreamBuiltinOutcome::Handled {
                    exit_code,
                    route: "rg-inproc",
                };
            }
        }
        let mut complete = opts.files_only;
        let mut only = None;
        if let Some(contents) = contents {
            let sensitive = !opts.ignore_case
                && (!opts.smart_case
                    || opts
                        .patterns
                        .iter()
                        .any(|p| p.chars().any(char::is_uppercase)));
            let needles = sensitive
                .then(|| Needles::new(&opts.patterns, opts.fixed_strings))
                .flatten();
            let paths = list.iter().map(PathBuf::as_path);
            let plan = tree_index::plan(&kept, list.len(), paths, contents, needles.as_ref());
            complete = plan.complete;
            only = plan.only;
        }
        *keep = removed
            .filter(|_| complete)
            .map(|removed| (key, kept, removed));
        if let Some(only) = only {
            few = only.len() <= FEW_FILES;
            let files: Vec<PathBuf> = only.into_iter().map(|i| list[i].clone()).collect();
            lookup = Lookup::Hit(Arc::new(files));
        }
    }
    // One folder is listed whole, on several threads; other targets are walked as they are read.
    let list = searched_root
        .is_some()
        .then(|| walk_cache::listed(lookup, &walk_builder, pick_file, PathBuf::as_path, stop));
    let files = move || -> Box<dyn Iterator<Item = Option<PathBuf>>> {
        match list {
            Some(list) => Box::new((0..list.len()).map(move |i| Some(list[i].clone()))),
            None => Box::new(
                walk_builder
                    .build()
                    .map(|entry| entry.ok().as_ref().and_then(pick_file)),
            ),
        }
    };

    if opts.files_only {
        return run_files_only_stream(
            files(),
            cwd,
            opts.explicit_dot,
            errors,
            stdout,
            stderr,
            stop,
            visited,
        );
    }

    let mut regex_builder = RegexMatcherBuilder::new();
    regex_builder
        .case_insensitive(opts.ignore_case)
        .case_smart(opts.smart_case)
        .fixed_strings(opts.fixed_strings)
        .word(opts.word_regexp);
    // `-o` finds the matches again inside a block of lines, so `^`, `$` and `\s` need the line rules
    // of rg.
    if opts.only_matching {
        regex_builder.multi_line(true).line_terminator(Some(b'\n'));
    }

    let matcher = match regex_builder.build_many(&opts.patterns) {
        Ok(m) => m,
        Err(e) => {
            let _ = stderr.write_all(format!("rg: regex error: {e}\n").as_bytes());
            return StreamBuiltinOutcome::Handled {
                exit_code: 2,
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

    if use_stdin {
        let label = Path::new("<stdin>");
        let shown = (opts.with_filename == Some(true)).then_some(label);
        let mut searcher = searcher_builder.build();
        let mut empty = io::empty();
        let reader: &mut dyn Read = match stdin {
            Some(r) => r,
            None => &mut empty,
        };
        let found = if opts.count || opts.files_with_matches || opts.quiet {
            let limit = if opts.count { opts.max_count } else { Some(1) };
            let mut count = 0u64;
            let sink = UTF8(|_, _| {
                if stop() {
                    return Ok(false);
                }
                count += 1;
                Ok(limit.is_none_or(|limit| count < limit))
            });
            let _ = searcher.search_reader(&matcher, reader, sink);
            if count > 0 {
                if opts.files_with_matches {
                    let _ = write_all_checked(stdout, b"<stdin>\n");
                } else if opts.count {
                    let line = match shown {
                        Some(_) => format!("<stdin>:{count}\n"),
                        None => format!("{count}\n"),
                    };
                    let _ = write_all_checked(stdout, line.as_bytes());
                }
                true
            } else {
                false
            }
        } else {
            let mut adapter = StreamingRgWriter {
                inner: stdout,
                stop,
                wrote_any: false,
                stopped: false,
            };
            {
                let mut printer = StandardBuilder::new()
                    .path(shown.is_some())
                    .build_no_color(&mut adapter);
                match shown {
                    Some(label) => {
                        let sink = printer.sink_with_path(&matcher, label);
                        let _ = searcher.search_reader(&matcher, reader, sink);
                    }
                    None => {
                        let sink = printer.sink(&matcher);
                        let _ = searcher.search_reader(&matcher, reader, sink);
                    }
                }
            }
            adapter.wrote_any
        };
        return StreamBuiltinOutcome::Handled {
            exit_code: i32::from(!found),
            route: "rg-inproc",
        };
    }

    let workers = ordered_pool::default_worker_count();
    let single_file = resolved_paths.len() == 1 && resolved_paths[0].is_file();
    let mut matched_any = false;

    if workers == 1 || single_file || few {
        let mut searcher = searcher_builder.build();
        let mut seen = BTreeSet::new();
        // A single named file is not walked.
        let mut walked = files();
        for path in walked.by_ref().flatten() {
            if stop() {
                break;
            }
            if let Some(c) = visited {
                c.fetch_add(1, Ordering::Relaxed);
            }
            let path = path.as_path();
            let label = show_path.then(|| display_path(path, cwd, opts.explicit_dot));
            if let Some((buf, count)) = search_one(
                &mut searcher,
                &matcher,
                &opts,
                path,
                label.as_deref(),
                contents,
            ) {
                matched_any = true;
                if opts.quiet {
                    break;
                }
                if stop()
                    || !emit_rg_match(&opts, show_path, cwd, &mut seen, stdout, path, &buf, count)
                {
                    break;
                }
            }
        }
    } else {
        let mut seen = BTreeSet::new();
        let outcome = ordered_pool::run_ordered_pool(
            PoolConfig::new(workers),
            stop,
            files,
            |_| {
                if let Some(c) = visited {
                    c.fetch_add(1, Ordering::Relaxed);
                }
            },
            || (matcher.clone(), searcher_builder.build()),
            |(matcher, searcher), paths, quit| {
                let mut hits = Vec::new();
                for path in paths {
                    if quit.load(Ordering::Relaxed) {
                        break;
                    }
                    let label = show_path.then(|| display_path(&path, cwd, opts.explicit_dot));
                    if let Some((out, count)) =
                        search_one(searcher, matcher, &opts, &path, label.as_deref(), contents)
                    {
                        hits.push((path, out, count));
                        if opts.quiet {
                            quit.store(true, Ordering::Relaxed);
                            break;
                        }
                    }
                }
                hits
            },
            |hits| opts.quiet && !hits.is_empty(),
            |batch_hits| {
                for (path, buf, count) in batch_hits {
                    matched_any = true;
                    if opts.quiet {
                        return ControlFlow::Break(());
                    }
                    if stop()
                        || !emit_rg_match(
                            &opts, show_path, cwd, &mut seen, stdout, &path, &buf, count,
                        )
                    {
                        return ControlFlow::Break(());
                    }
                }
                ControlFlow::Continue(())
            },
        );
        if outcome == PoolOutcome::ShortCircuited {
            matched_any = true;
        }
    }

    if !matched_any {
        let _ = stderr.write_all(errors.as_bytes());
        return StreamBuiltinOutcome::Handled {
            exit_code: if errors.is_empty() { 1 } else { 2 },
            route: "rg-inproc",
        };
    }

    if opts.quiet {
        return StreamBuiltinOutcome::Handled {
            exit_code: 0,
            route: "rg-inproc",
        };
    }

    if !errors.is_empty() {
        let _ = stderr.write_all(errors.as_bytes());
    }
    StreamBuiltinOutcome::Handled {
        exit_code: if errors.is_empty() { 0 } else { 2 },
        route: "rg-inproc",
    }
}

#[allow(clippy::too_many_arguments)]
fn emit_rg_match(
    opts: &RgOpts,
    show_path: bool,
    cwd: &Path,
    seen: &mut BTreeSet<PathBuf>,
    stdout: &mut dyn Write,
    path: &Path,
    buf: &[u8],
    count: u64,
) -> bool {
    let rel = display_path(path, cwd, opts.explicit_dot);
    if opts.files_with_matches {
        if seen.insert(rel.clone()) {
            let mut line = rel.to_string_lossy().into_owned();
            line.push('\n');
            write_all_checked(stdout, line.as_bytes())
        } else {
            true
        }
    } else if opts.count {
        let line = if show_path {
            format!("{}:{count}\n", rel.to_string_lossy())
        } else {
            format!("{count}\n")
        };
        write_all_checked(stdout, line.as_bytes())
    } else {
        write_all_checked(stdout, buf)
    }
}

const FILES_BLOCK: usize = 8 * 1024;

fn pick_file(entry: &ignore::DirEntry) -> Option<PathBuf> {
    entry
        .file_type()
        .is_some_and(|kind| kind.is_file())
        .then(|| entry.path().to_path_buf())
}

#[allow(clippy::too_many_arguments)]
fn run_files_only_stream(
    files: impl Iterator<Item = Option<PathBuf>>,
    cwd: &Path,
    explicit_dot: bool,
    errors: String,
    stdout: &mut dyn Write,
    stderr: &mut dyn Write,
    stop: &(dyn Fn() -> bool + Sync),
    visited: Option<&AtomicUsize>,
) -> StreamBuiltinOutcome {
    let mut found_any = false;
    // The first line goes out at once, so a closed pipe stops the walk; the others go in blocks.
    let mut block = Vec::with_capacity(FILES_BLOCK);
    for path in files.flatten() {
        if stop() {
            break;
        }
        if let Some(c) = visited {
            c.fetch_add(1, Ordering::Relaxed);
        }
        let rel = display_path(&path, cwd, explicit_dot);
        block.extend_from_slice(rel.to_string_lossy().as_bytes());
        block.push(b'\n');
        if !found_any || block.len() >= FILES_BLOCK {
            found_any = true;
            if !write_all_checked(stdout, &block) {
                block.clear();
                break;
            }
            block.clear();
        }
    }
    if !block.is_empty() {
        // A reader that is gone needs no more lines.
        write_all_checked(stdout, &block);
    }
    if !errors.is_empty() {
        let _ = stderr.write_all(errors.as_bytes());
    }
    StreamBuiltinOutcome::Handled {
        exit_code: match (errors.is_empty(), !found_any) {
            (false, _) => 2,
            (true, true) => 1,
            (true, false) => 0,
        },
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

        let mut our_out = Vec::new();
        let mut our_err = Vec::new();
        let StreamBuiltinOutcome::Handled {
            exit_code: our_code,
            ..
        } = run_rg_stream(&args, &dir, None, &mut our_out, &mut our_err, &|| false)
        else {
            panic!("expected in-process rg to handle args");
        };

        let mut real = run_command(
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
        let mut real_lines: Vec<String> = real
            .stdout
            .to_string_lossy()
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
        let mut our_nm_out = Vec::new();
        let mut our_nm_err = Vec::new();
        let StreamBuiltinOutcome::Handled {
            exit_code: our_nm_code,
            ..
        } = run_rg_stream(
            &nomatch_args,
            &dir,
            None,
            &mut our_nm_out,
            &mut our_nm_err,
            &|| false,
        )
        else {
            panic!("expected in-process rg");
        };
        let mut real_nm = run_command(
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
        assert_eq!(our_nm_out, real_nm.stdout.to_vec());
    }

    #[test]
    fn count_files_and_quiet_modes_work_without_line_numbers() {
        let dir = std::env::temp_dir().join(format!("axish-rg-modes-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("a.txt"), "hit\nmiss\nhit\n").unwrap();

        let run = |flag: &str| {
            let mut stdout = Vec::new();
            let mut stderr = Vec::new();
            match run_rg_stream(
                &[flag.into(), "hit".into(), "a.txt".into()],
                &dir,
                None,
                &mut stdout,
                &mut stderr,
                &|| false,
            ) {
                StreamBuiltinOutcome::Handled { exit_code, .. } => {
                    (exit_code, String::from_utf8(stdout).unwrap())
                }
                StreamBuiltinOutcome::Fallback => panic!("expected in-process rg for {flag}"),
            }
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
    fn streaming_rg_stdin_stops_early_on_broken_pipe() {
        use std::io::Write;
        use std::sync::atomic::{AtomicBool, Ordering};
        use std::sync::Arc;

        let (in_r, mut in_w) = axish_win32::os_pipe::pipe().unwrap();
        let (out_r, out_w) = axish_win32::os_pipe::pipe().unwrap();
        // Close downstream reader right away so rg observes broken pipe.
        drop(out_r);

        let saw_bp = Arc::new(AtomicBool::new(false));
        let saw_bp_c = saw_bp.clone();
        let feeder = std::thread::spawn(move || {
            let chunk = "needle-hit-0123456789\n".repeat(256);
            for _ in 0..4096 {
                match in_w.write_all(chunk.as_bytes()) {
                    Ok(()) => {}
                    Err(e) if crate::is_broken_pipe(&e) => {
                        saw_bp_c.store(true, Ordering::Relaxed);
                        break;
                    }
                    Err(e) => panic!("unexpected write error: {e}"),
                }
            }
        });

        let mut reader = in_r.into_file();
        let mut writer = out_w.into_file();
        let mut err = Vec::new();
        let outcome = run_rg_stream(
            &["needle".into()],
            Path::new("."),
            Some(&mut reader),
            &mut writer,
            &mut err,
            &|| false,
        );
        drop(reader);
        drop(writer);
        feeder.join().unwrap();

        assert!(matches!(outcome, StreamBuiltinOutcome::Handled { .. }));
        assert!(err.is_empty());
        assert!(
            saw_bp.load(Ordering::Relaxed),
            "expected rg stdin feeder to observe broken pipe early"
        );
    }

    fn make_many_files_tree(tag: &str, dirs: usize, files_per_dir: usize) -> PathBuf {
        let root = std::env::temp_dir().join(format!("axish-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).unwrap();
        for d in 0..dirs {
            let sub = root.join(format!("d{d:03}"));
            std::fs::create_dir_all(&sub).unwrap();
            for f in 0..files_per_dir {
                std::fs::write(
                    sub.join(format!("f{f:03}.txt")),
                    format!("needle line in d{d:03}/f{f:03}\n"),
                )
                .unwrap();
            }
        }
        root
    }

    #[test]
    fn streaming_rg_recursive_stops_early_on_broken_pipe() {
        let dir = make_many_files_tree("rg-rec-bp", 40, 50); // 2,000 files
        let (out_r, out_w) = axish_win32::os_pipe::pipe().unwrap();
        drop(out_r);

        let visited = AtomicUsize::new(0);
        let mut writer = out_w.into_file();
        let mut err = Vec::new();
        let outcome = run_rg_stream_inner(
            &["needle".into(), ".".into()],
            &dir,
            None,
            &mut writer,
            &mut err,
            &|| false,
            Some(&visited),
        );
        drop(writer);
        let _ = std::fs::remove_dir_all(&dir);

        assert!(matches!(
            outcome,
            StreamBuiltinOutcome::Handled { exit_code: 0, .. }
        ));
        assert!(err.is_empty());
        let seen = visited.load(Ordering::Relaxed);
        assert!(
            seen > 0 && seen < 256,
            "expected recursive rg to stop early on broken pipe, visited {seen} / 2000 files"
        );
    }

    #[test]
    fn streaming_rg_files_stops_early_on_broken_pipe() {
        let dir = make_many_files_tree("rg-files-bp", 40, 50); // 2,000 files
        let (out_r, out_w) = axish_win32::os_pipe::pipe().unwrap();
        drop(out_r);

        let visited = AtomicUsize::new(0);
        let mut writer = out_w.into_file();
        let mut err = Vec::new();
        let outcome = run_rg_stream_inner(
            &["--files".into(), ".".into()],
            &dir,
            None,
            &mut writer,
            &mut err,
            &|| false,
            Some(&visited),
        );
        drop(writer);
        let _ = std::fs::remove_dir_all(&dir);

        assert!(matches!(
            outcome,
            StreamBuiltinOutcome::Handled { exit_code: 0, .. }
        ));
        assert!(err.is_empty());
        let seen = visited.load(Ordering::Relaxed);
        assert!(
            seen > 0 && seen <= 16,
            "expected rg --files to stop immediately on broken pipe, visited {seen} / 2000 files"
        );
    }
}
