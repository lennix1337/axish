//! Runs in Git Bash what the in-process evaluator cannot run exactly like bash.
//!
//! The evaluator covers simple lists and pipelines. Loops, heredocs, `$((..))`, `${..}` and the GNU
//! tools without a builtin go to the bash of Git for Windows. PowerShell reads such lines
//! differently and can answer with wrong output and exit code 0, so it gets only PowerShell.

use std::borrow::Cow;
use std::collections::BTreeMap;
use std::env;
use std::path::{Path, PathBuf};
use std::sync::OnceLock;
use std::time::Duration;

use axish_builtins::command_name;
use axish_builtins::find;
use axish_builtins::text;
use axish_win32::runner::resolve_real_binary;
use deno_task_shell::parser::{
    Command, CommandInner, PipelineInner, Sequence, SequentialList, SimpleCommand, WordPart,
};

/// Environment variable that carries the script. It avoids the argument quoting and glob expansion
/// that MSYS programs apply to a Windows command line.
pub(crate) const SCRIPT_VAR: &str = "AXISH_SCRIPT";
/// Longest script that fits in one environment variable (the Windows limit is 32,767 characters).
const MAX_SCRIPT_VAR: usize = 30_000;

/// Bash builtins and GNU tools that have no in-process version. Git Bash runs the whole line,
/// because Windows has no such program or has another one with the same name (`find`, `sort`).
const BASH_COMMANDS: &[&str] = &[
    ".",
    "[",
    "[[",
    "alias",
    "awk",
    "base64",
    "bash",
    "basename",
    "cksum",
    "column",
    "comm",
    "command",
    "cut",
    "date",
    "dd",
    "declare",
    "df",
    "diff",
    "dirname",
    "du",
    "egrep",
    "eval",
    "exec",
    "expr",
    "fgrep",
    "file",
    "find",
    "fold",
    "gawk",
    "grep",
    "gunzip",
    "getopts",
    "gzip",
    "id",
    "join",
    "kill",
    "less",
    "let",
    "ln",
    "local",
    "mapfile",
    "md5sum",
    "mktemp",
    "nl",
    "nproc",
    "od",
    "paste",
    "popd",
    "printf",
    "pushd",
    "read",
    "readarray",
    "readlink",
    "readonly",
    "realpath",
    "sed",
    "seq",
    "set",
    "sha1sum",
    "sh",
    "sha256sum",
    "shift",
    "shopt",
    "shuf",
    "sleep",
    "sort",
    "source",
    "split",
    "tac",
    "tee",
    "test",
    "time",
    "timeout",
    "tr",
    "trap",
    "type",
    "typeset",
    "umask",
    "unalias",
    "uname",
    "uniq",
    "wait",
    "xargs",
    "xxd",
    "yes",
    "zcat",
    "{",
];

/// Verbs that start a PowerShell cmdlet name (`Get-ChildItem`). Other words with a hyphen
/// (`apt-get`, `docker-compose`) are programs.
const CMDLET_VERBS: &[&str] = &[
    "add",
    "clear",
    "compare",
    "convert",
    "convertfrom",
    "convertto",
    "copy",
    "disable",
    "enable",
    "expand",
    "export",
    "find",
    "foreach",
    "format",
    "get",
    "group",
    "import",
    "install",
    "invoke",
    "join",
    "measure",
    "move",
    "new",
    "out",
    "read",
    "receive",
    "register",
    "remove",
    "rename",
    "resolve",
    "restart",
    "select",
    "set",
    "show",
    "sort",
    "split",
    "start",
    "stop",
    "tee",
    "test",
    "uninstall",
    "unregister",
    "update",
    "wait",
    "where",
    "write",
];

/// Windows tools that take `/x` switches.
const SWITCH_TOOLS: &[&str] = &[
    "attrib",
    "certutil",
    "chkdsk",
    "cmd",
    "cscript",
    "dism",
    "fc",
    "find",
    "findstr",
    "forfiles",
    "icacls",
    "ipconfig",
    "msiexec",
    "net",
    "netsh",
    "powercfg",
    "reg",
    "regsvr32",
    "robocopy",
    "sc",
    "schtasks",
    "sfc",
    "shutdown",
    "sort",
    "systeminfo",
    "takeown",
    "taskkill",
    "tasklist",
    "timeout",
    "tree",
    "wevtutil",
    "where",
    "whoami",
    "wmic",
    "wscript",
    "xcopy",
];

