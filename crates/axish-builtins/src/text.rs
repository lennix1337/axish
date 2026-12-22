//! In-process `grep`, `sed -n` line ranges and `cut -c`, the text tools that agents run most.
//!
//! They print exactly what the tools of Git for Windows print, or they decline and the caller runs
//! the real tool. Both checks matter: `supports` decides from the arguments alone, before the line
//! starts, and `run` can still decline when a file has content that the real tool treats specially.

use std::collections::VecDeque;
use std::fs;
use std::io::{self, BufRead, Read};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::thread;

use globset::{GlobBuilder, GlobMatcher};
use grep_matcher::Matcher;
use grep_regex::{RegexMatcher, RegexMatcherBuilder};
use grep_searcher::{Searcher, SearcherBuilder, Sink, SinkContext, SinkMatch};

use crate::{msys_to_windows, BuiltinOutcome};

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

/// Runs the command. `stop` is asked before each file and ends a long search early; the caller
/// then reports the timeout or the cancellation.
pub fn run(
    cmd: &str,
    args: &[String],
    cwd: &Path,
    stdin: &[u8],
    stop: &(dyn Fn() -> bool + Sync),
) -> BuiltinOutcome {
    let done = match cmd {
        "grep" | "egrep" | "fgrep" => {
            GrepOpts::parse(cmd, args).and_then(|opts| run_grep(&opts, cwd, stdin, stop))
        }
        "sed" => parse_sed(args).and_then(|(ranges, files)| run_sed(&ranges, &files, cwd, stdin)),
        "cut" => parse_cut(args).and_then(|(range, files)| run_cut(range, &files, cwd, stdin)),
        _ => None,
    };
    match done {
        Some(Done {
            code,
            stdout,
            stderr,
        }) => BuiltinOutcome::Handled {
            exit_code: code,
            stdout,
            stderr: stderr.into_bytes(),
            route: ROUTE,
        },
        None => BuiltinOutcome::Fallback,
    }
}

struct Done {
    code: i32,
    stdout: Vec<u8>,
    stderr: String,
}

fn full_path(cwd: &Path, raw: &str) -> PathBuf {
    cwd.join(msys_to_windows(raw))
}

/// Largest file that is read into memory. The real tool streams a larger one.
const MAX_FILE_BYTES: u64 = 32 * 1024 * 1024;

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

fn sed_emit_line(stdout: &mut Vec<u8>, ranges: &[LineRange], number: usize, line: &[u8]) {
    for &(from, to) in ranges {
        // `9,3p` prints only line 9.
        if number >= from && (number <= to || number == from) {
            if stdout.last().is_some_and(|&b| b != b'\n') {
                stdout.push(b'\n');
            }
            if let Some(prefix) = line.strip_suffix(b"\r\n") {
                stdout.extend_from_slice(prefix);
                stdout.push(b'\n');
            } else {
                stdout.extend_from_slice(line);
            }
        }
    }
}

