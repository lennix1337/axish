//! Answers a whole line in-process when every command of it is read-only and prints exactly what
//! Git Bash prints. Anything else, any error and any message on stderr declines: nothing was written
//! anywhere, so the line then takes its normal route from the start.

use std::collections::hash_map::DefaultHasher;
use std::collections::BTreeMap;
use std::fs;
use std::hash::{Hash, Hasher};
use std::io::{ErrorKind, Read};
use std::path::{Path, PathBuf};
use std::sync::{Mutex, PoisonError};
use std::time::{Duration, SystemTime};

use axish_builtins::{find, try_run_builtin_stream, StreamBuiltinOutcome};
use axish_core::config::RuntimeConfig;
use axish_win32::runner::resolve_program;

use crate::gitbash;

type Stop<'a> = &'a (dyn Fn() -> bool + Sync);

#[derive(Debug, Clone, PartialEq)]
enum Piece {
    Text(String),
    /// The loop variable.
    Var(String),
}

#[derive(Debug, PartialEq)]
enum Token {
    Word(Vec<Piece>, bool),
    Pipe,
    And,
    Or,
    Semi,
}

#[derive(Debug)]
enum Step {
    /// Pipelines joined by `&&` (true) or `||` (false), read from left to right.
    Chain(Pipeline, Vec<(bool, Pipeline)>),
    For(String, Vec<String>, Vec<Step>),
}

type Pipeline = Vec<Vec<Vec<Piece>>>;

/// Characters that bash takes as they are in an unquoted word.
fn plain(c: char) -> bool {
    c.is_alphanumeric() || "-_./=,:+@%^".contains(c)
}

// The last `end_word!` leaves flags that nothing reads.
#[allow(unused_assignments)]
fn tokens(line: &str) -> Option<Vec<Token>> {
    let mut out = Vec::new();
    let mut chars = line.trim_end_matches('\n').chars().peekable();
    let mut word: Vec<Piece> = Vec::new();
    let (mut open, mut quoted) = (false, false);
    fn push(word: &mut Vec<Piece>, c: char) {
        match word.last_mut() {
            Some(Piece::Text(text)) => text.push(c),
            _ => word.push(Piece::Text(c.to_string())),
        }
    }
    macro_rules! end_word {
        () => {
            if open {
                out.push(Token::Word(std::mem::take(&mut word), quoted));
                (open, quoted) = (false, false);
            }
        };
    }
    while let Some(c) = chars.next() {
        match c {
            ' ' | '\t' => end_word!(),
            '|' => {
                end_word!();
                out.push(match chars.next_if_eq(&'|') {
                    Some(_) => Token::Or,
                    None => Token::Pipe,
                });
            }
            '&' => {
                end_word!();
                chars.next_if_eq(&'&')?;
                out.push(Token::And);
            }
            ';' => {
                end_word!();
                out.push(Token::Semi);
            }
            '\'' => {
                (open, quoted) = (true, true);
                push_text(&mut word, "");
                loop {
                    match chars.next()? {
                        '\'' => break,
                        '\0' | '\r' => return None,
                        c => push(&mut word, c),
                    }
                }
            }
            '"' => {
                (open, quoted) = (true, true);
                push_text(&mut word, "");
                loop {
                    match chars.next()? {
                        '"' => break,
                        '\\' | '`' | '!' | '\0' | '\r' => return None,
                        '$' => word.push(variable(&mut chars)?),
                        c => push(&mut word, c),
                    }
                }
            }
            '$' => {
                open = true;
                if chars.next_if_eq(&'(').is_some() {
                    chars.next_if_eq(&'(')?;
                    let value = arithmetic(&mut chars)?;
                    push_text(&mut word, &value.to_string());
                } else {
                    word.push(variable(&mut chars)?);
                }
            }
            '[' | ']' if !open && chars.peek().is_none_or(|n| " \t;&|".contains(*n)) => {
                open = true;
                push(&mut word, c);
            }
            '!' if !open && chars.peek().is_some_and(|n| " =".contains(*n)) => {
                open = true;
                push(&mut word, c);
            }
            c if plain(c) => {
                open = true;
                push(&mut word, c);
            }
            _ => return None,
        }
    }
    end_word!();
    Some(out)
}

fn push_text(word: &mut Vec<Piece>, more: &str) {
    match word.last_mut() {
        Some(Piece::Text(text)) => text.push_str(more),
        _ => word.push(Piece::Text(more.to_string())),
    }
}

/// `$name`. Only the variable of a loop may be read; `parse` checks that.
fn variable(chars: &mut std::iter::Peekable<std::str::Chars<'_>>) -> Option<Piece> {
    let mut name = String::new();
    while let Some(c) = chars.next_if(|c| c.is_ascii_alphanumeric() || *c == '_') {
        name.push(c);
    }
    (!name.is_empty()).then_some(Piece::Var(name))
}

/// The inside of `$((..))` with decimal numbers, `+ - * / %` and parentheses, as bash computes it.
fn arithmetic(chars: &mut std::iter::Peekable<std::str::Chars<'_>>) -> Option<i64> {
    let mut text = Vec::new();
    let mut depth = 0;
    loop {
        match chars.next()? {
            ')' if depth == 0 => {
                chars.next_if_eq(&')')?;
                break;
            }
            c => {
                depth += i32::from(c == '(') - i32::from(c == ')');
                text.push(c);
            }
        }
    }
    // `++`, `--` and `**` are other operators.
    if text.len() > 200
        || text
            .windows(2)
            .any(|w| w[0] == w[1] && "+-*".contains(w[0]))
    {
        return None;
    }
    let text: String = text.into_iter().collect();
    let mut rest = text.as_str();
    let value = sum(&mut rest)?;
    rest.trim().is_empty().then_some(value)
}

fn take(rest: &mut &str, operators: &str) -> Option<char> {
    let text = rest.trim_start();
    let c = text.chars().next().filter(|c| operators.contains(*c))?;
    *rest = &text[1..];
    Some(c)
}

fn sum(rest: &mut &str) -> Option<i64> {
    let mut value = product(rest)?;
    while let Some(op) = take(rest, "+-") {
        let right = product(rest)?;
        value = if op == '+' {
            value.wrapping_add(right)
        } else {
            value.wrapping_sub(right)
        };
    }
    Some(value)
}

fn product(rest: &mut &str) -> Option<i64> {
    let mut value = unary(rest)?;
    while let Some(op) = take(rest, "*/%") {
        let right = unary(rest)?;
        value = match op {
            '*' => value.wrapping_mul(right),
            '/' => value.checked_div(right)?,
            _ => value.checked_rem(right)?,
        };
    }
    Some(value)
}