/// The switch that a Windows tool gets for this word. `/F` is no path, and agents write `//F`,
/// which Git Bash passes as `/F`.
pub fn windows_switch(tool: &str, word: &str) -> Option<String> {
    let body = word.strip_prefix("//").or_else(|| word.strip_prefix('/'))?;
    let name = body.split(':').next().unwrap_or_default();
    let is_switch = !name.is_empty()
        && name.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'?')
        && !body.contains('/');
    (is_switch && SWITCH_TOOLS.contains(&command_name(tool).as_str())).then(|| format!("/{body}"))
}

/// Folder of Git for Windows, found through `git` on PATH or in the default install locations.
pub fn git_root() -> Option<PathBuf> {
    // The search walks PATH, which the daemon does not change. A missing Git is looked for again.
    static FOUND: OnceLock<PathBuf> = OnceLock::new();
    if let Some(root) = FOUND.get() {
        return Some(root.clone());
    }
    let root = find_git_root()?;
    Some(FOUND.get_or_init(|| root).clone())
}

fn find_git_root() -> Option<PathBuf> {
    let git = resolve_real_binary("git");
    let near_git = git.iter().flat_map(|p| p.ancestors()).map(PathBuf::from);
    let defaults = [("ProgramFiles", "Git"), ("LOCALAPPDATA", r"Programs\Git")]
        .into_iter()
        .filter_map(|(var, sub)| Some(PathBuf::from(env::var_os(var)?).join(sub)));
    near_git
        .chain(defaults)
        .find(|root| bash_exe(root).is_file())
}

fn bash_exe(root: &Path) -> PathBuf {
    root.join(r"usr\bin\bash.exe")
}

/// Path to Git for Windows `usr\bin\bash.exe` when installed.
pub fn bash_path() -> Option<PathBuf> {
    git_root().map(|root| bash_exe(&root))
}

/// One Git Bash process that runs a script.
pub struct BashCall {
    pub program: String,
    pub args: Vec<String>,
    pub env: BTreeMap<String, String>,
    /// Set when the script is too long for the environment and travels on stdin instead.
    pub stdin: Option<Vec<u8>>,
}

