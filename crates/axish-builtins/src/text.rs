//! In-process `grep`, `sed -n` line ranges and `cut -c`, the text tools that agents run most.
//!
//! They print exactly what the tools of Git for Windows print, or they decline and the caller runs
//! the real tool. Both checks matter: `supports` decides from the arguments alone, before the line
//! starts, and `run` can still decline when a file has content that the real tool treats specially.

use std::borrow::Cow;
use std::collections::{HashMap, VecDeque};
use std::fs::{self, File};
use std::io::{self, BufRead, BufReader, Cursor, Read, Write};
use std::ops::ControlFlow;
use std::sync::Arc;

use crate::folders;
use crate::tree_index::{self, Keep, Needles};
use crate::walk_cache::{self, Contents, Depends, Items, Lookup, Step};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};

use globset::{GlobBuilder, GlobMatcher};
use grep_matcher::Matcher;
use grep_regex::{RegexMatcher, RegexMatcherBuilder};
use grep_searcher::{Searcher, SearcherBuilder, Sink, SinkContext, SinkMatch};

use crate::ordered_pool::{self, PoolConfig, PoolOutcome};
use crate::{msys_to_windows, write_all_checked, BuiltinOutcome, StreamBuiltinOutcome};

const ROUTE: &str = "text-inproc";

/// True when `run` handles this command, judging by its name and arguments only.
pub fn supports(cmd: &str, args: &[String]) -> bool {
    match cmd {
        "grep" | "egrep" | "fgrep" => GrepOpts::parse(cmd, args).is_some(),
        "sed" => parse_sed(args).is_some(),
        "cut" => parse_cut(args).is_some(),
        _ => false,
    }
}

/// Whether a supported grep invocation consumes stdin rather than named files.
pub fn grep_reads_stdin(cmd: &str, args: &[String]) -> bool {
    matches!(cmd, "grep" | "egrep" | "fgrep")
        && GrepOpts::parse(cmd, args).is_some_and(|opts| {
            (opts.files.is_empty() && !opts.recursive) || opts.files.iter().any(|f| f == "-")
        })
}

/// Runs the command. `stop` is asked before each file and ends a long search early; the caller
/// then reports the timeout or the cancellation.
pub fn run(
    cmd: &str,
    args: &[String],
    cwd: &Path,
    stdin: &[u8],
    stop: &(dyn Fn() -> bool + Sync),
) -> BuiltinOutcome {
    let mut cursor = Cursor::new(stdin);
    let mut out = Vec::new();
    let mut err = Vec::new();
    match run_stream(cmd, args, cwd, Some(&mut cursor), &mut out, &mut err, stop) {
        StreamBuiltinOutcome::Handled { exit_code, route } => BuiltinOutcome::Handled {
            exit_code,
            stdout: out,
            stderr: err,
            route,
        },
        StreamBuiltinOutcome::Fallback => BuiltinOutcome::Fallback,
    }
}

/// Streaming variant of [`run`] that reads from `stdin` and writes incrementally to `stdout`/`stderr`.
pub fn run_stream(
    cmd: &str,
    args: &[String],
    cwd: &Path,
    stdin: Option<&mut dyn Read>,
    stdout: &mut dyn Write,
    stderr: &mut dyn Write,
    stop: &(dyn Fn() -> bool + Sync),
) -> StreamBuiltinOutcome {
    let code = match cmd {
        "grep" | "egrep" | "fgrep" => GrepOpts::parse(cmd, args)
            .and_then(|opts| run_grep_stream(&opts, cwd, stdin, stdout, stderr, stop)),
        "sed" => parse_sed(args).and_then(|(ranges, files)| {
            run_sed_stream(&ranges, &files, cwd, stdin, stdout, stderr, stop)
        }),
        "cut" => parse_cut(args)
            .and_then(|(range, files)| run_cut_stream(range, &files, cwd, stdin, stdout, stop)),
        _ => None,
    };
    match code {
        Some(exit_code) => StreamBuiltinOutcome::Handled {
            exit_code,
            route: ROUTE,
        },
        None => StreamBuiltinOutcome::Fallback,
    }
}

fn full_path(cwd: &Path, raw: &str) -> PathBuf {
    cwd.join(msys_to_windows(raw))
}

/// Largest file that is read into memory. The real tool streams a larger one.
const MAX_FILE_BYTES: u64 = 32 * 1024 * 1024;

#[cfg(test)]
fn read_bytes(path: &Path) -> io::Result<Vec<u8>> {
    if fs::metadata(path)?.len() > MAX_FILE_BYTES {
        return Err(io::Error::other("file too large to read into memory"));
    }
    fs::read(path)
}

/// `grep` and `sed` of Git for Windows read text: `\r\n` becomes `\n`. `cut` reads bytes.
fn without_cr(bytes: Vec<u8>) -> Vec<u8> {
    if !bytes.contains(&b'\r') {
        return bytes;
    }
    let mut out = Vec::with_capacity(bytes.len());
    for (i, &b) in bytes.iter().enumerate() {
        if b != b'\r' || bytes.get(i + 1) != Some(&b'\n') {
            out.push(b);
        }
    }
    out
}

/// `N` or `N,M` line ranges of a `sed -n '..p'` script. `usize::MAX` stands for `$`.
type LineRange = (usize, usize);

fn parse_sed(args: &[String]) -> Option<(Vec<LineRange>, Vec<String>)> {
    let [flag, script, files @ ..] = args else {
        return None;
    };
    if flag != "-n" || files.iter().any(|f| f.starts_with('-')) {
        return None;
    }
    let line = |raw: &str| match raw.trim() {
        "$" => Some(usize::MAX),
        n => parse_number(n).filter(|&n| n > 0),
    };
    let ranges = script
        .split(';')
        .map(|part| {
            let address = part.trim().strip_suffix('p')?;
            match address.split_once(',') {
                Some((from, to)) => Some((line(from)?, line(to)?)),
                None => line(address).map(|n| (n, n)),
            }
        })
        .collect::<Option<Vec<_>>>()?;
    // The last line is known only at the end, so `$` is fine as an end but not as a start.
    ranges
        .iter()
        .all(|r| r.0 != usize::MAX)
        .then(|| (ranges, files.to_vec()))
}

fn parse_number(raw: &str) -> Option<usize> {
    (!raw.is_empty() && raw.bytes().all(|b| b.is_ascii_digit()))
        .then(|| raw.parse().ok())
        .flatten()
}

/// `-A0` still prints `--` between matches, which only the real tool does.
fn parse_context(raw: &str) -> Option<usize> {
    parse_number(raw).filter(|&n| n > 0)
}

fn strip_line_cr(line: &mut Vec<u8>) {
    if line.ends_with(b"\r\n") {
        line.pop();
        line.pop();
        line.push(b'\n');
    }
}

fn run_sed_stream(
    ranges: &[LineRange],
    files: &[String],
    cwd: &Path,
    stdin: Option<&mut dyn Read>,
    stdout: &mut dyn Write,
    stderr: &mut dyn Write,
    stop: &(dyn Fn() -> bool + Sync),
) -> Option<i32> {
    // Open files upfront so non-NotFound errors fall back before writing any output.
    let mut opened: Vec<Option<File>> = Vec::with_capacity(files.len());
    let mut missing_msgs: Vec<String> = Vec::new();
    for file in files {
        match File::open(full_path(cwd, file)) {
            Ok(f) => opened.push(Some(f)),
            Err(e) if e.kind() == io::ErrorKind::NotFound => {
                missing_msgs.push(format!(
                    "sed: can't read {file}: No such file or directory\n"
                ));
                opened.push(None);
            }
            Err(_) => return None,
        }
    }
    let had_missing = !missing_msgs.is_empty();
    for msg in missing_msgs {
        let _ = stderr.write_all(msg.as_bytes());
    }

    let max_finite_line = if ranges.iter().all(|&(_, to)| to != usize::MAX) {
        Some(
            ranges
                .iter()
                .map(|&(from, to)| from.max(to))
                .max()
                .unwrap_or(0),
        )
    } else {
        None
    };

    let mut number = 0usize;
    let mut last_ended_nl = true;
    let mut process_reader = |reader: &mut dyn Read| -> bool {
        let mut br = BufReader::new(reader);
        let mut line = Vec::new();
        loop {
            if stop() {
                return false;
            }
            line.clear();
            match br.read_until(b'\n', &mut line) {
                Ok(0) => return true,
                Ok(_) => {
                    strip_line_cr(&mut line);
                    number += 1;
                    if let Some(max_l) = max_finite_line {
                        if number > max_l {
                            return false;
                        }
                    }
                    for &(from, to) in ranges {
                        // `9,3p` prints only line 9.
                        if number >= from && (number <= to || number == from) {
                            if !last_ended_nl && !write_all_checked(stdout, b"\n") {
                                return false;
                            }
                            if !write_all_checked(stdout, &line) {
                                return false;
                            }
                            last_ended_nl = line.ends_with(b"\n");
                        }
                    }
                }
                Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
                Err(_) => return true,
            }
        }
    };

    if files.is_empty() {
        let mut empty = io::empty();
        let reader: &mut dyn Read = match stdin {
            Some(r) => r,
            None => &mut empty,
        };
        let _ = process_reader(reader);
    } else {
        for mut file in opened.into_iter().flatten() {
            if !process_reader(&mut file) {
                break;
            }
        }
    }

    Some(if had_missing { 2 } else { 0 })
}