fn run_sed(ranges: &[LineRange], files: &[String], cwd: &Path, stdin: &[u8]) -> Option<Done> {
    let max_line = if ranges.iter().any(|&(_, to)| to == usize::MAX) {
        None
    } else {
        Some(
            ranges
                .iter()
                .map(|&(from, to)| from.max(to))
                .max()
                .unwrap_or(0),
        )
    };

    let mut stderr = String::new();
    let mut stdout = Vec::new();
    let mut number = 0usize;
    let mut bytes_read = 0u64;
    let mut stopped = max_line == Some(0);

    if files.is_empty() {
        if !stopped {
            for line in stdin.split_inclusive(|&b| b == b'\n') {
                bytes_read += line.len() as u64;
                if bytes_read > MAX_FILE_BYTES {
                    return None;
                }
                number += 1;
                sed_emit_line(&mut stdout, ranges, number, line);
                if max_line.is_some_and(|max| number >= max) {
                    break;
                }
            }
        }
    } else {
        let mut line_buf = Vec::new();
        for file in files {
            let opened = match fs::File::open(full_path(cwd, file)) {
                Ok(f) => f,
                Err(e) if e.kind() == io::ErrorKind::NotFound => {
                    stderr.push_str(&format!(
                        "sed: can't read {file}: No such file or directory\n"
                    ));
                    continue;
                }
                Err(_) => return None,
            };
            let Ok(meta) = opened.metadata() else {
                return None;
            };
            if meta.is_dir() {
                return None;
            }
            if stopped {
                continue;
            }
            let remaining = MAX_FILE_BYTES - bytes_read;
            let mut reader = io::BufReader::new(opened.take(remaining + 1));
            loop {
                line_buf.clear();
                let n = reader.read_until(b'\n', &mut line_buf).ok()?;
                if n == 0 {
                    break;
                }
                bytes_read += n as u64;
                if bytes_read > MAX_FILE_BYTES {
                    return None;
                }
                if line_buf.ends_with(b"\r\n") {
                    let len = line_buf.len();
                    line_buf[len - 2] = b'\n';
                    line_buf.truncate(len - 1);
                }
                number += 1;
                sed_emit_line(&mut stdout, ranges, number, &line_buf);
                if max_line.is_some_and(|max| number >= max) {
                    stopped = true;
                    break;
                }
            }
        }
    }

    Some(Done {
        code: if stderr.is_empty() { 0 } else { 2 },
        stdout,
        stderr,
    })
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

fn run_cut((from, to): LineRange, files: &[String], cwd: &Path, stdin: &[u8]) -> Option<Done> {
    let mut inputs = Vec::new();
    if files.is_empty() {
        inputs.push(stdin.to_vec());
    }
    for file in files {
        // The real tool reports a missing file.
        inputs.push(read_bytes(&full_path(cwd, file)).ok()?);
    }
    let mut stdout = Vec::new();
    for line in inputs
        .iter()
        .flat_map(|text| text.split_inclusive(|&b| b == b'\n'))
    {
        let line = line.strip_suffix(b"\n").unwrap_or(line);
        let start = (from - 1).min(line.len());
        stdout.extend_from_slice(&line[start..to.min(line.len()).max(start)]);
        stdout.push(b'\n');
    }
    Some(Done {
        code: 0,
        stdout,
        stderr: String::new(),
    })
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

struct GrepFile {
    /// Path as the output shows it.
    shown: String,
    path: PathBuf,
}

struct FileResult {
    stdout: Vec<u8>,
    selected: u64,
}

fn run_grep(
    opts: &GrepOpts,
    cwd: &Path,
    stdin: &[u8],
    stop: &(dyn Fn() -> bool + Sync),
) -> Option<Done> {
    let mut stderr = String::new();
    let mut targets = Vec::new();
    let mut failed = false;
    let mut searched_dir = false;

    if opts.files.is_empty() && !opts.recursive {
        let text = without_cr(stdin.to_vec());
        let result = search(
            opts,
            &text,
            "(standard input)",
            opts.with_name == Some(true),
        )?;
        return Some(finish(opts, vec![result], stderr, false));
    }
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
                walk(opts, &path, operand, &mut targets, stop)?;
            }
            Ok(_) => {
                let name = path.file_name()?.to_owned();
                if selects_file(opts, Path::new(&name)) {
                    targets.push(GrepFile {
                        shown: operand.clone(),
                        path,
                    });
                }
            }
            Err(e) if e.kind() == io::ErrorKind::NotFound => {
                failed = true;
                if !opts.silent {
                    stderr.push_str(&format!("grep: {operand}: No such file or directory\n"));
                }
            }
            Err(_) => return None,
        }
    }
    let show_name = opts
        .with_name
        .unwrap_or(searched_dir || opts.files.len() > 1);
    let results = search_files(opts, &targets, show_name, stop)?;
    Some(finish(opts, results, stderr, failed))
}

fn finish(opts: &GrepOpts, results: Vec<FileResult>, stderr: String, failed: bool) -> Done {
    let context = opts.before > 0 || opts.after > 0;
    let mut stdout = Vec::new();
    let mut selected = false;
    for result in results {
        selected |= result.selected > 0;
        if context && !stdout.is_empty() && !result.stdout.is_empty() {
            stdout.extend_from_slice(b"--\n");
        }
        stdout.extend_from_slice(&result.stdout);
    }
    let code = if failed && !(opts.output == Output::Quiet && selected) {
        2
    } else if selected {
        0
    } else {
        1
    };
    Done {
        code,
        stdout,
        stderr,
    }
}