pub fn bash_call(root: &Path, script: &str, vars: &BTreeMap<String, String>) -> BashCall {
    let mut env = vars.clone();
    let path_key = env
        .keys()
        .find(|k| k.eq_ignore_ascii_case("PATH"))
        .cloned()
        .unwrap_or_else(|| "PATH".to_string());
    let path = env
        .get(&path_key)
        .cloned()
        .or_else(|| env::var("PATH").ok())
        .unwrap_or_default();
    let git = root.display();
    env.insert(path_key, format!(r"{git}\mingw64\bin;{git}\usr\bin;{path}"));
    env.insert("MSYSTEM".to_string(), "MINGW64".to_string());
    // Without a locale the GNU tools read bytes, and `t.tulo` does not find "título".
    if !["LANG", "LC_ALL", "LC_CTYPE"]
        .iter()
        .any(|k| env.get(*k).is_some_and(|v| !v.is_empty()))
    {
        env.insert("LANG".to_string(), "C.UTF-8".to_string());
    }

    let long = script.len() > MAX_SCRIPT_VAR;
    let runner = if long {
        r#"eval "$(cat)""#.to_string()
    } else {
        env.insert(SCRIPT_VAR.to_string(), script.to_string());
        format!(r#"eval "unset {SCRIPT_VAR}; ${SCRIPT_VAR}""#)
    };
    BashCall {
        program: bash_exe(root).display().to_string(),
        args: vec!["-c".to_string(), runner],
        env,
        stdin: long.then(|| script.as_bytes().to_vec()),
    }
}

/// Reads the arguments of `sleep`: `5`, `0.5`, `2m`. `None` for anything else.
pub fn sleep_time(args: &[String]) -> Option<Duration> {
    let times: Option<Vec<Duration>> = args.iter().map(|a| duration(a)).collect();
    times.filter(|t| !t.is_empty()).map(|t| t.iter().sum())
}

/// Reads `timeout 30 command args`. `None` with options, without a limit, or for a shell builtin.
pub fn timeout_call(args: &[String]) -> Option<(Duration, &[String])> {
    let (limit, command) = args.split_first()?;
    let limit = duration(limit).filter(|d| !d.is_zero())?;
    let name = command_name(command.first()?);
    let runs = !["cd", "exit", "export", "unset", ":"].contains(&name.as_str());
    runs.then_some((limit, command))
}

fn duration(text: &str) -> Option<Duration> {
    let (number, unit) = match text.strip_suffix(['s', 'm', 'h', 'd']) {
        Some(number) => (number, text.as_bytes()[text.len() - 1]),
        None => (text, b's'),
    };
    if number.is_empty() || !number.bytes().all(|b| b.is_ascii_digit() || b == b'.') {
        return None;
    }
    let factor = match unit {
        b's' => 1.0,
        b'm' => 60.0,
        b'h' => 3_600.0,
        _ => 86_400.0,
    };
    Duration::try_from_secs_f64(number.parse::<f64>().ok()? * factor).ok()
}

/// Quotes one already expanded command so that bash runs it word for word.
pub fn quote_command(cmd: &str, args: &[String]) -> String {
    std::iter::once(cmd)
        .chain(args.iter().map(String::as_str))
        .map(|w| format!("'{}'", w.replace('\'', r"'\''")))
        .collect::<Vec<_>>()
        .join(" ")
}

/// True when `cmd` is a GNU tool that must come from Git.
pub fn is_git_tool(cmd: &str, args: &[String]) -> bool {
    const BUILTIN_TOOLS: &[&str] = &[
        "cat", "cp", "echo", "env", "head", "ls", "mkdir", "mv", "rm", "stat", "tail", "touch",
        "wc", "which",
    ];
    let name = command_name(cmd);
    BUILTIN_TOOLS.contains(&name.as_str())
        || (BASH_COMMANDS.contains(&name.as_str())
            && !uses_windows_switches(args.iter().map(String::as_str)))
}

/// `timeout /t 5`, `sort /r`: the Windows program with the same name is meant.
fn uses_windows_switches<'a>(args: impl IntoIterator<Item = &'a str>) -> bool {
    args.into_iter().any(|a| {
        a.strip_prefix('/')
            .is_some_and(|s| matches!(s.len(), 1 | 2) && s.bytes().all(|b| b.is_ascii_alphabetic()))
    })
}

/// True when the evaluator would run this parsed line differently from bash.
pub fn needs_bash(command: &str, list: &SequentialList) -> bool {
    let mut commands = Vec::new();
    collect_commands(list, &mut commands);
    // The safety checks see a program name that comes from a variable only in-process.
    if commands.iter().any(|c| {
        !matches!(
            c.args.first().map(|w| w.parts().as_slice()),
            None | Some([WordPart::Text(_)])
        )
    }) {
        return false;
    }
    has_bash_expansion(command)
        || uses_path_variable(command)
        || with_bash_quotes(command).is_none()
        || command.replace("/dev/null", "").contains("/dev/")
        || list.items.iter().any(|item| item.is_async)
        || commands.iter().any(|c| is_bash_command(c, command))
}

fn is_bash_command(simple: &SimpleCommand, line: &str) -> bool {
    let Some([WordPart::Text(name)]) = simple.args.first().map(|w| w.parts().as_slice()) else {
        return false;
    };
    let texts = simple.args[1..]
        .iter()
        .filter_map(|w| match w.parts().as_slice() {
            [WordPart::Text(t)] => Some(t.as_str()),
            _ => None,
        });
    // Bash splits the output of an unquoted `$(..)` into words; the evaluator keeps one word.
    let splits_output = simple
        .args
        .iter()
        .any(|w| w.parts().iter().any(|p| matches!(p, WordPart::Command(_))));
    let in_process = || {
        literal_args(simple).is_some_and(|args| match name.as_str() {
            "sleep" => sleep_time(&args).is_some(),
            "timeout" => timeout_call(&args).is_some(),
            _ => {
                !has_bare_backslash(line)
                    && (text::supports(name, &args)
                        || (command_name(name) == "find" && find::supports(&args)))
            }
        })
    };
    // `cd -P`, `export -n`: the evaluator knows only the plain forms.
    let has_option = matches!(name.as_str(), "cd" | "export" | "unset")
        && texts.clone().any(|t| t.starts_with('-') && t != "-");
    splits_output
        || has_option
        || (BASH_COMMANDS.contains(&command_name(name).as_str())
            && !uses_windows_switches(texts)
            && !in_process())
}