/// `cut -cN-M`: a byte range, because `cut` of coreutils counts bytes even in UTF-8.
fn parse_cut(args: &[String]) -> Option<(LineRange, Vec<String>)> {
    let [flag, files @ ..] = args else {
        return None;
    };
    if files.iter().any(|f| f.starts_with('-')) {
        return None;
    }
    let list = flag.strip_prefix("-c")?;
    let (from, to) = match list.split_once('-') {
        Some((from, to)) => (
            if from.is_empty() {
                1
            } else {
                parse_number(from)?
            },
            if to.is_empty() {
                usize::MAX
            } else {
                parse_number(to)?
            },
        ),
        None => (parse_number(list)?, parse_number(list)?),
    };
    (list != "-" && from > 0 && to >= from).then(|| ((from, to), files.to_vec()))
}

fn run_cut_stream(
    (from, to): LineRange,
    files: &[String],
    cwd: &Path,
    stdin: Option<&mut dyn Read>,
    stdout: &mut dyn Write,
    stop: &(dyn Fn() -> bool + Sync),
) -> Option<i32> {
    // Open all files before writing so a missing/unreadable file still falls back cleanly.
    let mut opened = Vec::with_capacity(files.len());
    for file in files {
        opened.push(File::open(full_path(cwd, file)).ok()?);
    }

    let mut process_reader = |reader: &mut dyn Read| -> bool {
        let mut br = BufReader::new(reader);
        let mut line = Vec::new();
        loop {
            if stop() {
                return false;
            }
            line.clear();
            match br.read_until(b'\n', &mut line) {
                Ok(0) => return true,
                Ok(_) => {
                    let body = line.strip_suffix(b"\n").unwrap_or(&line);
                    let start = (from - 1).min(body.len());
                    let end = to.min(body.len()).max(start);
                    if !write_all_checked(stdout, &body[start..end])
                        || !write_all_checked(stdout, b"\n")
                    {
                        return false;
                    }
                }
                Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
                Err(_) => return true,
            }
        }
    };

    if files.is_empty() {
        let mut empty = io::empty();
        let reader: &mut dyn Read = match stdin {
            Some(r) => r,
            None => &mut empty,
        };
        let _ = process_reader(reader);
    } else {
        for mut file in opened {
            if !process_reader(&mut file) {
                break;
            }
        }
    }

    Some(0)
}

#[derive(Clone, Copy, PartialEq)]
enum Syntax {
    Basic,
    Extended,
    Fixed,
}

#[derive(Clone, Copy, PartialEq)]
enum Output {
    Lines,
    OnlyMatching,
    Count,
    Files,
    Quiet,
}

struct GrepOpts {
    matcher: RegexMatcher,
    files: Vec<String>,
    output: Output,
    recursive: bool,
    invert: bool,
    numbers: bool,
    with_name: Option<bool>,
    silent: bool,
    before: usize,
    after: usize,
    max: Option<u64>,
    include: Vec<GlobMatcher>,
    exclude: Vec<GlobMatcher>,
    exclude_dir: Vec<GlobMatcher>,
    /// The command and its arguments, which name a remembered result.
    command: String,
    /// What a file must hold to show in the output; `None` when every file can.
    needles: Option<Needles>,
}

impl GrepOpts {
    /// `None` for anything that is not covered exactly.
    fn parse(cmd: &str, args: &[String]) -> Option<Self> {
        let mut syntax = match cmd {
            "egrep" => Syntax::Extended,
            "fgrep" => Syntax::Fixed,
            _ => Syntax::Basic,
        };
        let mut patterns: Vec<String> = Vec::new();
        let mut words: Vec<String> = Vec::new();
        let mut output = Output::Lines;
        let (mut recursive, mut invert, mut numbers, mut silent) = (false, false, false, false);
        let (mut ignore_case, mut word) = (false, false);
        let mut with_name = None;
        let (mut before, mut after) = (0, 0);
        let mut max = None;
        let (mut include, mut exclude, mut exclude_dir) = (Vec::new(), Vec::new(), Vec::new());

        let mut set_output = |new: Output| {
            let first = output == Output::Lines || output == new;
            output = new;
            first
        };
        let mut rest = args.iter();
        while let Some(arg) = rest.next() {
            if arg == "--" {
                words.extend(rest.by_ref().cloned());
            } else if let Some(long) = arg.strip_prefix("--") {
                match long.split_once('=') {
                    Some(("include", glob)) => include.push(name_glob(glob)?),
                    Some(("exclude", glob)) => exclude.push(name_glob(glob)?),
                    Some(("exclude-dir", glob)) => {
                        exclude_dir.push(name_glob(glob.trim_end_matches('/'))?);
                    }
                    Some(("color" | "colour", "never" | "auto")) => {}
                    _ => return None,
                }
            } else if arg.len() > 1 && arg.starts_with('-') {
                for (at, flag) in arg[1..].char_indices() {
                    let tail = &arg[1 + at + flag.len_utf8()..];
                    let mut value = || {
                        if tail.is_empty() {
                            rest.next().cloned()
                        } else {
                            Some(tail.to_string())
                        }
                    };
                    match flag {
                        'n' => numbers = true,
                        'i' => ignore_case = true,
                        'v' => invert = true,
                        'w' => word = true,
                        'r' => recursive = true,
                        's' => silent = true,
                        'h' => with_name = Some(false),
                        'H' => with_name = Some(true),
                        'E' => syntax = Syntax::Extended,
                        'F' => syntax = Syntax::Fixed,
                        'G' => syntax = Syntax::Basic,
                        'o' => set_output(Output::OnlyMatching).then_some(())?,
                        'c' => set_output(Output::Count).then_some(())?,
                        'l' => set_output(Output::Files).then_some(())?,
                        'q' => set_output(Output::Quiet).then_some(())?,
                        'e' => patterns.push(value()?),
                        'A' => after = parse_context(&value()?)?,
                        'B' => before = parse_context(&value()?)?,
                        'C' => {
                            before = parse_context(&value()?)?;
                            after = before;
                        }
                        'm' => max = Some(parse_number(&value()?)? as u64),
                        '0'..='9' if at == 0 => {
                            before = parse_context(&arg[1..])?;
                            after = before;
                        }
                        _ => return None,
                    }
                    if matches!(flag, 'e' | 'A' | 'B' | 'C' | 'm' | '0'..='9') {
                        break;
                    }
                }
            } else {
                words.push(arg.clone());
            }
        }
        if patterns.is_empty() {
            if words.is_empty() {
                return None;
            }
            patterns.push(words.remove(0));
        }
        let context = before > 0 || after > 0;
        // Combinations with their own rules in GNU grep stay with GNU grep.
        if (context && (output != Output::Lines || max.is_some()))
            || (output == Output::OnlyMatching && (invert || word))
            || (!include.is_empty() && !exclude.is_empty())
            || max == Some(0)
        {
            return None;
        }

        // `-v` and `-c` also print files without the pattern.
        let needles = (!ignore_case && !invert && output != Output::Count)
            .then(|| {
                let lines: Vec<String> = patterns
                    .iter()
                    .flat_map(|p| p.split('\n'))
                    .map(str::to_string)
                    .collect();
                Needles::new(&lines, matches!(syntax, Syntax::Fixed))
            })
            .flatten();
        let mut translated = Vec::new();
        for line in patterns.iter().flat_map(|p| p.split('\n')) {
            translated.push(match syntax {
                Syntax::Fixed => escape_literal(line),
                Syntax::Basic => translate_regex(line, false)?,
                Syntax::Extended => translate_regex(line, true)?,
            });
        }
        // GNU grep takes the longest alternative, this engine the first one. Only `-o` shows it.
        if output == Output::OnlyMatching
            && (translated.len() > 1 || translated[0].contains('|'))
            && !is_only_literal_alternatives(&translated)
        {
            return None;
        }
        let matcher = RegexMatcherBuilder::new()
            .case_insensitive(ignore_case)
            .word(word)
            .line_terminator(Some(b'\n'))
            .build_many(&translated)
            .ok()?;
        Some(Self {
            matcher,
            files: words,
            output,
            recursive,
            invert,
            numbers,
            with_name,
            silent,
            before,
            after,
            max,
            include,
            exclude,
            exclude_dir,
            command: format!("{cmd} {args:?}"),
            needles,
        })
    }
}

/// `-o` with plain words is safe when no word is the start of another one.
fn is_only_literal_alternatives(translated: &[String]) -> bool {
    let words: Vec<&str> = translated.iter().flat_map(|t| t.split('|')).collect();
    words.iter().all(|w| {
        !w.is_empty()
            && w.chars()
                .all(|c| c.is_alphanumeric() || " _-:/\"'=<>@,;".contains(c))
    }) && !words.iter().enumerate().any(|(i, a)| {
        words
            .iter()
            .enumerate()
            .any(|(j, b)| i != j && b.starts_with(a))
    })
}

fn name_glob(glob: &str) -> Option<GlobMatcher> {
    if glob.is_empty() || glob.contains(['/', '\\', '{', '}', '!']) {
        return None;
    }
    Some(GlobBuilder::new(glob).build().ok()?.compile_matcher())
}

fn escape_literal(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    for c in text.chars() {
        push_literal(&mut out, c);
    }
    out
}