fn selects_file(opts: &GrepOpts, name: &Path) -> bool {
    (opts.include.is_empty() || opts.include.iter().any(|g| g.is_match(name)))
        && !opts.exclude.iter().any(|g| g.is_match(name))
}

/// Lists the files below `dir` in directory order, as `grep -r` does. It does not follow links.
fn walk(
    opts: &GrepOpts,
    dir: &Path,
    shown: &str,
    out: &mut Vec<GrepFile>,
    stop: &(dyn Fn() -> bool + Sync),
) -> Option<()> {
    if stop() {
        return Some(());
    }
    let mut pending = VecDeque::new();
    for entry in fs::read_dir(dir).ok()? {
        let entry = entry.ok()?;
        let name = entry.file_name();
        let kind = entry.file_type().ok()?;
        let text = name.to_str()?;
        let shown = if shown.is_empty() {
            text.to_string()
        } else {
            format!("{}/{text}", shown.trim_end_matches('/'))
        };
        if kind.is_dir() {
            if !opts.exclude_dir.iter().any(|g| g.is_match(&name)) {
                pending.push_back((entry.path(), shown, true));
            }
        } else if kind.is_file() && selects_file(opts, Path::new(&name)) {
            pending.push_back((entry.path(), shown, false));
        }
    }
    for (path, shown, is_dir) in pending {
        if is_dir {
            walk(opts, &path, &shown, out, stop)?;
        } else {
            out.push(GrepFile { shown, path });
        }
    }
    Some(())
}

/// Searches the files on a few threads and returns the results in file order.
fn search_files(
    opts: &GrepOpts,
    files: &[GrepFile],
    show_name: bool,
    stop: &(dyn Fn() -> bool + Sync),
) -> Option<Vec<FileResult>> {
    let one = |file: &GrepFile| {
        if stop() {
            return Some(FileResult {
                stdout: Vec::new(),
                selected: 0,
            });
        }
        let text = without_cr(read_bytes(&file.path).ok()?);
        search(opts, &text, &file.shown, show_name)
    };
    let workers = thread::available_parallelism()
        .map_or(1, |n| n.get())
        .min(8)
        .min(files.len() / 8 + 1);
    if workers == 1 {
        return files.iter().map(one).collect();
    }
    let next = AtomicUsize::new(0);
    let mut results: Vec<Option<FileResult>> = Vec::new();
    results.resize_with(files.len(), || None);
    let batches = thread::scope(|scope| {
        let handles: Vec<_> = (0..workers)
            .map(|_| {
                scope.spawn(|| {
                    let mut batch = Vec::new();
                    loop {
                        let at = next.fetch_add(1, Ordering::Relaxed);
                        let Some(file) = files.get(at) else {
                            return Some(batch);
                        };
                        batch.push((at, one(file)?));
                    }
                })
            })
            .collect();
        handles
            .into_iter()
            .map(|h| h.join().ok().flatten())
            .collect::<Option<Vec<_>>>()
    })?;
    for (at, result) in batches.into_iter().flatten() {
        results[at] = Some(result);
    }
    results.into_iter().collect()
}