/// The arguments of a command that has no variables or substitutions.
fn literal_args(simple: &SimpleCommand) -> Option<Vec<String>> {
    fn literal(parts: &[WordPart], out: &mut String) -> Option<()> {
        for part in parts {
            match part {
                WordPart::Text(text) => out.push_str(text),
                WordPart::Quoted(inner) => literal(inner, out)?,
                _ => return None,
            }
        }
        Some(())
    }
    simple.args[1..]
        .iter()
        .map(|word| {
            let mut text = String::new();
            literal(word.parts(), &mut text).map(|()| text)
        })
        .collect()
}

/// True when a backslash stands outside quotes. Bash removes it, but the parser keeps most of them
/// because they can belong to a Windows path. A regular expression would change its meaning.
fn has_bare_backslash(command: &str) -> bool {
    let (mut single, mut double) = (false, false);
    let mut chars = command.chars();
    while let Some(c) = chars.next() {
        match c {
            '\\' if !single => {
                if !double {
                    return true;
                }
                chars.next();
            }
            '\'' if !double => single = !single,
            '"' if !single => double = !double,
            _ => {}
        }
    }
    false
}

/// Rewrites the double-quoted text that the parser reads differently from bash, so that it reads
/// the same: `"fn \("` keeps its backslash, `"a\\b"` loses one, and `"~/x"` does not expand.
/// Returns `None` when such text shares quotes with a `$(..)`, which only bash untangles.
pub fn with_bash_quotes(command: &str) -> Option<Cow<'_, str>> {
    let (mut single, mut double) = (false, false);
    let mut substitution = false;
    let mut changed = false;
    let mut out = String::with_capacity(command.len() + 16);
    let mut chars = command.chars().peekable();
    while let Some(c) = chars.next() {
        match c {
            '\\' if !single => {
                let next = chars.next();
                let literal = match next {
                    Some('\\') if double => Some(r"'\'"),
                    Some('(') if double => Some(r"'\('"),
                    Some(')') if double => Some(r"'\)'"),
                    Some('~') if double => Some(r"'\~'"),
                    Some('\'') if double => Some(r#"'\'"'""#),
                    _ => None,
                };
                if let Some(literal) = literal {
                    changed = true;
                    out.push('"');
                    out.push_str(literal);
                    out.push('"');
                } else {
                    out.push(c);
                    out.extend(next);
                }
                continue;
            }
            '\'' if !double => single = !single,
            '"' if !single => {
                double = !double;
                if double && chars.peek() == Some(&'~') {
                    chars.next();
                    changed = true;
                    out.push_str(r#"'~'""#);
                    continue;
                }
            }
            '`' if double => substitution = true,
            '$' if double && chars.peek() == Some(&'(') => substitution = true,
            _ => {}
        }
        out.push(c);
    }
    match (changed, substitution) {
        (true, true) => None,
        (true, false) => Some(Cow::Owned(out)),
        _ => Some(Cow::Borrowed(command)),
    }
}

/// Every simple command of a line, also inside subshells and `$(..)`.
fn collect_commands<'a>(list: &'a SequentialList, out: &mut Vec<&'a SimpleCommand>) {
    fn in_parts<'a>(parts: &'a [WordPart], out: &mut Vec<&'a SimpleCommand>) {
        for part in parts {
            match part {
                WordPart::Command(list) => collect_commands(list, out),
                WordPart::Quoted(inner) => in_parts(inner, out),
                _ => {}
            }
        }
    }
    fn in_seq<'a>(seq: &'a Sequence, out: &mut Vec<&'a SimpleCommand>) {
        match seq {
            Sequence::ShellVar(var) => in_parts(var.value.parts(), out),
            Sequence::Pipeline(p) => in_pipeline(&p.inner, out),
            Sequence::BooleanList(b) => {
                in_seq(&b.current, out);
                in_seq(&b.next, out);
            }
        }
    }
    fn in_pipeline<'a>(inner: &'a PipelineInner, out: &mut Vec<&'a SimpleCommand>) {
        match inner {
            PipelineInner::Command(c) => in_command(c, out),
            PipelineInner::PipeSequence(s) => {
                in_command(&s.current, out);
                in_pipeline(&s.next, out);
            }
        }
    }
    fn in_command<'a>(cmd: &'a Command, out: &mut Vec<&'a SimpleCommand>) {
        match &cmd.inner {
            CommandInner::Subshell(list) => collect_commands(list, out),
            CommandInner::Simple(simple) => {
                for word in &simple.args {
                    in_parts(word.parts(), out);
                }
                out.push(simple);
            }
        }
    }
    for item in &list.items {
        in_seq(&item.sequence, out);
    }
}