fn unary(rest: &mut &str) -> Option<i64> {
    match take(rest, "+-(") {
        Some('+') => unary(rest),
        Some('-') => unary(rest).map(i64::wrapping_neg),
        Some(_) => {
            let value = sum(rest)?;
            take(rest, ")")?;
            Some(value)
        }
        None => {
            let text = rest.trim_start();
            let end = text
                .find(|c: char| !c.is_ascii_alphanumeric() && c != '_' && c != '#')
                .unwrap_or(text.len());
            let number = &text[..end];
            *rest = &text[end..];
            // A leading zero means octal; letters are a variable or another base.
            let decimal = number.bytes().all(|b| b.is_ascii_digit())
                && (number.len() == 1 || !number.starts_with('0'));
            decimal.then(|| number.parse().ok())?
        }
    }
}

/// The word as a keyword: one unquoted piece of text.
fn keyword(token: Option<&Token>) -> Option<&str> {
    match token {
        Some(Token::Word(pieces, false)) => match pieces.as_slice() {
            [Piece::Text(text)] => Some(text),
            _ => None,
        },
        _ => None,
    }
}

/// Steps up to the end of the line, or up to `done` inside a loop.
fn parse(tokens: &[Token], at: &mut usize, loop_var: Option<&str>) -> Option<Vec<Step>> {
    let mut steps = Vec::new();
    loop {
        match keyword(tokens.get(*at)) {
            None if *at >= tokens.len() => return loop_var.is_none().then_some(steps),
            Some("done") if loop_var.is_some() && !steps.is_empty() => {
                *at += 1;
                return Some(steps);
            }
            Some("for") if loop_var.is_none() => {
                let name = keyword(tokens.get(*at + 1))?;
                // Upper case names are those of the shell itself.
                if !name.bytes().all(|b| b.is_ascii_lowercase())
                    || keyword(tokens.get(*at + 2))? != "in"
                {
                    return None;
                }
                *at += 3;
                let mut values = Vec::new();
                while let Some(value) = keyword(tokens.get(*at)) {
                    values.push(value.to_string());
                    *at += 1;
                }
                if tokens.get(*at) != Some(&Token::Semi) || keyword(tokens.get(*at + 1))? != "do" {
                    return None;
                }
                *at += 2;
                let body = parse(tokens, at, Some(name))?;
                steps.push(Step::For(name.to_string(), values, body));
            }
            _ => {
                let first = pipeline(tokens, at, loop_var)?;
                let mut rest = Vec::new();
                while let Some(and) = match tokens.get(*at) {
                    Some(Token::And) => Some(true),
                    Some(Token::Or) => Some(false),
                    _ => None,
                } {
                    *at += 1;
                    rest.push((and, pipeline(tokens, at, loop_var)?));
                }
                steps.push(Step::Chain(first, rest));
            }
        }
        match tokens.get(*at) {
            Some(Token::Semi) => *at += 1,
            None => {}
            _ => return None,
        }
    }
}

fn pipeline(tokens: &[Token], at: &mut usize, loop_var: Option<&str>) -> Option<Pipeline> {
    let mut stages = Vec::new();
    loop {
        let mut words = Vec::new();
        while let Some(Token::Word(pieces, quoted)) = tokens.get(*at) {
            let known = pieces.iter().all(|piece| match piece {
                Piece::Var(name) => Some(name.as_str()) == loop_var,
                Piece::Text(_) => true,
            });
            if !known {
                return None;
            }
            words.push(pieces.clone());
            // A `=` in the first word assigns a variable.
            if words.len() == 1
                && !quoted
                && matches!(pieces.as_slice(), [Piece::Text(t)] if t.contains('='))
            {
                return None;
            }
            *at += 1;
        }
        // A reserved word there is other syntax, or a syntax error that bash reports for the whole
        // line, also after `true ||`.
        const RESERVED: &[&str] = &[
            "!", "case", "coproc", "do", "done", "elif", "else", "esac", "fi", "for", "function",
            "if", "in", "select", "then", "time", "until", "while",
        ];
        match words.first().map(Vec::as_slice) {
            None => return None,
            Some([Piece::Text(first)]) if RESERVED.contains(&first.as_str()) => return None,
            Some(_) => {}
        }
        stages.push(words);
        if tokens.get(*at) != Some(&Token::Pipe) {
            return Some(stages);
        }
        *at += 1;
    }
}

struct Line<'a> {
    cwd: &'a Path,
    vars: &'a BTreeMap<String, String>,
    config: &'a RuntimeConfig,
    stop: Stop<'a>,
    out: Vec<u8>,
    steps: usize,
    route: bool,
}

/// Output and exit code of a line.
pub(crate) struct Answer {
    pub(crate) stdout: Vec<u8>,
    pub(crate) exit_code: i32,
}

/// `None`: not a line of this kind; nothing happened.
pub(crate) fn run(
    command: &str,
    cwd: &Path,
    vars: &BTreeMap<String, String>,
    config: &RuntimeConfig,
    stop: Stop<'_>,
) -> Option<Answer> {
    if command.len() > 4096 || command.trim_end_matches('\n').contains('\n') {
        return None;
    }
    let tokens = tokens(command)?;
    let steps = parse(&tokens, &mut 0, None)?;
    if steps.is_empty() || !shell_is_plain(vars) {
        return None;
    }
    let mut line = Line {
        cwd,
        vars,
        config,
        stop,
        out: Vec::new(),
        steps: 0,
        route: false,
    };
    let exit_code = line.run(&steps, ("", ""))?;
    (!stop()).then_some(Answer {
        stdout: line.out,
        exit_code,
    })
}

/// False when the environment changes what bash or the tools do.
fn shell_is_plain(vars: &BTreeMap<String, String>) -> bool {
    !vars.iter().any(|(name, value)| {
        let name = name.to_ascii_uppercase();
        name.starts_with("BASH_FUNC_")
            || matches!(
                name.as_str(),
                "BASH_ENV" | "SHELLOPTS" | "BASHOPTS" | "POSIXLY_CORRECT"
            )
            || ((name.starts_with("LC_") || name == "LANG")
                && !matches!(value.as_str(), "" | "C" | "POSIX" | "C.UTF-8"))
    })
}

/// A relative path that Windows and Git Bash read as the same file.
fn plain_path(word: &str) -> bool {
    const DEVICES: &[&str] = &["con", "prn", "aux", "nul", "com", "lpt"];
    !word.is_empty()
        && !word.starts_with(['/', '~', '-'])
        && !word.ends_with('/')
        && !word.contains(|c: char| c.is_control() || "\\:*?\"<>|".contains(c))
        && word.split('/').all(|part| {
            let stem = part
                .split('.')
                .next()
                .unwrap_or_default()
                .to_ascii_lowercase();
            let stem = stem.trim_end_matches(|c: char| c.is_ascii_digit());
            matches!(part, "." | "..") || (!part.ends_with(['.', ' ']) && !DEVICES.contains(&stem))
        })
}