fn push_literal(out: &mut String, c: char) {
    if r"\.+*?()|[]{}^$#&-~".contains(c) {
        out.push('\\');
    }
    out.push(c);
}

/// Translates a POSIX regular expression to the syntax of the `regex` crate, or `None` when a
/// construct has no exact equivalent (back-references, `\d`, odd repetitions).
fn translate_regex(pattern: &str, extended: bool) -> Option<String> {
    let chars: Vec<char> = pattern.chars().collect();
    let mut out = String::with_capacity(pattern.len() + 8);
    let mut depth = 0usize;
    // True where an expression starts: `*` is a literal there and `^` is an anchor.
    let mut at_start = true;
    let mut i = 0;
    while i < chars.len() {
        let c = chars[i];
        let escaped = c == '\\';
        let symbol = if escaped { *chars.get(i + 1)? } else { c };
        let width = if escaped { 2 } else { 1 };
        // `(` in extended syntax and `\(` in basic syntax are the same operator.
        let operator = "(){}|+?".contains(symbol) && escaped != extended;
        i += width;

        if operator {
            match symbol {
                '(' => {
                    depth += 1;
                    out.push_str("(?:");
                    at_start = true;
                    continue;
                }
                ')' => {
                    depth = depth.checked_sub(1)?;
                    if at_start {
                        return None;
                    }
                    out.push(')');
                }
                '|' => {
                    out.push('|');
                    at_start = true;
                    continue;
                }
                '{' => {
                    if at_start {
                        return None;
                    }
                    let close = chars[i..].iter().position(|&c| c == '}')?;
                    let mut body: String = chars[i..i + close].iter().collect();
                    i += close + 1;
                    if !extended {
                        body = body.strip_suffix('\\')?.to_string();
                    }
                    let (low, high) = body.split_once(',').unwrap_or((&body, &body));
                    let low = if low.is_empty() {
                        0
                    } else {
                        parse_number(low)?
                    };
                    let high = if high.is_empty() {
                        None
                    } else {
                        Some(parse_number(high)?)
                    };
                    if high.is_some_and(|h| h < low || h > 1000) || low > 1000 {
                        return None;
                    }
                    out.push_str(&match high {
                        Some(high) => format!("{{{low},{high}}}"),
                        None => format!("{{{low},}}"),
                    });
                    if chars.get(i).is_some_and(|c| "*+?{".contains(*c)) {
                        return None;
                    }
                }
                '}' => return None,
                _ => {
                    // `+` or `?`: a repetition of nothing or of a repetition has odd rules.
                    if at_start || out.ends_with(['*', '+', '?']) && !ends_escaped(&out) {
                        return None;
                    }
                    out.push(symbol);
                }
            }
            at_start = false;
            continue;
        }

        if escaped {
            match symbol {
                'w' | 'W' | 's' | 'S' | 'b' | 'B' => {
                    out.push('\\');
                    out.push(symbol);
                }
                '<' => out.push_str(r"\b{start}"),
                '>' => out.push_str(r"\b{end}"),
                c if c.is_ascii_punctuation() && c != '`' && c != '\'' => push_literal(&mut out, c),
                _ => return None,
            }
            at_start = false;
            continue;
        }

        match c {
            '[' => i = translate_bracket(&chars, i, &mut out)?,
            '.' => out.push('.'),
            '*' if at_start => {
                if extended {
                    return None;
                }
                out.push_str(r"\*");
            }
            '*' => {
                if out.ends_with(['*', '+', '?']) && !ends_escaped(&out) {
                    return None;
                }
                out.push('*');
            }
            '^' if extended || at_start => {
                out.push('^');
                // Still the start: `^*` is a literal star in basic syntax.
                continue;
            }
            '$' => {
                let at_end = i == chars.len()
                    || (chars[i] == '\\' && matches!(chars.get(i + 1), Some(')' | '|')));
                if extended || at_end {
                    out.push('$');
                } else {
                    out.push_str(r"\$");
                }
            }
            _ => push_literal(&mut out, c),
        }
        at_start = false;
    }
    (depth == 0).then_some(out)
}

/// True when the last character of `out` is escaped, so it is a literal.
fn ends_escaped(out: &str) -> bool {
    let body = &out[..out.len() - 1];
    (body.len() - body.trim_end_matches('\\').len()) % 2 == 1
}

/// Translates `[...]` from the character after `[`. In POSIX a backslash inside is a literal.
fn translate_bracket(chars: &[char], mut i: usize, out: &mut String) -> Option<usize> {
    out.push('[');
    if chars.get(i) == Some(&'^') {
        // A negated class must not match the line terminator.
        out.push_str(r"^\n");
        i += 1;
    }
    let first = i;
    loop {
        let c = *chars.get(i)?;
        match c {
            ']' if i > first => {
                out.push(']');
                return Some(i + 1);
            }
            '[' if matches!(chars.get(i + 1), Some(':')) => {
                let close = chars[i + 2..].windows(2).position(|w| w == [':', ']'])?;
                let name: String = chars[i + 2..i + 2 + close].iter().collect();
                const CLASSES: &[&str] = &[
                    "alnum", "alpha", "blank", "cntrl", "digit", "lower", "punct", "space",
                    "upper", "xdigit",
                ];
                if !CLASSES.contains(&name.as_str()) {
                    return None;
                }
                out.push_str(&format!("[:{name}:]"));
                i += close + 4;
            }
            '[' if matches!(chars.get(i + 1), Some('.' | '=')) => return None,
            '-' if i > first && chars.get(i + 1).is_some_and(|&n| n != ']') => {
                let (from, to) = (chars[i - 1], chars[i + 1]);
                // Only plain ranges such as `a-z`; anything else has corner cases.
                if !(from.is_ascii_alphanumeric() && to.is_ascii_alphanumeric() && from <= to) {
                    return None;
                }
                out.push('-');
                out.push(to);
                i += 2;
            }
            _ => {
                push_literal(out, c);
                i += 1;
            }
        }
    }
}

#[derive(Clone)]
struct GrepFile {
    /// Path as the output shows it.
    shown: String,
    path: PathBuf,
}

struct FileResult {
    stdout: Vec<u8>,
    selected: u64,
}