/// Finds expansions that the parser accepts but leaves as text or reads as a command: `$((1+2))`,
/// `${x%y}`, `$1`, `$@`, `$$` and `$'..'`.
/// True when the line reads or sets PATH. Bash keeps it as a list of Unix folders.
fn uses_path_variable(command: &str) -> bool {
    let is_name = |c: char| c.is_alphanumeric() || c == '_';
    command.match_indices("PATH").any(|(at, word)| {
        let (before, after) = (&command[..at], &command[at + word.len()..]);
        (before.ends_with('$') && !after.starts_with(is_name))
            || (after.starts_with('=') && !before.ends_with(is_name))
    })
}

fn has_bash_expansion(command: &str) -> bool {
    let (mut single, mut double) = (false, false);
    let mut chars = command.char_indices().peekable();
    while let Some((at, c)) = chars.next() {
        match c {
            '\\' if !single => {
                chars.next();
            }
            '\'' if !double => single = !single,
            '"' if !single => double = !double,
            '$' if !single => {
                let rest = &command[at + 1..];
                if rest.starts_with("((")
                    || (rest.starts_with('\'') && !double)
                    || rest.starts_with(|n: char| "{@*#$!-".contains(n) || n.is_ascii_digit())
                {
                    return true;
                }
            }
            _ => {}
        }
    }
    false
}

/// True for text that only PowerShell can run. Everything else that the evaluator cannot parse is
/// bash.
pub fn looks_like_powershell(command: &str) -> bool {
    const SIGNS: &[&str] = &[
        "$_",
        "$env:",
        "${env:",
        "$null",
        "$true",
        "$false",
        "$psscriptroot",
        "$lastexitcode",
        "$erroractionpreference",
        "@{",
        "@(",
        "]::",
        "@'",
        "@\"",
    ];
    const PAREN_KEYWORDS: &[&str] = &["if", "elseif", "while", "for", "foreach", "switch"];

    let bare = blank_quoted_text(command).to_ascii_lowercase();
    if SIGNS.iter().any(|sign| bare.contains(sign)) {
        return true;
    }
    bare.split([';', '|', '\n', '{', '(', '&', '='])
        .any(|statement| {
            let first = statement.split_whitespace().next().unwrap_or("");
            first.split_once('-').is_some_and(|(verb, noun)| {
                CMDLET_VERBS.contains(&verb)
                    && !noun.is_empty()
                    && noun.bytes().all(|b| b.is_ascii_alphanumeric())
            })
        })
        || bare.split([';', '\n', '{', '}']).any(|statement| {
            let statement = statement.trim_start();
            // `$x = 1`, `$x.Name = 1`, `& "C:\x.exe"`, `if ($x) ..` (bash writes `for ((`)
            let assigns = statement.starts_with('$')
                && statement
                    .split_once('=')
                    .is_some_and(|(left, _)| !left.trim_end().contains(char::is_whitespace));
            let word_end = statement
                .find(|c: char| !c.is_ascii_alphabetic())
                .unwrap_or(statement.len());
            let after = statement[word_end..].trim_start();
            assigns
                || statement.starts_with("& ")
                || (PAREN_KEYWORDS.contains(&&statement[..word_end])
                    && after.starts_with('(')
                    && !after.starts_with("(("))
        })
}