/// `None` when the file has a selected line and a NUL byte: the real grep then prints
/// `Binary file .. matches` instead of the lines.
fn search(opts: &GrepOpts, text: &[u8], name: &str, show_name: bool) -> Option<FileResult> {
    let mut printer = GrepPrinter {
        opts,
        name: show_name.then_some(name),
        out: Vec::new(),
        selected: 0,
    };
    let stop_after_first = matches!(opts.output, Output::Files | Output::Quiet);
    SearcherBuilder::new()
        .line_number(true)
        .invert_match(opts.invert)
        .before_context(opts.before)
        .after_context(opts.after)
        .max_matches(if stop_after_first { Some(1) } else { opts.max })
        .build()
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
    fn sed_streaming_handles_crlf_bare_cr_ranges_and_trailing_errors() {
        let dir = std::env::temp_dir().join(format!("axish-sed-stream-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(dir.join("sub")).unwrap();

        // CRLF lines containing bare `\r` mid-line and at EOF without `\n`.
        fs::write(dir.join("cr.txt"), b"a\rb\r\nc\rd\r\ne\r").unwrap();
        // File without trailing newline for multi-file newline insertion check.
        fs::write(dir.join("no_nl.txt"), b"first\nsecond").unwrap();
        fs::write(dir.join("more.txt"), b"third\nfourth\nfifth\n").unwrap();

        // Bare `\r` is preserved while trailing `\r\n` becomes `\n` (both file and stdin).
        assert_eq!(
            run_in(&dir, "sed", &["-n", "1,$p", "cr.txt"], ""),
            Some((0, "a\rb\nc\rd\ne\r".to_string()))
        );
        assert_eq!(
            run_in(&dir, "sed", &["-n", "1,2p"], "a\rb\r\nc\rd\r\ne\r"),
            Some((0, "a\rb\nc\rd\n".to_string()))
        );
        assert_eq!(
            run_in(&dir, "sed", &["-n", "3p"], "a\rb\r\nc\rd\r\ne\r"),
            Some((0, "e\r".to_string()))
        );

        // Inverted range stops after line `from` and prints only that line.
        assert_eq!(
            run_in(&dir, "sed", &["-n", "4,2p", "no_nl.txt", "more.txt"], ""),
            Some((0, "fourth\n".to_string()))
        );

        // Multi-file range inserts `\n` when a printed line lacks one before another printed line.
        assert_eq!(
            run_in(&dir, "sed", &["-n", "2,3p", "no_nl.txt", "more.txt"], ""),
            Some((0, "second\nthird\n".to_string()))
        );

        // `$` range reads through all files to EOF.
        assert_eq!(
            run_in(&dir, "sed", &["-n", "4,$p", "no_nl.txt", "more.txt"], ""),
            Some((0, "fourth\nfifth\n".to_string()))
        );

        // Trailing missing file after early exit still reports exit code 2 and stderr.
        match run(
            "sed",
            &words(&["-n", "1p", "more.txt", "missing.txt"]),
            &dir,
            &[],
            &|| false,
        ) {
            BuiltinOutcome::Handled {
                exit_code,
                stdout,
                stderr,
                ..
            } => {
                assert_eq!(exit_code, 2);
                assert_eq!(stdout, b"third\n");
                assert_eq!(
                    String::from_utf8(stderr).unwrap(),
                    "sed: can't read missing.txt: No such file or directory\n"
                );
            }
            BuiltinOutcome::Fallback => panic!("expected Handled with exit code 2"),
        }

        // Trailing directory after early exit still falls back to external sed.
        assert_eq!(
            run_in(&dir, "sed", &["-n", "1p", "more.txt", "sub"], ""),
            None
        );

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn sed_streaming_respects_max_file_bytes_on_large_files() {
        let dir = std::env::temp_dir().join(format!("axish-sed-large-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();

        // Create a file larger than MAX_FILE_BYTES (32 MiB + ~64 KiB).
        let path = dir.join("over_limit.txt");
        {
            use std::io::Write;
            let mut f = io::BufWriter::new(fs::File::create(&path).unwrap());
            let line = b"0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef\r\n";
            let lines = (MAX_FILE_BYTES as usize / line.len()) + 1024;
            for _ in 0..lines {
                f.write_all(line).unwrap();
            }
            f.flush().unwrap();
        }
        assert!(fs::metadata(&path).unwrap().len() > MAX_FILE_BYTES);

        // Early line stop succeeds in-process without reading past MAX_FILE_BYTES.
        let expected_line = "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef\n";
        assert_eq!(
            run_in(&dir, "sed", &["-n", "1,3p", "over_limit.txt"], ""),
            Some((0, expected_line.repeat(3)))
        );

        // Unbounded `$` range exceeds MAX_FILE_BYTES and falls back to external sed.
        assert_eq!(
            run_in(&dir, "sed", &["-n", "1,$p", "over_limit.txt"], ""),
            None
        );

        let _ = fs::remove_dir_all(&dir);
    }
}