fn emit_grep_line(
    opts: &GrepOpts,
    name: Option<&str>,
    number: u64,
    separator: char,
    text: &[u8],
    stdout: &mut dyn Write,
) -> bool {
    let mut line_buf = Vec::new();
    if let Some(name) = name {
        line_buf.extend_from_slice(name.as_bytes());
        line_buf.push(separator as u8);
    }
    if opts.numbers {
        line_buf.extend_from_slice(format!("{number}{separator}").as_bytes());
    }
    line_buf.extend_from_slice(text);
    if !text.ends_with(b"\n") {
        line_buf.push(b'\n');
    }
    write_all_checked(stdout, &line_buf)
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum StreamReadErrorPolicy {
    StopAndSummarize,
    ReturnError,
}

struct StreamGrepResult {
    selected: bool,
    broken_pipe: bool,
    io_err: Option<io::Error>,
}

#[allow(clippy::too_many_arguments)]
fn stream_grep_reader<R: Read>(
    opts: &GrepOpts,
    reader: R,
    shown: &str,
    show_name: bool,
    context: bool,
    wrote_any: &mut bool,
    stdout: &mut dyn Write,
    stop: &(dyn Fn() -> bool + Sync),
    read_error_policy: StreamReadErrorPolicy,
) -> StreamGrepResult {
    let label = show_name.then_some(shown);
    let stop_after_first = matches!(opts.output, Output::Files | Output::Quiet);
    let max = if stop_after_first { Some(1) } else { opts.max };

    let mut br = BufReader::new(reader);
    let mut line = Vec::new();
    let mut line_no = 0u64;
    let mut selected = 0u64;
    let mut before_buf: VecDeque<(u64, Vec<u8>)> = VecDeque::with_capacity(opts.before);
    let mut after_remaining = 0usize;
    let mut last_printed_line: Option<u64> = None;
    let mut wrote_in_file = false;
    let mut broken_pipe = false;

    loop {
        if stop() {
            break;
        }
        line.clear();
        match br.read_until(b'\n', &mut line) {
            Ok(0) => break,
            Ok(_) => {}
            Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
            Err(e) => match read_error_policy {
                StreamReadErrorPolicy::StopAndSummarize => break,
                StreamReadErrorPolicy::ReturnError => {
                    return StreamGrepResult {
                        selected: selected > 0,
                        broken_pipe,
                        io_err: Some(e),
                    };
                }
            },
        }
        strip_line_cr(&mut line);
        line_no += 1;
        let body = line.strip_suffix(b"\n").unwrap_or(&line);
        let raw_match = opts.matcher.is_match(body).unwrap_or(false);
        let is_selected = if opts.invert { !raw_match } else { raw_match };

        if is_selected {
            selected += 1;
            if matches!(opts.output, Output::Lines | Output::OnlyMatching) && line.contains(&0) {
                let notice = format!("Binary file {shown} matches\n");
                if !write_all_checked(stdout, notice.as_bytes()) {
                    broken_pipe = true;
                }
                break;
            }
            match opts.output {
                Output::Lines => {
                    let first_ctx_line = before_buf.front().map_or(line_no, |(n, _)| *n);
                    let need_sep = if !wrote_in_file {
                        context && *wrote_any
                    } else {
                        context && last_printed_line.is_some_and(|prev| first_ctx_line > prev + 1)
                    };
                    if need_sep && !write_all_checked(stdout, b"--\n") {
                        broken_pipe = true;
                        break;
                    }
                    while let Some((ctx_no, ctx_line)) = before_buf.pop_front() {
                        if !emit_grep_line(opts, label, ctx_no, '-', &ctx_line, stdout) {
                            return StreamGrepResult {
                                selected: true,
                                broken_pipe: true,
                                io_err: None,
                            };
                        }
                        *wrote_any = true;
                    }
                    if !emit_grep_line(opts, label, line_no, ':', &line, stdout) {
                        broken_pipe = true;
                        break;
                    }
                    wrote_in_file = true;
                    *wrote_any = true;
                    last_printed_line = Some(line_no);
                    after_remaining = opts.after;
                }
                Output::OnlyMatching => {
                    let mut spans = Vec::new();
                    let _ = opts.matcher.find_iter(body, |m| {
                        if m.end() > m.start() {
                            spans.push((m.start(), m.end()));
                        }
                        true
                    });
                    for (start, end) in spans {
                        if !emit_grep_line(opts, label, line_no, ':', &body[start..end], stdout) {
                            return StreamGrepResult {
                                selected: true,
                                broken_pipe: true,
                                io_err: None,
                            };
                        }
                        wrote_in_file = true;
                        *wrote_any = true;
                    }
                }
                Output::Count | Output::Files | Output::Quiet => {}
            }
            if max.is_some_and(|m| selected >= m) {
                break;
            }
        } else if matches!(opts.output, Output::Lines) {
            if after_remaining > 0 {
                if !emit_grep_line(opts, label, line_no, '-', &line, stdout) {
                    broken_pipe = true;
                    break;
                }
                wrote_in_file = true;
                *wrote_any = true;
                last_printed_line = Some(line_no);
                after_remaining -= 1;
            } else if opts.before > 0 {
                if before_buf.len() == opts.before {
                    before_buf.pop_front();
                }
                before_buf.push_back((line_no, line.clone()));
            }
        }
    }

    if !broken_pipe {
        match opts.output {
            Output::Count => {
                let out = if show_name {
                    format!("{shown}:{selected}\n")
                } else {
                    format!("{selected}\n")
                };
                if !write_all_checked(stdout, out.as_bytes()) {
                    broken_pipe = true;
                } else {
                    *wrote_any = true;
                }
            }
            Output::Files if selected > 0 => {
                let out = format!("{shown}\n");
                if !write_all_checked(stdout, out.as_bytes()) {
                    broken_pipe = true;
                } else {
                    *wrote_any = true;
                }
            }
            _ => {}
        }
    }

    StreamGrepResult {
        selected: selected > 0,
        broken_pipe,
        io_err: None,
    }
}

fn run_grep_stdin_stream(
    opts: &GrepOpts,
    stdin: Option<&mut dyn Read>,
    stdout: &mut dyn Write,
    stop: &(dyn Fn() -> bool + Sync),
) -> i32 {
    let mut empty = io::empty();
    let reader: &mut dyn Read = match stdin {
        Some(r) => r,
        None => &mut empty,
    };
    let show_name = opts.with_name == Some(true);
    let context = opts.before > 0 || opts.after > 0;
    let mut wrote_any = false;
    let res = stream_grep_reader(
        opts,
        reader,
        "(standard input)",
        show_name,
        context,
        &mut wrote_any,
        stdout,
        stop,
        StreamReadErrorPolicy::StopAndSummarize,
    );
    if res.selected {
        0
    } else {
        1
    }
}

fn run_grep_stream(
    opts: &GrepOpts,
    cwd: &Path,
    stdin: Option<&mut dyn Read>,
    stdout: &mut dyn Write,
    stderr: &mut dyn Write,
    stop: &(dyn Fn() -> bool + Sync),
) -> Option<i32> {
    run_grep_stream_inner(opts, cwd, stdin, stdout, stderr, stop, None)
}

fn run_grep_stream_inner(
    opts: &GrepOpts,
    cwd: &Path,
    stdin: Option<&mut dyn Read>,
    stdout: &mut dyn Write,
    stderr: &mut dyn Write,
    stop: &(dyn Fn() -> bool + Sync),
    visited: Option<&AtomicUsize>,
) -> Option<i32> {
    let code = |result: &Option<i32>| *result;
    tree_index::recorded(stdout, stderr, stop, code, |stdout, stderr, keep| {
        search_operands(opts, cwd, stdin, stdout, stderr, stop, visited, keep)
    })
}

#[allow(clippy::too_many_arguments)]
fn search_operands(
    opts: &GrepOpts,
    cwd: &Path,
    stdin: Option<&mut dyn Read>,
    stdout: &mut dyn Write,
    stderr: &mut dyn Write,
    stop: &(dyn Fn() -> bool + Sync),
    visited: Option<&AtomicUsize>,
    keep: &mut Keep,
) -> Option<i32> {
    if opts.files.is_empty() && !opts.recursive {
        return Some(run_grep_stdin_stream(opts, stdin, stdout, stop));
    }

    let mut err_buf = String::new();
    let mut initial_items = VecDeque::new();
    let mut failed = false;
    let mut searched_dir = false;

    let operands = if opts.files.is_empty() {
        vec![String::new()]
    } else {
        opts.files.clone()
    };
    for operand in &operands {
        if operand == "-" {
            return None;
        }
        let path = if operand.is_empty() {
            cwd.to_path_buf()
        } else {
            full_path(cwd, operand)
        };
        match fs::metadata(&path) {
            Ok(meta) if meta.is_dir() => {
                if !opts.recursive {
                    return None;
                }
                searched_dir = true;
                initial_items.push_back(WalkItem::Dir {
                    path,
                    shown: operand.clone(),
                });
            }
            Ok(_) => {
                let name = path.file_name()?.to_owned();
                if selects_file(opts, Path::new(&name)) {
                    initial_items.push_back(WalkItem::File(GrepFile {
                        shown: operand.clone(),
                        path,
                    }));
                }
            }
            Err(e) if e.kind() == io::ErrorKind::NotFound => {
                failed = true;
                if !opts.silent {
                    err_buf.push_str(&format!("grep: {operand}: No such file or directory\n"));
                }
            }
            Err(_) => return None,
        }
    }

    let contents = match initial_items.front() {
        Some(WalkItem::Dir { path, .. }) if operands.len() == 1 => walk_cache::contents(path),
        _ => None,
    };

    // The files of one folder are the same until a name changes.
    let cached_root = match initial_items.front() {
        Some(WalkItem::Dir { path, shown }) if operands.len() == 1 => {
            Some((path.clone(), shown.clone()))
        }
        _ => None,
    };

    let show_name = opts
        .with_name
        .unwrap_or(searched_dir || opts.files.len() > 1);
    let context = opts.before > 0 || opts.after > 0;
    let workers = ordered_pool::default_worker_count();
    let single_file = !searched_dir && initial_items.len() <= 1;

    let mut state = GrepEmitState {
        err_buf: &mut err_buf,
        err_flushed: false,
        failed: &mut failed,
        wrote_any: false,
        selected: false,
    };

    let mut lookup = match &cached_root {
        Some((root, shown)) => {
            let globs = |globs: &[GlobMatcher]| {
                let globs: Vec<&str> = globs.iter().map(|g| g.glob().glob()).collect();
                format!("{globs:?}")
            };
            let key = format!(
                "grep|{shown}|{}|{}|{}",
                globs(&opts.include),
                globs(&opts.exclude),
                globs(&opts.exclude_dir)
            );
            let depends = Depends {
                hidden: true,
                ..Depends::default()
            };
            walk_cache::lookup_with(root, key, depends, contents)
        }
        None => Lookup::Miss(None),
    };
    // Threads cost more to start than a few files cost to search.
    let mut few = false;
    // A kept list can be answered from an earlier run, or searched only where a match can be.
    if let (Lookup::Hit(list), Some(contents)) = (&lookup, contents) {
        let kept: tree_index::List = list.clone();
        let removed = contents.version().0;
        let key = format!("{}\0{}", opts.command, cwd.display());
        if let Some((output, code)) = tree_index::recall(&key, &kept, removed) {
            // A reader that is gone needs no more lines.
            let _ = stdout.write_all(&output);
            return Some(code);
        }
        let paths = list
            .iter()
            .map(|item: &Result<GrepFile, Arc<WalkError>>| match item {
                Ok(file) => file.path.as_path(),
                Err(_) => Path::new(""),
            });
        let plan = tree_index::plan(&kept, list.len(), paths, contents, opts.needles.as_ref());
        *keep = plan.complete.then_some((key, kept, removed));
        if let Some(only) = plan.only {
            few = only.len() <= tree_index::FEW_FILES;
            lookup = Lookup::Hit(Arc::new(
                only.into_iter().map(|i| list[i].clone()).collect(),
            ));
        }
    }
    let files = move || {
        Items::new(lookup, || {
            LazyGrepWalk::new(opts, initial_items, stop).map(|item| match item {
                Ok(file) => Step::Keep(Ok(file)),
                Err(error) => Step::Fail(Some(Err(Arc::new(error)))),
            })
        })
        .flatten()
    };

    if workers == 1 || single_file || few {
        let searcher = &mut grep_searcher(opts);
        for item in files() {
            if stop() {
                break;
            }
            let outcome = match item {
                Ok(file) => {
                    if let Some(c) = visited {
                        c.fetch_add(1, Ordering::Relaxed);
                    }
                    search_one_grep_file(searcher, opts, file, show_name, contents)
                }
                Err(we) => GrepFileOutcome::WalkError(we),
            };
            match handle_grep_outcome(
                opts, show_name, context, outcome, &mut state, stdout, stderr, stop,
            ) {
                EmitAction::Continue => {}
                EmitAction::Stop => break,
                EmitAction::Fallback => return None,
            }
        }
    } else {
        let mut should_fallback = false;
        let outcome = ordered_pool::run_ordered_pool(
            PoolConfig::new(workers),
            stop,
            || files().map(Some),
            |item| {
                if item.is_ok() {
                    if let Some(c) = visited {
                        c.fetch_add(1, Ordering::Relaxed);
                    }
                }
            },
            || grep_searcher(opts),
            |searcher, items, quit| {
                let mut outcomes = Vec::new();
                for item in items {
                    if quit.load(Ordering::Relaxed) || stop() {
                        outcomes.push(GrepFileOutcome::Stopped);
                        break;
                    }
                    let outcome = match item {
                        Ok(file) => search_one_grep_file(searcher, opts, file, show_name, contents),
                        Err(we) => GrepFileOutcome::WalkError(we),
                    };
                    if opts.output == Output::Quiet && outcome.has_match() {
                        quit.store(true, Ordering::Relaxed);
                        outcomes.push(outcome);
                        break;
                    }
                    if matches!(
                        &outcome,
                        GrepFileOutcome::Result(res) if res.selected == 0 && res.stdout.is_empty()
                    ) {
                        continue;
                    }
                    outcomes.push(outcome);
                }
                outcomes
            },
            |outcomes| {
                opts.output == Output::Quiet && outcomes.iter().any(GrepFileOutcome::has_match)
            },
            |batch_outcomes| {
                for item in batch_outcomes {
                    match handle_grep_outcome(
                        opts, show_name, context, item, &mut state, stdout, stderr, stop,
                    ) {
                        EmitAction::Continue => {}
                        EmitAction::Stop => return ControlFlow::Break(()),
                        EmitAction::Fallback => {
                            should_fallback = true;
                            return ControlFlow::Break(());
                        }
                    }
                }
                ControlFlow::Continue(())
            },
        );
        if outcome == PoolOutcome::ShortCircuited {
            state.selected = true;
        }
        if should_fallback {
            return None;
        }
    }

    if !state.err_flushed && !state.err_buf.is_empty() {
        let _ = stderr.write_all(state.err_buf.as_bytes());
    }
    let selected = state.selected;
    let code = if failed && !(opts.output == Output::Quiet && selected) {
        2
    } else if selected {
        0
    } else {
        1
    };
    Some(code)
}

fn selects_file(opts: &GrepOpts, name: &Path) -> bool {
    (opts.include.is_empty() || opts.include.iter().any(|g| g.is_match(name)))
        && !opts.exclude.iter().any(|g| g.is_match(name))
}

enum WalkItem {
    File(GrepFile),
    Dir { path: PathBuf, shown: String },
}

struct WalkError {
    shown: String,
    err: Option<io::Error>,
}

/// Lazy directory-order iterator yielding files below target directories in `fs::read_dir` DFS order.
struct LazyGrepWalk<'a> {
    opts: &'a GrepOpts,
    stack: Vec<VecDeque<WalkItem>>,
    /// Folders that were read ahead. One that is not here is read when the walk comes to it.
    ahead: HashMap<PathBuf, Frame>,
}