/// A word that Git Bash passes unchanged to a Windows program.
fn not_converted(word: &str) -> bool {
    !word.starts_with('/') && !word.contains("=/") && !word.contains(":/") && !word.contains("//")
}

impl Line<'_> {
    fn run(&mut self, steps: &[Step], var: (&str, &str)) -> Option<i32> {
        let mut code = 0;
        for step in steps {
            match step {
                Step::Chain(first, rest) => {
                    code = self.pipeline(first, var)?;
                    for (and, next) in rest {
                        if (code == 0) == *and {
                            code = self.pipeline(next, var)?;
                        }
                    }
                }
                Step::For(name, values, body) => {
                    code = 0;
                    for value in values {
                        code = self.run(body, (name, value))?;
                    }
                }
            }
        }
        Some(code)
    }

    fn pipeline(&mut self, stages: &Pipeline, var: (&str, &str)) -> Option<i32> {
        self.steps += 1;
        if self.steps > 1000 || self.out.len() > 4 << 20 || (self.stop)() {
            return None;
        }
        let mut data: Option<Vec<u8>> = None;
        let mut code = 0;
        for (i, stage) in stages.iter().enumerate() {
            let words: Vec<String> = stage
                .iter()
                .map(|pieces| {
                    pieces
                        .iter()
                        .map(|p| match p {
                            Piece::Text(t) => t.as_str(),
                            Piece::Var(_) => var.1,
                        })
                        .collect()
                })
                .collect();
            let (name, args) = words.split_first()?;
            if self.config.find_blocked_in_invocation(name, args).is_some() {
                return None;
            }
            // The search runs in-process only where the order of its lines does not show.
            let sorted_next = stages
                .get(i + 1)
                .is_some_and(|next| matches!(next[0].as_slice(), [Piece::Text(t)] if t == "sort"));
            let input = data.take();
            let (status, out) = match (name.as_str(), input) {
                ("rg", None) if sorted_next => self.rg(args)?,
                (_, None) => self.source(name, args)?,
                (_, Some(input)) => (0, self.filter(name, args, input)?),
            };
            code = status;
            data = Some(out);
        }
        self.out.extend(data?);
        Some(code)
    }

    /// A command that reads no standard input.
    fn source(&mut self, name: &str, args: &[String]) -> Option<(i32, Vec<u8>)> {
        let line = |text: String| Some((0, format!("{text}\n").into_bytes()));
        let words: Vec<&str> = args.iter().map(String::as_str).collect();
        match (name, words.as_slice()) {
            ("echo", _) => {
                let option = words.first().is_some_and(|w| {
                    w.len() > 1 && w.starts_with('-') && w[1..].bytes().all(|b| b"neE".contains(&b))
                });
                if option || words.iter().any(|w| w.contains('\\')) {
                    return None;
                }
                line(words.join(" "))
            }
            ("true", []) => Some((0, Vec::new())),
            ("false", []) => Some((1, Vec::new())),
            ("basename" | "dirname", [path]) => {
                line(path_part(name == "basename", path)?.to_string())
            }
            ("test", _) => Some((self.test(&words)?, Vec::new())),
            ("[", [test @ .., "]"]) => Some((self.test(test)?, Vec::new())),
            ("find", _) => {
                let mut out = Vec::new();
                match find::run_find_stream(args, self.cwd, &mut out, self.stop) {
                    StreamBuiltinOutcome::Handled { exit_code: 0, .. } => {
                        self.route = true;
                        Some((0, out))
                    }
                    _ => None,
                }
            }
            ("awk", [program, file]) => Some((0, self.awk(program, file)?)),
            ("jq", _) => Some((0, self.jq(&words)?)),
            _ => None,
        }
    }

    fn test(&self, words: &[&str]) -> Option<i32> {
        let holds = match words {
            ["-n", text] => !text.is_empty(),
            ["-z", text] => text.is_empty(),
            ["-f", path] => self.kind(path)?.is_some_and(|folder| !folder),
            ["-d", path] => self.kind(path)?.is_some_and(|folder| folder),
            ["-e", path] => self.kind(path)?.is_some(),
            [left, "=", right] if !left.starts_with(['-', '!', '(']) => left == right,
            [left, "!=", right] if !left.starts_with(['-', '!', '(']) => left != right,
            _ => return None,
        };
        Some(i32::from(!holds))
    }

    /// `Some(None)`: no such file. `Some(Some(true))`: a folder.
    fn kind(&self, word: &str) -> Option<Option<bool>> {
        if !plain_path(word) {
            return None;
        }
        let path = self.cwd.join(word);
        match fs::metadata(&path) {
            Ok(meta) => Some(Some(meta.is_dir())),
            Err(e) if e.kind() == ErrorKind::NotFound => {
                // Cygwin also finds `name.exe` and the shortcut `name.lnk`.
                let other = [".exe", ".lnk"].iter().any(|ext| {
                    let mut name = path.clone().into_os_string();
                    name.push(ext);
                    PathBuf::from(name).exists()
                });
                (!other).then_some(None)
            }
            Err(_) => None,
        }
    }

    fn read(&self, word: &str) -> Option<Vec<u8>> {
        if self.kind(word)? != Some(false) {
            return None;
        }
        let path = self.cwd.join(word);
        if fs::metadata(&path).ok()?.len() > 32 << 20 {
            return None;
        }
        fs::read(path).ok()
    }

    fn rg(&mut self, args: &[String]) -> Option<(i32, Vec<u8>)> {
        if !args.iter().all(|a| not_converted(a)) {
            return None;
        }
        let (mut out, mut err) = (Vec::new(), Vec::new());
        let outcome = try_run_builtin_stream(
            "rg", args, self.cwd, self.vars, None, &mut out, &mut err, self.stop,
        );
        match outcome {
            StreamBuiltinOutcome::Handled {
                exit_code: exit_code @ (0 | 1),
                ..
            } if err.is_empty() => Some((exit_code, out)),
            _ => None,
        }
    }

    /// Only `/literal text/{n++} END{print n}` on one file.
    fn awk(&self, program: &str, file: &str) -> Option<Vec<u8>> {
        let rest = program.trim().strip_prefix('/')?;
        let (literal, rest) = rest.split_once('/')?;
        let squeezed: String = rest.split_whitespace().collect::<Vec<_>>().join(" ");
        let count = ["n", "c", "count", "cnt", "i", "k", "m", "x"]
            .into_iter()
            .find(|v| {
                [
                    format!("{{{v}++}} END{{print {v}}}"),
                    format!("{{{v}++}} END {{print {v}}}"),
                    format!("{{ {v}++ }} END {{ print {v} }}"),
                    format!("{{{v}++}}END{{print {v}}}"),
                ]
                .contains(&squeezed)
            });
        let simple = !literal.is_empty()
            && literal
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || " _:;,<>@#%&-".contains(c));
        if count.is_none() || !simple || file.contains('=') {
            return None;
        }
        let bytes = self.read(file)?;
        // gawk warns about bytes that are no UTF-8.
        let text = std::str::from_utf8(&bytes).ok()?;
        if text.contains('\0') {
            return None;
        }
        let found = text
            .split_terminator('\n')
            .filter(|l| l.contains(literal))
            .count();
        Some(match found {
            0 => b"\n".to_vec(),
            n => format!("{n}\n").into_bytes(),
        })
    }

    /// Only `jq [-r] [-c] .a.b file` with a text (under `-r`), a boolean or null as the result.
    fn jq(&self, words: &[&str]) -> Option<Vec<u8>> {
        let mut raw = false;
        let mut rest = words;
        while let [option @ ("-r" | "-c"), tail @ ..] = rest {
            raw |= *option == "-r";
            rest = tail;
        }
        let [filter, file] = rest else {
            return None;
        };
        let keys: Vec<&str> = filter.strip_prefix('.')?.split('.').collect();
        let identifier = |k: &&str| {
            k.starts_with(|c: char| c.is_ascii_alphabetic() || c == '_')
                && k.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_')
        };
        if !keys.iter().all(identifier) || !not_converted(file) {
            return None;
        }
        let bytes = self.read(file)?;
        let document: serde_json::Value = serde_json::from_slice(&bytes).ok()?;
        let mut value = &document;
        for key in keys {
            value = match value {
                serde_json::Value::Object(map) => map.get(key).unwrap_or(&serde_json::Value::Null),
                serde_json::Value::Null => value,
                _ => return None,
            };
        }
        let text = match value {
            serde_json::Value::String(text) if raw && !text.contains(['\0', '\r']) => text.clone(),
            serde_json::Value::Bool(b) => b.to_string(),
            serde_json::Value::Null => "null".to_string(),
            _ => return None,
        };
        let newline = jq_newline(self.cwd, self.vars, self.stop)?;
        Some(format!("{text}\n").replace('\n', newline).into_bytes())
    }

    fn filter(&mut self, name: &str, args: &[String], input: Vec<u8>) -> Option<Vec<u8>> {
        let words: Vec<&str> = args.iter().map(String::as_str).collect();
        match (name, words.as_slice()) {
            ("sort", options) => sort(options, &input),
            ("uniq", ["-c"]) => uniq_count(&input),
            ("head", options) => head(options, input),
            ("wc", ["-l"]) => {
                Some(format!("{}\n", input.iter().filter(|&&b| b == b'\n').count()).into_bytes())
            }
            ("xargs", ["wc", "-l"]) => self.xargs_wc(&input),
            _ => None,
        }
    }

    /// `xargs wc -l`: GNU wc runs once for each command line that xargs fills, with its own total
    /// and number width.
    fn xargs_wc(&self, input: &[u8]) -> Option<Vec<u8>> {
        let text = std::str::from_utf8(input).ok()?;
        // Blanks, quotes and backslashes split or change the names.
        if text.contains(|c: char| c != '\n' && (c.is_ascii_whitespace() || "'\"\\\0".contains(c)))
        {
            return None;
        }
        let names: Vec<&str> = text.split('\n').filter(|n| !n.is_empty()).collect();
        if names.is_empty() || names.len() > 20_000 || !names.iter().all(|n| plain_path(n)) {
            return None;
        }
        let limit = xargs_limit(self.cwd, self.vars, self.stop)?;
        let counts = self.count_lines(&names)?;

        let mut out = String::new();
        let mut start = 0;
        while start < names.len() {
            // `wc` and `-l` with their terminators.
            let mut used = 6;
            let mut end = start;
            // It also stops at a count of arguments, `wc` and `-l` included.
            while end < names.len()
                && used + names[end].len() < limit
                && end - start + 4 < limit / 8
            {
                used += names[end].len() + 1;
                end += 1;
            }
            if end == start {
                return None;
            }
            let size: u64 = counts[start..end].iter().map(|c| c.1).sum();
            let width = if end - start == 1 {
                1
            } else {
                size.max(1).to_string().len()
            };
            for (name, (lines, _)) in names[start..end].iter().zip(&counts[start..end]) {
                out.push_str(&format!("{lines:>width$} {name}\n"));
            }
            if end - start > 1 {
                let total: u64 = counts[start..end].iter().map(|c| c.0).sum();
                out.push_str(&format!("{total:>width$} total\n"));
            }
            start = end;
        }
        Some(out.into_bytes())
    }

    /// Lines and bytes of each file.
    fn count_lines(&self, names: &[&str]) -> Option<Vec<(u64, u64)>> {
        let count = |name: &&str| -> Option<(u64, u64)> {
            if (self.stop)() {
                return None;
            }
            let mut file = fs::File::open(self.cwd.join(name)).ok()?;
            if !file.metadata().ok()?.is_file() {
                return None;
            }
            let mut chunk = [0u8; 32 * 1024];
            let (mut lines, mut bytes) = (0, 0);
            loop {
                let n = file.read(&mut chunk).ok()?;
                if n == 0 {
                    return Some((lines, bytes));
                }
                lines += chunk[..n].iter().filter(|&&b| b == b'\n').count() as u64;
                bytes += n as u64;
            }
        };
        let workers = std::thread::available_parallelism().map_or(4, |n| n.get().min(12));
        let part = names.len().div_ceil(workers).max(16);
        std::thread::scope(|scope| {
            let handles: Vec<_> = names
                .chunks(part)
                .map(|chunk| {
                    scope.spawn(move || chunk.iter().map(count).collect::<Option<Vec<_>>>())
                })
                .collect();
            let mut all = Vec::with_capacity(names.len());
            for handle in handles {
                all.extend(handle.join().ok()??);
            }
            Some(all)
        })
    }
}

