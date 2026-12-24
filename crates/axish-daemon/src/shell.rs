use std::borrow::Cow;
use std::collections::{BTreeMap, BTreeSet};
use std::fs::{self, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use crate::gitbash;
use crate::heredoc;
use axish_builtins::{command_name, msys_to_windows, text, try_run_builtin, BuiltinOutcome};
use axish_core::config::{format_blocked_command_error, RuntimeConfig, ShellKind};
use axish_pypool::{parse_python_fastpath, PythonPool};
use axish_win32::lock::describe_file_locks;
use axish_win32::runner::{
    build_verbatim_cmd_command_line, resolve_program, run_cmd_verbatim_with_cancel,
    run_command_with_cancel, CANCELLED_EXIT_CODE,
};
use deno_task_shell::parser::{
    self, BooleanListOperator, Command, CommandInner, EnvVar, IoFile, PipeSequenceOperator,
    Pipeline, PipelineInner, RedirectFd, RedirectOp, RedirectOpInput, RedirectOpOutput, Sequence,
    SequentialList, SimpleCommand, Word, WordPart,
};

#[derive(Debug, Clone)]
pub struct ShellExecOutput {
    pub exit_code: i32,
    pub stdout: Vec<u8>,
    pub stderr: Vec<u8>,
    pub timed_out: bool,
    pub cancelled: bool,
    pub route: String,
}

/// Shared flag a caller raises to stop a running command line and kill its process trees.
pub type CancelFlag = Arc<AtomicBool>;

/// Non-zero exit code returned when a command or working directory is blocked by safety config.
pub const BLOCKED_EXIT_CODE: i32 = 126;

/// Non-zero exit code returned when an explicitly requested shell binary is not installed.
pub const SHELL_NOT_FOUND_EXIT_CODE: i32 = 127;

struct ShellEnv {
    cwd: PathBuf,
    vars: BTreeMap<String, String>,
    /// Variables set without `export`: the commands of the line do not get them.
    unexported: BTreeSet<String>,
    /// Bodies of the heredocs of the line.
    heredocs: Vec<String>,
    /// One deadline for the whole command line: `a && b && c` shares a single timeout budget.
    deadline: Instant,
    cancel: Option<CancelFlag>,
    pypool: Option<PythonPool>,
    config: RuntimeConfig,
    routes: Vec<String>,
    fallback_used: bool,
    timed_out: bool,
    cancelled: bool,
    blocked: bool,
    /// Set by `exit`: nothing else of this shell runs.
    exited: bool,
    /// What the commands inside `$(..)` wrote to stderr.
    substitution_stderr: Vec<u8>,
    /// Another command, a variable or a file receives the output, not the agent.
    captured: bool,
    /// Exit code of the last finished command, read by `$?`.
    last_exit: i32,
}

impl ShellEnv {
    fn new(cwd: &Path, mut vars: BTreeMap<String, String>, timeout: Duration) -> Self {
        // Programs that Windows starts have `Path`. Bash and its scripts say `PATH`.
        if let Some(path) = vars.remove("Path") {
            vars.entry("PATH".to_string()).or_insert(path);
        }
        // The caller's PWD can be another folder than the one of this command.
        vars.insert("PWD".to_string(), with_slashes(cwd));
        let mut unexported = BTreeSet::new();
        if !vars.contains_key("HOME") {
            if let Some(home) = vars.get("USERPROFILE") {
                vars.insert("HOME".to_string(), home.replace('\\', "/"));
                unexported.insert("HOME".to_string());
            }
        }
        Self {
            cwd: cwd.to_path_buf(),
            vars,
            unexported,
            heredocs: Vec::new(),
            deadline: Instant::now() + timeout,
            cancel: None,
            pypool: None,
            config: RuntimeConfig::default(),
            routes: Vec::new(),
            fallback_used: false,
            timed_out: false,
            cancelled: false,
            blocked: false,
            exited: false,
            substitution_stderr: Vec::new(),
            captured: false,
            last_exit: 0,
        }
    }

    fn stopped(&self) -> bool {
        self.timed_out || self.cancelled || self.blocked || self.exited
    }

    /// Runs `body` as a subshell: its `cd`, variables and `exit` stay inside.
    fn subshell<T>(&mut self, body: impl FnOnce(&mut Self) -> T) -> T {
        let state = (
            self.cwd.clone(),
            self.vars.clone(),
            self.unexported.clone(),
            self.exited,
        );
        let result = body(self);
        (self.cwd, self.vars, self.unexported, self.exited) = state;
        result
    }

    /// The environment of the commands that this shell starts.
    fn exported(&self) -> BTreeMap<String, String> {
        let mut vars = self.vars.clone();
        for name in &self.unexported {
            vars.remove(name);
        }
        vars
    }

    /// Runs `NAME=value`. Its exit code is the one of the last `$(..)` in the value.
    fn assign(&mut self, var: &EnvVar) -> i32 {
        fn runs_command(parts: &[WordPart]) -> bool {
            parts.iter().any(|part| match part {
                WordPart::Command(_) => true,
                WordPart::Quoted(inner) => runs_command(inner),
                _ => false,
            })
        }
        let value = expand_text(var.value.parts(), self);
        if self.vars.insert(var.name.clone(), value).is_none() {
            self.unexported.insert(var.name.clone());
        }
        if !runs_command(var.value.parts()) {
            self.last_exit = 0;
        }
        self.last_exit
    }

    fn cancel_flag(&self) -> Option<&AtomicBool> {
        self.cancel.as_deref()
    }

    /// Time left for the next command, or `None` (and the matching stop flag set) when the
    /// deadline has passed or the caller cancelled.
    fn budget(&mut self) -> Option<Duration> {
        if self.cancel_flag().is_some_and(|c| c.load(Ordering::SeqCst)) {
            self.cancelled = true;
            return None;
        }
        let left = self.deadline.saturating_duration_since(Instant::now());
        if left.is_zero() {
            self.timed_out = true;
            return None;
        }
        Some(left)
    }

    fn stop_code(&self) -> i32 {
        if self.cancelled {
            CANCELLED_EXIT_CODE
        } else {
            124
        }
    }
}

fn with_slashes(path: &Path) -> String {
    path.to_string_lossy().replace('\\', "/")
}

fn parse_line(command: &str) -> Result<SequentialList, impl std::fmt::Display> {
    parser::parse(&gitbash::with_bash_quotes(command).unwrap_or(command.into()))
}

pub(crate) fn check_shell_guardrails(
    config: &RuntimeConfig,
    command: &str,
    shell: ShellKind,
) -> Result<(), String> {
    let matched = match shell {
        ShellKind::Auto | ShellKind::Bash => config.find_blocked_in_command_line(command),
        ShellKind::Pwsh | ShellKind::PowerShell | ShellKind::Cmd => {
            config.find_blocked_in_raw_command_line(command)
        }
    };
    if let Some(matched) = matched {
        return Err(format_blocked_command_error(&matched));
    }
    if !config.allowed_directories.is_empty() && shell != ShellKind::Auto {
        return Err(
            "[AXI: blocked_directory] explicit shells cannot enforce allowed_directories\n"
                .to_string(),
        );
    }
    Ok(())
}

#[allow(clippy::too_many_arguments)]
pub fn eval_posix_command(
    command: &str,
    cwd: &Path,
    vars: BTreeMap<String, String>,
    timeout: Duration,
    pypool: Option<&PythonPool>,
    cancel: Option<CancelFlag>,
    config: &RuntimeConfig,
    shell: ShellKind,
) -> ShellExecOutput {
    if let Err(msg) = config.check_allowed_directory(cwd) {
        return blocked_shell_output(msg);
    }
    if let Err(msg) = check_shell_guardrails(config, command, shell) {
        return blocked_shell_output(msg);
    }

    match shell {
        ShellKind::Auto => {}
        ShellKind::Bash => {
            let Some(root) = gitbash::git_root() else {
                return shell_not_found_output("Git Bash (usr\\bin\\bash.exe) not found");
            };
            return run_git_bash(&root, command, cwd, &vars, timeout, cancel.as_deref());
        }
        ShellKind::Pwsh => {
            let Some(exe) = resolve_program("pwsh", None, Some(&vars)) else {
                return shell_not_found_output("pwsh not found on PATH");
            };
            return run_explicit_powershell(
                &exe,
                "pwsh",
                command,
                cwd,
                &vars,
                timeout,
                cancel.as_deref(),
            );
        }
        ShellKind::PowerShell => {
            let Some(exe) = resolve_program("powershell", None, Some(&vars)) else {
                return shell_not_found_output("powershell not found on PATH");
            };
            return run_explicit_powershell(
                &exe,
                "powershell",
                command,
                cwd,
                &vars,
                timeout,
                cancel.as_deref(),
            );
        }
        ShellKind::Cmd => {
            let Some(exe) = resolve_program("cmd", None, Some(&vars)) else {
                return shell_not_found_output("cmd.exe not found on PATH");
            };
            return run_cmd_explicit(&exe, command, cwd, &vars, timeout, cancel.as_deref());
        }
    }

    // `cd` leaves the allowed directories unchecked inside bash, so a restricted daemon delegates
    // only what it cannot evaluate at all.
    let restricted = !config.allowed_directories.is_empty();
    let (line, heredocs) = match heredoc::extract(command) {
        Some(found) => (found.line.into(), found.bodies),
        None => (Cow::Borrowed(command), Vec::new()),
    };
    let parsed = parse_line(&line);
    let bash = match &parsed {
        Ok(list) => {
            !restricted
                && !invokes_unresolved_cmdlet(list, cwd, &vars)
                && gitbash::needs_bash(&line, list)
        }
        Err(_) => !gitbash::looks_like_powershell(command),
    };
    if let Some(root) = bash.then(gitbash::git_root).flatten() {
        return run_git_bash(&root, command, cwd, &vars, timeout, cancel.as_deref());
    }

    let list = match parsed {
        Ok(ast) => ast,
        Err(err) => {
            // PowerShell syntax (script blocks, `$x = ..`), or no Git Bash: delegate to real pwsh.
            let parse_error = format!("[AXI: parse_error] {err}\n");
            return run_pwsh_fallback(
                command,
                cwd,
                &vars,
                timeout,
                cancel.as_deref(),
                Some(parse_error),
                config,
            );
        }
    };
    if invokes_unresolved_cmdlet(&list, cwd, &vars) {
        return run_pwsh_fallback(
            command,
            cwd,
            &vars,
            timeout,
            cancel.as_deref(),
            None,
            config,
        );
    }

    let mut ctx = ShellEnv {
        heredocs,
        cancel,
        pypool: pypool.cloned(),
        config: config.clone(),
        ..ShellEnv::new(cwd, vars, timeout)
    };

    let (code, stdout, stderr) = eval_list(&list, &mut ctx, None);
    let route = summarize_route(&ctx.routes);
    ShellExecOutput {
        exit_code: code,
        stdout,
        stderr,
        timed_out: ctx.timed_out,
        cancelled: ctx.cancelled,
        route,
    }
}

fn blocked_shell_output(stderr: String) -> ShellExecOutput {
    ShellExecOutput {
        exit_code: BLOCKED_EXIT_CODE,
        stdout: Vec::new(),
        stderr: stderr.into_bytes(),
        timed_out: false,
        cancelled: false,
        route: "blocked".to_string(),
    }
}

fn shell_not_found_output(detail: &str) -> ShellExecOutput {
    ShellExecOutput {
        exit_code: SHELL_NOT_FOUND_EXIT_CODE,
        stdout: Vec::new(),
        stderr: format!("[AXI: shell_not_found] {detail}\n").into_bytes(),
        timed_out: false,
        cancelled: false,
        route: "shell-not-found".to_string(),
    }
}

/// Runs a whole line in an explicitly selected PowerShell (`pwsh` or `powershell`) binary.
fn run_explicit_powershell(
    exe: &Path,
    route: &str,
    command: &str,
    cwd: &Path,
    vars: &BTreeMap<String, String>,
    timeout: Duration,
    cancel: Option<&AtomicBool>,
) -> ShellExecOutput {
    let script = pwsh_script(command);
    let args: Vec<String> = [
        "-NoLogo",
        "-NoProfile",
        "-NonInteractive",
        "-Command",
        &script,
    ]
    .into_iter()
    .map(str::to_string)
    .collect();
    let program = exe.to_string_lossy();
    match run_command_with_cancel(
        &program,
        &args,
        Some(cwd),
        Some(vars),
        None,
        timeout,
        cancel,
    ) {
        Ok(res) => ShellExecOutput {
            exit_code: res.exit_code,
            stdout: res.stdout,
            stderr: res.stderr,
            timed_out: res.timed_out,
            cancelled: res.cancelled,
            route: route.to_string(),
        },
        Err(e) => ShellExecOutput {
            exit_code: SHELL_NOT_FOUND_EXIT_CODE,
            stdout: Vec::new(),
            stderr: format!("[AXI: spawn_error] {program}: {e}\n").into_bytes(),
            timed_out: false,
            cancelled: false,
            route: "spawn-error".to_string(),
        },
    }
}

/// Runs a whole line verbatim in `cmd.exe /D /S /C "<command>"`.
fn run_cmd_explicit(
    exe: &Path,
    command: &str,
    cwd: &Path,
    vars: &BTreeMap<String, String>,
    timeout: Duration,
    cancel: Option<&AtomicBool>,
) -> ShellExecOutput {
    match run_cmd_verbatim_with_cancel(exe, command, Some(cwd), Some(vars), timeout, cancel) {
        Ok(res) => ShellExecOutput {
            exit_code: res.exit_code,
            stdout: res.stdout,
            stderr: res.stderr,
            timed_out: res.timed_out,
            cancelled: res.cancelled,
            route: "cmd".to_string(),
        },
        Err(e) => ShellExecOutput {
            exit_code: SHELL_NOT_FOUND_EXIT_CODE,
            stdout: Vec::new(),
            stderr: format!("[AXI: spawn_error] {}: {e}\n", exe.display()).into_bytes(),
            timed_out: false,
            cancelled: false,
            route: "spawn-error".to_string(),
        },
    }
}

/// Runs a whole line in Git Bash. The caller has already applied the safety checks.
fn run_git_bash(
    root: &Path,
    command: &str,
    cwd: &Path,
    vars: &BTreeMap<String, String>,
    timeout: Duration,
    cancel: Option<&AtomicBool>,
) -> ShellExecOutput {
    let call = gitbash::bash_call(root, command, vars);
    let run = run_command_with_cancel(
        &call.program,
        &call.args,
        Some(cwd),
        Some(&call.env),
        call.stdin.as_deref(),
        timeout,
        cancel,
    );
    match run {
        Ok(res) => ShellExecOutput {
            exit_code: res.exit_code,
            stdout: res.stdout,
            stderr: res.stderr,
            timed_out: res.timed_out,
            cancelled: res.cancelled,
            route: "git-bash".to_string(),
        },
        Err(e) => ShellExecOutput {
            exit_code: 127,
            stdout: Vec::new(),
            stderr: format!("[AXI: spawn_error] {}: {e}\n", call.program).into_bytes(),
            timed_out: false,
            cancelled: false,
            route: "spawn-error".to_string(),
        },
    }
}

/// `command` for `pwsh -Command`. Redirected pwsh writes in the OEM code page, which breaks accents, unless told UTF-8.
pub fn pwsh_script(command: &str) -> String {
    format!("[Console]::OutputEncoding=[Text.Encoding]::UTF8; {command}")
}

fn run_pwsh_fallback(
    command: &str,
    cwd: &Path,
    vars: &BTreeMap<String, String>,
    timeout: Duration,
    cancel: Option<&AtomicBool>,
    parse_error: Option<String>,
    config: &RuntimeConfig,
) -> ShellExecOutput {
    if let Err(msg) = config.check_allowed_directory(cwd) {
        return blocked_shell_output(msg);
    }
    if let Some(matched) = config.find_blocked_in_raw_command_line(command) {
        return blocked_shell_output(format_blocked_command_error(&matched));
    }

    let not_run = |stderr: String| ShellExecOutput {
        exit_code: 2,
        stdout: Vec::new(),
        stderr: stderr.into_bytes(),
        timed_out: false,
        cancelled: false,
        route: "parse-error".to_string(),
    };
    let Some(program) = ["pwsh", "powershell"]
        .into_iter()
        .find(|p| resolve_program(p, None, Some(vars)).is_some())
    else {
        return not_run(parse_error.unwrap_or_else(|| "[AXI: pwsh not found]\n".into()));
    };

    // Agents write bash redirections (`2>/dev/null`) out of habit; pwsh spells the sink `$null`.
    let script = pwsh_script(&command.replace("/dev/null", "$null"));
    let args: Vec<String> = [
        "-NoLogo",
        "-NoProfile",
        "-NonInteractive",
        "-Command",
        &script,
    ]
    .into_iter()
    .map(str::to_string)
    .collect();
    match run_command_with_cancel(program, &args, Some(cwd), Some(vars), None, timeout, cancel) {
        Ok(res) => {
            let mut stderr = res.stderr;
            if res.exit_code != 0 {
                if let Some(e) = parse_error {
                    stderr.extend_from_slice(b"[AXI: not POSIX-lite, ran via pwsh] ");
                    stderr.extend_from_slice(e.as_bytes());
                }
            }
            ShellExecOutput {
                exit_code: res.exit_code,
                stdout: res.stdout,
                stderr,
                timed_out: res.timed_out,
                cancelled: res.cancelled,
                route: "fallback".to_string(),
            }
        }
        Err(e) => not_run(format!("[AXI: spawn_error] {program}: {e}\n")),
    }
}

/// True when a command word is PowerShell-only (`Verb-Noun` cmdlet, `foreach`, `$x = ...`,
/// `[Type]::Member`) and not an axish builtin or PATH executable, so POSIX-lite cannot run it.
fn invokes_unresolved_cmdlet(
    list: &SequentialList,
    cwd: &Path,
    vars: &BTreeMap<String, String>,
) -> bool {
    let is_program = |name: &str| resolve_program(name, Some(cwd), Some(vars)).is_some();
    type IsProgram<'a> = &'a dyn Fn(&str) -> bool;
    fn in_list(list: &SequentialList, known: IsProgram) -> bool {
        list.items.iter().any(|i| in_seq(&i.sequence, known))
    }
    fn in_seq(seq: &Sequence, known: IsProgram) -> bool {
        match seq {
            Sequence::ShellVar(_) => false,
            Sequence::Pipeline(p) => in_pipeline(&p.inner, known),
            Sequence::BooleanList(b) => in_seq(&b.current, known) || in_seq(&b.next, known),
        }
    }
    fn in_pipeline(inner: &PipelineInner, known: IsProgram) -> bool {
        match inner {
            PipelineInner::Command(c) => in_cmd(c, known),
            PipelineInner::PipeSequence(s) => {
                in_cmd(&s.current, known) || in_pipeline(&s.next, known)
            }
        }
    }
    fn in_cmd(cmd: &Command, known: IsProgram) -> bool {
        match &cmd.inner {
            CommandInner::Subshell(list) => in_list(list, known),
            CommandInner::Simple(simple) => {
                let second_is_assign = simple.args.get(1).is_some_and(
                    |w| matches!(w.parts().as_slice(), [WordPart::Text(t)] if t == "="),
                );
                match simple.args.first().map(|w| w.parts().as_slice()) {
                    // `$x = ...` is a PowerShell assignment, not a command.
                    Some([WordPart::Variable(_), ..]) => second_is_assign,
                    Some([WordPart::Text(name)]) => is_pwsh_word(name) && !known(name),
                    Some([WordPart::Text(name), ..]) => name.starts_with('['),
                    _ => false,
                }
            }
        }
    }
    in_list(list, &is_program)
}

fn is_pwsh_word(name: &str) -> bool {
    const KEYWORDS: &[&str] = &["foreach", "function", "param", "try", "switch", "filter"];
    // `[Type]::Member`, but not the bash tests `[` and `[[`.
    if name.starts_with('[') && !name.trim_start_matches('[').is_empty()
        || KEYWORDS.iter().any(|k| name.eq_ignore_ascii_case(k))
    {
        return true;
    }
    name.split_once('-').is_some_and(|(verb, noun)| {
        !verb.is_empty()
            && !noun.is_empty()
            && verb.chars().all(|c| c.is_ascii_alphabetic())
            && noun.chars().all(|c| c.is_ascii_alphanumeric())
    })
}

fn summarize_route(routes: &[String]) -> String {
    if routes.is_empty() {
        return "builtin".to_string();
    }
    if routes.len() == 1 {
        return routes[0].clone();
    }
    if routes.iter().all(|r| r != "external" && r != "fallback") {
        return "pipeline-inproc".to_string();
    }
    routes.join("+")
}

fn eval_list(
    list: &SequentialList,
    ctx: &mut ShellEnv,
    stdin: Option<&[u8]>,
) -> (i32, Vec<u8>, Vec<u8>) {
    let mut last_code = 0;
    let mut out_all = Vec::new();
    let mut err_all = Vec::new();

    for item in &list.items {
        let (code, out, err) = eval_sequence(&item.sequence, ctx, stdin);
        last_code = code;
        out_all.extend_from_slice(&out);
        err_all.extend_from_slice(&err);
        if ctx.stopped() {
            break;
        }
    }

    (last_code, out_all, err_all)
}

fn eval_sequence(
    seq: &Sequence,
    ctx: &mut ShellEnv,
    stdin: Option<&[u8]>,
) -> (i32, Vec<u8>, Vec<u8>) {
    match seq {
        Sequence::ShellVar(var) => {
            let code = ctx.assign(var);
            (
                code,
                Vec::new(),
                std::mem::take(&mut ctx.substitution_stderr),
            )
        }
        Sequence::Pipeline(p) => eval_pipeline(p, ctx, stdin),
        Sequence::BooleanList(b) => {
            // The tree leans to the right (`a && (b || c)`), but bash reads from left to right:
            // each operator looks at the exit code of the last command that ran.
            let (mut code, mut out, mut err) = eval_sequence(&b.current, ctx, stdin);
            let mut list = b;
            while !ctx.stopped() {
                let (step, rest) = match &list.next {
                    Sequence::BooleanList(next) => (&next.current, Some(next)),
                    last => (last, None),
                };
                let runs = match list.op {
                    BooleanListOperator::And => code == 0,
                    BooleanListOperator::Or => code != 0,
                };
                if runs {
                    let (step_code, step_out, step_err) = eval_sequence(step, ctx, stdin);
                    code = step_code;
                    out.extend_from_slice(&step_out);
                    err.extend_from_slice(&step_err);
                }
                let Some(next) = rest else { break };
                list = next;
            }
            (code, out, err)
        }
    }
}

fn eval_pipeline(
    pipeline: &Pipeline,
    ctx: &mut ShellEnv,
    stdin: Option<&[u8]>,
) -> (i32, Vec<u8>, Vec<u8>) {
    let stages = flatten_pipeline(&pipeline.inner);
    let mut cur_stdin: Vec<u8> = stdin.unwrap_or(&[]).to_vec();
    let mut all_stderr = Vec::new();
    let mut last_code = 0;

    for (idx, (cmd, pipe_op)) in stages.iter().enumerate() {
        let is_last = idx + 1 == stages.len();
        let stage_in = if idx == 0 && stdin.is_none() {
            None
        } else {
            Some(cur_stdin.as_slice())
        };
        let outer = ctx.captured;
        ctx.captured |= !is_last || writes_to_file(cmd);
        let (code, out, err) = if stages.len() == 1 {
            eval_command(cmd, ctx, stage_in)
        } else {
            ctx.subshell(|sub| eval_command(cmd, sub, stage_in))
        };
        ctx.captured = outer;
        last_code = code;

        if !is_last {
            match pipe_op {
                Some(PipeSequenceOperator::StdoutStderr) => {
                    cur_stdin = out;
                    cur_stdin.extend_from_slice(&err);
                }
                _ => {
                    cur_stdin = out;
                    all_stderr.extend_from_slice(&err);
                }
            }
        } else {
            cur_stdin = out;
            all_stderr.extend_from_slice(&err);
        }

        if ctx.stopped() {
            break;
        }
    }

    if pipeline.negated {
        last_code = if last_code == 0 { 1 } else { 0 };
    }
    ctx.last_exit = last_code;
    (last_code, cur_stdin, all_stderr)
}

fn writes_to_file(cmd: &Command) -> bool {
    cmd.redirect.as_ref().is_some_and(|r| {
        matches!(r.op, RedirectOp::Output(_)) && !matches!(r.maybe_fd, Some(RedirectFd::Fd(2)))
    })
}

fn flatten_pipeline(inner: &PipelineInner) -> Vec<(&Command, Option<PipeSequenceOperator>)> {
    let mut stages = Vec::new();
    let mut cursor = inner;
    loop {
        match cursor {
            PipelineInner::Command(cmd) => {
                stages.push((cmd, None));
                break;
            }
            PipelineInner::PipeSequence(seq) => {
                stages.push((&seq.current, Some(seq.op)));
                cursor = &seq.next;
            }
        }
    }
    stages
}

fn eval_command(
    cmd: &Command,
    ctx: &mut ShellEnv,
    stdin: Option<&[u8]>,
) -> (i32, Vec<u8>, Vec<u8>) {
    let mut effective_stdin = stdin.map(|s| s.to_vec());
    if let Some(ref redir) = cmd.redirect {
        if let RedirectOp::Input(RedirectOpInput::Redirect) = redir.op {
            if let IoFile::Word(ref w) = redir.io_file {
                let raw_path = expand_text(w.parts(), ctx);
                let path = resolve_shell_path(&ctx.cwd, &raw_path);
                match fs::read(&path) {
                    Ok(bytes) => effective_stdin = Some(bytes),
                    Err(e) => {
                        return (
                            1,
                            Vec::new(),
                            format!("axish: {}: {e}\n", path.display()).into_bytes(),
                        );
                    }
                }
            }
        }
    }

    let (code, mut stdout, mut stderr) = match &cmd.inner {
        CommandInner::Simple(simple) => {
            eval_simple_command(simple, ctx, effective_stdin.as_deref())
        }
        CommandInner::Subshell(list) => {
            ctx.subshell(|sub| eval_list(list, sub, effective_stdin.as_deref()))
        }
    };

    if let Some(ref redir) = cmd.redirect {
        if let RedirectOp::Output(ref out_op) = redir.op {
            let append = matches!(out_op, RedirectOpOutput::Append);
            match (&redir.maybe_fd, &redir.io_file) {
                (Some(RedirectFd::Fd(2)), IoFile::Fd(1)) => {
                    stdout.extend_from_slice(&stderr);
                    stderr.clear();
                }
                (Some(RedirectFd::Fd(1)) | None, IoFile::Fd(2)) => {
                    stderr.extend_from_slice(&stdout);
                    stdout.clear();
                }
                (fd, IoFile::Word(ref w)) => {
                    let raw_path = expand_text(w.parts(), ctx);
                    let path = resolve_shell_path(&ctx.cwd, &raw_path);
                    let data = match fd {
                        Some(RedirectFd::Fd(2)) => std::mem::take(&mut stderr),
                        Some(RedirectFd::StdoutStderr) => {
                            let mut both = std::mem::take(&mut stdout);
                            both.extend_from_slice(&std::mem::take(&mut stderr));
                            both
                        }
                        _ => std::mem::take(&mut stdout),
                    };
                    if let Err(e) = write_redirect_file(&path, &data, append) {
                        let hint = if e.raw_os_error() == Some(32) {
                            describe_file_locks(&path)
                                .map(|l| format!(" [locked by: {l}]"))
                                .unwrap_or_default()
                        } else {
                            String::new()
                        };
                        stderr.extend_from_slice(
                            format!("axish: {}: {e}{hint}\n", path.display()).as_bytes(),
                        );
                        return (1, stdout, stderr);
                    }
                }
                _ => {}
            }
        }
    }
    // Bash expands the words before it redirects the command.
    if !ctx.substitution_stderr.is_empty() {
        let mut all = std::mem::take(&mut ctx.substitution_stderr);
        all.extend_from_slice(&stderr);
        stderr = all;
    }

    ctx.last_exit = code;
    (code, stdout, stderr)
}

fn write_redirect_file(path: &Path, data: &[u8], append: bool) -> std::io::Result<()> {
    let mut opts = OpenOptions::new();
    opts.create(true).write(true);
    if append {
        opts.append(true);
    } else {
        opts.truncate(true);
    }
    let mut file = opts.open(path)?;
    file.write_all(data)
}

fn eval_simple_command(
    simple: &SimpleCommand,
    ctx: &mut ShellEnv,
    stdin: Option<&[u8]>,
) -> (i32, Vec<u8>, Vec<u8>) {
    if ctx.budget().is_none() {
        return (ctx.stop_code(), Vec::new(), Vec::new());
    }
    if simple.args.is_empty() {
        let mut code = 0;
        for var in &simple.env_vars {
            code = ctx.assign(var);
        }
        return (code, Vec::new(), Vec::new());
    }
    let mut env = ctx.exported();
    for var in &simple.env_vars {
        let value = expand_text(var.value.parts(), ctx);
        env.insert(var.name.clone(), value);
    }
    let words = expand_args(simple, ctx);
    run_words(&words, &env, ctx, stdin)
}

/// The words of a command after the expansion of variables, globs and Unix paths.
fn expand_args(simple: &SimpleCommand, ctx: &mut ShellEnv) -> Vec<String> {
    let mut words: Vec<String> = Vec::new();
    for w in &simple.args {
        // `timeout 5 ssh host cat /tmp/x`: the rules of `ssh` apply.
        let tool = match words.first().map(String::as_str) {
            Some("timeout") => words.get(2).or(words.first()),
            _ => words.first(),
        }
        .cloned()
        .unwrap_or_default();
        let as_typed = takes_paths_as_typed(&tool);
        for field in expand_fields(w, ctx) {
            let word = field.text;
            let switch = gitbash::windows_switch(&tool, &word);
            let path = msys_to_windows(&word);
            if let Some(switch) = switch {
                words.push(switch);
            } else if field.globs {
                // `/c/a/*.rs` expands as `C:/a/*.rs`; show the matches as typed.
                let folder = word
                    .find(GLOB_CHARS)
                    .and_then(|at| word[..at].rfind('/'))
                    .map_or(0, |slash| slash + 1);
                let (typed, name) = word.split_at(folder);
                let full = path.strip_suffix(name).unwrap_or_default();
                words.extend(expand_glob(&ctx.cwd, &path).into_iter().map(|found| {
                    match found.strip_prefix(full) {
                        Some(rest) if as_typed => format!("{typed}{rest}"),
                        _ => found,
                    }
                }));
            } else {
                words.push(if as_typed { word } else { path });
            }
        }
    }
    words
}

fn run_words(
    words: &[String],
    env: &BTreeMap<String, String>,
    ctx: &mut ShellEnv,
    stdin: Option<&[u8]>,
) -> (i32, Vec<u8>, Vec<u8>) {
    let Some((cmd, args)) = words.split_first() else {
        return (0, Vec::new(), Vec::new());
    };
    if let Some(matched) = ctx.config.find_blocked_in_invocation(cmd, args) {
        ctx.blocked = true;
        ctx.routes.push("blocked".to_string());
        return (
            BLOCKED_EXIT_CODE,
            Vec::new(),
            format_blocked_command_error(&matched).into_bytes(),
        );
    }

    let name = command_name(cmd);
    // The `/` after a folder name helps an agent, but breaks `ls | grep 'name$'`.
    let plain_ls: Vec<String> = if name == "ls" && ctx.captured {
        std::iter::once("-1".to_string())
            .chain(args.iter().cloned())
            .collect()
    } else {
        Vec::new()
    };

    // Shell state builtins
    match name.as_str() {
        ":" => (0, Vec::new(), Vec::new()),
        heredoc::HEREDOC => {
            let number = args.first().and_then(|n| n.parse::<usize>().ok());
            let body = number.and_then(|n| ctx.heredocs.get(n)).cloned();
            (0, body.unwrap_or_default().into_bytes(), Vec::new())
        }
        "cd" => {
            ctx.routes.push("builtin".to_string());
            let fail = |why: String| (1, Vec::new(), format!("cd: {why}\n").into_bytes());
            let back = args.first().is_some_and(|dir| dir == "-");
            let target = match args {
                [] => ctx.vars.get("USERPROFILE").or_else(|| ctx.vars.get("HOME")),
                [_] if back => ctx.vars.get("OLDPWD"),
                [dir] => Some(dir),
                _ => return fail("too many arguments".to_string()),
            };
            let Some(dir) = target.map(|dir| resolve_shell_path(&ctx.cwd, dir)) else {
                return fail(
                    if back {
                        "OLDPWD not set"
                    } else {
                        "HOME not set"
                    }
                    .to_string(),
                );
            };
            match fs::canonicalize(&dir) {
                Ok(canon) if canon.is_dir() => {
                    let clean = strip_verbatim(canon);
                    if let Err(msg) = ctx.config.check_allowed_directory(&clean) {
                        ctx.blocked = true;
                        ctx.routes.push("blocked".to_string());
                        return (BLOCKED_EXIT_CODE, Vec::new(), msg.into_bytes());
                    }
                    let old = with_slashes(&ctx.cwd);
                    ctx.vars.insert("OLDPWD".to_string(), old);
                    ctx.vars.insert("PWD".to_string(), with_slashes(&clean));
                    let shown = if back {
                        format!("{}\n", clean.display()).into_bytes()
                    } else {
                        Vec::new()
                    };
                    ctx.cwd = clean;
                    (0, shown, Vec::new())
                }
                Ok(_) => fail(format!("{}: Not a directory", dir.display())),
                Err(e) => fail(format!("{}: {e}", dir.display())),
            }
        }
        "export" => {
            ctx.routes.push("builtin".to_string());
            for a in args {
                let (name, value) = match a.split_once('=') {
                    Some((name, value)) => (name, Some(value)),
                    None => (a.as_str(), None),
                };
                if let Some(value) = value {
                    ctx.vars.insert(name.to_string(), value.to_string());
                }
                ctx.unexported.remove(name);
            }
            (0, Vec::new(), Vec::new())
        }
        "unset" => {
            ctx.routes.push("builtin".to_string());
            for a in args {
                ctx.vars.remove(a);
                ctx.unexported.remove(a);
            }
            (0, Vec::new(), Vec::new())
        }
        "exit" => {
            ctx.routes.push("builtin".to_string());
            ctx.exited = true;
            let code = args.first().map_or(ctx.last_exit, |code| {
                code.parse::<i32>().map_or(2, |code| code & 0xff)
            });
            (code, Vec::new(), Vec::new())
        }
        "sleep" if gitbash::sleep_time(args).is_some() => {
            ctx.routes.push("builtin".to_string());
            let end = Instant::now() + gitbash::sleep_time(args).unwrap_or_default();
            loop {
                let left = end.saturating_duration_since(Instant::now());
                if left.is_zero() {
                    return (0, Vec::new(), Vec::new());
                }
                let Some(budget) = ctx.budget() else {
                    return (ctx.stop_code(), Vec::new(), Vec::new());
                };
                std::thread::sleep(left.min(budget).min(Duration::from_millis(50)));
            }
        }
        "timeout" if gitbash::timeout_call(args).is_some() => {
            let Some((limit, command)) = gitbash::timeout_call(args) else {
                unreachable!("checked by the guard");
            };
            let outer = ctx.deadline;
            ctx.deadline = outer.min(Instant::now() + limit);
            let (code, out, err) = run_words(command, env, ctx, stdin);
            let own_limit = ctx.deadline < outer;
            ctx.deadline = outer;
            if ctx.timed_out && own_limit {
                ctx.timed_out = false;
                return (124, out, err);
            }
            (code, out, err)
        }
        _ if is_python(&name) => {
            // Windows Python has no `python3.exe`.
            let known = |name: &str| resolve_program(name, Some(&ctx.cwd), Some(env)).is_some();
            let python = if name == "python3" && !known(cmd) {
                "python"
            } else {
                cmd
            };
            if let Some(pool) = ctx.pypool.clone() {
                if let Some(job_spec) = parse_python_fastpath(python, args, stdin.is_some()) {
                    let Some(budget) = ctx.budget() else {
                        return (ctx.stop_code(), Vec::new(), Vec::new());
                    };
                    if let Some(res) =
                        pool.try_execute(&job_spec, &ctx.cwd, env, stdin, budget, ctx.cancel_flag())
                    {
                        ctx.routes.push("python-warm".to_string());
                        ctx.timed_out |= res.timed_out;
                        ctx.cancelled |= res.cancelled;
                        return (res.exit_code, res.stdout, res.stderr);
                    }
                }
            }
            ctx.fallback_used = true;
            run_external_with_job(python, args, env, stdin, ctx)
        }
        _ if is_text_tool(cmd) => {
            let cancel = ctx.cancel.clone();
            let deadline = ctx.deadline;
            let stop = move || {
                Instant::now() >= deadline
                    || cancel.as_ref().is_some_and(|c| c.load(Ordering::SeqCst))
            };
            match text::run(cmd, args, &ctx.cwd, stdin.unwrap_or(&[]), &stop) {
                BuiltinOutcome::Handled {
                    exit_code,
                    stdout,
                    stderr,
                    route,
                } => {
                    ctx.routes.push(route.to_string());
                    if ctx.budget().is_none() {
                        return (ctx.stop_code(), stdout, stderr);
                    }
                    (exit_code, stdout, stderr)
                }
                BuiltinOutcome::Fallback => run_external_with_job(cmd, args, env, stdin, ctx),
            }
        }
        _ => match try_run_builtin(
            cmd,
            if plain_ls.is_empty() { args } else { &plain_ls },
            &ctx.cwd,
            env,
            stdin,
        ) {
            BuiltinOutcome::Handled {
                exit_code,
                stdout,
                stderr,
                route,
            } => {
                ctx.routes.push(route.to_string());
                (exit_code, stdout, stderr)
            }
            BuiltinOutcome::Fallback => {
                if name == "rg" {
                    ctx.fallback_used = true;
                }
                run_external_with_job(cmd, args, env, stdin, ctx)
            }
        },
    }
}

fn run_external_with_job(
    cmd: &str,
    args: &[String],
    env: &BTreeMap<String, String>,
    stdin: Option<&[u8]>,
    ctx: &mut ShellEnv,
) -> (i32, Vec<u8>, Vec<u8>) {
    let Some(budget) = ctx.budget() else {
        return (ctx.stop_code(), Vec::new(), Vec::new());
    };
    // A GNU tool, a builtin with a flag that only the real tool knows, or something that Windows
    // cannot start: a script, or a program that only Git has.
    let git_tool = (gitbash::is_git_tool(cmd, args) || !is_windows_program(cmd, &ctx.cwd, env))
        .then(gitbash::git_root)
        .flatten()
        .map(|root| gitbash::bash_call(&root, &gitbash::quote_command(cmd, args), env));
    let (program, args, env) = match &git_tool {
        Some(call) => (call.program.clone(), call.args.as_slice(), &call.env),
        None => (normalize_program_path(cmd), args, env),
    };
    match run_command_with_cancel(
        &program,
        args,
        Some(&ctx.cwd),
        Some(env),
        stdin,
        budget,
        ctx.cancel_flag(),
    ) {
        Ok(res) => {
            ctx.routes.push(if ctx.fallback_used {
                "fallback".to_string()
            } else {
                "external".to_string()
            });
            ctx.timed_out |= res.timed_out;
            ctx.cancelled |= res.cancelled;
            (res.exit_code, res.stdout, res.stderr)
        }
        Err(e) => {
            ctx.routes.push("spawn-error".to_string());
            (
                127,
                Vec::new(),
                format!("[AXI: spawn_error] {program}: {e}\n").into_bytes(),
            )
        }
    }
}

fn is_python(name: &str) -> bool {
    matches!(name.rsplit(['/', '\\']).next(), Some("python" | "python3"))
}

/// True when Windows itself can start what this command names.
fn is_windows_program(cmd: &str, cwd: &Path, env: &BTreeMap<String, String>) -> bool {
    resolve_program(cmd, Some(cwd), Some(env)).is_some_and(|file| {
        file.extension().is_some_and(|ext| {
            ["exe", "cmd", "bat", "com"]
                .iter()
                .any(|known| ext.eq_ignore_ascii_case(known))
        })
    })
}

fn normalize_program_path(cmd: &str) -> String {
    if cmd.contains('/') {
        cmd.replace('/', "\\")
    } else {
        cmd.to_string()
    }
}

/// Commands whose arguments keep their Unix form. The builtins resolve and print paths as they were
/// typed, and `/c/x` can be a pattern. The last group runs commands on another system.
fn takes_paths_as_typed(cmd: &str) -> bool {
    const COREUTILS: &[&str] = &[
        "cat", "cp", "echo", "env", "head", "ls", "mkdir", "mv", "rm", "stat", "tail", "touch",
        "wc", "which",
    ];
    const REMOTE: &[&str] = &["docker", "kubectl", "podman", "ssh", "wsl"];
    is_text_tool(cmd) || COREUTILS.contains(&cmd) || REMOTE.contains(&cmd)
}

fn is_text_tool(cmd: &str) -> bool {
    matches!(cmd, "grep" | "egrep" | "fgrep" | "sed" | "cut")
}

const GLOB_CHARS: [char; 3] = ['*', '?', '['];

/// Expands a glob like bash: sorted matches, paths relative to `cwd` when the pattern is,
/// hidden files only when the pattern names the dot, and the literal word when nothing matches.
fn expand_glob(cwd: &Path, pattern: &str) -> Vec<String> {
    let absolute = Path::new(pattern).is_absolute();
    let full = if absolute {
        pattern.to_string()
    } else {
        format!(
            "{}/{}",
            glob::Pattern::escape(&cwd.to_string_lossy()),
            pattern.trim_start_matches("./")
        )
    };
    let options = glob::MatchOptions {
        case_sensitive: true,
        require_literal_separator: true,
        require_literal_leading_dot: true,
    };
    let Ok(paths) = glob::glob_with(&full, options) else {
        return vec![pattern.to_string()];
    };
    let prefix = if pattern.starts_with("./") { "./" } else { "" };
    let mut matches: Vec<String> = paths
        .filter_map(Result::ok)
        .map(|p| {
            let shown = if absolute {
                p
            } else {
                p.strip_prefix(cwd).map(Path::to_path_buf).unwrap_or(p)
            };
            format!("{prefix}{}", shown.to_string_lossy().replace('\\', "/"))
        })
        .collect();
    if matches.is_empty() {
        return vec![pattern.to_string()];
    }
    matches.sort();
    matches
}

/// `fs::canonicalize` returns verbatim paths (`\\?\C:\x`); keep the plain form for `pwd`.
fn strip_verbatim(path: PathBuf) -> PathBuf {
    match path.to_str().and_then(|s| s.strip_prefix(r"\\?\")) {
        Some(rest) if !rest.starts_with("UNC\\") => PathBuf::from(rest),
        _ => path,
    }
}

fn resolve_shell_path(cwd: &Path, raw: &str) -> PathBuf {
    let win = msys_to_windows(raw).replace('/', "\\");
    let p = Path::new(&win);
    if p.is_absolute() {
        p.to_path_buf()
    } else {
        cwd.join(p)
    }
}

/// The text of a word where bash splits nothing: a value, a file name, a quoted string.
fn expand_text(parts: &[WordPart], ctx: &mut ShellEnv) -> String {
    parts.iter().map(|part| expand_part(part, ctx)).collect()
}

fn expand_part(part: &WordPart, ctx: &mut ShellEnv) -> String {
    match part {
        WordPart::Text(text) => text.clone(),
        WordPart::Variable(name) if name == "?" => ctx.last_exit.to_string(),
        WordPart::Variable(name) => ctx.vars.get(name).cloned().unwrap_or_default(),
        WordPart::Tilde => {
            let home = ctx.vars.get("USERPROFILE").or_else(|| ctx.vars.get("HOME"));
            home.cloned().unwrap_or_else(|| "~".to_string())
        }
        WordPart::Quoted(inner) => expand_text(inner, ctx),
        WordPart::Command(list) => {
            let outer = std::mem::replace(&mut ctx.captured, true);
            let (code, out, err) = ctx.subshell(|sub| eval_list(list, sub, None));
            ctx.captured = outer;
            ctx.last_exit = code;
            ctx.substitution_stderr.extend_from_slice(&err);
            String::from_utf8_lossy(&out)
                .trim_end_matches(['\r', '\n'])
                .to_string()
        }
        WordPart::Brace(words) => {
            let words: Vec<String> = words
                .iter()
                .map(|word| expand_text(word.parts(), ctx))
                .collect();
            words.join(" ")
        }
    }
}

/// One argument of a command.
#[derive(Default)]
struct Field {
    text: String,
    /// It has a `*`, `?` or `[` outside quotes: `ls *.md` globs, `rg 'a.*b'` does not.
    globs: bool,
}

/// Expands one word to the arguments that bash makes of it: `{a,b}` gives two, and a variable
/// outside quotes splits at blanks and disappears when it is empty.
fn expand_fields(word: &Word, ctx: &mut ShellEnv) -> Vec<Field> {
    let mut variants: Vec<Vec<&WordPart>> = vec![Vec::new()];
    for part in word.parts() {
        let choices: Vec<Vec<&WordPart>> = match part {
            WordPart::Brace(words) => words.iter().map(|w| w.parts().iter().collect()).collect(),
            other => vec![vec![other]],
        };
        variants = variants
            .iter()
            .flat_map(|start| choices.iter().map(|end| [&start[..], &end[..]].concat()))
            .collect();
    }

    let mut fields = Vec::new();
    for parts in variants {
        let mut open: Option<Field> = None;
        for part in parts {
            let text = expand_part(part, ctx);
            if !matches!(part, WordPart::Variable(_) | WordPart::Command(_)) {
                let field = open.get_or_insert_default();
                field.globs |= matches!(part, WordPart::Text(_)) && text.contains(GLOB_CHARS);
                field.text.push_str(&text);
                continue;
            }
            for (at, piece) in text.split([' ', '\t', '\n']).enumerate() {
                if at > 0 {
                    fields.extend(open.take());
                }
                if !piece.is_empty() {
                    let field = open.get_or_insert_default();
                    field.globs |= piece.contains(GLOB_CHARS);
                    field.text.push_str(piece);
                }
            }
        }
        fields.extend(open);
    }
    fields
}

/// How a background job is launched: one external program with its own cwd and environment.
#[derive(Debug, Clone)]
pub struct BackgroundPlan {
    pub program: String,
    pub args: Vec<String>,
    pub cwd: PathBuf,
    pub env: BTreeMap<String, String>,
    /// When set, the job supervisor spawns `program` with this exact command line instead of
    /// `CommandLineToArgvW` quoting (used for explicit `cmd.exe /D /S /C`).
    pub raw_cmdline: Option<String>,
}

/// Returns the command without its trailing `&` when the whole line is one async item
/// (`npm run dev &`), the shape agents use to ask for a background process.
pub fn strip_single_async(command: &str) -> Option<String> {
    let list = parse_line(command).ok()?;
    let [item] = list.items.as_slice() else {
        return None;
    };
    if !item.is_async {
        return None;
    }
    let trimmed = command.trim_end();
    let stripped = trimmed.strip_suffix('&')?;
    if stripped.ends_with('&') {
        return None;
    }
    Some(stripped.trim_end().to_string())
}

/// Plans a background launch. When `shell` is `ShellKind::Auto`, `cd dir && export K=V && K2=V2
/// program args` spawns `program` directly (so its output streams and its tree is killable); any
/// other shape runs in Git Bash, or via pwsh when it is PowerShell. Explicit shells (`bash`,
/// `pwsh`, `powershell`, `cmd`) dispatch directly to the requested binary without fallback.
pub fn plan_background(
    command: &str,
    cwd: &Path,
    vars: BTreeMap<String, String>,
    shell: ShellKind,
) -> Result<BackgroundPlan, String> {
    match shell {
        ShellKind::Auto => {}
        ShellKind::Bash => {
            let Some(root) = gitbash::git_root() else {
                return Err(
                    "[AXI: shell_not_found] Git Bash (usr\\bin\\bash.exe) not found\n".to_string(),
                );
            };
            let call = gitbash::bash_call(&root, command, &vars);
            if call.stdin.is_some() {
                return Err(
                    "[AXI: spawn_error] bash background script exceeds environment size limit\n"
                        .to_string(),
                );
            }
            return Ok(BackgroundPlan {
                program: call.program,
                args: call.args,
                cwd: cwd.to_path_buf(),
                env: call.env,
                raw_cmdline: None,
            });
        }
        ShellKind::Pwsh | ShellKind::PowerShell => {
            let name = shell.as_str();
            let Some(exe) = resolve_program(name, None, Some(&vars)) else {
                return Err(format!("[AXI: shell_not_found] {name} not found on PATH\n"));
            };
            return Ok(BackgroundPlan {
                program: exe.to_string_lossy().into_owned(),
                args: [
                    "-NoLogo",
                    "-NoProfile",
                    "-NonInteractive",
                    "-Command",
                    &pwsh_script(command),
                ]
                .into_iter()
                .map(str::to_string)
                .collect(),
                cwd: cwd.to_path_buf(),
                env: vars,
                raw_cmdline: None,
            });
        }
        ShellKind::Cmd => {
            let Some(exe) = resolve_program("cmd", None, Some(&vars)) else {
                return Err("[AXI: shell_not_found] cmd.exe not found on PATH\n".to_string());
            };
            let raw_cmdline = build_verbatim_cmd_command_line(&exe, command)
                .map_err(|e| format!("[AXI: spawn_error] cmd: {e}\n"))?;
            return Ok(BackgroundPlan {
                program: exe.to_string_lossy().into_owned(),
                args: vec![
                    "/D".to_string(),
                    "/S".to_string(),
                    "/C".to_string(),
                    command.to_string(),
                ],
                cwd: cwd.to_path_buf(),
                env: vars,
                raw_cmdline: Some(raw_cmdline),
            });
        }
    }

    if let Some(plan) = plan_direct(command, cwd, vars.clone()) {
        return Ok(plan);
    }
    let powershell = match parse_line(command) {
        Ok(list) => invokes_unresolved_cmdlet(&list, cwd, &vars),
        Err(_) => gitbash::looks_like_powershell(command),
    };
    if let Some(root) = (!powershell).then(gitbash::git_root).flatten() {
        let call = gitbash::bash_call(&root, command, &vars);
        if call.stdin.is_none() {
            return Ok(BackgroundPlan {
                program: call.program,
                args: call.args,
                cwd: cwd.to_path_buf(),
                env: call.env,
                raw_cmdline: None,
            });
        }
    }
    let program = ["pwsh", "powershell"]
        .into_iter()
        .find(|p| resolve_program(p, None, Some(&vars)).is_some())
        .unwrap_or("pwsh");
    Ok(BackgroundPlan {
        program: program.to_string(),
        args: [
            "-NoLogo",
            "-NoProfile",
            "-NonInteractive",
            "-Command",
            &pwsh_script(command),
        ]
        .into_iter()
        .map(str::to_string)
        .collect(),
        cwd: cwd.to_path_buf(),
        env: vars,
        raw_cmdline: None,
    })
}

fn plan_direct(
    command: &str,
    cwd: &Path,
    vars: BTreeMap<String, String>,
) -> Option<BackgroundPlan> {
    let list = parse_line(command).ok()?;
    let [item] = list.items.as_slice() else {
        return None;
    };
    if item.is_async
        || invokes_unresolved_cmdlet(&list, cwd, &vars)
        || gitbash::needs_bash(command, &list)
    {
        return None;
    }

    fn leaves<'a>(seq: &'a Sequence, out: &mut Vec<&'a Sequence>) -> bool {
        match seq {
            Sequence::BooleanList(b) => {
                matches!(b.op, BooleanListOperator::And)
                    && leaves(&b.current, out)
                    && leaves(&b.next, out)
            }
            other => {
                out.push(other);
                true
            }
        }
    }
    let mut steps = Vec::new();
    if !leaves(&item.sequence, &mut steps) {
        return None;
    }

    let mut ctx = ShellEnv::new(cwd, vars, Duration::from_secs(5));
    let (last, prefix) = steps.split_last()?;
    for step in prefix {
        match step {
            Sequence::ShellVar(_) => {
                eval_sequence(step, &mut ctx, None);
            }
            Sequence::Pipeline(p) => {
                let simple = single_simple_command(p)?;
                let name = simple
                    .args
                    .first()
                    .map(|w| expand_text(w.parts(), &mut ctx))?;
                if !matches!(name.as_str(), "cd" | "export" | "unset") {
                    return None;
                }
                let (code, _, _) = eval_simple_command(simple, &mut ctx, None);
                if code != 0 {
                    return None;
                }
            }
            Sequence::BooleanList(_) => return None,
        }
    }

    let Sequence::Pipeline(p) = last else {
        return None;
    };
    let simple = single_simple_command(p)?;
    let mut env = ctx.exported();
    for var in &simple.env_vars {
        let value = expand_text(var.value.parts(), &mut ctx);
        env.insert(var.name.clone(), value);
    }
    let words = expand_args(simple, &mut ctx);
    let (program, args) = words.split_first()?;
    if !is_windows_program(program, &ctx.cwd, &env) {
        return None;
    }
    let program = normalize_program_path(program);
    Some(BackgroundPlan {
        program,
        args: args.to_vec(),
        cwd: ctx.cwd,
        env,
        raw_cmdline: None,
    })
}

fn single_simple_command(p: &Pipeline) -> Option<&SimpleCommand> {
    if p.negated {
        return None;
    }
    let PipelineInner::Command(cmd) = &p.inner else {
        return None;
    };
    if cmd.redirect.is_some() {
        return None;
    }
    match &cmd.inner {
        CommandInner::Simple(simple) => Some(simple),
        CommandInner::Subshell(_) => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Runs with the PATH of a process that Windows starts, not of a Git Bash session.
    fn run(command: &str, cwd: &Path) -> ShellExecOutput {
        let mut vars: BTreeMap<String, String> = std::env::vars().collect();
        vars.retain(|k, _| !matches!(k.as_str(), "MSYSTEM" | "LANG" | "LC_ALL" | "LC_CTYPE"));
        for (key, value) in &mut vars {
            if key.eq_ignore_ascii_case("PATH") {
                *value = value
                    .split(';')
                    .filter(|dir| !dir.to_ascii_lowercase().contains(r"\usr\bin"))
                    .collect::<Vec<_>>()
                    .join(";");
            }
        }
        let cfg = RuntimeConfig::default();
        eval_posix_command(
            command,
            cwd,
            vars,
            Duration::from_secs(30),
            None,
            None,
            &cfg,
            ShellKind::Auto,
        )
    }

    #[test]
    fn blocklist_rejects_posix_pipeline_var_expansion_and_pwsh_fallback() {
        let tmp = std::env::temp_dir();
        for cmd in [
            "diskpart /s script.txt",
            "echo ok && reg query HKLM",
            "echo hi | format C:",
            "CMD=shutdown; $CMD /s /t 0",
            "Get-Process | ForEach-Object { bcdedit /enum }",
        ] {
            let out = run(cmd, &tmp);
            assert_eq!(out.exit_code, BLOCKED_EXIT_CODE, "cmd={cmd}");
            assert_eq!(out.route, "blocked", "cmd={cmd}");
            let err = String::from_utf8_lossy(&out.stderr);
            assert!(
                err.contains("[AXI: blocked_command]"),
                "cmd={cmd} err={err}"
            );
        }
    }

    #[test]
    fn bash_syntax_and_gnu_tools_give_the_same_result_as_git_bash() {
        let dir = std::env::temp_dir().join(format!("axish-gitbash-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(dir.join("sub")).unwrap();
        fs::write(dir.join("a.txt"), "foo\nbar\na|b\nfoo\n").unwrap();
        fs::write(dir.join("sub/b.rs"), "fn main() {}\n").unwrap();
        for (cmd, expected) in [
            ("for i in 1 2; do echo $i; done", "1\n2\n"),
            ("if [ -f a.txt ]; then echo y; else echo n; fi", "y\n"),
            ("[ -d sub ] && echo dir", "dir\n"),
            ("[[ a.txt == *.txt ]] && echo m", "m\n"),
            ("echo $((1+2))", "3\n"),
            ("x=abc; echo ${x%c} \"${#x}\"", "ab 3\n"),
            ("cat <<EOF\nn=$((2*3))\nEOF", "n=6\n"),
            ("grep -n \"a|b\\|bar\" a.txt", "2:bar\n3:a|b\n"),
            (
                "cat a.txt | sort | uniq -c | sort -rn | head -1",
                "      2 foo\n",
            ),
            ("find . -name '*.rs'", "./sub/b.rs\n"),
            ("cat $(echo a.txt sub/b.rs) | wc -l", "5\n"),
            ("tail -n +3 a.txt", "a|b\nfoo\n"),
            (r#"echo "a\(b\)" "it\'s" "p\~q" "a\\b" "~/z""#, "a\\(b\\) it\\'s p\\~q a\\b ~/z\n"),
            (r#"rg -c "main\(" sub/b.rs"#, "1\n"),
            (r#"grep -c "\(foo\|bar\)$" a.txt"#, "3\n"),
            ("echo *.TXT *.txt /c/x", "*.TXT a.txt /c/x\n"),
            ("ls sub/b.rs . | head -3", "sub/b.rs\n\n.:\n"),
            ("ls | grep '^sub$'; echo \"$(ls .)\" | tail -1; ls", "sub\nsub\na.txt\nsub/\n"),
            ("echo título | grep -ci 'T.TULO'", "1\n"),
            ("echo título | grep -i 'T.TULO' | sed 's/í/i/'", "titulo\n"),
            ("grep -A0 -n foo a.txt", "1:foo\n--\n4:foo\n"),
            ("echo t > /tmp/axish-tmp-test; cat /tmp/axish-tmp-test; grep -l t /tmp/axish-tmp-*; rm /tmp/axish-tmp-test", "t\n/tmp/axish-tmp-test\n"),
            ("echo -e 'a\\tb'", "a\tb\n"),
            ("printf '%s\\n' \"it's\" '$x'", "it's\n$x\n"),
        ] {
            let out = run(cmd, &dir);
            assert_eq!(
                (out.exit_code, String::from_utf8_lossy(&out.stdout).as_ref()),
                (0, expected),
                "cmd={cmd} route={} stderr={}",
                out.route,
                String::from_utf8_lossy(&out.stderr)
            );
        }

        let long = format!("cat <<'EOF' | wc -c\n{}\nEOF", "x".repeat(60_000));
        assert_eq!(run(&long, &dir).stdout, b"60001\n");
        assert_eq!(run("exit 7 | true; (exit 3); exit $?", &dir).exit_code, 3);
        let ps = run("$x = 2; Write-Output ($x * 3)", &dir);
        assert_eq!(String::from_utf8_lossy(&ps.stdout).trim(), "6");
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn blocklist_covers_loops_that_run_in_git_bash() {
        let tmp = std::env::temp_dir();
        for cmd in [
            "for i in 1; do reg delete HKCU\\Foo; done",
            "if true; then shutdown /s; fi",
            "f() { diskpart; }; f",
        ] {
            assert_eq!(run(cmd, &tmp).exit_code, BLOCKED_EXIT_CODE, "cmd={cmd}");
        }
        let data = run("cat <<'EOF'\nreg = 1\nEOF", &tmp);
        assert_eq!(data.stdout, b"reg = 1\n");
    }

    #[test]
    fn msys_paths_become_windows_paths() {
        assert_eq!(msys_to_windows("/dev/null"), "NUL");
        assert_eq!(msys_to_windows("/c/Users/me"), "C:/Users/me");
        assert_eq!(msys_to_windows("/d"), "D:/");
        assert_eq!(msys_to_windows("C:/x"), "C:/x");
        assert_eq!(msys_to_windows("/usr/bin"), "/usr/bin");
        assert_eq!(msys_to_windows("src/a/b"), "src/a/b");
    }

    #[test]
    fn unquoted_globs_expand_like_bash() {
        let dir = std::env::temp_dir().join(format!("axish-glob-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(dir.join("sub")).unwrap();
        for f in ["b.md", "a.md", "c.txt", ".hidden.md", "sub/d.md"] {
            fs::write(dir.join(f), "x").unwrap();
        }
        let stdout = |cmd: &str| {
            String::from_utf8_lossy(&run(cmd, &dir).stdout)
                .trim()
                .to_string()
        };
        assert_eq!(stdout("echo *.md"), "a.md b.md");
        assert_eq!(stdout("echo ./?.txt"), "./c.txt");
        assert_eq!(stdout("echo sub/*.md"), "sub/d.md");
        assert_eq!(stdout("echo '*.md' \"*.md\""), "*.md *.md");
        assert_eq!(stdout("echo *.none"), "*.none");
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn exit_status_is_readable_with_dollar_question() {
        let tmp = std::env::temp_dir();
        let out = run("ls axish-missing-file 2>NUL; echo \"st=$?\"", &tmp);
        assert_eq!(String::from_utf8_lossy(&out.stdout).trim(), "st=2");
        let out = run("echo ok >NUL && echo \"st=$?\"", &tmp);
        assert_eq!(String::from_utf8_lossy(&out.stdout).trim(), "st=0");
    }

    #[test]
    fn dev_null_and_drive_paths_work_like_git_bash() {
        let tmp = std::env::temp_dir();
        let out = run(
            "echo hidden > /dev/null && ls axish-missing 2>/dev/null; echo done",
            &tmp,
        );
        assert_eq!(String::from_utf8_lossy(&out.stdout).trim(), "done");
        assert!(
            out.stderr.is_empty(),
            "{}",
            String::from_utf8_lossy(&out.stderr)
        );

        let tmp_str = tmp.to_string_lossy().replace('\\', "/");
        let (drive, rest) = tmp_str.split_once(':').unwrap();
        let msys = format!("/{}{rest}", drive.to_ascii_lowercase());
        let out = run(&format!("cd {msys} && pwd"), Path::new("."));
        let pwd = String::from_utf8_lossy(&out.stdout).trim().to_string();
        assert!(!pwd.starts_with(r"\\?\"), "verbatim prefix in pwd: {pwd}");
        // `cd` canonicalizes, so compare with the canonical temp dir: CI runners give TEMP as an
        // 8.3 short path (RUNNER~1) and TEMP can also be a junction.
        let expected = strip_verbatim(fs::canonicalize(&tmp).unwrap());
        assert_eq!(
            pwd.trim_end_matches('\\').to_ascii_lowercase(),
            expected
                .to_string_lossy()
                .trim_end_matches('\\')
                .to_ascii_lowercase()
        );
    }

    /// Each expected value is what Git Bash prints and returns.
    #[test]
    fn control_flow_and_variables_work_like_bash() {
        let dir = std::env::temp_dir().join(format!("axish-flow-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(dir.join("sub")).unwrap();
        fs::write(dir.join("a.txt"), "one\n").unwrap();
        fs::write(dir.join("sub/c.txt"), "two\n").unwrap();
        fs::write(dir.join("s.sh"), "#!/bin/bash\necho \"sh $1\"\nexit 3\n").unwrap();
        for (cmd, code, expected) in [
            ("cd nope || exit 1; rm a.txt", 1, ""),
            ("cat a.txt; exit 4; echo no", 4, "one\n"),
            ("false; exit; echo no", 1, ""),
            ("(exit 4; echo no); echo $?", 0, "4\n"),
            ("exit 2 | cat; echo on", 0, "on\n"),
            ("false && echo a || echo b", 0, "b\n"),
            ("true || echo a && echo b", 0, "b\n"),
            ("X=$(cat nope) || echo failed", 0, "failed\n"),
            (
                "X=\"$(cd sub && cat c.txt)\"; cat a.txt; echo $X",
                0,
                "one\ntwo\n",
            ),
            ("cd sub; echo ${PWD##*/}; cat c.txt", 0, "sub\ntwo\n"),
            ("cd sub && cd - >/dev/null && cat a.txt", 0, "one\n"),
            ("cd a b || echo many", 0, "many\n"),
            ("A='x  y'; echo $A; echo \"$A\"", 0, "x y\nx  y\n"),
            ("A='*.txt'; echo $A \"$A\"", 0, "a.txt *.txt\n"),
            ("A=; echo $A x$A \"$A\"y", 0, "x y\n"),
            (
                "A=1; cmd //c 'echo %A%'; export A; cmd //c 'echo %A%'",
                0,
                "%A%\n1\n",
            ),
            ("A=2 cmd //c 'echo %A%'", 0, "2\n"),
            (
                "cat > l <<'E'\na\nb\nE\ncat l | rg b; cat l | rg -c .; rg a < l; rg -n b - < l",
                0,
                "b\n2\na\n2:b\n",
            ),
            ("rg one nope.txt a.txt; echo $?", 0, "a.txt:one\n2\n"),
            ("./s.sh hi", 3, "sh hi\n"),
            ("cd sub && ../s.sh up || echo $?", 0, "sh up\n3\n"),
            (
                "timeout 5 cat a.txt && sleep 0.01 && echo ok",
                0,
                "one\nok\n",
            ),
            ("timeout 0.2 sleep 5; echo $?", 0, "124\n"),
            ("cat <<'E' | wc -l > n; cat n\n$x\n`y`\nE\n", 0, "2\n"),
            (
                "cat > h.txt <<'E'\na 'b' \"$c\"\nE\ncat h.txt",
                0,
                "a 'b' \"$c\"\n",
            ),
        ] {
            let out = run(cmd, &dir);
            assert_eq!(
                (
                    out.exit_code,
                    String::from_utf8_lossy(&out.stdout).replace('\r', "")
                ),
                (code, expected.to_string()),
                "{cmd:?} route={} err={}",
                out.route,
                String::from_utf8_lossy(&out.stderr)
            );
        }
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_command_gets_the_environment_and_the_path_of_its_caller() {
        let dir = std::env::temp_dir().join(format!("axish-env-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(dir.join("bin")).unwrap();
        fs::write(dir.join("bin/axishlab.cmd"), "@echo found\r\n").unwrap();
        // `cargo test` sets this for the process that plays the daemon here.
        assert!(std::env::var("CARGO_MANIFEST_DIR").is_ok());
        let mut vars: BTreeMap<String, String> = std::env::vars()
            .filter(|(k, _)| k != "CARGO_MANIFEST_DIR" && !k.eq_ignore_ascii_case("PATH"))
            .collect();
        let path = std::env::var("PATH").unwrap();
        vars.insert(
            "Path".into(),
            format!("{};{path}", dir.join("bin").display()),
        );
        let out = eval_posix_command(
            "axishlab; cmd //c 'echo %CARGO_MANIFEST_DIR%'",
            &dir,
            vars,
            Duration::from_secs(20),
            None,
            None,
            &RuntimeConfig::default(),
            ShellKind::Auto,
        );
        let _ = fs::remove_dir_all(&dir);
        assert_eq!(
            String::from_utf8_lossy(&out.stdout).replace('\r', ""),
            "found\n%CARGO_MANIFEST_DIR%\n",
            "{}",
            String::from_utf8_lossy(&out.stderr)
        );
    }

    #[test]
    fn explicit_cmd_executes_batch_chains_and_percent_vars_verbatim() {
        let dir = std::env::temp_dir().join(format!("axish-cmd-verbatim-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        fs::write(
            dir.join("setup env.bat"),
            "@echo off\r\nset GREETING=hello world\r\n",
        )
        .unwrap();

        let mut vars: BTreeMap<String, String> = std::env::vars().collect();
        vars.retain(|key, _| {
            !key.eq_ignore_ascii_case("VAR") && !key.eq_ignore_ascii_case("GREETING")
        });
        let cfg = RuntimeConfig::default();

        let out1 = eval_posix_command(
            "set VAR=1 && echo %VAR%",
            &dir,
            vars.clone(),
            Duration::from_secs(15),
            None,
            None,
            &cfg,
            ShellKind::Cmd,
        );
        assert_eq!(
            out1.exit_code,
            0,
            "{}",
            String::from_utf8_lossy(&out1.stderr)
        );
        assert_eq!(out1.route, "cmd");
        assert_eq!(String::from_utf8_lossy(&out1.stdout).trim(), "%VAR%");

        let out2 = eval_posix_command(
            r#"call "setup env.bat" && echo "%GREETING%""#,
            &dir,
            vars,
            Duration::from_secs(15),
            None,
            None,
            &cfg,
            ShellKind::Cmd,
        );
        let _ = fs::remove_dir_all(&dir);
        assert_eq!(
            out2.exit_code,
            0,
            "{}",
            String::from_utf8_lossy(&out2.stderr)
        );
        assert_eq!(out2.route, "cmd");
        assert_eq!(
            String::from_utf8_lossy(&out2.stdout).trim(),
            "\"%GREETING%\""
        );
    }

    #[test]
    fn explicit_shell_enforces_guardrails_and_fails_fast_when_missing() {
        let tmp = std::env::temp_dir();
        let mut cfg = RuntimeConfig::default();

        // Blocked command is rejected before any explicit shell dispatch
        for shell in [
            ShellKind::Bash,
            ShellKind::Pwsh,
            ShellKind::PowerShell,
            ShellKind::Cmd,
        ] {
            let out = eval_posix_command(
                "diskpart /s script.txt",
                &tmp,
                BTreeMap::new(),
                Duration::from_secs(5),
                None,
                None,
                &cfg,
                shell,
            );
            assert_eq!(out.exit_code, BLOCKED_EXIT_CODE, "shell={shell:?}");
            assert_eq!(out.route, "blocked", "shell={shell:?}");
            assert!(
                String::from_utf8_lossy(&out.stderr).contains("[AXI: blocked_command]"),
                "shell={shell:?}"
            );
        }

        // Non-POSIX shells must inspect the raw line, not strip heredoc-shaped text.
        for shell in [ShellKind::Pwsh, ShellKind::PowerShell, ShellKind::Cmd] {
            let out = eval_posix_command(
                "echo <<'EOF'\ndiskpart\nEOF",
                &tmp,
                BTreeMap::new(),
                Duration::from_secs(5),
                None,
                None,
                &cfg,
                shell,
            );
            assert_eq!(out.exit_code, BLOCKED_EXIT_CODE, "shell={shell:?}");
            assert!(String::from_utf8_lossy(&out.stderr).contains("[AXI: blocked_command]"));
        }

        // Explicit shells cannot enforce directory changes, even from an allowed cwd.
        cfg.allowed_directories = vec![tmp.to_string_lossy().into_owned()];
        for shell in [
            ShellKind::Bash,
            ShellKind::Pwsh,
            ShellKind::PowerShell,
            ShellKind::Cmd,
        ] {
            let out = eval_posix_command(
                "cd ..",
                &tmp,
                BTreeMap::new(),
                Duration::from_secs(5),
                None,
                None,
                &cfg,
                shell,
            );
            assert_eq!(out.exit_code, BLOCKED_EXIT_CODE, "shell={shell:?}");
            assert!(String::from_utf8_lossy(&out.stderr).contains("[AXI: blocked_directory]"));
        }

        // Disallowed cwd is rejected before any explicit shell dispatch
        cfg.allowed_directories = vec![tmp
            .join("nonexistent-allowed-dir-only")
            .to_string_lossy()
            .into_owned()];
        for shell in [
            ShellKind::Bash,
            ShellKind::Pwsh,
            ShellKind::PowerShell,
            ShellKind::Cmd,
        ] {
            let out = eval_posix_command(
                "echo ok",
                &tmp,
                BTreeMap::new(),
                Duration::from_secs(5),
                None,
                None,
                &cfg,
                shell,
            );
            assert_eq!(out.exit_code, BLOCKED_EXIT_CODE, "shell={shell:?}");
            assert_eq!(out.route, "blocked", "shell={shell:?}");
            assert!(
                String::from_utf8_lossy(&out.stderr).contains("[AXI: blocked_directory]"),
                "shell={shell:?}"
            );
        }

        // Missing binary on PATH fails fast with [AXI: shell_not_found] and never falls back
        let clean_cfg = RuntimeConfig::default();
        let empty_path: BTreeMap<String, String> = [("PATH".to_string(), String::new())].into();
        for shell in [ShellKind::Pwsh, ShellKind::PowerShell, ShellKind::Cmd] {
            let out = eval_posix_command(
                "echo hi",
                &tmp,
                empty_path.clone(),
                Duration::from_secs(5),
                None,
                None,
                &clean_cfg,
                shell,
            );
            assert_eq!(out.exit_code, SHELL_NOT_FOUND_EXIT_CODE, "shell={shell:?}");
            assert_eq!(out.route, "shell-not-found", "shell={shell:?}");
            assert!(
                String::from_utf8_lossy(&out.stderr).contains("[AXI: shell_not_found]"),
                "shell={shell:?}: {}",
                String::from_utf8_lossy(&out.stderr)
            );

            let bg_err = plan_background("echo hi", &tmp, empty_path.clone(), shell).unwrap_err();
            assert!(
                bg_err.contains("[AXI: shell_not_found]"),
                "shell={shell:?}: {bg_err}"
            );
        }
    }

    #[test]
    fn plan_background_supports_explicit_cmd_verbatim() {
        let tmp = std::env::temp_dir();
        let vars: BTreeMap<String, String> = std::env::vars().collect();
        let plan = plan_background("set X=1 && echo %X%", &tmp, vars, ShellKind::Cmd).unwrap();
        let raw = plan
            .raw_cmdline
            .as_deref()
            .expect("cmd background plan sets raw_cmdline");
        assert!(raw.contains(r#"/D /S /C "set X=1 && echo %X%""#), "{raw}");
    }
}