/// Replaces the text inside quotes and the bodies of heredocs with nothing, so that data does not
/// look like code.
fn blank_quoted_text(command: &str) -> String {
    let command = axish_core::config::without_heredoc_bodies(command);
    let mut out = String::with_capacity(command.len());
    let mut quote: Option<char> = None;
    let mut chars = command.chars();
    while let Some(c) = chars.next() {
        match quote {
            Some(q) if c == q => {
                quote = None;
                out.push(c);
            }
            Some(q) => {
                if c == '\\' && q == '"' {
                    chars.next();
                }
            }
            None => {
                if c == '\'' || c == '"' {
                    quote = Some(c);
                }
                out.push(c);
            }
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use deno_task_shell::parser;

    #[test]
    fn powershell_is_told_apart_from_bash() {
        for ps in [
            "Get-ChildItem | Where-Object { $_.Length -gt 1 }",
            "$x = 5; Write-Output $x",
            "foreach ($f in $files) { $f.Name }",
            "if (Test-Path x) { 'y' }",
            "& \"C:\\x y\\a.exe\" --v",
            "[Math]::Round(2.5)",
            "$env:PATH -split ';'",
            "ls | % { $_.Name }",
            "@{a=1} | ConvertTo-Json",
            "$h = @'\ntext\n'@",
        ] {
            assert!(looks_like_powershell(ps), "{ps}");
        }
        for sh in [
            "for i in 1 2; do echo $i; done",
            "if [ -f x ]; then echo y; fi",
            "while read -r l; do echo \"$l\"; done < f",
            "for ((i=0;i<3;i++)); do echo $i; done",
            "cat <<'EOF' > a.ps1\nGet-Item x | % { $_ }\nEOF",
            "python - <<'EOF'\nif (x):\n  y = {1: 2}\nEOF",
            "git commit -m 'Get-Item $_ fix'",
            "case $x in a) echo 1;; esac",
            "docker-compose up -d && for i in 1; do :; done",
            "f() { echo hi; }; f",
            "for i in 1; do x \"\\$o=@(\\$_)\"; done",
        ] {
            assert!(!looks_like_powershell(sh), "{sh}");
        }
    }

    #[test]
    fn only_lines_that_the_evaluator_gets_wrong_go_to_bash() {
        let needs = |cmd: &str| needs_bash(cmd, &parser::parse(cmd).expect(cmd));
        for cmd in [
            "echo $((1+2))",
            "x=5; echo ${x}",
            "echo \"${x:-a}\"",
            "cat a | sort | uniq -c",
            "grep -P 'x' a",
            "grep a\\.b c",
            "echo \"$(echo x) \\( y\"",
            "cat < /dev/stdin",
            "sed 's/a/b/' c",
            "find . -newer a",
            "wc -l $(git ls-files)",
            "x=$(sort a); echo $x",
            "(cd sub && sort a)",
            "npm start & sleep 1; curl localhost",
            "/usr/bin/find . -empty",
        ] {
            assert!(needs(cmd), "{cmd}");
        }
        for cmd in [
            "cd src && rg -n 'a${b}' | head -5",
            "git log --format=%H | head -3",
            "python -c 'print(1)' && cargo build",
            "cat a.txt > b.txt; echo \"st=$?\"",
            "echo \"$(git rev-parse HEAD)\"",
            "timeout /t 5",
            "find . -name '*.rs'",
            "echo 'costs $5' \\$1",
            "$TOOL find x | sort",
            "cd src && grep -rn \"a\\|b\" --include=*.rs . | cut -c1-120 | head -5",
            "sed -n '10,20p;30p' src/a.rs",
        ] {
            assert!(!needs(cmd), "{cmd}");
        }
    }

    #[test]
    fn double_quotes_are_rewritten_to_what_bash_reads() {
        for (line, rewritten) in [
            (r#"rg "fn \(" src"#, r#"rg "fn "'\('"" src"#),
            (r#"echo "a\\b" '\(' \("#, r#"echo "a"'\'"b" '\(' \("#),
            (r#"echo "~/x""#, r#"echo '~'"/x""#),
            (r#"grep "a\|b" c"#, r#"grep "a\|b" c"#),
        ] {
            assert_eq!(with_bash_quotes(line).as_deref(), Some(rewritten));
        }
    }

    #[test]
    fn quoted_commands_survive_bash() {
        let args = ["it's".to_string(), "$x".to_string()];
        assert_eq!(quote_command("tail", &args), r"'tail' 'it'\''s' '$x'");
    }
}