type Frame = Result<VecDeque<WalkItem>, WalkError>;

/// The frames of the tree of one folder operand, read on several threads.
fn read_ahead(
    opts: &GrepOpts,
    root: &Path,
    shown: &str,
    stop: &(dyn Fn() -> bool + Sync),
) -> HashMap<PathBuf, Frame> {
    folders::read_tree(root, stop, |folder, _| {
        let below_root: Vec<_> = folder
            .strip_prefix(root)
            .into_iter()
            .flat_map(|rest| rest.iter())
            .filter_map(|name| name.to_str())
            .collect();
        let shown = match (shown, below_root.join("/")) {
            (shown, below) if below.is_empty() => shown.to_string(),
            ("", below) => below,
            (shown, below) => format!("{}/{below}", shown.trim_end_matches('/')),
        };
        let frame = read_dir_frame(opts, folder, &shown);
        let below = frame
            .iter()
            .flatten()
            .filter_map(|item| match item {
                WalkItem::Dir { path, .. } => Some(path.clone()),
                WalkItem::File(_) => None,
            })
            .collect();
        (frame, below)
    })
}

impl<'a> LazyGrepWalk<'a> {
    fn new(
        opts: &'a GrepOpts,
        initial: VecDeque<WalkItem>,
        stop: &(dyn Fn() -> bool + Sync),
    ) -> Self {
        let ahead = match (initial.len(), initial.front()) {
            (1, Some(WalkItem::Dir { path, shown })) => read_ahead(opts, path, shown, stop),
            _ => HashMap::new(),
        };
        let mut stack = Vec::new();
        if !initial.is_empty() {
            stack.push(initial);
        }
        Self { opts, stack, ahead }
    }
}

impl Iterator for LazyGrepWalk<'_> {
    type Item = Result<GrepFile, WalkError>;

    fn next(&mut self) -> Option<Self::Item> {
        while let Some(top) = self.stack.last_mut() {
            if let Some(item) = top.pop_front() {
                match item {
                    WalkItem::File(file) => return Some(Ok(file)),
                    WalkItem::Dir { path, shown } => match self
                        .ahead
                        .remove(&path)
                        .unwrap_or_else(|| read_dir_frame(self.opts, &path, &shown))
                    {
                        Ok(frame) => {
                            if !frame.is_empty() {
                                self.stack.push(frame);
                            }
                        }
                        Err(err) => return Some(Err(err)),
                    },
                }
            } else {
                self.stack.pop();
            }
        }
        None
    }
}

fn read_dir_frame(
    opts: &GrepOpts,
    dir: &Path,
    shown: &str,
) -> Result<VecDeque<WalkItem>, WalkError> {
    let mut pending = VecDeque::new();
    let rd = fs::read_dir(dir).map_err(|err| WalkError {
        shown: shown.to_string(),
        err: Some(err),
    })?;
    for entry in rd {
        let entry = entry.map_err(|err| WalkError {
            shown: shown.to_string(),
            err: Some(err),
        })?;
        let name = entry.file_name();
        let kind = entry.file_type().map_err(|err| WalkError {
            shown: shown.to_string(),
            err: Some(err),
        })?;
        let Some(text) = name.to_str() else {
            return Err(WalkError {
                shown: shown.to_string(),
                err: None,
            });
        };
        let child_shown = if shown.is_empty() {
            text.to_string()
        } else {
            format!("{}/{text}", shown.trim_end_matches('/'))
        };
        if kind.is_dir() {
            if !opts.exclude_dir.iter().any(|g| g.is_match(&name)) {
                pending.push_back(WalkItem::Dir {
                    path: entry.path(),
                    shown: child_shown,
                });
            }
        } else if kind.is_file() && selects_file(opts, Path::new(&name)) {
            pending.push_back(WalkItem::File(GrepFile {
                shown: child_shown,
                path: entry.path(),
            }));
        }
    }
    Ok(pending)
}

enum GrepFileOutcome {
    Result(FileResult),
    BinaryMatch { shown: String },
    TooLarge { path: PathBuf, shown: String },
    IoError { shown: String, err: io::Error },
    WalkError(Arc<WalkError>),
    Stopped,
}

impl GrepFileOutcome {
    fn has_match(&self) -> bool {
        match self {
            Self::Result(res) => res.selected > 0,
            Self::BinaryMatch { .. } => true,
            Self::TooLarge { .. } | Self::IoError { .. } | Self::WalkError(_) | Self::Stopped => {
                false
            }
        }
    }
}

struct GrepEmitState<'a> {
    err_buf: &'a mut String,
    err_flushed: bool,
    failed: &'a mut bool,
    wrote_any: bool,
    selected: bool,
}

impl GrepEmitState<'_> {
    fn flush_err(&mut self, stderr: &mut dyn Write) {
        if !self.err_flushed && !self.err_buf.is_empty() {
            let _ = stderr.write_all(self.err_buf.as_bytes());
            self.err_flushed = true;
        }
    }
}

enum EmitAction {
    Continue,
    Stop,
    Fallback,
}