fn path_part(base: bool, path: &str) -> Option<&str> {
    if path.is_empty()
        || path.starts_with(['/', '-', '~'])
        || path.contains(['\\', ':'])
        || path.contains(char::is_control)
    {
        return None;
    }
    let path = path.trim_end_matches('/');
    Some(match path.rsplit_once('/') {
        Some((_, name)) if base => name,
        Some((parents, _)) => parents.trim_end_matches('/'),
        None if base => path,
        None => ".",
    })
}

/// The lines of `input`, when the C.UTF-8 order of Git Bash is the byte order for them.
fn lines(input: &[u8]) -> Option<Vec<&str>> {
    let text = std::str::from_utf8(input).ok()?;
    // Cygwin compares UTF-16 units, which differ from the byte order above the surrogates.
    let ordered = !text.chars().any(|c| c == '\0' || c >= '\u{e000}');
    ordered.then(|| text.split_terminator('\n').collect())
}

/// Sign, integer digits and fraction digits of the number at the start of a line, as `sort -n`
/// reads it.
fn number(line: &str) -> (i8, &str, &str) {
    let text = line.trim_start_matches([' ', '\t']);
    let (negative, text) = match text.strip_prefix('-') {
        Some(rest) => (true, rest),
        None => (false, text),
    };
    let digits = |s: &str| s.bytes().take_while(u8::is_ascii_digit).count();
    let (integer, rest) = text.split_at(digits(text));
    let fraction = rest.strip_prefix('.').map_or("", |f| &f[..digits(f)]);
    let (integer, fraction) = (
        integer.trim_start_matches('0'),
        fraction.trim_end_matches('0'),
    );
    let sign = match (integer.is_empty() && fraction.is_empty(), negative) {
        (true, _) => 0,
        (false, true) => -1,
        (false, false) => 1,
    };
    (sign, integer, fraction)
}

