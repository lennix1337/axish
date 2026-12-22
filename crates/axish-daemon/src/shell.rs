use std::collections::BTreeMap;
use std::fs::{self, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use crate::gitbash;
use axish_builtins::{msys_to_windows, text, try_run_builtin, BuiltinOutcome};
use axish_core::config::{format_blocked_command_error, RuntimeConfig};
use axish_pypool::{parse_python_fastpath, PythonPool};
use axish_win32::lock::describe_file_locks;
use axish_win32::runner::{resolve_real_binary, run_command_with_cancel, CANCELLED_EXIT_CODE};
use deno_task_shell::parser::{
    self, BooleanListOperator, Command, CommandInner, IoFile, PipeSequenceOperator, Pipeline,
    PipelineInner, RedirectFd, RedirectOp, RedirectOpInput, RedirectOpOutput, Sequence,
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

struct ShellEnv {
    cwd: PathBuf,
    vars: BTreeMap<String, String>,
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
    /// Another command, a variable or a file receives the output, not the agent.
    captured: bool,
    /// Exit code of the last finished command, read by `$?`.
    last_exit: i32,
}

impl ShellEnv {
    fn stopped(&self) -> bool {
        self.timed_out || self.cancelled || self.blocked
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

fn parse_line(command: &str) -> Result<SequentialList, impl std::fmt::Display> {
    parser::parse(&gitbash::with_bash_quotes(command).unwrap_or(command.into()))
}

pub fn eval_posix_command(
    command: &str,
    cwd: &Path,
    vars: BTreeMap<String, String>,
    timeout: Duration,
    pypool: Option<&PythonPool>,
    cancel: Option<CancelFlag>,
    config: &RuntimeConfig,
) -> ShellExecOutput {
    if let Err(msg) = config.check_allowed_directory(cwd) {
        return blocked_shell_output(msg);
    }
    if let Some(matched) = config.find_blocked_in_command_line(command) {
        return blocked_shell_output(format_blocked_command_error(&matched));
    }

    // `cd` leaves the allowed directories unchecked inside bash, so a restricted daemon delegates
    // only what it cannot evaluate at all.
    let restricted = !config.allowed_directories.is_empty();
    let parsed = parse_line(command);
    let bash = match &parsed {
        Ok(list) => {
            !restricted && !invokes_unresolved_cmdlet(list) && gitbash::needs_bash(command, list)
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
    if invokes_unresolved_cmdlet(&list) {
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
        cwd: cwd.to_path_buf(),
        vars,
        deadline: Instant::now() + timeout,
        cancel,
        pypool: pypool.cloned(),
        config: config.clone(),
        routes: Vec::new(),
        fallback_used: false,
        timed_out: false,
        cancelled: false,
        blocked: false,
        captured: false,
        last_exit: 0,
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
    if let Some(matched) = config.find_blocked_in_command_line(command) {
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
        .find(|p| resolve_real_binary(p).is_some())
    else {
        return not_run(parse_error.unwrap_or_else(|| "[AXI: pwsh not found]\n".into()));
    };

    // Redirected pwsh writes in the OEM code page by default; force UTF-8 for the AXI layer.
    // Agents write bash redirections (`2>/dev/null`) out of habit; pwsh spells the sink `$null`.
    let command = command.replace("/dev/null", "$null");
    let script = format!("[Console]::OutputEncoding=[Text.Encoding]::UTF8; {command}");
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
fn invokes_unresolved_cmdlet(list: &SequentialList) -> bool {
    fn in_list(list: &SequentialList) -> bool {
        list.items.iter().any(|i| in_seq(&i.sequence))
    }
    fn in_seq(seq: &Sequence) -> bool {
        match seq {
            Sequence::ShellVar(_) => false,
            Sequence::Pipeline(p) => in_pipeline(&p.inner),
            Sequence::BooleanList(b) => in_seq(&b.current) || in_seq(&b.next),
        }
    }
    fn in_pipeline(inner: &PipelineInner) -> bool {
        match inner {
            PipelineInner::Command(c) => in_cmd(c),
            PipelineInner::PipeSequence(s) => in_cmd(&s.current) || in_pipeline(&s.next),
        }
    }
    fn in_cmd(cmd: &Command) -> bool {
        match &cmd.inner {
            CommandInner::Subshell(list) => in_list(list),
            CommandInner::Simple(simple) => {
                let second_is_assign = simple.args.get(1).is_some_and(
                    |w| matches!(w.parts().as_slice(), [WordPart::Text(t)] if t == "="),
                );
                match simple.args.first().map(|w| w.parts().as_slice()) {
                    // `$x = ...` is a PowerShell assignment, not a command.
                    Some([WordPart::Variable(_), ..]) => second_is_assign,
                    Some([WordPart::Text(name)]) => {
                        is_pwsh_word(name) && resolve_real_binary(name).is_none()
                    }
                    Some([WordPart::Text(name), ..]) => name.starts_with('['),
                    _ => false,
                }
            }
        }
    }
    in_list(list)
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
            let val = expand_word_single(&var.value, ctx);
            ctx.vars.insert(var.name.clone(), val);
            (0, Vec::new(), Vec::new())
        }
        Sequence::Pipeline(p) => eval_pipeline(p, ctx, stdin),
        Sequence::BooleanList(b) => {
            let (code, mut out, mut err) = eval_sequence(&b.current, ctx, stdin);
            if ctx.stopped() {
                return (code, out, err);
            }
            let should_run_next = match b.op {
                BooleanListOperator::And => code == 0,
                BooleanListOperator::Or => code != 0,
            };
            if should_run_next {
                let (next_code, next_out, next_err) = eval_sequence(&b.next, ctx, stdin);
                out.extend_from_slice(&next_out);
                err.extend_from_slice(&next_err);
                (next_code, out, err)
            } else {
                (code, out, err)
            }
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
        let (code, out, err) = eval_command(cmd, ctx, stage_in);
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
                let raw_path = expand_word_single(w, ctx);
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
            let mut sub_ctx = ShellEnv {
                cwd: ctx.cwd.clone(),
                vars: ctx.vars.clone(),
                deadline: ctx.deadline,
                cancel: ctx.cancel.clone(),
                pypool: ctx.pypool.clone(),
                config: ctx.config.clone(),
                routes: Vec::new(),
                fallback_used: false,
                timed_out: false,
                cancelled: false,
                blocked: false,
                captured: ctx.captured,
                last_exit: ctx.last_exit,
            };
            let res = eval_list(list, &mut sub_ctx, effective_stdin.as_deref());
            ctx.routes.extend(sub_ctx.routes);
            ctx.fallback_used |= sub_ctx.fallback_used;
            ctx.timed_out |= sub_ctx.timed_out;
            ctx.cancelled |= sub_ctx.cancelled;
            ctx.blocked |= sub_ctx.blocked;
            res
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
                    let raw_path = expand_word_single(w, ctx);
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
    let mut merged_env = ctx.vars.clone();
    for ev in &simple.env_vars {
        let val = expand_word_single(&ev.value, ctx);
        merged_env.insert(ev.name.clone(), val);
    }

    if simple.args.is_empty() {
        ctx.vars = merged_env;
        return (0, Vec::new(), Vec::new());
    }

    let mut words: Vec<String> = Vec::new();
    for w in &simple.args {
        let globbing = has_unquoted_glob(w.parts());
        let as_typed = words.first().is_some_and(|cmd| takes_paths_as_typed(cmd));
        for word in expand_word(w, ctx) {
            let path = msys_to_windows(&word);
            if globbing {
                // `/c/a/*.rs` expands as `C:/a/*.rs`; show the matches as typed.
                let folder = word
                    .find(['*', '?', '['])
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
    if words.is_empty() {
        return (0, Vec::new(), Vec::new());
    }

    let cmd = &words[0];
    let args = &words[1..];
    if let Some(matched) = ctx.config.find_blocked_in_invocation(cmd, args) {
        ctx.blocked = true;
        ctx.routes.push("blocked".to_string());
        return (
            BLOCKED_EXIT_CODE,
            Vec::new(),
            format_blocked_command_error(&matched).into_bytes(),
        );
    }

    let lower = cmd.to_ascii_lowercase();
    let stem = Path::new(&lower)
        .file_stem()
        .and_then(|s| s.to_str())
        .unwrap_or(&lower);

    // The `/` after a folder name helps an agent, but breaks `ls | grep 'name$'`.
    let plain_ls: Vec<String> = if stem == "ls" && ctx.captured {
        std::iter::once("-1".to_string())
            .chain(args.iter().cloned())
            .collect()
    } else {
        Vec::new()
    };

    // Shell state builtins
    match stem {
        "cd" => {
            ctx.routes.push("builtin".to_string());
            let target = args
                .first()
                .map(|s| resolve_shell_path(&ctx.cwd, s))
                .or_else(|| ctx.vars.get("USERPROFILE").map(PathBuf::from))
                .or_else(|| ctx.vars.get("HOME").map(PathBuf::from));
            let Some(dir) = target else {
                return (1, Vec::new(), b"cd: missing target directory\n".to_vec());
            };
            match fs::canonicalize(&dir) {
                Ok(canon) if canon.is_dir() => {
                    let clean = strip_verbatim(canon);
                    if let Err(msg) = ctx.config.check_allowed_directory(&clean) {
                        ctx.blocked = true;
                        ctx.routes.push("blocked".to_string());
                        return (BLOCKED_EXIT_CODE, Vec::new(), msg.into_bytes());
                    }
                    ctx.cwd = clean;
                    (0, Vec::new(), Vec::new())
                }
                Ok(_) => (
                    1,
                    Vec::new(),
                    format!("cd: {}: Not a directory\n", dir.display()).into_bytes(),
                ),
                Err(e) => (
                    1,
                    Vec::new(),
                    format!("cd: {}: {e}\n", dir.display()).into_bytes(),
                ),
            }
        }
        "export" => {
            ctx.routes.push("builtin".to_string());
            for a in args {
                if let Some((k, v)) = a.split_once('=') {
                    ctx.vars.insert(k.to_string(), v.to_string());
                }
            }
            (0, Vec::new(), Vec::new())
        }
        "unset" => {
            ctx.routes.push("builtin".to_string());
            for a in args {
                ctx.vars.remove(a);
            }
            (0, Vec::new(), Vec::new())
        }
        "exit" => {
            ctx.routes.push("builtin".to_string());
            let code = args
                .first()
                .and_then(|s| s.parse::<i32>().ok())
                .unwrap_or(0);
            (code, Vec::new(), Vec::new())
        }
        "python" | "python3" | "py" => {
            if let Some(pool) = ctx.pypool.clone() {
                if let Some(job_spec) = parse_python_fastpath(args) {
                    let Some(budget) = ctx.budget() else {
                        return (ctx.stop_code(), Vec::new(), Vec::new());
                    };
                    if let Some(res) = pool.try_execute(
                        &job_spec,
                        &ctx.cwd,
                        &merged_env,
                        stdin,
                        budget,
                        ctx.cancel_flag(),
                    ) {
                        ctx.routes.push("python-warm".to_string());
                        ctx.timed_out |= res.timed_out;
                        ctx.cancelled |= res.cancelled;
                        return (
                            res.exit_code,
                            res.stdout.into_bytes(),
                            res.stderr.into_bytes(),
                        );
                    }
                }
            }
            ctx.fallback_used = true;
            run_external_with_job(cmd, args, &merged_env, stdin, ctx)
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
                BuiltinOutcome::Fallback => {
                    run_external_with_job(cmd, args, &merged_env, stdin, ctx)
                }
            }
        }
        _ => match try_run_builtin(
            cmd,
            if plain_ls.is_empty() { args } else { &plain_ls },
            &ctx.cwd,
            &merged_env,
            stdin.unwrap_or(&[]),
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
                if stem == "rg" {
                    ctx.fallback_used = true;
                }
                run_external_with_job(cmd, args, &merged_env, stdin, ctx)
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
    // A GNU tool, or a builtin with a flag that only the real tool knows.
    let git_tool = gitbash::git_root()
        .filter(|root| gitbash::is_git_tool(root, cmd, args))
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

/// Bash expands only glob characters outside quotes: `ls *.md` globs, `rg 'a.*b'` does not.
fn has_unquoted_glob(parts: &[WordPart]) -> bool {
    parts
        .iter()
        .any(|p| matches!(p, WordPart::Text(t) if t.contains(['*', '?', '['])))
}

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

fn expand_word_single(word: &Word, ctx: &mut ShellEnv) -> String {
    expand_word(word, ctx).join(" ")
}

fn expand_word(word: &Word, ctx: &mut ShellEnv) -> Vec<String> {
    expand_word_parts(word.parts(), ctx)
}

fn expand_word_parts(parts: &[WordPart], ctx: &mut ShellEnv) -> Vec<String> {
    let mut results = vec![String::new()];
    for part in parts {
        let pieces: Vec<String> = match part {
            WordPart::Text(t) => vec![t.clone()],
            WordPart::Variable(name) if name == "?" => vec![ctx.last_exit.to_string()],
            WordPart::Variable(name) => {
                vec![ctx.vars.get(name).cloned().unwrap_or_default()]
            }
            WordPart::Tilde => {
                let home = ctx
                    .vars
                    .get("USERPROFILE")
                    .or_else(|| ctx.vars.get("HOME"))
                    .cloned()
                    .unwrap_or_else(|| "~".to_string());
                vec![home]
            }
            WordPart::Quoted(inner) => {
                vec![expand_word_parts(inner, ctx).join("")]
            }
            WordPart::Command(list) => {
                let outer = std::mem::replace(&mut ctx.captured, true);
                let (_, out, _) = eval_list(list, ctx, None);
                ctx.captured = outer;
                let text = String::from_utf8_lossy(&out)
                    .trim_end_matches(['\r', '\n'])
                    .to_string();
                vec![text]
            }
            WordPart::Brace(alts) => alts.iter().flat_map(|w| expand_word(w, ctx)).collect(),
        };

        let mut next = Vec::with_capacity(results.len() * pieces.len().max(1));
        for prefix in &results {
            for piece in &pieces {
                let mut combined = prefix.clone();
                combined.push_str(piece);
                next.push(combined);
            }
        }
        results = next;
    }
    results
}

/// How a background job is launched: one external program with its own cwd and environment.
#[derive(Debug, Clone)]
pub struct BackgroundPlan {
    pub program: String,
    pub args: Vec<String>,
    pub cwd: PathBuf,
    pub env: BTreeMap<String, String>,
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

/// Plans a background launch. `cd dir && export K=V && K2=V2 program args` spawns `program`
/// directly (so its output streams and its tree is killable); any other shape runs in Git Bash, or
/// via pwsh when it is PowerShell.
pub fn plan_background(
    command: &str,
    cwd: &Path,
    vars: BTreeMap<String, String>,
) -> BackgroundPlan {
    if let Some(plan) = plan_direct(command, cwd, vars.clone()) {
        return plan;
    }
    let powershell = match parse_line(command) {
        Ok(list) => invokes_unresolved_cmdlet(&list),
        Err(_) => gitbash::looks_like_powershell(command),
    };
    if let Some(root) = (!powershell).then(gitbash::git_root).flatten() {
        let call = gitbash::bash_call(&root, command, &vars);
        if call.stdin.is_none() {
            return BackgroundPlan {
                program: call.program,
                args: call.args,
                cwd: cwd.to_path_buf(),
                env: call.env,
            };
        }
    }
    let program = ["pwsh", "powershell"]
        .into_iter()
        .find(|p| resolve_real_binary(p).is_some())
        .unwrap_or("pwsh");
    BackgroundPlan {
        program: program.to_string(),
        args: [
            "-NoLogo",
            "-NoProfile",
            "-NonInteractive",
            "-Command",
            &format!("[Console]::OutputEncoding=[Text.Encoding]::UTF8; {command}"),
        ]
        .into_iter()
        .map(str::to_string)
        .collect(),
        cwd: cwd.to_path_buf(),
        env: vars,
    }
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
    if item.is_async || invokes_unresolved_cmdlet(&list) {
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

    let mut ctx = ShellEnv {
        cwd: cwd.to_path_buf(),
        vars,
        deadline: Instant::now() + Duration::from_secs(5),
        cancel: None,
        pypool: None,
        config: RuntimeConfig::default(),
        routes: Vec::new(),
        fallback_used: false,
        timed_out: false,
        cancelled: false,
        blocked: false,
        captured: false,
        last_exit: 0,
    };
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
                    .map(|w| expand_word_single(w, &mut ctx))?;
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
    let mut env = ctx.vars.clone();
    for ev in &simple.env_vars {
        let val = expand_word_single(&ev.value, &mut ctx);
        env.insert(ev.name.clone(), val);
    }
    let mut words = Vec::new();
    for w in &simple.args {
        words.extend(expand_word(w, &mut ctx));
    }
    let (program, args) = words.split_first()?;
    let program = normalize_program_path(program);
    resolve_real_binary(&program)?;
    Some(BackgroundPlan {
        program,
        args: args.to_vec(),
        cwd: ctx.cwd,
        env,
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
        assert_eq!(String::from_utf8_lossy(&out.stdout).trim(), "st=1");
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
}