fn search_one_grep_file(
    searcher: &mut Searcher,
    opts: &GrepOpts,
    file: GrepFile,
    show_name: bool,
    contents: Option<Contents>,
) -> GrepFileOutcome {
    let kept = contents.and_then(|contents| contents.get(&file.path));
    // One open for the size and the content.
    let read = match &kept {
        Some(kept) => Ok(Some(Cow::Borrowed(&kept.bytes[..]))),
        None => fs::File::open(&file.path).and_then(|mut open| {
            let len = open.metadata()?.len();
            if len > MAX_FILE_BYTES {
                return Ok(None);
            }
            let mut bytes = Vec::with_capacity(len as usize);
            Read::read_to_end(&mut open, &mut bytes)?;
            Ok(Some(Cow::Owned(bytes)))
        }),
    };
    let bytes = match read {
        Ok(Some(b)) => b,
        Ok(None) => {
            return GrepFileOutcome::TooLarge {
                path: file.path,
                shown: file.shown,
            };
        }
        Err(err) => {
            return GrepFileOutcome::IoError {
                shown: file.shown,
                err,
            };
        }
    };
    let text = match &kept {
        Some(kept) if kept.has_cr => {
            Cow::Borrowed(&kept.lf.get_or_init(|| without_cr(kept.bytes.clone()))[..])
        }
        Some(_) => bytes,
        None => Cow::Owned(without_cr(bytes.into_owned())),
    };
    match search(searcher, opts, &text, &file.shown, show_name) {
        Some(res) => GrepFileOutcome::Result(res),
        None => {
            if text.contains(&0) {
                GrepFileOutcome::BinaryMatch { shown: file.shown }
            } else {
                GrepFileOutcome::IoError {
                    shown: file.shown,
                    err: io::Error::other("search failed"),
                }
            }
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn handle_grep_outcome(
    opts: &GrepOpts,
    show_name: bool,
    context: bool,
    outcome: GrepFileOutcome,
    state: &mut GrepEmitState<'_>,
    stdout: &mut dyn Write,
    stderr: &mut dyn Write,
    stop: &(dyn Fn() -> bool + Sync),
) -> EmitAction {
    match outcome {
        GrepFileOutcome::Stopped => EmitAction::Stop,
        GrepFileOutcome::Result(result) => {
            if result.selected > 0 {
                state.selected = true;
                if opts.output == Output::Quiet {
                    return EmitAction::Stop;
                }
            }
            if result.stdout.is_empty() {
                return EmitAction::Continue;
            }
            if stop() {
                return EmitAction::Stop;
            }
            state.flush_err(stderr);
            if context && state.wrote_any && !write_all_checked(stdout, b"--\n") {
                return EmitAction::Stop;
            }
            if !write_all_checked(stdout, &result.stdout) {
                return EmitAction::Stop;
            }
            state.wrote_any = true;
            EmitAction::Continue
        }
        GrepFileOutcome::BinaryMatch { shown } => {
            if opts.output == Output::Quiet {
                state.selected = true;
                return EmitAction::Stop;
            }
            if !state.wrote_any {
                return EmitAction::Fallback;
            }
            if stop() {
                return EmitAction::Stop;
            }
            state.selected = true;
            state.flush_err(stderr);
            let notice = format!("Binary file {shown} matches\n");
            if !write_all_checked(stdout, notice.as_bytes()) {
                return EmitAction::Stop;
            }
            EmitAction::Continue
        }
        GrepFileOutcome::TooLarge { path, shown } => {
            if !state.wrote_any {
                return EmitAction::Fallback;
            }
            state.flush_err(stderr);
            let (file_selected, broken_pipe, io_err) = stream_large_grep_file(
                opts,
                &path,
                &shown,
                show_name,
                context,
                &mut state.wrote_any,
                stdout,
                stop,
            );
            state.selected |= file_selected;
            if let Some(err) = io_err {
                *state.failed = true;
                if !opts.silent {
                    let _ = stderr.write_all(format!("grep: {shown}: {err}\n").as_bytes());
                }
            }
            if broken_pipe || (opts.output == Output::Quiet && state.selected) {
                EmitAction::Stop
            } else {
                EmitAction::Continue
            }
        }
        GrepFileOutcome::IoError { shown, err } => {
            if !state.wrote_any {
                return EmitAction::Fallback;
            }
            *state.failed = true;
            state.flush_err(stderr);
            if !opts.silent {
                let _ = stderr.write_all(format!("grep: {shown}: {err}\n").as_bytes());
            }
            EmitAction::Continue
        }
        GrepFileOutcome::WalkError(we) => {
            if !state.wrote_any {
                return EmitAction::Fallback;
            }
            *state.failed = true;
            state.flush_err(stderr);
            if !opts.silent {
                if let Some(err) = &we.err {
                    let _ = stderr.write_all(format!("grep: {}: {err}\n", we.shown).as_bytes());
                }
            }
            EmitAction::Continue
        }
    }
}

/// Streams a >32 MiB file line-by-line after stdout has already been emitted so we never
/// fall back to external `grep` and duplicate output.
#[allow(clippy::too_many_arguments)]
fn stream_large_grep_file(
    opts: &GrepOpts,
    path: &Path,
    shown: &str,
    show_name: bool,
    context: bool,
    wrote_any: &mut bool,
    stdout: &mut dyn Write,
    stop: &(dyn Fn() -> bool + Sync),
) -> (bool, bool, Option<io::Error>) {
    let file = match File::open(path) {
        Ok(f) => f,
        Err(e) => return (false, false, Some(e)),
    };
    let res = stream_grep_reader(
        opts,
        file,
        shown,
        show_name,
        context,
        wrote_any,
        stdout,
        stop,
        StreamReadErrorPolicy::ReturnError,
    );
    (res.selected, res.broken_pipe, res.io_err)
}

/// Test-only helper kept for `a_stopped_search_reads_no_file`.
#[cfg(test)]
fn search_files(
    opts: &GrepOpts,
    files: &[GrepFile],
    show_name: bool,
    stop: &(dyn Fn() -> bool + Sync),
) -> Option<Vec<FileResult>> {
    files
        .iter()
        .map(|file| {
            if stop() {
                return Some(FileResult {
                    stdout: Vec::new(),
                    selected: 0,
                });
            }
            let text = without_cr(read_bytes(&file.path).ok()?);
            search(
                &mut grep_searcher(opts),
                opts,
                &text,
                &file.shown,
                show_name,
            )
        })
        .collect()
}

fn grep_searcher(opts: &GrepOpts) -> Searcher {
    let stop_after_first = matches!(opts.output, Output::Files | Output::Quiet);
    SearcherBuilder::new()
        .line_number(true)
        .invert_match(opts.invert)
        .before_context(opts.before)
        .after_context(opts.after)
        .max_matches(if stop_after_first { Some(1) } else { opts.max })
        .build()
}

/// `None` when the file has a selected line and a NUL byte: the real grep then prints
/// `Binary file .. matches` instead of the lines.
fn search(
    searcher: &mut Searcher,
    opts: &GrepOpts,
    text: &[u8],
    name: &str,
    show_name: bool,
) -> Option<FileResult> {
    let mut printer = GrepPrinter {
        opts,
        name: show_name.then_some(name),
        out: Vec::new(),
        selected: 0,
    };
    searcher
        .search_slice(&opts.matcher, text, &mut printer)
        .ok()?;
    let GrepPrinter {
        mut out, selected, ..
    } = printer;
    if selected > 0
        && matches!(opts.output, Output::Lines | Output::OnlyMatching)
        && text.contains(&0)
    {
        return None;
    }
    match opts.output {
        Output::Count => {
            if show_name {
                out.extend_from_slice(name.as_bytes());
                out.push(b':');
            }
            out.extend_from_slice(format!("{selected}\n").as_bytes());
        }
        Output::Files if selected > 0 => {
            out.extend_from_slice(name.as_bytes());
            out.push(b'\n');
        }
        _ => {}
    }
    Some(FileResult {
        stdout: out,
        selected,
    })
}

struct GrepPrinter<'a> {
    opts: &'a GrepOpts,
    name: Option<&'a str>,
    out: Vec<u8>,
    selected: u64,
}

impl GrepPrinter<'_> {
    fn line(&mut self, number: Option<u64>, separator: char, text: &[u8]) {
        if let Some(name) = self.name {
            self.out.extend_from_slice(name.as_bytes());
            self.out.push(separator as u8);
        }
        if self.opts.numbers {
            self.out
                .extend_from_slice(format!("{}{separator}", number.unwrap_or(0)).as_bytes());
        }
        self.out.extend_from_slice(text);
        if !text.ends_with(b"\n") {
            self.out.push(b'\n');
        }
    }
}

impl Sink for &mut GrepPrinter<'_> {
    type Error = io::Error;

    fn matched(&mut self, _: &Searcher, found: &SinkMatch<'_>) -> io::Result<bool> {
        self.selected += 1;
        match self.opts.output {
            Output::Lines => self.line(found.line_number(), ':', found.bytes()),
            Output::OnlyMatching => {
                let line = found.bytes().strip_suffix(b"\n").unwrap_or(found.bytes());
                let mut spans = Vec::new();
                self.opts
                    .matcher
                    .find_iter(line, |m| {
                        if m.end() > m.start() {
                            spans.push((m.start(), m.end()));
                        }
                        true
                    })
                    .map_err(io::Error::other)?;
                for (start, end) in spans {
                    self.line(found.line_number(), ':', &line[start..end]);
                }
            }
            _ => {}
        }
        Ok(true)
    }

    fn context(&mut self, _: &Searcher, context: &SinkContext<'_>) -> io::Result<bool> {
        self.line(context.line_number(), '-', context.bytes());
        Ok(true)
    }

    fn context_break(&mut self, _: &Searcher) -> io::Result<bool> {
        self.out.extend_from_slice(b"--\n");
        Ok(true)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn words(args: &[&str]) -> Vec<String> {
        args.iter().map(|a| a.to_string()).collect()
    }

    /// Exit code and stdout, or `None` when the real tool must run.
    fn run_in(dir: &Path, cmd: &str, args: &[&str], stdin: &str) -> Option<(i32, String)> {
        match run(cmd, &words(args), dir, stdin.as_bytes(), &|| false) {
            BuiltinOutcome::Handled {
                exit_code, stdout, ..
            } => Some((exit_code, String::from_utf8(stdout).unwrap())),
            BuiltinOutcome::Fallback => None,
        }
    }

    /// Expected values were recorded from GNU grep 3.0, sed 4.9 and cut 8.32 of Git for Windows.
    #[test]
    fn output_matches_the_tools_of_git_for_windows() {
        let dir = std::env::temp_dir().join(format!("axish-text-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(dir.join("src/deep")).unwrap();
        fs::write(dir.join("a.txt"), "foo\nbar\na|b\nx+y\nfoo_bar foo\n").unwrap();
        fs::write(dir.join("crlf.txt"), "foo\r\nbar\r\n").unwrap();
        fs::write(dir.join("src/b.rs"), "fn a() {}\nlet b;\nlet c;\nfn d() {}").unwrap();
        fs::write(dir.join("src/deep/c.rs"), "fn e() {}\n").unwrap();
        fs::write(dir.join("src/n.md"), "fn\n").unwrap();
        let cases: &[(&str, &[&str], i32, &str)] = &[
            (
                "grep",
                &["-n", r"foo\|a|b", "a.txt"],
                0,
                "1:foo\n3:a|b\n5:foo_bar foo\n",
            ),
            (
                "grep",
                &["-nE", "^(foo|x\\+y)$", "a.txt"],
                0,
                "1:foo\n4:x+y\n",
            ),
            ("grep", &["x+y", "a.txt", "crlf.txt"], 0, "a.txt:x+y\n"),
            ("grep", &["-n", "foo$", "crlf.txt"], 0, "1:foo\n"),
            (
                "grep",
                &["-c", "fn", "a.txt", "src/b.rs"],
                0,
                "a.txt:0\nsrc/b.rs:2\n",
            ),
            ("grep", &["-on", "o[^ ]*r", "a.txt"], 0, "5:oo_bar\n"),
            ("grep", &["-w", "foo", "a.txt"], 0, "foo\nfoo_bar foo\n"),
            (
                "grep",
                &["-A1", "-n", "fn", "src/b.rs"],
                0,
                "1:fn a() {}\n2-let b;\n--\n4:fn d() {}\n",
            ),
            (
                "grep",
                &["-rn", "--include=*.rs", "fn", "src"],
                0,
                "src/b.rs:1:fn a() {}\nsrc/b.rs:4:fn d() {}\nsrc/deep/c.rs:1:fn e() {}\n",
            ),
            (
                "grep",
                &["-rl", "--exclude-dir=deep", "fn"],
                0,
                "src/b.rs\nsrc/n.md\n",
            ),
            (
                "grep",
                &["-rn", "bar", "a.txt"],
                0,
                "2:bar\n5:foo_bar foo\n",
            ),
            ("grep", &["zzz", "a.txt"], 1, ""),
            ("grep", &["foo", "nope", "crlf.txt"], 2, "crlf.txt:foo\n"),
            ("sed", &["-n", "4p;1,2p", "a.txt"], 0, "foo\nbar\nx+y\n"),
            ("sed", &["-n", "3,$p", "src/b.rs"], 0, "let c;\nfn d() {}"),
            ("sed", &["-n", "4,2p", "a.txt"], 0, "x+y\n"),
            ("sed", &["-n", "2p", "crlf.txt"], 0, "bar\n"),
            ("cut", &["-c2-3", "a.txt"], 0, "oo\nar\n|b\n+y\noo\n"),
            ("cut", &["-c2-", "crlf.txt"], 0, "oo\r\nar\r\n"),
        ];
        for (cmd, args, code, stdout) in cases {
            assert_eq!(
                run_in(&dir, cmd, args, ""),
                Some((*code, stdout.to_string())),
                "{cmd} {args:?}"
            );
        }
        assert_eq!(
            run_in(&dir, "grep", &["-n", "b"], "a\nb"),
            Some((0, "2:b\n".to_string()))
        );

        // A NUL byte in a file with a match, and a directory without -r, need the real grep.
        fs::write(dir.join("bin.dat"), "foo\0\n").unwrap();
        assert_eq!(run_in(&dir, "grep", &["foo", "bin.dat"], ""), None);
        assert_eq!(run_in(&dir, "grep", &["foo", "src"], ""), None);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn commands_with_other_rules_go_to_the_real_tool() {
        for (cmd, args) in [
            ("grep", &["-P", "x", "f"][..]),
            ("grep", &[r"\(a\)\1", "f"]),
            ("grep", &[r"\d", "f"]),
            ("grep", &["-E", "a**", "f"]),
            ("grep", &["-o", r"foo\|foobar", "f"]),
            ("grep", &["-L", "x", "f"]),
            ("grep", &["-A0", "x", "f"]),
            ("grep", &["-n"]),
            ("sed", &["s/a/b/", "f"]),
            ("sed", &["-n", "/x/p", "f"]),
            ("sed", &["-i", "1p", "f"]),
            ("cut", &["-d:", "-f1", "f"]),
            ("cut", &["-c1,3", "f"]),
        ] {
            assert!(!supports(cmd, &words(args)), "{cmd} {args:?}");
        }
    }

    #[test]
    fn a_stopped_search_reads_no_file() {
        let missing = Path::new(r"C:\axish-missing-dir");
        let opts = GrepOpts::parse("grep", &words(&["x"])).unwrap();
        let file = GrepFile {
            shown: "f".into(),
            path: missing.join("f"),
        };
        assert!(search_files(&opts, &[file], false, &|| true).is_some());
    }

    #[test]
    fn streaming_grep_stops_cleanly_on_broken_pipe() {
        let (r, w) = axish_win32::os_pipe::pipe().unwrap();
        // Close reader immediately so the first write sees BrokenPipe.
        drop(r);
        let mut writer = w.into_file();
        let input = "match-line\n".repeat(10_000);
        let mut cursor = std::io::Cursor::new(input.as_bytes());
        let mut err = Vec::new();
        let outcome = run_stream(
            "grep",
            &words(&["match"]),
            Path::new("."),
            Some(&mut cursor),
            &mut writer,
            &mut err,
            &|| false,
        );
        assert!(matches!(
            outcome,
            StreamBuiltinOutcome::Handled { exit_code: 0, .. }
        ));
        assert!(err.is_empty());
        // Grep must stop well before consuming the entire input buffer.
        assert!((cursor.position() as usize) < input.len());
    }

    fn make_many_grep_files(tag: &str, dirs: usize, files_per_dir: usize) -> PathBuf {
        let root = std::env::temp_dir().join(format!("axish-grep-{tag}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        fs::create_dir_all(&root).unwrap();
        for d in 0..dirs {
            let sub = root.join(format!("d{d:03}"));
            fs::create_dir_all(&sub).unwrap();
            for f in 0..files_per_dir {
                fs::write(
                    sub.join(format!("f{f:03}.txt")),
                    format!("needle in d{d:03}/f{f:03}\n"),
                )
                .unwrap();
            }
        }
        root
    }

    #[test]
    fn streaming_grep_recursive_stops_early_on_broken_pipe() {
        let dir = make_many_grep_files("rec-bp", 40, 50); // 2,000 files
        let (out_r, out_w) = axish_win32::os_pipe::pipe().unwrap();
        drop(out_r);

        let opts = GrepOpts::parse("grep", &words(&["-r", "needle", "."])).unwrap();
        let visited = AtomicUsize::new(0);
        let mut writer = out_w.into_file();
        let mut err = Vec::new();
        let code = run_grep_stream_inner(
            &opts,
            &dir,
            None,
            &mut writer,
            &mut err,
            &|| false,
            Some(&visited),
        );
        drop(writer);
        let _ = fs::remove_dir_all(&dir);

        assert_eq!(code, Some(0));
        assert!(err.is_empty());
        let seen = visited.load(Ordering::Relaxed);
        assert!(
            seen > 0 && seen < 256,
            "expected grep -r to stop early on broken pipe, visited {seen} / 2000 files"
        );
    }

    #[test]
    fn grep_recursive_quiet_stops_after_first_match() {
        let dir = make_many_grep_files("rec-quiet", 40, 50); // 2,000 files
        let opts = GrepOpts::parse("grep", &words(&["-rq", "needle", "."])).unwrap();
        let visited = AtomicUsize::new(0);
        let mut out = Vec::new();
        let mut err = Vec::new();
        let code = run_grep_stream_inner(
            &opts,
            &dir,
            None,
            &mut out,
            &mut err,
            &|| false,
            Some(&visited),
        );
        let _ = fs::remove_dir_all(&dir);

        assert_eq!(code, Some(0));
        assert!(out.is_empty());
        assert!(err.is_empty());
        let seen = visited.load(Ordering::Relaxed);
        assert!(
            seen > 0 && seen < 256,
            "expected grep -rq to stop after first match, visited {seen} / 2000 files"
        );
    }

    #[test]
    fn grep_recursive_binary_after_text_match_does_not_fallback_or_duplicate() {
        let dir = std::env::temp_dir().join(format!("axish-grep-bin-after-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(dir.join("first")).unwrap();
        fs::create_dir_all(dir.join("second")).unwrap();
        fs::write(dir.join("first/a.txt"), "needle text line\n").unwrap();
        fs::write(dir.join("second/b.bin"), b"needle\0binary\n").unwrap();

        let mut out = Vec::new();
        let mut err = Vec::new();
        let outcome = run_stream(
            "grep",
            &words(&["-r", "needle", "first", "second"]),
            &dir,
            None,
            &mut out,
            &mut err,
            &|| false,
        );
        let _ = fs::remove_dir_all(&dir);

        assert_eq!(
            outcome,
            StreamBuiltinOutcome::Handled {
                exit_code: 0,
                route: ROUTE,
            }
        );
        assert!(err.is_empty());
        assert_eq!(
            String::from_utf8(out).unwrap(),
            "first/a.txt:needle text line\nBinary file second/b.bin matches\n"
        );
    }

    struct ScriptedReader {
        steps: VecDeque<io::Result<Vec<u8>>>,
    }

    impl ScriptedReader {
        fn new(steps: Vec<io::Result<Vec<u8>>>) -> Self {
            Self {
                steps: steps.into(),
            }
        }
    }

    impl Read for ScriptedReader {
        fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
            match self.steps.pop_front() {
                None => Ok(0),
                Some(Err(e)) => Err(e),
                Some(Ok(chunk)) => {
                    let n = chunk.len().min(buf.len());
                    buf[..n].copy_from_slice(&chunk[..n]);
                    if n < chunk.len() {
                        self.steps.push_front(Ok(chunk[n..].to_vec()));
                    }
                    Ok(n)
                }
            }
        }
    }

    struct BrokenPipeWriter {
        allow_writes: usize,
        written: Vec<u8>,
    }

    impl BrokenPipeWriter {
        fn new(allow_writes: usize) -> Self {
            Self {
                allow_writes,
                written: Vec::new(),
            }
        }
    }

    impl Write for BrokenPipeWriter {
        fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
            if self.allow_writes == 0 {
                return Err(io::Error::new(io::ErrorKind::BrokenPipe, "broken pipe"));
            }
            self.allow_writes -= 1;
            self.written.extend_from_slice(buf);
            Ok(buf.len())
        }

        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }

    #[test]
    fn stdin_streaming_handles_context_only_matching_max_and_summaries() {
        let input = "l1\r\nhit one\r\nl3\r\nl4\r\nl5\r\nhit two hit\r\nl7\r\n";

        let opts = GrepOpts::parse("grep", &words(&["-n", "-B1", "-A1", "hit"])).unwrap();
        let mut cursor = Cursor::new(input.as_bytes());
        let mut out = Vec::new();
        let code = run_grep_stdin_stream(&opts, Some(&mut cursor), &mut out, &|| false);
        assert_eq!(code, 0);
        assert_eq!(
            String::from_utf8(out).unwrap(),
            "1-l1\n2:hit one\n3-l3\n--\n5-l5\n6:hit two hit\n7-l7\n"
        );

        let opts = GrepOpts::parse("grep", &words(&["-on", "-m2", "hit"])).unwrap();
        let mut cursor = Cursor::new(input.as_bytes());
        let mut out = Vec::new();
        let code = run_grep_stdin_stream(&opts, Some(&mut cursor), &mut out, &|| false);
        assert_eq!(code, 0);
        assert_eq!(String::from_utf8(out).unwrap(), "2:hit\n6:hit\n6:hit\n");

        let opts = GrepOpts::parse("grep", &words(&["-Hc", "hit"])).unwrap();
        let mut cursor = Cursor::new(input.as_bytes());
        let mut out = Vec::new();
        let code = run_grep_stdin_stream(&opts, Some(&mut cursor), &mut out, &|| false);
        assert_eq!(code, 0);
        assert_eq!(String::from_utf8(out).unwrap(), "(standard input):2\n");

        let opts = GrepOpts::parse("grep", &words(&["-l", "hit"])).unwrap();
        let mut cursor = Cursor::new(input.as_bytes());
        let mut out = Vec::new();
        let code = run_grep_stdin_stream(&opts, Some(&mut cursor), &mut out, &|| false);
        assert_eq!(code, 0);
        assert_eq!(String::from_utf8(out).unwrap(), "(standard input)\n");
    }

    #[test]
    fn large_file_streaming_emits_separators_after_prior_output() {
        let dir = std::env::temp_dir().join(format!("axish-large-sep-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let path = dir.join("big.txt");
        fs::write(&path, "a\r\nmatch1\r\nb\r\nc\r\nd\r\nmatch2\r\ne\r\n").unwrap();

        let opts = GrepOpts::parse("grep", &words(&["-n", "-B1", "-A1", "match"])).unwrap();
        let mut wrote_any = true;
        let mut out = Vec::new();
        let (selected, broken_pipe, io_err) = stream_large_grep_file(
            &opts,
            &path,
            "big.txt",
            true,
            true,
            &mut wrote_any,
            &mut out,
            &|| false,
        );
        let _ = fs::remove_dir_all(&dir);

        assert!(selected);
        assert!(!broken_pipe);
        assert!(io_err.is_none());
        assert!(wrote_any);
        assert_eq!(
            String::from_utf8(out).unwrap(),
            "--\nbig.txt-1-a\nbig.txt:2:match1\nbig.txt-3-b\n--\nbig.txt-5-d\nbig.txt:6:match2\nbig.txt-7-e\n"
        );
    }

    #[test]
    fn streaming_grep_detects_binary_in_stdin_and_large_file() {
        let opts = GrepOpts::parse("grep", &words(&["needle"])).unwrap();

        let mut cursor = Cursor::new(b"prefix\nneedle\0rest\nneedle again\n".as_slice());
        let mut out = Vec::new();
        let code = run_grep_stdin_stream(&opts, Some(&mut cursor), &mut out, &|| false);
        assert_eq!(code, 0);
        assert_eq!(
            String::from_utf8(out).unwrap(),
            "Binary file (standard input) matches\n"
        );

        let dir = std::env::temp_dir().join(format!("axish-large-bin-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let path = dir.join("blob.bin");
        fs::write(&path, b"prefix\nneedle\0rest\nneedle again\n").unwrap();

        let mut wrote_any = true;
        let mut out = Vec::new();
        let (selected, broken_pipe, io_err) = stream_large_grep_file(
            &opts,
            &path,
            "blob.bin",
            true,
            false,
            &mut wrote_any,
            &mut out,
            &|| false,
        );
        let _ = fs::remove_dir_all(&dir);

        assert!(selected);
        assert!(!broken_pipe);
        assert!(io_err.is_none());
        assert_eq!(
            String::from_utf8(out).unwrap(),
            "Binary file blob.bin matches\n"
        );
    }

    #[test]
    fn streaming_grep_handles_broken_pipe_early_exit() {
        let opts = GrepOpts::parse("grep", &words(&["-B1", "match"])).unwrap();
        let input = "ctx\nmatch 1\nctx\nmatch 2\nctx\nmatch 3\n";

        let mut writer = BrokenPipeWriter::new(1);
        let mut wrote_any = false;
        let res = stream_grep_reader(
            &opts,
            Cursor::new(input.as_bytes()),
            "large.txt",
            true,
            true,
            &mut wrote_any,
            &mut writer,
            &|| false,
            StreamReadErrorPolicy::ReturnError,
        );
        assert!(res.selected);
        assert!(res.broken_pipe);
        assert!(res.io_err.is_none());
        assert!(wrote_any);
        assert_eq!(
            String::from_utf8(writer.written).unwrap(),
            "large.txt-ctx\n"
        );
    }

    #[test]
    fn streaming_grep_retries_interrupted_and_respects_read_error_policy() {
        let opts = GrepOpts::parse("grep", &words(&["-c", "hit"])).unwrap();

        // Stdin policy: retries Interrupted, stops on other read error, and still emits -c summary.
        let mut stdin_reader = ScriptedReader::new(vec![
            Err(io::Error::new(io::ErrorKind::Interrupted, "retry")),
            Ok(b"hit 1\n".to_vec()),
            Err(io::Error::new(io::ErrorKind::Interrupted, "retry")),
            Err(io::Error::other("disk read failed")),
            Ok(b"hit 2\n".to_vec()),
        ]);
        let mut out = Vec::new();
        let code = run_grep_stdin_stream(&opts, Some(&mut stdin_reader), &mut out, &|| false);
        assert_eq!(code, 0);
        assert_eq!(String::from_utf8(out).unwrap(), "1\n");

        // Large-file policy: retries Interrupted, returns io::Error on non-Interrupted error without summary.
        let file_reader = ScriptedReader::new(vec![
            Err(io::Error::new(io::ErrorKind::Interrupted, "retry")),
            Ok(b"hit 1\n".to_vec()),
            Err(io::Error::new(io::ErrorKind::Interrupted, "retry")),
            Err(io::Error::other("disk read failed")),
            Ok(b"hit 2\n".to_vec()),
        ]);
        let mut wrote_any = false;
        let mut out = Vec::new();
        let res = stream_grep_reader(
            &opts,
            file_reader,
            "big.txt",
            true,
            false,
            &mut wrote_any,
            &mut out,
            &|| false,
            StreamReadErrorPolicy::ReturnError,
        );
        assert!(res.selected);
        assert!(!res.broken_pipe);
        assert_eq!(
            res.io_err.as_ref().map(io::Error::to_string).as_deref(),
            Some("disk read failed")
        );
        assert!(out.is_empty());
        assert!(!wrote_any);
    }
}