fn numeric(a: &str, b: &str) -> std::cmp::Ordering {
    let (a, b) = (number(a), number(b));
    a.0.cmp(&b.0).then_with(|| {
        let size = (a.1.len(), a.1, a.2).cmp(&(b.1.len(), b.1, b.2));
        if a.0 < 0 {
            size.reverse()
        } else {
            size
        }
    })
}

fn sort(options: &[&str], input: &[u8]) -> Option<Vec<u8>> {
    let (mut by_number, mut reverse) = (false, false);
    for option in options {
        for c in option.strip_prefix('-').filter(|o| !o.is_empty())?.chars() {
            match c {
                'n' => by_number = true,
                'r' => reverse = true,
                _ => return None,
            }
        }
    }
    let mut lines = lines(input)?;
    lines.sort_unstable_by(|a, b| {
        let order = if by_number {
            numeric(a, b).then_with(|| a.cmp(b))
        } else {
            a.cmp(b)
        };
        if reverse {
            order.reverse()
        } else {
            order
        }
    });
    let mut out = Vec::with_capacity(input.len() + 1);
    for line in lines {
        out.extend_from_slice(line.as_bytes());
        out.push(b'\n');
    }
    Some(out)
}

fn uniq_count(input: &[u8]) -> Option<Vec<u8>> {
    let lines = lines(input)?;
    let mut out = String::new();
    for group in lines.chunk_by(|a, b| a == b) {
        out.push_str(&format!("{:>7} {}\n", group.len(), group[0]));
    }
    Some(out.into_bytes())
}

/// `head`, `head -5` and `head -n 5`.
fn head(options: &[&str], mut input: Vec<u8>) -> Option<Vec<u8>> {
    let count = match options {
        [] => "10",
        ["-n", count] => count,
        [option] => option
            .strip_prefix("-n")
            .or_else(|| option.strip_prefix('-'))?,
        _ => return None,
    };
    if !count.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    let count: usize = count.parse().ok()?;
    let end = input
        .iter()
        .enumerate()
        .filter(|(_, &b)| b == b'\n')
        .map(|(i, _)| i + 1)
        .take(count)
        .enumerate()
        .last();
    match end {
        _ if count == 0 => input.clear(),
        Some((seen, end)) if seen + 1 == count => input.truncate(end),
        _ => {}
    }
    Some(input)
}

const PROBE_POLL_INTERVAL: Duration = Duration::from_millis(5);
const JQ_CACHE_CAPACITY: usize = 8;
const XARGS_CACHE_CAPACITY: usize = 64;

struct ProbeOutput {
    stdout: Vec<u8>,
    stderr: Vec<u8>,
}

/// Runs a short probe subprocess while polling `stop` so `INPROC_LIMIT` or caller cancellation
/// terminates and reaps the child promptly. Stdout and stderr are drained concurrently to prevent
/// 4 KB Windows pipe buffer deadlocks.
fn run_probe_output(cmd: &mut std::process::Command, stop: Stop<'_>) -> Option<ProbeOutput> {
    if stop() {
        return None;
    }
    let mut child = cmd
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .spawn()
        .ok()?;
    let stdout_pipe = child.stdout.take();
    let stderr_pipe = child.stderr.take();
    let stdout_reader = std::thread::spawn(move || {
        let mut buf = Vec::new();
        if let Some(mut pipe) = stdout_pipe {
            let _ = pipe.read_to_end(&mut buf);
        }
        buf
    });
    let stderr_reader = std::thread::spawn(move || {
        let mut buf = Vec::new();
        if let Some(mut pipe) = stderr_pipe {
            let _ = pipe.read_to_end(&mut buf);
        }
        buf
    });

    loop {
        match child.try_wait() {
            Ok(Some(_status)) => break,
            Ok(None) => {
                if stop() {
                    let _ = child.kill();
                    let _ = child.wait();
                    return None;
                }
                std::thread::sleep(PROBE_POLL_INTERVAL);
            }
            Err(_) => {
                let _ = child.kill();
                let _ = child.wait();
                return None;
            }
        }
    }

    if stop() {
        return None;
    }

    let stdout = stdout_reader.join().ok()?;
    let stderr = stderr_reader.join().ok()?;
    Some(ProbeOutput { stdout, stderr })
}

/// Bounded in-memory LRU cache that holds its lock only for lookups and insertions, never while
/// running a probe callback.
struct ProbeCache<K, V, const CAP: usize> {
    entries: Mutex<Vec<(K, V)>>,
}

impl<K, V, const CAP: usize> ProbeCache<K, V, CAP> {
    const fn new() -> Self {
        Self {
            entries: Mutex::new(Vec::new()),
        }
    }

    fn get(&self, key: &K) -> Option<V>
    where
        K: PartialEq,
        V: Copy,
    {
        let mut entries = self.entries.lock().unwrap_or_else(PoisonError::into_inner);
        let idx = entries.iter().position(|(k, _)| k == key)?;
        let value = entries[idx].1;
        if idx + 1 < entries.len() {
            entries[idx..].rotate_left(1);
        }
        Some(value)
    }

    fn insert(&self, key: K, value: V)
    where
        K: PartialEq,
    {
        let mut entries = self.entries.lock().unwrap_or_else(PoisonError::into_inner);
        if let Some(idx) = entries.iter().position(|(k, _)| k == &key) {
            entries[idx].1 = value;
            if idx + 1 < entries.len() {
                entries[idx..].rotate_left(1);
            }
            return;
        }
        if entries.len() >= CAP {
            entries.remove(0);
        }
        entries.push((key, value));
    }

    fn get_or_probe<F>(&self, key: K, stop: Stop<'_>, probe: F) -> Option<V>
    where
        K: PartialEq,
        V: Copy,
        F: FnOnce(&K, Stop<'_>) -> Option<V>,
    {
        if let Some(value) = self.get(&key) {
            return Some(value);
        }
        if stop() {
            return None;
        }
        let value = probe(&key, stop)?;
        self.insert(key, value);
        Some(value)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
struct XargsKey(u64, u64);

fn xargs_cache_key(cwd: &Path, vars: &BTreeMap<String, String>) -> XargsKey {
    let mut h1 = DefaultHasher::new();
    0x01u8.hash(&mut h1);
    cwd.hash(&mut h1);
    vars.len().hash(&mut h1);
    for (k, v) in vars {
        k.len().hash(&mut h1);
        k.hash(&mut h1);
        v.len().hash(&mut h1);
        v.hash(&mut h1);
    }

    let mut h2 = DefaultHasher::new();
    0x9e37_79b9_7f4a_7c15u64.hash(&mut h2);
    vars.len().hash(&mut h2);
    cwd.hash(&mut h2);
    for (k, v) in vars {
        v.len().hash(&mut h2);
        v.hash(&mut h2);
        k.len().hash(&mut h2);
        k.hash(&mut h2);
    }

    XargsKey(h1.finish(), h2.finish())
}

fn parse_jq_newline(stdout: &[u8]) -> Option<&'static str> {
    match stdout {
        b"a\n" => Some("\n"),
        b"a\r\n" => Some("\r\n"),
        _ => None,
    }
}

fn parse_xargs_limit(stderr: &[u8]) -> Option<usize> {
    let report = std::str::from_utf8(stderr).ok()?;
    report
        .lines()
        .find_map(|l| l.strip_prefix("Size of command buffer we are actually using: "))?
        .trim()
        .parse()
        .ok()
}

fn probe_jq_newline_cmd(cmd: &mut std::process::Command, stop: Stop<'_>) -> Option<&'static str> {
    let probe = run_probe_output(cmd, stop)?;
    parse_jq_newline(&probe.stdout)
}

fn probe_xargs_limit_cmd(cmd: &mut std::process::Command, stop: Stop<'_>) -> Option<usize> {
    let probe = run_probe_output(cmd, stop)?;
    parse_xargs_limit(&probe.stderr)
}

/// The end of line that the `jq` of the caller writes: its Windows builds differ.
fn jq_newline(cwd: &Path, vars: &BTreeMap<String, String>, stop: Stop<'_>) -> Option<&'static str> {
    type Key = (PathBuf, u64, Option<SystemTime>);
    static SEEN: ProbeCache<Key, &'static str, JQ_CACHE_CAPACITY> = ProbeCache::new();
    let program = resolve_program("jq", Some(cwd), Some(vars))?;
    if !program
        .extension()
        .is_some_and(|e| e.eq_ignore_ascii_case("exe"))
    {
        return None;
    }
    let meta = fs::metadata(&program).ok()?;
    let key = (program, meta.len(), meta.modified().ok());
    SEEN.get_or_probe(key, stop, |key, stop| {
        let mut cmd = std::process::Command::new(&key.0);
        cmd.args(["-rn", "\"a\""])
            .stdin(std::process::Stdio::null());
        probe_jq_newline_cmd(&mut cmd, stop)
    })
}

/// The command buffer of `xargs`. It depends on the size of the environment as Git Bash builds it,
/// so the real `xargs` reports it once for each folder and environment.
fn xargs_limit(cwd: &Path, vars: &BTreeMap<String, String>, stop: Stop<'_>) -> Option<usize> {
    static SEEN: ProbeCache<XargsKey, usize, XARGS_CACHE_CAPACITY> = ProbeCache::new();
    let key = xargs_cache_key(cwd, vars);
    SEEN.get_or_probe(key, stop, |_, stop| {
        let call = gitbash::bash_call(&gitbash::git_root()?, "true | xargs --show-limits -r", vars);
        if call.stdin.is_some() {
            return None;
        }
        let mut cmd = std::process::Command::new(&call.program);
        cmd.args(&call.args)
            .env_clear()
            .envs(&call.env)
            .current_dir(cwd)
            .stdin(std::process::Stdio::null());
        probe_xargs_limit_cmd(&mut cmd, stop)
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn answered_lines_match_git_bash_and_the_rest_decline() {
        if gitbash::git_root().is_none() {
            return;
        }
        let dir = std::env::temp_dir().join(format!("axish-fastline-{}", std::process::id()));
        fs::create_dir_all(dir.join("src/deep dir")).unwrap();
        fs::create_dir_all(dir.join("many")).unwrap();
        let write = |name: &str, data: &[u8]| fs::write(dir.join(name), data).unwrap();
        write("a.py", b"def a\nimport b\ndef c\r\n  def d");
        write("b.py", &b"x\n".repeat(700));
        write(
            "src/c.py",
            b"from os import x\nfrom os import y\nfrom re import z\n",
        );
        write("src/D.py", b"from abc\nFrom _a\n");
        write("src/n.txt", b"10 b\n9 a\n -2 c\n1.50 d\n1.5 e\n-0 f\n1,000 g\nabc\n\n007 h\n+3 i\n.5 j\n10 B\n10 _\n\xc3\xa9\nz\nE\n");
        write("tool.exe", b"");
        write(
            "p.json",
            br#"{"name":"x","o":{"k":true,"n":null,"s":"a\nb \u00e9"},"v":1.50,"name":"y"}"#,
        );
        // Enough names for `xargs` to fill several command lines.
        for i in 0..900 {
            write(
                &format!("many/a_rather_long_file_name_{i:04}.rs"),
                &b"l\n".repeat(i % 7 + 1),
            );
        }
        // Short names, so that `xargs` stops at the number of arguments.
        fs::create_dir_all(dir.join("s")).unwrap();
        for i in 0..3500 {
            write(&format!("s/{i}"), b"l\n");
        }
        let mut vars: BTreeMap<String, String> = std::env::vars().collect();
        vars.retain(|k, _| !k.starts_with("LC_") && k != "LANG");
        let config = RuntimeConfig::default();
        let never = || false;
        let bash = |line: &str| {
            let call = gitbash::bash_call(&gitbash::git_root().unwrap(), line, &vars);
            std::process::Command::new(&call.program)
                .args(&call.args)
                .env_clear()
                .envs(&call.env)
                .current_dir(&dir)
                .stdin(std::process::Stdio::null())
                .output()
                .unwrap()
        };
        let mut wrong = Vec::new();
        for line in [
            "echo ok",
            "echo  a   'b  c' \"d\" e=f; echo; echo -x",
            "echo $((1+2*3)) $(( (7 - 10) / 2 )) $((-7 % 3)) x$((2+2))y",
            "for i in 1 2 3 4 5; do echo $i; done",
            "for f in a b; do echo \"<$f>\" $f.txt; basename x/$f; done; echo $((3*3))",
            "test -f a.py && echo yes || echo no; basename a/b/c; dirname a/b/c",
            "test -f nope && echo yes || echo no",
            "test -d src && test -e src/c.py && echo both",
            "[ -f src ] || echo folder",
            "false || true && echo z",
            "true && false",
            "test a = b; test a != b && echo ne; test -n ''",
            "basename a/b/; basename a; dirname a; dirname a//b//; basename ..; dirname ./x",
            "find . -name '*.py' | sort",
            "find . -name '*.py' | xargs wc -l | sort -rn | head -5",
            "find . -name '*.py' | xargs wc -l",
            "find . -name a.py | xargs wc -l",
            "find . -type f | sort | head -n 3",
            "find many -type f | xargs wc -l",
            "find many -type f | xargs wc -l | sort -rn | head",
            "find s -type f | xargs wc -l | sort -rn | head",
            "find src -name '*.txt' | wc -l",
            "rg -o '^from [a-z]+' src -N -I | sort | uniq -c | sort -rn | head",
            "rg -o 'zzz' src -N -I | sort | uniq -c",
            "rg -o 'from|import' src -N -I | sort",
            "rg -o -w -i 'from' . -I | sort | uniq -c",
            "rg -o 'def\\s*' . -N -I | sort | uniq -c",
            "rg -o 'import\\s+\\w+$' . | sort",
            "rg -o 'x*' src -I -N | sort | uniq -c",
            "rg -o '[0-9]+$' . -n | sort",
            "rg -c from src | sort",
            "awk '/def /{n++} END{print n}' a.py",
            "awk '/nothing/{n++} END{print n}' a.py",
            "awk '/x/ {count++} END {print count}' b.py",
            "jq -r .name p.json",
            "jq -r .o.s p.json",
            "jq .o.k p.json",
            "jq -c .o.n p.json",
            "jq -r .missing.deeper p.json",
        ] {
            let real = bash(line);
            match run(line, &dir, &vars, &config, &never) {
                Some(answer)
                    if answer.stdout == real.stdout
                        && Some(answer.exit_code) == real.status.code()
                        && real.stderr.is_empty() => {}
                Some(answer) => wrong.push(format!(
                    "{line}\n  got {} {:?}\n  bash {:?} {:?} {:?}",
                    answer.exit_code,
                    String::from_utf8_lossy(&answer.stdout[..answer.stdout.len().min(400)]),
                    real.status.code(),
                    String::from_utf8_lossy(&real.stdout[..real.stdout.len().min(400)]),
                    String::from_utf8_lossy(&real.stderr),
                )),
                None => wrong.push(format!("declined: {line}")),
            }
        }
        // Where `xargs` cuts the list depends on the size of the environment.
        let check_pad = |pad: usize| {
            let mut vars = vars.clone();
            vars.insert("AXISH_PAD".to_string(), "p".repeat(pad));
            let line = "find many -type f | xargs wc -l | sort | uniq -c";
            let got = run(line, &dir, &vars, &config, &never).expect("answered");
            let call = gitbash::bash_call(&gitbash::git_root().unwrap(), line, &vars);
            let real = std::process::Command::new(&call.program)
                .args(&call.args)
                .env_clear()
                .envs(&call.env)
                .current_dir(&dir)
                .output()
                .unwrap();
            let (got, real) = (
                String::from_utf8_lossy(&got.stdout).into_owned(),
                String::from_utf8_lossy(&real.stdout).into_owned(),
            );
            let lines = |a: &str, b: &str| -> Vec<String> {
                let b: std::collections::HashSet<&str> = b.lines().collect();
                let only = a.lines().filter(|l| !b.contains(l));
                only.take(8).map(str::to_string).collect()
            };
            assert!(
                got == real,
                "pad {pad}: only axish {:?}, only bash {:?}",
                lines(&got, &real),
                lines(&real, &got)
            );
        };
        // Each length is on its own, so four of them run at a time.
        std::thread::scope(|scope| {
            for first in 0..4 {
                let check_pad = &check_pad;
                scope.spawn(move || (first..48).step_by(4).for_each(check_pad));
            }
        });
        // The orders of `sort` and `uniq` on mixed text.
        let text = fs::read(dir.join("src/n.txt")).unwrap();
        for options in ["", "-r", "-n", "-rn", "-n -r"] {
            let line = format!("cat src/n.txt | sort {options} | uniq -c");
            let words: Vec<&str> = options.split_whitespace().collect();
            let got = sort(&words, &text).and_then(|sorted| uniq_count(&sorted));
            assert_eq!(got.unwrap(), bash(&line).stdout, "{line}");
        }
        for line in [
            "echo -n x",
            "test -e tool && echo found",
            "echo 'a\\tb'",
            "echo *.py",
            "echo $HOME",
            "echo $((010+1))",
            "echo $((1/0))",
            "echo $((2**3))",
            "echo $((x+1))",
            "for i in {1..3}; do echo $i; done",
            "for i in 1; do echo $j; done",
            "x=1; echo ok",
            "echo a > f",
            "echo a 2>/dev/null",
            "basename /a/b",
            "test -f /dev/null",
            "cat a.py | sort",
            "find nope -name x | sort",
            "find . -name '*.py' -delete",
            "find . | xargs wc -l",
            "find . -type f | xargs rm",
            "rg -n def . | head",
            "rg nope nope_dir | sort",
            "sort a.py",
            "awk '{print $1}' a.py",
            "awk '/d.f/{n++} END{print n}' a.py",
            "jq . p.json",
            "jq .v p.json",
            "jq -r .name.x p.json",
            "jq -r .name nope.json",
            "echo a &",
            "(echo a)",
            "true || done",
            "true || fi",
            "echo a; done",
            "echo ok\r",
            "awk '/=a/{n++} END{print n}' a.py",
            "for i in 1; do echo $i; done | sort",
            "echo a # b",
        ] {
            if run(line, &dir, &vars, &config, &never).is_some() {
                wrong.push(format!("answered: {line}"));
            }
        }
        let _ = fs::remove_dir_all(&dir);
        assert!(wrong.is_empty(), "{}", wrong.join("\n"));
    }

    #[test]
    fn probe_cache_releases_lock_during_slow_probe() {
        use std::sync::{mpsc, Arc};
        use std::time::Instant;

        let cache = Arc::new(ProbeCache::<u64, usize, 8>::new());
        cache.insert(1, 42);

        let (entered_tx, entered_rx) = mpsc::channel();
        let (release_tx, release_rx) = mpsc::channel();

        let slow_cache = Arc::clone(&cache);
        let slow_thread = std::thread::spawn(move || {
            let never = || false;
            slow_cache.get_or_probe(2, &never, |_, _| {
                entered_tx.send(()).unwrap();
                // Stay in the probe until the concurrent cached lookup finishes.
                // If the cache lock were held across this probe, the hit thread would block
                // and this recv would time out.
                release_rx
                    .recv_timeout(Duration::from_secs(2))
                    .expect("cached lookup stalled behind slow probe");
                Some(99)
            })
        });

        entered_rx
            .recv_timeout(Duration::from_secs(2))
            .expect("slow probe did not start");

        let start = Instant::now();
        let never = || false;
        let hit = cache.get_or_probe(1, &never, |_, _| {
            panic!("cached key must not invoke probe");
        });
        let hit_elapsed = start.elapsed();
        assert_eq!(hit, Some(42));
        assert!(
            hit_elapsed < Duration::from_millis(200),
            "cached lookup took too long: {hit_elapsed:?}"
        );

        release_tx.send(()).unwrap();
        assert_eq!(slow_thread.join().unwrap(), Some(99));
        assert_eq!(cache.get(&2), Some(99));
    }

    #[test]
    fn jq_and_xargs_probes_cancel_and_reap_child_on_stop() {
        use std::sync::atomic::{AtomicBool, Ordering};
        use std::sync::Arc;
        use std::time::Instant;

        let slow_command = || {
            if let Some(root) = gitbash::git_root() {
                let call = gitbash::bash_call(&root, "sleep 10", &BTreeMap::new());
                let mut cmd = std::process::Command::new(&call.program);
                cmd.args(&call.args)
                    .env_clear()
                    .envs(&call.env)
                    .stdin(std::process::Stdio::null());
                cmd
            } else {
                let mut cmd = std::process::Command::new("cmd.exe");
                cmd.args(["/C", "ping -n 11 127.0.0.1 >NUL"])
                    .stdin(std::process::Stdio::null());
                cmd
            }
        };

        // Test jq probe path cancellation.
        let jq_cache = ProbeCache::<u64, &'static str, JQ_CACHE_CAPACITY>::new();
        let stop_flag = Arc::new(AtomicBool::new(false));
        let trigger_flag = Arc::clone(&stop_flag);
        let trigger = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(40));
            trigger_flag.store(true, Ordering::SeqCst);
        });
        let stop = || stop_flag.load(Ordering::SeqCst);
        let start = Instant::now();
        let jq_res = jq_cache.get_or_probe(1, &stop, |_, stop| {
            let mut cmd = slow_command();
            probe_jq_newline_cmd(&mut cmd, stop)
        });
        let jq_elapsed = start.elapsed();
        trigger.join().unwrap();
        assert_eq!(jq_res, None);
        assert_eq!(jq_cache.get(&1), None);
        assert!(
            jq_elapsed < Duration::from_secs(2),
            "jq probe did not cancel promptly: {jq_elapsed:?}"
        );

        // Test xargs probe path cancellation.
        let xargs_cache = ProbeCache::<XargsKey, usize, XARGS_CACHE_CAPACITY>::new();
        let stop_flag = Arc::new(AtomicBool::new(false));
        let trigger_flag = Arc::clone(&stop_flag);
        let trigger = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(40));
            trigger_flag.store(true, Ordering::SeqCst);
        });
        let stop = || stop_flag.load(Ordering::SeqCst);
        let start = Instant::now();
        let key = xargs_cache_key(Path::new("."), &BTreeMap::new());
        let xargs_res = xargs_cache.get_or_probe(key, &stop, |_, stop| {
            let mut cmd = slow_command();
            probe_xargs_limit_cmd(&mut cmd, stop)
        });
        let xargs_elapsed = start.elapsed();
        trigger.join().unwrap();
        assert_eq!(xargs_res, None);
        assert_eq!(xargs_cache.get(&key), None);
        assert!(
            xargs_elapsed < Duration::from_secs(2),
            "xargs probe did not cancel promptly: {xargs_elapsed:?}"
        );
    }

    #[test]
    fn probe_output_drains_large_stdout_and_stderr_without_deadlock() {
        let Some(root) = gitbash::git_root() else {
            return;
        };
        let call = gitbash::bash_call(
            &root,
            "head -c 65536 /dev/zero | tr '\\0' 'o'; head -c 65536 /dev/zero | tr '\\0' 'e' >&2",
            &BTreeMap::new(),
        );
        let mut cmd = std::process::Command::new(&call.program);
        cmd.args(&call.args)
            .env_clear()
            .envs(&call.env)
            .stdin(std::process::Stdio::null());
        let never = || false;
        let out = run_probe_output(&mut cmd, &never).expect("probe output");
        assert_eq!(out.stdout.len(), 65536);
        assert_eq!(out.stderr.len(), 65536);
    }

    #[test]
    fn xargs_cache_key_is_compact_and_evicts_single_oldest_entry() {
        assert_eq!(std::mem::size_of::<XargsKey>(), 16);

        let mut vars_a = BTreeMap::new();
        vars_a.insert("PATH".to_string(), r"C:\Windows\System32".to_string());
        vars_a.insert("FOO".to_string(), "1".to_string());

        let mut vars_b = vars_a.clone();
        vars_b.insert("FOO".to_string(), "2".to_string());

        let k1 = xargs_cache_key(Path::new(r"C:\repo\a"), &vars_a);
        let k1_again = xargs_cache_key(Path::new(r"C:\repo\a"), &vars_a);
        let k2 = xargs_cache_key(Path::new(r"C:\repo\b"), &vars_a);
        let k3 = xargs_cache_key(Path::new(r"C:\repo\a"), &vars_b);
        assert_eq!(k1, k1_again);
        assert_ne!(k1, k2);
        assert_ne!(k1, k3);

        let cache = ProbeCache::<XargsKey, usize, XARGS_CACHE_CAPACITY>::new();
        let mut keys = Vec::with_capacity(XARGS_CACHE_CAPACITY + 1);
        for i in 0..=XARGS_CACHE_CAPACITY {
            let cwd = PathBuf::from(format!(r"C:\repo\dir_{i}"));
            keys.push(xargs_cache_key(&cwd, &vars_a));
        }

        for (i, &key) in keys.iter().take(XARGS_CACHE_CAPACITY).enumerate() {
            cache.insert(key, 10_000 + i);
        }

        // Touch key 0 so it becomes hot (most recently used); key 1 is now the oldest.
        assert_eq!(cache.get(&keys[0]), Some(10_000));

        // Inserting the 65th distinct key evicts only the single least-recently-used entry (key 1).
        cache.insert(keys[XARGS_CACHE_CAPACITY], 10_000 + XARGS_CACHE_CAPACITY);

        assert_eq!(cache.get(&keys[1]), None, "oldest entry should be evicted");
        assert_eq!(cache.get(&keys[0]), Some(10_000), "hot entry should remain");
        for (i, &key) in keys.iter().enumerate().skip(2) {
            assert_eq!(
                cache.get(&key),
                Some(10_000 + i),
                "recent entry {i} should remain cached"
            );
        }
    }
}
