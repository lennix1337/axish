use std::borrow::Cow;
use std::collections::{BTreeMap, BTreeSet};
use std::fs::{self, File, OpenOptions};
use std::io::{self, Cursor, Read, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::thread;
use std::time::{Duration, Instant};

use crate::bashpool;
use crate::fastline;
use crate::gitbash;
use crate::heredoc;
use crate::pwshpool;
use axish_builtins::{
    command_name, find, msys_to_windows, text, try_run_builtin_stream, StreamBuiltinOutcome,
};
use axish_core::config::{format_blocked_command_error, RuntimeConfig, ShellKind};
use axish_pypool::{parse_python_fastpath, PythonPool, PythonStdin};
use axish_win32::conpty::{DEFAULT_CONPTY_COLS, DEFAULT_CONPTY_ROWS};
use axish_win32::lock::describe_file_locks;
use axish_win32::os_pipe;
use axish_win32::runner::{
    build_verbatim_cmd_command_line, finish_process_or_yield, resolve_program,
    run_cmd_verbatim_or_yield, run_command_or_yield, spawn_with_stdio_in_job, wait_or_kill,
    wait_or_yield, ChildStdio, OutputCapture, ProcessOutcome, WaitOutcome, YieldedProcess,
    CANCELLED_EXIT_CODE,
};
use axish_win32::{SpillBuffer, DEFAULT_SPILL_MAX_BYTES};
use deno_task_shell::parser::{
    self, BooleanListOperator, Command, CommandInner, EnvVar, IoFile, PipeSequenceOperator,
    Pipeline, PipelineInner, RedirectFd, RedirectOp, RedirectOpInput, RedirectOpOutput, Sequence,
    SequentialList, SimpleCommand, Word, WordPart,
};

#[derive(Debug)]
pub struct ShellExecOutput {
    pub exit_code: i32,
    pub stdout: SpillBuffer,
    pub stderr: SpillBuffer,
    pub timed_out: bool,
    pub cancelled: bool,
    pub route: String,
}

/// Optional foreground execution controls for [`eval_posix_command_with_options`].
#[derive(Debug, Clone, Copy, Default)]
pub struct EvalOptions {
    /// When true, expiring the foreground wait window yields a live process tree instead of
    /// killing it.
    pub detach_on_timeout: bool,
    /// When true (with `detach_on_timeout`), attach a writable stdin pipe so `job input` can
    /// interact with the promoted process after handoff.
    pub interactive: bool,
    /// When true, allocate a native Windows ConPTY pseudoconsole for the foreground command.
    pub tty: bool,
    /// Initial ConPTY width in columns (default 120 when `tty` is true).
    pub cols: Option<u16>,
    /// Initial ConPTY height in rows (default 30 when `tty` is true).
    pub rows: Option<u16>,
}

impl EvalOptions {
    fn tty_size(&self) -> Option<(u16, u16)> {
        self.tty.then(|| {
            (
                self.cols.unwrap_or(DEFAULT_CONPTY_COLS),
                self.rows.unwrap_or(DEFAULT_CONPTY_ROWS),
            )
        })
    }
}

/// Outcome of foreground shell evaluation: either completed or yielded for background promotion.
pub enum ShellExecOutcome {
    Finished(ShellExecOutput),
    Yielded {
        yielded: YieldedProcess,
        prefix_stdout: SpillBuffer,
        prefix_stderr: SpillBuffer,
        route: String,
    },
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
    /// Per-stage exit codes of the last executed pipeline in left-to-right order (for `pipefail`).
    last_pipestatus: Vec<i32>,
    /// Whether an external child should yield instead of being killed when the deadline expires.
    detach_on_timeout: bool,
    /// Whether an external child should get a writable stdin pipe for post-handoff `job input`.
    interactive: bool,
    /// Populated when an external child yields on timeout, halting any remaining commands.
    yielded: Option<YieldedProcess>,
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
            last_pipestatus: Vec::new(),
            detach_on_timeout: false,
            interactive: false,
            yielded: None,
        }
    }

    fn stopped(&self) -> bool {
        self.timed_out || self.cancelled || self.blocked || self.exited || self.yielded.is_some()
    }

    /// Creates an isolated subshell environment for a concurrent pipeline stage.
    fn fork_subshell(&self, captured: bool) -> Self {
        Self {
            cwd: self.cwd.clone(),
            vars: self.vars.clone(),
            unexported: self.unexported.clone(),
            heredocs: self.heredocs.clone(),
            deadline: self.deadline,
            cancel: self.cancel.clone(),
            pypool: self.pypool.clone(),
            config: self.config.clone(),
            routes: Vec::new(),
            fallback_used: false,
            timed_out: false,
            cancelled: false,
            blocked: false,
            exited: false,
            substitution_stderr: Vec::new(),
            captured,
            last_exit: self.last_exit,
            last_pipestatus: Vec::new(),
            detach_on_timeout: false,
            interactive: false,
            yielded: None,
        }
    }

    fn stop_fn(&self) -> impl Fn() -> bool + Sync {
        let cancel = self.cancel.clone();
        let deadline = self.deadline;
        move || {
            Instant::now() >= deadline || cancel.as_ref().is_some_and(|c| c.load(Ordering::SeqCst))
        }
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
    if let Some(matched) = config.find_blocked_for_shell(command, shell) {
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
    match eval_posix_command_with_options(
        command,
        cwd,
        vars,
        timeout,
        pypool,
        cancel,
        config,
        shell,
        EvalOptions::default(),
    ) {
        ShellExecOutcome::Finished(out) => out,
        ShellExecOutcome::Yielded { .. } => {
            unreachable!("EvalOptions::default() never yields")
        }
    }
}

#[allow(clippy::too_many_arguments)]
pub fn eval_posix_command_with_options(
    command: &str,
    cwd: &Path,
    vars: BTreeMap<String, String>,
    timeout: Duration,
    pypool: Option<&PythonPool>,
    cancel: Option<CancelFlag>,
    config: &RuntimeConfig,
    shell: ShellKind,
    options: EvalOptions,
) -> ShellExecOutcome {
    if let Err(msg) = config.check_allowed_directory(cwd) {
        return ShellExecOutcome::Finished(blocked_shell_output(msg));
    }
    if let Err(msg) = check_shell_guardrails(config, command, shell) {
        return ShellExecOutcome::Finished(blocked_shell_output(msg));
    }

    match shell {
        ShellKind::Auto => {}
        ShellKind::Bash => {
            let Some(root) = gitbash::git_root() else {
                return ShellExecOutcome::Finished(shell_not_found_output(
                    "Git Bash (usr\\bin\\bash.exe) not found",
                ));
            };
            return run_git_bash(
                &root,
                command,
                cwd,
                &vars,
                timeout,
                cancel.as_deref(),
                options,
            );
        }
        ShellKind::Pwsh => {
            let Some(exe) = resolve_program("pwsh", None, Some(&vars)) else {
                return ShellExecOutcome::Finished(shell_not_found_output(
                    "pwsh not found on PATH",
                ));
            };
            return run_explicit_powershell(
                &exe,
                "pwsh",
                command,
                cwd,
                &vars,
                timeout,
                cancel.as_deref(),
                options,
            );
        }
        ShellKind::PowerShell => {
            let Some(exe) = resolve_program("powershell", None, Some(&vars)) else {
                return ShellExecOutcome::Finished(shell_not_found_output(
                    "powershell not found on PATH",
                ));
            };
            return run_explicit_powershell(
                &exe,
                "powershell",
                command,
                cwd,
                &vars,
                timeout,
                cancel.as_deref(),
                options,
            );
        }
        ShellKind::PwshAuto => {
            let Some((program, exe)) = resolve_powershell_program(Some(&vars)) else {
                return ShellExecOutcome::Finished(shell_not_found_output(
                    "neither pwsh nor powershell found on PATH",
                ));
            };
            return run_explicit_powershell(
                &exe,
                program,
                command,
                cwd,
                &vars,
                timeout,
                cancel.as_deref(),
                options,
            );
        }
        ShellKind::Cmd => {
            let Some(exe) = resolve_program("cmd", None, Some(&vars)) else {
                return ShellExecOutcome::Finished(shell_not_found_output(
                    "cmd.exe not found on PATH",
                ));
            };
            return run_cmd_explicit(
                &exe,
                command,
                cwd,
                &vars,
                timeout,
                cancel.as_deref(),
                options,
            );
        }
    }

    if options.tty {
        return run_auto_conpty(
            command,
            cwd,
            vars,
            timeout,
            cancel.as_deref(),
            config,
            options,
        );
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
            // The in-process evaluator cannot hand off the rest of a line, so a line that may be
            // promoted to a job runs whole in one Git Bash process tree.
            !restricted
                && !invokes_unresolved_cmdlet(list, cwd, &vars)
                && (options.detach_on_timeout || gitbash::needs_bash(&line, list))
        }
        Err(_) => !gitbash::looks_like_powershell(command),
    };
    // Read-only lines that need no process. jq is a program of its own, so it goes here too.
    let inproc = !restricted && heredocs.is_empty() && (bash || command.starts_with("jq "));
    if let Some(answer) = inproc
        .then(|| run_inproc(command, cwd, &vars, timeout, cancel.as_deref(), config))
        .flatten()
    {
        return ShellExecOutcome::Finished(answer);
    }
    if let Some(root) = bash.then(gitbash::git_root).flatten() {
        return run_git_bash(
            &root,
            command,
            cwd,
            &vars,
            timeout,
            cancel.as_deref(),
            options,
        );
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
                options,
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
            options,
        );
    }

    // A hand-off here would drop whatever follows the yielded command, so only a lone one may yield.
    let lone =
        matches!(list.items.as_slice(), [item] if matches!(item.sequence, Sequence::Pipeline(_)));
    let detach_on_timeout = options.detach_on_timeout && lone;

    let mut ctx = ShellEnv {
        heredocs,
        cancel,
        pypool: pypool.cloned(),
        config: config.clone(),
        detach_on_timeout,
        interactive: detach_on_timeout && options.interactive,
        ..ShellEnv::new(cwd, vars, timeout)
    };

    let (code, stdout, mut stderr) = eval_list(&list, &mut ctx, None);
    let route = summarize_route(&ctx.routes);
    if let Some(yielded) = ctx.yielded.take() {
        return ShellExecOutcome::Yielded {
            yielded,
            prefix_stdout: stdout,
            prefix_stderr: stderr,
            route,
        };
    }
    if ctx.timed_out && options.detach_on_timeout && !ctx.cancelled {
        stderr.write_bytes(
            b"[AXI: detach_unsupported] in-process builtin or pipeline cannot be detached on timeout; use background=true or an explicit shell\n",
        );
        return ShellExecOutcome::Finished(ShellExecOutput {
            exit_code: 1,
            stdout,
            stderr,
            timed_out: false,
            cancelled: false,
            route,
        });
    }
    ShellExecOutcome::Finished(ShellExecOutput {
        exit_code: code,
        stdout,
        stderr,
        timed_out: ctx.timed_out,
        cancelled: ctx.cancelled,
        route,
    })
}

/// Longest time of an in-process attempt; a slower line runs in its normal route.
const INPROC_LIMIT: Duration = Duration::from_secs(1);

fn run_inproc(
    command: &str,
    cwd: &Path,
    vars: &BTreeMap<String, String>,
    timeout: Duration,
    cancel: Option<&AtomicBool>,
    config: &RuntimeConfig,
) -> Option<ShellExecOutput> {
    // Without Git Bash these lines have other results.
    gitbash::git_root()?;
    let end = Instant::now() + timeout.min(INPROC_LIMIT);
    let stop = move || Instant::now() >= end || cancel.is_some_and(|c| c.load(Ordering::SeqCst));
    let answer = fastline::run(command, cwd, vars, config, &stop)?;
    // The answer is in memory already: a temporary file would only cost time.
    let mut stdout = SpillBuffer::with_limits(answer.stdout.len(), DEFAULT_SPILL_MAX_BYTES);
    stdout.write_bytes(&answer.stdout);
    Some(ShellExecOutput {
        exit_code: answer.exit_code,
        stdout,
        stderr: SpillBuffer::new(),
        timed_out: false,
        cancelled: false,
        route: "inproc".to_string(),
    })
}

fn blocked_shell_output(stderr: String) -> ShellExecOutput {
    ShellExecOutput {
        exit_code: BLOCKED_EXIT_CODE,
        stdout: SpillBuffer::new(),
        stderr: SpillBuffer::from(stderr),
        timed_out: false,
        cancelled: false,
        route: "blocked".to_string(),
    }
}

fn shell_not_found_output(detail: &str) -> ShellExecOutput {
    ShellExecOutput {
        exit_code: SHELL_NOT_FOUND_EXIT_CODE,
        stdout: SpillBuffer::new(),
        stderr: SpillBuffer::from(format!("[AXI: shell_not_found] {detail}\n")),
        timed_out: false,
        cancelled: false,
        route: "shell-not-found".to_string(),
    }
}

fn map_process_outcome(
    outcome: std::io::Result<ProcessOutcome>,
    route: &str,
    program: impl std::fmt::Display,
) -> ShellExecOutcome {
    match outcome {
        Ok(ProcessOutcome::Finished(res)) => ShellExecOutcome::Finished(ShellExecOutput {
            exit_code: res.exit_code,
            stdout: res.stdout,
            stderr: res.stderr,
            timed_out: res.timed_out,
            cancelled: res.cancelled,
            route: route.to_string(),
        }),
        Ok(ProcessOutcome::Yielded(yielded)) => ShellExecOutcome::Yielded {
            yielded,
            prefix_stdout: SpillBuffer::new(),
            prefix_stderr: SpillBuffer::new(),
            route: route.to_string(),
        },
        Err(e) => ShellExecOutcome::Finished(ShellExecOutput {
            exit_code: SHELL_NOT_FOUND_EXIT_CODE,
            stdout: SpillBuffer::new(),
            stderr: SpillBuffer::from(format!("[AXI: spawn_error] {program}: {e}\n")),
            timed_out: false,
            cancelled: false,
            route: "spawn-error".to_string(),
        }),
    }
}

/// Runs a whole line in `ShellKind::Auto` mode inside a single native Windows ConPTY process tree.
#[allow(clippy::too_many_arguments)]
fn run_auto_conpty(
    command: &str,
    cwd: &Path,
    vars: BTreeMap<String, String>,
    timeout: Duration,
    cancel: Option<&AtomicBool>,
    config: &RuntimeConfig,
    options: EvalOptions,
) -> ShellExecOutcome {
    let plan = match plan_command(command, cwd, vars, ShellKind::Auto, true) {
        Ok(plan) => plan,
        Err(stderr) => {
            let route = if stderr.contains("[AXI: shell_not_found]") {
                "shell-not-found"
            } else {
                "spawn-error"
            };
            return ShellExecOutcome::Finished(ShellExecOutput {
                exit_code: SHELL_NOT_FOUND_EXIT_CODE,
                stdout: SpillBuffer::new(),
                stderr: SpillBuffer::from(stderr),
                timed_out: false,
                cancelled: false,
                route: route.to_string(),
            });
        }
    };
    if let Err(msg) = config.check_allowed_directory(&plan.cwd) {
        return ShellExecOutcome::Finished(blocked_shell_output(msg));
    }
    if let Some(matched) = config.find_blocked_in_invocation(&plan.program, &plan.args) {
        return ShellExecOutcome::Finished(blocked_shell_output(format_blocked_command_error(
            &matched,
        )));
    }
    map_process_outcome(
        run_command_or_yield(
            &plan.program,
            &plan.args,
            Some(&plan.cwd),
            Some(&plan.env),
            None,
            timeout,
            cancel,
            !options.detach_on_timeout,
            options.detach_on_timeout && (options.interactive || options.tty),
            options.tty_size(),
        ),
        "conpty",
        &plan.program,
    )
}

/// Runs a whole line in an explicitly selected PowerShell (`pwsh` or `powershell`) binary.
#[allow(clippy::too_many_arguments)]
fn run_explicit_powershell(
    exe: &Path,
    route: &str,
    command: &str,
    cwd: &Path,
    vars: &BTreeMap<String, String>,
    timeout: Duration,
    cancel: Option<&AtomicBool>,
    options: EvalOptions,
) -> ShellExecOutcome {
    let script = pwsh_script(command);
    let mut args: Vec<String> = vec!["-NoLogo".into(), "-NoProfile".into()];
    if !options.tty && !(options.detach_on_timeout && options.interactive) {
        args.push("-NonInteractive".into());
    }
    args.push("-Command".into());
    args.push(script);
    map_process_outcome(
        run_powershell(exe, &args, cwd, vars, timeout, cancel, options),
        route,
        exe.to_string_lossy(),
    )
}

/// Starts PowerShell with `args`, the script last, or hands the script to a waiting process.
fn run_powershell(
    exe: &Path,
    args: &[String],
    cwd: &Path,
    vars: &BTreeMap<String, String>,
    timeout: Duration,
    cancel: Option<&AtomicBool>,
    options: EvalOptions,
) -> std::io::Result<ProcessOutcome> {
    let keeps_stdin = options.detach_on_timeout && (options.interactive || options.tty);
    let pooled = (!options.tty && !keeps_stdin)
        .then(|| pwshpool::Call::new(exe, args, vars))
        .flatten();
    let deadline = Instant::now() + timeout;
    let warm = pooled
        .as_ref()
        .and_then(|call| call.start(cwd, deadline, cancel));
    let remaining = deadline.saturating_duration_since(Instant::now());
    let run = match warm {
        Some(worker) => Ok(finish_process_or_yield(
            worker,
            None,
            remaining,
            cancel,
            !options.detach_on_timeout,
            false,
        )),
        None => run_command_or_yield(
            &exe.to_string_lossy(),
            args,
            Some(cwd),
            Some(vars),
            None,
            remaining,
            cancel,
            !options.detach_on_timeout,
            keeps_stdin,
            options.tty_size(),
        ),
    };
    // After the script, so that it does not see the next process or share the processor with it.
    if let Some(call) = pooled {
        call.replenish();
    }
    run
}

/// Runs a whole line verbatim in `cmd.exe /D /S /C "<command>"`.
fn run_cmd_explicit(
    exe: &Path,
    command: &str,
    cwd: &Path,
    vars: &BTreeMap<String, String>,
    timeout: Duration,
    cancel: Option<&AtomicBool>,
    options: EvalOptions,
) -> ShellExecOutcome {
    map_process_outcome(
        run_cmd_verbatim_or_yield(
            exe,
            command,
            Some(cwd),
            Some(vars),
            timeout,
            cancel,
            !options.detach_on_timeout,
            options.detach_on_timeout && (options.interactive || options.tty),
            options.tty_size(),
        ),
        "cmd",
        exe.display(),
    )
}

/// Runs a whole line in Git Bash. The caller has already applied the safety checks.
fn run_git_bash(
    root: &Path,
    command: &str,
    cwd: &Path,
    vars: &BTreeMap<String, String>,
    timeout: Duration,
    cancel: Option<&AtomicBool>,
    options: EvalOptions,
) -> ShellExecOutcome {
    let call = gitbash::bash_call(root, command, vars);
    if options.tty && call.stdin.is_some() {
        return ShellExecOutcome::Finished(ShellExecOutput {
            exit_code: 127,
            stdout: SpillBuffer::new(),
            stderr: SpillBuffer::from(
                "[AXI: spawn_error] bash ConPTY script exceeds environment size limit\n"
                    .to_string(),
            ),
            timed_out: false,
            cancelled: false,
            route: "spawn-error".to_string(),
        });
    }
    let keeps_stdin = options.detach_on_timeout && (options.interactive || options.tty);
    let deadline = Instant::now() + timeout;
    // A waiting worker has no terminal, and its stdin ends before the script starts.
    let warm = (!options.tty && !keeps_stdin)
        .then(|| bashpool::start(&call, cwd, deadline, cancel))
        .flatten();
    let remaining = deadline.saturating_duration_since(Instant::now());
    let run = match warm {
        Some(worker) => Ok(finish_process_or_yield(
            worker,
            None,
            remaining,
            cancel,
            !options.detach_on_timeout,
            false,
        )),
        None => run_command_or_yield(
            &call.program,
            &call.args,
            Some(cwd),
            Some(&call.env),
            call.stdin.as_deref(),
            remaining,
            cancel,
            !options.detach_on_timeout,
            keeps_stdin,
            options.tty_size(),
        ),
    };
    map_process_outcome(run, "git-bash", &call.program)
}

/// `command` for `pwsh -Command`. Redirected pwsh writes in the OEM code page, which breaks accents, unless told UTF-8.
pub fn pwsh_script(command: &str) -> String {
    format!("[Console]::OutputEncoding=[Text.Encoding]::UTF8; {command}")
}

/// Resolves a PowerShell executable on `PATH`, preferring PowerShell 7 (`pwsh`) and falling back
/// to Windows PowerShell (`powershell`).
pub fn resolve_powershell_program(
    vars: Option<&BTreeMap<String, String>>,
) -> Option<(&'static str, PathBuf)> {
    ["pwsh", "powershell"]
        .into_iter()
        .find_map(|name| resolve_program(name, None, vars).map(|path| (name, path)))
}

#[allow(clippy::too_many_arguments)]
fn run_pwsh_fallback(
    command: &str,
    cwd: &Path,
    vars: &BTreeMap<String, String>,
    timeout: Duration,
    cancel: Option<&AtomicBool>,
    parse_error: Option<String>,
    config: &RuntimeConfig,
    options: EvalOptions,
) -> ShellExecOutcome {
    if let Err(msg) = config.check_allowed_directory(cwd) {
        return ShellExecOutcome::Finished(blocked_shell_output(msg));
    }
    if let Some(matched) = config.find_blocked_in_raw_command_line(command) {
        return ShellExecOutcome::Finished(blocked_shell_output(format_blocked_command_error(
            &matched,
        )));
    }

    let not_run = |stderr: String| {
        ShellExecOutcome::Finished(ShellExecOutput {
            exit_code: 2,
            stdout: SpillBuffer::new(),
            stderr: SpillBuffer::from(stderr),
            timed_out: false,
            cancelled: false,
            route: "parse-error".to_string(),
        })
    };
    let Some((program, exe)) = resolve_powershell_program(Some(vars)) else {
        return not_run(parse_error.unwrap_or_else(|| "[AXI: pwsh not found]\n".into()));
    };

    // Agents write bash redirections (`2>/dev/null`) out of habit; pwsh spells the sink `$null`.
    let script = pwsh_script(&command.replace("/dev/null", "$null"));
    let mut args: Vec<String> = vec!["-NoLogo".into(), "-NoProfile".into()];
    if !options.tty && !(options.detach_on_timeout && options.interactive) {
        args.push("-NonInteractive".into());
    }
    args.push("-Command".into());
    args.push(script);
    let run = run_powershell(&exe, &args, cwd, vars, timeout, cancel, options);
    match run {
        Ok(ProcessOutcome::Finished(res)) => {
            let mut stderr = res.stderr;
            if res.exit_code != 0 {
                if let Some(e) = parse_error {
                    stderr.write_bytes(b"[AXI: not POSIX-lite, ran via pwsh] ");
                    stderr.write_bytes(e.as_bytes());
                }
            }
            ShellExecOutcome::Finished(ShellExecOutput {
                exit_code: res.exit_code,
                stdout: res.stdout,
                stderr,
                timed_out: res.timed_out,
                cancelled: res.cancelled,
                route: "fallback".to_string(),
            })
        }
        Ok(ProcessOutcome::Yielded(yielded)) => ShellExecOutcome::Yielded {
            yielded,
            prefix_stdout: SpillBuffer::new(),
            prefix_stderr: SpillBuffer::new(),
            route: "fallback".to_string(),
        },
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

enum CommandInput<'a> {
    None,
    Bytes(&'a [u8]),
    File(File),
}

impl<'a> CommandInput<'a> {
    fn from_slice(stdin: Option<&'a [u8]>) -> Self {
        match stdin {
            Some(b) => Self::Bytes(b),
            None => Self::None,
        }
    }

    fn is_some(&self) -> bool {
        !matches!(self, Self::None)
    }

    fn try_clone(&self) -> Self {
        match self {
            Self::None => Self::None,
            Self::Bytes(b) => Self::Bytes(b),
            Self::File(f) => f.try_clone().map(Self::File).unwrap_or(Self::None),
        }
    }

    fn as_reader(&mut self) -> Option<InputReader<'_>> {
        match self {
            Self::None => None,
            Self::Bytes(b) => Some(InputReader::Bytes(Cursor::new(b))),
            Self::File(f) => Some(InputReader::File(f)),
        }
    }
}

enum InputReader<'a> {
    Bytes(Cursor<&'a [u8]>),
    File(&'a mut File),
}

impl Read for InputReader<'_> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        match self {
            Self::Bytes(c) => c.read(buf),
            Self::File(f) => f.read(buf),
        }
    }
}

enum CommandOutput<'a> {
    Spill(&'a mut SpillBuffer),
    File(File),
    Redirect {
        file: File,
        error: Option<io::Error>,
    },
}

impl Write for CommandOutput<'_> {
    fn write(&mut self, data: &[u8]) -> io::Result<usize> {
        match self {
            Self::Spill(buf) => buf.write(data),
            Self::File(file) => file.write(data),
            Self::Redirect { file, error } => {
                let result = match file.write(data) {
                    Ok(0) if !data.is_empty() => Err(io::Error::from(io::ErrorKind::WriteZero)),
                    result => result,
                };
                if let Err(err) = &result {
                    if err.kind() != io::ErrorKind::Interrupted && error.is_none() {
                        *error = Some(io::Error::new(err.kind(), err.to_string()));
                    }
                }
                result
            }
        }
    }

    fn flush(&mut self) -> io::Result<()> {
        match self {
            Self::Spill(buf) => buf.flush(),
            Self::File(file) => file.flush(),
            Self::Redirect { file, error } => match file.flush() {
                Err(err) => {
                    if error.is_none() {
                        *error = Some(io::Error::new(err.kind(), err.to_string()));
                    }
                    Err(err)
                }
                ok => ok,
            },
        }
    }
}

impl CommandOutput<'_> {
    fn write_all_ignore_broken_pipe(&mut self, data: &[u8]) {
        let _ = self.write_all(data);
    }

    /// Moves `src` in O(1) when this sink is an empty [`CommandOutput::Spill`], otherwise streams
    /// its bytes in 8 KiB chunks without loading spilled output into RAM.
    fn consume_spill_ignore_broken_pipe(&mut self, mut src: SpillBuffer) {
        if src.is_empty() {
            return;
        }
        if let Self::Spill(dst) = self {
            if dst.is_empty() {
                **dst = src;
                return;
            }
        }
        let _ = src.copy_to(self);
    }

    fn as_writer(&mut self) -> &mut dyn Write {
        self
    }

    fn try_clone_file(&self) -> io::Result<Option<File>> {
        match self {
            Self::File(f) => f.try_clone().map(Some),
            Self::Spill(_) | Self::Redirect { .. } => Ok(None),
        }
    }

    fn finish_redirect(mut self) -> Option<io::Error> {
        let _ = self.flush();
        if let Self::Redirect { file, error } = self {
            let close_error = axish_win32::close_file(file).err();
            error.or(close_error)
        } else {
            None
        }
    }
}

fn eval_list(
    list: &SequentialList,
    ctx: &mut ShellEnv,
    stdin: Option<&[u8]>,
) -> (i32, SpillBuffer, SpillBuffer) {
    let mut out_all = SpillBuffer::new();
    let mut err_all = SpillBuffer::new();
    let code = eval_list_io(
        list,
        ctx,
        CommandInput::from_slice(stdin),
        &mut CommandOutput::Spill(&mut out_all),
        &mut CommandOutput::Spill(&mut err_all),
    );
    (code, out_all, err_all)
}

fn eval_list_io(
    list: &SequentialList,
    ctx: &mut ShellEnv,
    stdin: CommandInput<'_>,
    stdout: &mut CommandOutput<'_>,
    stderr: &mut CommandOutput<'_>,
) -> i32 {
    if list.items.len() == 1 {
        return eval_sequence_io(&list.items[0].sequence, ctx, stdin, stdout, stderr);
    }
    let mut last_code = 0;
    for item in &list.items {
        let code = eval_sequence_io(&item.sequence, ctx, stdin.try_clone(), stdout, stderr);
        last_code = code;
        if ctx.stopped() {
            break;
        }
    }
    last_code
}

fn eval_sequence_io(
    seq: &Sequence,
    ctx: &mut ShellEnv,
    stdin: CommandInput<'_>,
    stdout: &mut CommandOutput<'_>,
    stderr: &mut CommandOutput<'_>,
) -> i32 {
    match seq {
        Sequence::ShellVar(var) => {
            let code = ctx.assign(var);
            if !ctx.substitution_stderr.is_empty() {
                let sub_err = std::mem::take(&mut ctx.substitution_stderr);
                stderr.write_all_ignore_broken_pipe(&sub_err);
            }
            code
        }
        Sequence::Pipeline(p) => eval_pipeline_io(p, ctx, stdin, stdout, stderr),
        Sequence::BooleanList(b) => {
            // The tree leans to the right (`a && (b || c)`), but bash reads from left to right:
            // each operator looks at the exit code of the last command that ran.
            let mut code = eval_sequence_io(&b.current, ctx, stdin.try_clone(), stdout, stderr);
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
                    code = eval_sequence_io(step, ctx, stdin.try_clone(), stdout, stderr);
                }
                let Some(next) = rest else { break };
                list = next;
            }
            code
        }
    }
}

struct StageOutcome {
    exit_code: i32,
    routes: Vec<String>,
    timed_out: bool,
    cancelled: bool,
    blocked: bool,
}

fn eval_pipeline_io(
    pipeline: &Pipeline,
    ctx: &mut ShellEnv,
    stdin: CommandInput<'_>,
    stdout: &mut CommandOutput<'_>,
    stderr: &mut CommandOutput<'_>,
) -> i32 {
    let stages = flatten_pipeline(&pipeline.inner);
    if stages.is_empty() {
        ctx.last_pipestatus.clear();
        ctx.last_exit = 0;
        return 0;
    }

    // Single-stage fast path: run directly without spawning pipeline coordinator threads.
    if stages.len() == 1 {
        let (cmd, _) = stages[0];
        let outer = ctx.captured;
        ctx.captured |= writes_to_file(cmd);
        let mut code = eval_command_io(cmd, ctx, stdin, stdout, stderr);
        ctx.captured = outer;
        ctx.last_pipestatus = vec![code];
        if pipeline.negated {
            code = i32::from(code == 0);
        }
        ctx.last_exit = code;
        return code;
    }

    let num_stages = stages.len();
    let mut inter_pipes = Vec::with_capacity(num_stages - 1);
    for _ in 0..(num_stages - 1) {
        match os_pipe::pipe() {
            Ok(pair) => inter_pipes.push(pair),
            Err(e) => {
                stderr.write_all_ignore_broken_pipe(
                    format!("axish: failed to create pipe: {e}\n").as_bytes(),
                );
                ctx.last_exit = 1;
                return 1;
            }
        }
    }

    // Prepare final stdout pipe if the caller expects an in-memory buffer; otherwise stream
    // directly into the caller's File handle.
    let (final_out_file, out_reader_opt) = match stdout.try_clone_file() {
        Ok(Some(f)) => (f, None),
        Ok(None) => match os_pipe::pipe() {
            Ok((r, w)) => (w.into_file(), Some(r)),
            Err(e) => {
                stderr.write_all_ignore_broken_pipe(
                    format!("axish: failed to create stdout pipe: {e}\n").as_bytes(),
                );
                ctx.last_exit = 1;
                return 1;
            }
        },
        Err(e) => {
            stderr.write_all_ignore_broken_pipe(
                format!("axish: failed to duplicate stdout handle: {e}\n").as_bytes(),
            );
            ctx.last_exit = 1;
            return 1;
        }
    };

    // Prepare shared stderr pipe for normal stages (non-`|&`).
    let (shared_err_file, err_reader_opt) = match stderr.try_clone_file() {
        Ok(Some(f)) => (f, None),
        Ok(None) => match os_pipe::pipe() {
            Ok((r, w)) => (w.into_file(), Some(r)),
            Err(e) => {
                stderr.write_all_ignore_broken_pipe(
                    format!("axish: failed to create stderr pipe: {e}\n").as_bytes(),
                );
                ctx.last_exit = 1;
                return 1;
            }
        },
        Err(e) => {
            stderr.write_all_ignore_broken_pipe(
                format!("axish: failed to duplicate stderr handle: {e}\n").as_bytes(),
            );
            ctx.last_exit = 1;
            return 1;
        }
    };

    // If stage 0 receives borrowed bytes, feed them through an OS pipe on a scoped thread.
    let (stage0_input, stdin_feeder) = match stdin {
        CommandInput::None => (CommandInput::None, None),
        CommandInput::File(f) => (CommandInput::File(f), None),
        CommandInput::Bytes(slice) => match os_pipe::pipe() {
            Ok((r, w)) => (CommandInput::File(r.into_file()), Some((w, slice))),
            Err(e) => {
                stderr.write_all_ignore_broken_pipe(
                    format!("axish: failed to create stdin pipe: {e}\n").as_bytes(),
                );
                ctx.last_exit = 1;
                return 1;
            }
        },
    };

    // Pre-wire each stage's owned stdin/stdout/stderr handles before spawning so the parent
    // drops every unused pipe handle immediately.
    let mut stage_specs: Vec<(&Command, ShellEnv, CommandInput<'static>, File, File)> =
        Vec::with_capacity(num_stages);

    let mut cur_in: CommandInput<'static> = match stage0_input {
        CommandInput::None => CommandInput::None,
        CommandInput::File(f) => CommandInput::File(f),
        CommandInput::Bytes(_) => unreachable!("bytes converted to pipe above"),
    };
    let mut pipe_iter = inter_pipes.into_iter();
    let mut final_out_opt = Some(final_out_file);

    for (idx, (cmd, pipe_op)) in stages.iter().enumerate() {
        let is_last = idx + 1 == num_stages;
        let (stage_out, next_in) = if !is_last {
            let (next_r, cur_w) = pipe_iter.next().expect("inter-stage pipe");
            (
                cur_w.into_file(),
                Some(CommandInput::File(next_r.into_file())),
            )
        } else {
            (final_out_opt.take().expect("final stdout handle"), None)
        };

        let stage_err = if !is_last && matches!(pipe_op, Some(PipeSequenceOperator::StdoutStderr)) {
            match stage_out.try_clone() {
                Ok(cloned) => cloned,
                Err(e) => {
                    stderr.write_all_ignore_broken_pipe(
                        format!("axish: failed to duplicate |& pipe handle: {e}\n").as_bytes(),
                    );
                    ctx.last_exit = 1;
                    return 1;
                }
            }
        } else {
            match shared_err_file.try_clone() {
                Ok(cloned) => cloned,
                Err(e) => {
                    stderr.write_all_ignore_broken_pipe(
                        format!("axish: failed to duplicate stderr handle: {e}\n").as_bytes(),
                    );
                    ctx.last_exit = 1;
                    return 1;
                }
            }
        };

        let captured = ctx.captured || !is_last || writes_to_file(cmd);
        let sub = ctx.fork_subshell(captured);
        stage_specs.push((cmd, sub, cur_in, stage_out, stage_err));
        cur_in = next_in.unwrap_or(CommandInput::None);
    }

    // Close the coordinator's own copy of the shared stderr write end immediately so the
    // stderr drainer observes EOF as soon as all stages finish.
    drop(shared_err_file);

    let (outcomes, collected_out, collected_err) = thread::scope(|s| {
        let feeder_handle = stdin_feeder.map(|(mut w, slice)| {
            s.spawn(move || {
                let _ = w.write_all(slice);
                let _ = w.flush();
            })
        });

        let out_handle = out_reader_opt.map(|mut r| {
            s.spawn(move || {
                let mut buf = SpillBuffer::new();
                let _ = buf.drain_reader(&mut r);
                buf
            })
        });

        let err_handle = err_reader_opt.map(|mut r| {
            s.spawn(move || {
                let mut buf = SpillBuffer::new();
                let _ = buf.drain_reader(&mut r);
                buf
            })
        });

        let stage_handles: Vec<_> = stage_specs
            .into_iter()
            .map(|(cmd, mut sub, stage_in, stage_out_file, stage_err_file)| {
                s.spawn(move || {
                    let mut out = CommandOutput::File(stage_out_file);
                    let mut err = CommandOutput::File(stage_err_file);
                    let exit_code = eval_command_io(cmd, &mut sub, stage_in, &mut out, &mut err);
                    // Drop handles explicitly before returning so downstream sees EOF and
                    // upstream sees broken pipe immediately.
                    drop(out);
                    drop(err);
                    StageOutcome {
                        exit_code,
                        routes: sub.routes,
                        timed_out: sub.timed_out,
                        cancelled: sub.cancelled,
                        blocked: sub.blocked,
                    }
                })
            })
            .collect();

        let mut outcomes = Vec::with_capacity(stage_handles.len());
        for handle in stage_handles {
            match handle.join() {
                Ok(outcome) => outcomes.push(outcome),
                Err(_) => outcomes.push(StageOutcome {
                    exit_code: 1,
                    routes: Vec::new(),
                    timed_out: false,
                    cancelled: false,
                    blocked: false,
                }),
            }
        }

        if let Some(h) = feeder_handle {
            let _ = h.join();
        }
        let out_buf = out_handle.and_then(|h| h.join().ok());
        let err_buf = err_handle.and_then(|h| h.join().ok());
        (outcomes, out_buf, err_buf)
    });

    if let Some(buf) = collected_out {
        stdout.consume_spill_ignore_broken_pipe(buf);
    }
    if let Some(buf) = collected_err {
        stderr.consume_spill_ignore_broken_pipe(buf);
    }

    let mut stage_codes = Vec::with_capacity(outcomes.len());
    for outcome in outcomes {
        stage_codes.push(outcome.exit_code);
        ctx.routes.extend(outcome.routes);
        ctx.timed_out |= outcome.timed_out;
        ctx.cancelled |= outcome.cancelled;
        ctx.blocked |= outcome.blocked;
    }

    let mut last_code = if ctx.cancelled {
        130
    } else if ctx.timed_out {
        124
    } else {
        *stage_codes.last().unwrap_or(&0)
    };
    ctx.last_pipestatus = stage_codes;
    if pipeline.negated && !ctx.cancelled && !ctx.timed_out {
        last_code = i32::from(last_code == 0);
    }
    ctx.last_exit = last_code;
    last_code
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

fn open_redirect_file(path: &Path, append: bool) -> io::Result<File> {
    let mut opts = OpenOptions::new();
    opts.create(true).write(true);
    if append {
        opts.append(true);
    } else {
        opts.truncate(true);
    }
    opts.open(path)
}

fn format_redirect_open_error(path: &Path, e: &io::Error) -> String {
    let hint = if e.raw_os_error() == Some(32) {
        describe_file_locks(path)
            .map(|l| format!(" [locked by: {l}]"))
            .unwrap_or_default()
    } else {
        String::new()
    };
    format!("axish: {}: {e}{hint}\n", path.display())
}

fn eval_command_io<'o, 'e>(
    cmd: &Command,
    ctx: &mut ShellEnv,
    mut effective_stdin: CommandInput<'_>,
    stdout: &mut CommandOutput<'o>,
    stderr: &mut CommandOutput<'e>,
) -> i32 {
    let stderr_start = match stderr {
        CommandOutput::Spill(buf) => buf.len(),
        CommandOutput::File(_) | CommandOutput::Redirect { .. } => 0,
    };
    if let Some(ref redir) = cmd.redirect {
        if let RedirectOp::Input(RedirectOpInput::Redirect) = redir.op {
            if let IoFile::Word(ref w) = redir.io_file {
                let raw_path = expand_text(w.parts(), ctx);
                let path = resolve_shell_path(&ctx.cwd, &raw_path);
                match File::open(&path) {
                    Ok(file) => effective_stdin = CommandInput::File(file),
                    Err(e) => {
                        stderr.write_all_ignore_broken_pipe(
                            format!("axish: {}: {e}\n", path.display()).as_bytes(),
                        );
                        ctx.last_exit = 1;
                        return 1;
                    }
                }
            }
        }
    }

    let mut redir_out_file: Option<CommandOutput<'o>> = None;
    let mut redir_err_file: Option<CommandOutput<'e>> = None;
    let mut redir_path = None;
    let mut merge_err_to_out = false;
    let mut merge_out_to_err = false;
    let mut temp_buf = SpillBuffer::new();

    if let Some(ref redir) = cmd.redirect {
        if let RedirectOp::Output(ref out_op) = redir.op {
            let append = matches!(out_op, RedirectOpOutput::Append);
            match (&redir.maybe_fd, &redir.io_file) {
                (Some(RedirectFd::Fd(2)), IoFile::Fd(1)) => match stdout.try_clone_file() {
                    Ok(Some(f)) => redir_err_file = Some(CommandOutput::File(f)),
                    Ok(None) => merge_err_to_out = true,
                    Err(e) => {
                        stderr
                            .write_all_ignore_broken_pipe(format!("axish: 2>&1: {e}\n").as_bytes());
                        ctx.last_exit = 1;
                        return 1;
                    }
                },
                (Some(RedirectFd::Fd(1)) | None, IoFile::Fd(2)) => match stderr.try_clone_file() {
                    Ok(Some(f)) => redir_out_file = Some(CommandOutput::File(f)),
                    Ok(None) => merge_out_to_err = true,
                    Err(e) => {
                        stderr
                            .write_all_ignore_broken_pipe(format!("axish: 1>&2: {e}\n").as_bytes());
                        ctx.last_exit = 1;
                        return 1;
                    }
                },
                (fd, IoFile::Word(ref w)) => {
                    let raw_path = expand_text(w.parts(), ctx);
                    let path = resolve_shell_path(&ctx.cwd, &raw_path);
                    match open_redirect_file(&path, append) {
                        Ok(file) => {
                            redir_path = Some(path.clone());
                            match fd {
                                Some(RedirectFd::Fd(2)) => {
                                    redir_err_file =
                                        Some(CommandOutput::Redirect { file, error: None });
                                }
                                Some(RedirectFd::StdoutStderr) => match file.try_clone() {
                                    Ok(file2) => {
                                        redir_out_file =
                                            Some(CommandOutput::Redirect { file, error: None });
                                        redir_err_file = Some(CommandOutput::Redirect {
                                            file: file2,
                                            error: None,
                                        });
                                    }
                                    Err(e) => {
                                        stderr.write_all_ignore_broken_pipe(
                                            format_redirect_open_error(&path, &e).as_bytes(),
                                        );
                                        ctx.last_exit = 1;
                                        return 1;
                                    }
                                },
                                _ => {
                                    redir_out_file =
                                        Some(CommandOutput::Redirect { file, error: None });
                                }
                            }
                        }
                        Err(e) => {
                            stderr.write_all_ignore_broken_pipe(
                                format_redirect_open_error(&path, &e).as_bytes(),
                            );
                            ctx.last_exit = 1;
                            return 1;
                        }
                    }
                }
                _ => {}
            }
        }
    }

    let mut code = if merge_err_to_out {
        let mut temp_err = CommandOutput::Spill(&mut temp_buf);
        let eff_out = redir_out_file.as_mut().unwrap_or(stdout);
        run_command_inner(&cmd.inner, ctx, effective_stdin, eff_out, &mut temp_err)
    } else if merge_out_to_err {
        let mut temp_out = CommandOutput::Spill(&mut temp_buf);
        let eff_err = redir_err_file.as_mut().unwrap_or(stderr);
        run_command_inner(&cmd.inner, ctx, effective_stdin, &mut temp_out, eff_err)
    } else {
        let eff_out = redir_out_file.as_mut().unwrap_or(stdout);
        let eff_err = redir_err_file.as_mut().unwrap_or(stderr);
        run_command_inner(&cmd.inner, ctx, effective_stdin, eff_out, eff_err)
    };

    for output in [redir_out_file, redir_err_file].into_iter().flatten() {
        if let Some(err) = output.finish_redirect() {
            let path = redir_path
                .as_deref()
                .unwrap_or_else(|| Path::new("redirect"));
            stderr.write_all_ignore_broken_pipe(
                format!("axish: {}: {err}\n", path.display()).as_bytes(),
            );
            code = 1;
        }
    }

    if merge_err_to_out && !temp_buf.is_empty() {
        stdout.consume_spill_ignore_broken_pipe(temp_buf);
    } else if merge_out_to_err && !temp_buf.is_empty() {
        stderr.consume_spill_ignore_broken_pipe(temp_buf);
    }

    // Bash expands the words before it redirects the command.
    if !ctx.substitution_stderr.is_empty() {
        let sub_err = std::mem::take(&mut ctx.substitution_stderr);
        match stderr {
            CommandOutput::Spill(buf) => {
                buf.insert_or_append(stderr_start, &sub_err);
            }
            CommandOutput::File(_) | CommandOutput::Redirect { .. } => {
                stderr.write_all_ignore_broken_pipe(&sub_err);
            }
        }
    }

    ctx.last_exit = code;
    code
}

fn run_command_inner(
    inner: &CommandInner,
    ctx: &mut ShellEnv,
    stdin: CommandInput<'_>,
    stdout: &mut CommandOutput<'_>,
    stderr: &mut CommandOutput<'_>,
) -> i32 {
    match inner {
        CommandInner::Simple(simple) => eval_simple_command_io(simple, ctx, stdin, stdout, stderr),
        CommandInner::Subshell(list) => {
            ctx.subshell(|sub| eval_list_io(list, sub, stdin, stdout, stderr))
        }
    }
}

fn eval_simple_command_io(
    simple: &SimpleCommand,
    ctx: &mut ShellEnv,
    stdin: CommandInput<'_>,
    stdout: &mut CommandOutput<'_>,
    stderr: &mut CommandOutput<'_>,
) -> i32 {
    if ctx.budget().is_none() {
        return ctx.stop_code();
    }
    if simple.args.is_empty() {
        let mut code = 0;
        for var in &simple.env_vars {
            code = ctx.assign(var);
        }
        return code;
    }
    let mut env = ctx.exported();
    for var in &simple.env_vars {
        let value = expand_text(var.value.parts(), ctx);
        env.insert(var.name.clone(), value);
    }
    let words = expand_args(simple, ctx);
    run_words_io(&words, &env, ctx, stdin, stdout, stderr)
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

fn run_words_io(
    words: &[String],
    env: &BTreeMap<String, String>,
    ctx: &mut ShellEnv,
    mut stdin: CommandInput<'_>,
    stdout: &mut CommandOutput<'_>,
    stderr: &mut CommandOutput<'_>,
) -> i32 {
    let Some((cmd, args)) = words.split_first() else {
        return 0;
    };
    if let Some(matched) = ctx.config.find_blocked_in_invocation(cmd, args) {
        ctx.blocked = true;
        ctx.routes.push("blocked".to_string());
        stderr.write_all_ignore_broken_pipe(format_blocked_command_error(&matched).as_bytes());
        return BLOCKED_EXIT_CODE;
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
        ":" => 0,
        heredoc::HEREDOC => {
            let number = args.first().and_then(|n| n.parse::<usize>().ok());
            let body = number.and_then(|n| ctx.heredocs.get(n)).cloned();
            if let Some(body) = body {
                stdout.write_all_ignore_broken_pipe(body.as_bytes());
            }
            0
        }
        "cd" => {
            ctx.routes.push("builtin".to_string());
            let mut fail = |why: String| {
                stderr.write_all_ignore_broken_pipe(format!("cd: {why}\n").as_bytes());
                1
            };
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
                        stderr.write_all_ignore_broken_pipe(msg.as_bytes());
                        return BLOCKED_EXIT_CODE;
                    }
                    let old = with_slashes(&ctx.cwd);
                    ctx.vars.insert("OLDPWD".to_string(), old);
                    ctx.vars.insert("PWD".to_string(), with_slashes(&clean));
                    if back {
                        stdout.write_all_ignore_broken_pipe(
                            format!("{}\n", clean.display()).as_bytes(),
                        );
                    }
                    ctx.cwd = clean;
                    0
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
            0
        }
        "unset" => {
            ctx.routes.push("builtin".to_string());
            for a in args {
                ctx.vars.remove(a);
                ctx.unexported.remove(a);
            }
            0
        }
        "exit" => {
            ctx.routes.push("builtin".to_string());
            ctx.exited = true;
            args.first().map_or(ctx.last_exit, |code| {
                code.parse::<i32>().map_or(2, |code| code & 0xff)
            })
        }
        "sleep" if gitbash::sleep_time(args).is_some() => {
            ctx.routes.push("builtin".to_string());
            let end = Instant::now() + gitbash::sleep_time(args).unwrap_or_default();
            loop {
                let left = end.saturating_duration_since(Instant::now());
                if left.is_zero() {
                    return 0;
                }
                let Some(budget) = ctx.budget() else {
                    return ctx.stop_code();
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
            let code = run_words_io(command, env, ctx, stdin, stdout, stderr);
            let own_limit = ctx.deadline < outer;
            ctx.deadline = outer;
            if ctx.timed_out && own_limit {
                ctx.timed_out = false;
                return 124;
            }
            code
        }
        _ if is_python(&name) => {
            // Windows Python has no `python3.exe`.
            let known = |name: &str| resolve_program(name, Some(&ctx.cwd), Some(env)).is_some();
            let python = if name == "python3" && !known(cmd) {
                "python"
            } else {
                cmd
            };
            if !ctx.interactive {
                if let Some(pool) = ctx.pypool.clone() {
                    if let Some(job_spec) = parse_python_fastpath(python, args, stdin.is_some()) {
                        let Some(budget) = ctx.budget() else {
                            return ctx.stop_code();
                        };
                        let py_stdin = match stdin {
                            CommandInput::None => PythonStdin::None,
                            CommandInput::Bytes(b) => PythonStdin::Bytes(b),
                            CommandInput::File(f) => PythonStdin::File(f),
                        };
                        let kill_on_timeout = !(ctx.detach_on_timeout && !ctx.captured);
                        match pool.try_execute_or_yield(
                            &job_spec,
                            &ctx.cwd,
                            env,
                            py_stdin,
                            budget,
                            ctx.cancel_flag(),
                            kill_on_timeout,
                        ) {
                            Ok(outcome) => {
                                ctx.routes.push("python-warm".to_string());
                                match outcome {
                                    ProcessOutcome::Finished(res) => {
                                        ctx.timed_out |= res.timed_out;
                                        ctx.cancelled |= res.cancelled;
                                        stdout.consume_spill_ignore_broken_pipe(res.stdout);
                                        stderr.consume_spill_ignore_broken_pipe(res.stderr);
                                        return res.exit_code;
                                    }
                                    ProcessOutcome::Yielded(yielded) => {
                                        ctx.yielded = Some(yielded);
                                        return 0;
                                    }
                                }
                            }
                            Err(returned_stdin) => {
                                stdin = match returned_stdin {
                                    PythonStdin::None => CommandInput::None,
                                    PythonStdin::Bytes(b) => CommandInput::Bytes(b),
                                    PythonStdin::File(f) => CommandInput::File(f),
                                };
                            }
                        }
                    }
                }
            }
            ctx.fallback_used = true;
            run_external_with_job_io(python, args, env, stdin, stdout, stderr, ctx)
        }
        "find" => {
            let stop = ctx.stop_fn();
            match find::run_find_stream(args, &ctx.cwd, stdout.as_writer(), &stop) {
                StreamBuiltinOutcome::Handled { exit_code, route } => {
                    ctx.routes.push(route.to_string());
                    if ctx.budget().is_none() {
                        return ctx.stop_code();
                    }
                    exit_code
                }
                StreamBuiltinOutcome::Fallback => {
                    run_external_with_job_io(cmd, args, env, stdin, stdout, stderr, ctx)
                }
            }
        }
        _ if is_text_tool(cmd) => {
            // GNU grep decides binary handling from buffered input, including bytes after a
            // matching line. Delegate before reading so the real tool receives every byte.
            if stdin.is_some() && text::grep_reads_stdin(cmd, args) {
                return run_external_with_job_io(cmd, args, env, stdin, stdout, stderr, ctx);
            }
            let stop = ctx.stop_fn();
            let outcome = {
                let mut reader = stdin.as_reader();
                text::run_stream(
                    cmd,
                    args,
                    &ctx.cwd,
                    reader.as_mut().map(|r| r as &mut dyn Read),
                    stdout.as_writer(),
                    stderr.as_writer(),
                    &stop,
                )
            };
            match outcome {
                StreamBuiltinOutcome::Handled { exit_code, route } => {
                    ctx.routes.push(route.to_string());
                    if ctx.budget().is_none() {
                        return ctx.stop_code();
                    }
                    exit_code
                }
                StreamBuiltinOutcome::Fallback => {
                    run_external_with_job_io(cmd, args, env, stdin, stdout, stderr, ctx)
                }
            }
        }
        _ => {
            let stop = ctx.stop_fn();
            let outcome = {
                let mut reader = stdin.as_reader();
                try_run_builtin_stream(
                    cmd,
                    if plain_ls.is_empty() { args } else { &plain_ls },
                    &ctx.cwd,
                    env,
                    reader.as_mut().map(|r| r as &mut dyn Read),
                    stdout.as_writer(),
                    stderr.as_writer(),
                    &stop,
                )
            };
            match outcome {
                StreamBuiltinOutcome::Handled { exit_code, route } => {
                    ctx.routes.push(route.to_string());
                    if ctx.budget().is_none() {
                        return ctx.stop_code();
                    }
                    exit_code
                }
                StreamBuiltinOutcome::Fallback => {
                    if name == "rg" {
                        ctx.fallback_used = true;
                    }
                    run_external_with_job_io(cmd, args, env, stdin, stdout, stderr, ctx)
                }
            }
        }
    }
}

fn run_external_with_job_io(
    cmd: &str,
    args: &[String],
    env: &BTreeMap<String, String>,
    stdin: CommandInput<'_>,
    stdout: &mut CommandOutput<'_>,
    stderr: &mut CommandOutput<'_>,
    ctx: &mut ShellEnv,
) -> i32 {
    let Some(budget) = ctx.budget() else {
        return ctx.stop_code();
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

    let can_detach = ctx.detach_on_timeout && !ctx.captured;

    // Wire stdin directly through OS handles when file-backed, attach a writable pipe when
    // interactive detach is requested, or feed borrowed bytes over a pipe.
    let (in_stdio, in_feeder, stdin_for_yield) = match stdin {
        CommandInput::None if can_detach && ctx.interactive => match os_pipe::pipe() {
            Ok((r, w)) => (ChildStdio::Handle(r.into_file()), None, Some(w.into_file())),
            Err(e) => {
                ctx.routes.push("spawn-error".to_string());
                stderr.write_all_ignore_broken_pipe(
                    format!("[AXI: spawn_error] {program}: {e}\n").as_bytes(),
                );
                return 127;
            }
        },
        CommandInput::None => (ChildStdio::Null, None, None),
        CommandInput::File(f) => (ChildStdio::Handle(f), None, None),
        CommandInput::Bytes(slice) => match os_pipe::pipe() {
            Ok((r, w)) => (ChildStdio::Handle(r.into_file()), Some((w, slice)), None),
            Err(e) => {
                ctx.routes.push("spawn-error".to_string());
                stderr.write_all_ignore_broken_pipe(
                    format!("[AXI: spawn_error] {program}: {e}\n").as_bytes(),
                );
                return 127;
            }
        },
    };

    // Wire stdout directly through OS handles when file-backed, or drain into memory when buffered.
    let (out_stdio, out_reader) = match stdout.try_clone_file() {
        Ok(Some(f)) => (ChildStdio::Handle(f), None),
        Ok(None) => match os_pipe::pipe() {
            Ok((r, w)) => (ChildStdio::Handle(w.into_file()), Some(r)),
            Err(e) => {
                ctx.routes.push("spawn-error".to_string());
                stderr.write_all_ignore_broken_pipe(
                    format!("[AXI: spawn_error] {program}: {e}\n").as_bytes(),
                );
                return 127;
            }
        },
        Err(e) => {
            ctx.routes.push("spawn-error".to_string());
            stderr.write_all_ignore_broken_pipe(
                format!("[AXI: spawn_error] {program}: {e}\n").as_bytes(),
            );
            return 127;
        }
    };

    // Wire stderr directly through OS handles when file-backed, or drain into memory when buffered.
    let (err_stdio, err_reader) = match stderr.try_clone_file() {
        Ok(Some(f)) => (ChildStdio::Handle(f), None),
        Ok(None) => match os_pipe::pipe() {
            Ok((r, w)) => (ChildStdio::Handle(w.into_file()), Some(r)),
            Err(e) => {
                ctx.routes.push("spawn-error".to_string());
                stderr.write_all_ignore_broken_pipe(
                    format!("[AXI: spawn_error] {program}: {e}\n").as_bytes(),
                );
                return 127;
            }
        },
        Err(e) => {
            ctx.routes.push("spawn-error".to_string());
            stderr.write_all_ignore_broken_pipe(
                format!("[AXI: spawn_error] {program}: {e}\n").as_bytes(),
            );
            return 127;
        }
    };

    let child = match spawn_with_stdio_in_job(
        &program,
        args,
        Some(&ctx.cwd),
        Some(env),
        in_stdio,
        out_stdio,
        err_stdio,
        None,
    ) {
        Ok(c) => c,
        Err(e) => {
            ctx.routes.push("spawn-error".to_string());
            stderr.write_all_ignore_broken_pipe(
                format!("[AXI: spawn_error] {program}: {e}\n").as_bytes(),
            );
            return 127;
        }
    };

    let cancel_flag = ctx.cancel_flag();
    if can_detach {
        let mut io_threads = Vec::new();
        if let Some((mut w, slice)) = in_feeder {
            let owned = slice.to_vec();
            io_threads.push(thread::spawn(move || {
                let _ = w.write_all(&owned);
                let _ = w.flush();
            }));
        }
        let capture = OutputCapture::new();
        if let Some(r) = out_reader {
            io_threads.push(capture.spawn_reader(r.into_file(), false));
        }
        if let Some(r) = err_reader {
            io_threads.push(capture.spawn_reader(r.into_file(), true));
        }

        let outcome = wait_or_yield(&child.process, &child.job, budget, cancel_flag, false);
        ctx.routes.push(if ctx.fallback_used {
            "fallback".to_string()
        } else {
            "external".to_string()
        });
        return match outcome {
            WaitOutcome::Yielded => {
                ctx.yielded = Some(YieldedProcess {
                    process: child.process,
                    job: child.job,
                    stdin: stdin_for_yield,
                    pty: None,
                    capture,
                    stdin_cancel: None,
                    io_threads,
                });
                0
            }
            other => {
                let (exit_code, timed_out, cancelled) = match other {
                    WaitOutcome::Exited(code) => (code, false, false),
                    WaitOutcome::TimedOut => (124, true, false),
                    WaitOutcome::Cancelled => (CANCELLED_EXIT_CODE, false, true),
                    WaitOutcome::Yielded => unreachable!(),
                };
                drop(stdin_for_yield);
                drop(child.process);
                drop(child.job);
                for h in io_threads {
                    let _ = h.join();
                }
                let (out_buf, err_buf) = capture.take_spill_buffers();
                stdout.consume_spill_ignore_broken_pipe(out_buf);
                stderr.consume_spill_ignore_broken_pipe(err_buf);
                ctx.timed_out |= timed_out;
                ctx.cancelled |= cancelled;
                exit_code
            }
        };
    }

    let (exit_code, timed_out, cancelled) = thread::scope(|s| {
        let in_handle = in_feeder.map(|(mut w, slice)| {
            s.spawn(move || {
                let _ = w.write_all(slice);
                let _ = w.flush();
            })
        });
        let out_handle = out_reader.map(|mut r| {
            s.spawn(move || {
                let _ = io::copy(&mut r, stdout.as_writer());
            })
        });
        let err_handle = err_reader.map(|mut r| {
            s.spawn(move || {
                let _ = io::copy(&mut r, stderr.as_writer());
            })
        });

        let (exit_code, timed_out, cancelled) =
            match wait_or_kill(&child.process, &child.job, budget, cancel_flag) {
                WaitOutcome::Exited(code) => (code, false, false),
                WaitOutcome::TimedOut => (124, true, false),
                WaitOutcome::Cancelled => (CANCELLED_EXIT_CODE, false, true),
                WaitOutcome::Yielded => unreachable!("wait_or_kill always kills on timeout"),
            };

        drop(child.process);
        drop(child.job);

        if let Some(h) = in_handle {
            let _ = h.join();
        }
        if let Some(h) = out_handle {
            let _ = h.join();
        }
        if let Some(h) = err_handle {
            let _ = h.join();
        }
        (exit_code, timed_out, cancelled)
    });

    ctx.routes.push(if ctx.fallback_used {
        "fallback".to_string()
    } else {
        "external".to_string()
    });
    ctx.timed_out |= timed_out;
    ctx.cancelled |= cancelled;
    exit_code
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
    matches!(cmd, "grep" | "egrep" | "fgrep" | "sed" | "cut" | "find")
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
            let (code, mut out, mut err) = ctx.subshell(|sub| eval_list(list, sub, None));
            ctx.captured = outer;
            ctx.last_exit = code;
            let _ = err.copy_to(&mut ctx.substitution_stderr);
            out.to_string_lossy()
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
    plan_command(command, cwd, vars, shell, false)
}

fn plan_command(
    command: &str,
    cwd: &Path,
    vars: BTreeMap<String, String>,
    shell: ShellKind,
    omit_pwsh_noninteractive: bool,
) -> Result<BackgroundPlan, String> {
    let pwsh_args = |cmd: &str| {
        let mut args = vec!["-NoLogo".to_string(), "-NoProfile".to_string()];
        if !omit_pwsh_noninteractive {
            args.push("-NonInteractive".to_string());
        }
        args.push("-Command".to_string());
        args.push(pwsh_script(cmd));
        args
    };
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
                args: pwsh_args(command),
                cwd: cwd.to_path_buf(),
                env: vars,
                raw_cmdline: None,
            });
        }
        ShellKind::PwshAuto => {
            let Some((_, exe)) = resolve_powershell_program(Some(&vars)) else {
                return Err(
                    "[AXI: shell_not_found] neither pwsh nor powershell found on PATH\n"
                        .to_string(),
                );
            };
            return Ok(BackgroundPlan {
                program: exe.to_string_lossy().into_owned(),
                args: pwsh_args(command),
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
    let program = resolve_powershell_program(Some(&vars))
        .map(|(name, _)| name)
        .unwrap_or("pwsh");
    Ok(BackgroundPlan {
        program: program.to_string(),
        args: pwsh_args(command),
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
                let mut sink_out = SpillBuffer::new();
                let mut sink_err = SpillBuffer::new();
                eval_sequence_io(
                    step,
                    &mut ctx,
                    CommandInput::None,
                    &mut CommandOutput::Spill(&mut sink_out),
                    &mut CommandOutput::Spill(&mut sink_err),
                );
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
                let mut sink_out = SpillBuffer::new();
                let mut sink_err = SpillBuffer::new();
                let code = eval_simple_command_io(
                    simple,
                    &mut ctx,
                    CommandInput::None,
                    &mut CommandOutput::Spill(&mut sink_out),
                    &mut CommandOutput::Spill(&mut sink_err),
                );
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

    #[allow(dead_code)]
    struct TestShellOutput {
        exit_code: i32,
        stdout: Vec<u8>,
        stderr: Vec<u8>,
        timed_out: bool,
        cancelled: bool,
        route: String,
    }

    impl From<ShellExecOutput> for TestShellOutput {
        fn from(mut out: ShellExecOutput) -> Self {
            Self {
                exit_code: out.exit_code,
                stdout: out.stdout.to_vec(),
                stderr: out.stderr.to_vec(),
                timed_out: out.timed_out,
                cancelled: out.cancelled,
                route: out.route,
            }
        }
    }

    /// Runs with the PATH of a process that Windows starts, not of a Git Bash session.
    fn run(command: &str, cwd: &Path) -> TestShellOutput {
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
        .into()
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
        let mut out = eval_posix_command(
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
            out.stdout.to_string_lossy().replace('\r', ""),
            "found\n%CARGO_MANIFEST_DIR%\n",
            "{}",
            out.stderr.to_string_lossy()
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

        let mut out1 = eval_posix_command(
            "set VAR=1 && echo %VAR%",
            &dir,
            vars.clone(),
            Duration::from_secs(15),
            None,
            None,
            &cfg,
            ShellKind::Cmd,
        );
        assert_eq!(out1.exit_code, 0, "{}", out1.stderr.to_string_lossy());
        assert_eq!(out1.route, "cmd");
        assert_eq!(out1.stdout.to_string_lossy().trim(), "%VAR%");

        let mut out2 = eval_posix_command(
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
        assert_eq!(out2.exit_code, 0, "{}", out2.stderr.to_string_lossy());
        assert_eq!(out2.route, "cmd");
        assert_eq!(out2.stdout.to_string_lossy().trim(), "\"%GREETING%\"");
    }

    #[test]
    fn explicit_cmd_and_pwsh_run_pipelines() {
        let cwd = std::env::temp_dir();
        let vars: BTreeMap<String, String> = std::env::vars().collect();
        for (shell, command, expected, route) in [
            (ShellKind::Cmd, "echo alpha | findstr alpha", "alpha", "cmd"),
            (
                ShellKind::Pwsh,
                "'alpha','beta' | Where-Object { $_ -eq 'beta' }",
                "beta",
                "pwsh",
            ),
        ] {
            let mut out = eval_posix_command(
                command,
                &cwd,
                vars.clone(),
                Duration::from_secs(15),
                None,
                None,
                &RuntimeConfig::default(),
                shell,
            );
            assert_eq!(out.exit_code, 0, "{}", out.stderr.to_string_lossy());
            assert_eq!(out.route, route);
            assert_eq!(out.stdout.to_string_lossy().trim(), expected);
        }
        let out = run("echo alpha | cat | wc -l", &cwd);
        assert_eq!(out.exit_code, 0);
        assert_eq!(String::from_utf8_lossy(&out.stdout).trim(), "1");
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
            ShellKind::PwshAuto,
            ShellKind::Cmd,
        ] {
            let mut out = eval_posix_command(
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
                out.stderr
                    .to_string_lossy()
                    .contains("[AXI: blocked_command]"),
                "shell={shell:?}"
            );
        }

        // Non-POSIX shells must inspect the raw line, not strip heredoc-shaped text.
        for shell in [
            ShellKind::Pwsh,
            ShellKind::PowerShell,
            ShellKind::PwshAuto,
            ShellKind::Cmd,
        ] {
            let mut out = eval_posix_command(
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
            assert!(out
                .stderr
                .to_string_lossy()
                .contains("[AXI: blocked_command]"));
        }

        // Shell-specific quoting: cmd.exe treats `'` as literal; Bash handles `$'...'` escapes.
        for (shell, cmd) in [
            (ShellKind::Cmd, "echo ' & diskpart '"),
            (ShellKind::Bash, "printf $'a\\' ' ; diskpart # '"),
            (
                ShellKind::Bash,
                "printf $'a\\' <<\"true\" ' # '\ndiskpart\ntrue",
            ),
        ] {
            let mut out = eval_posix_command(
                cmd,
                &tmp,
                BTreeMap::new(),
                Duration::from_secs(5),
                None,
                None,
                &cfg,
                shell,
            );
            assert_eq!(
                out.exit_code, BLOCKED_EXIT_CODE,
                "shell={shell:?} cmd={cmd}"
            );
            assert!(out
                .stderr
                .to_string_lossy()
                .contains("[AXI: blocked_command]"));
        }

        // Explicit shells cannot enforce directory changes, even from an allowed cwd.
        cfg.allowed_directories = vec![tmp.to_string_lossy().into_owned()];
        for shell in [
            ShellKind::Bash,
            ShellKind::Pwsh,
            ShellKind::PowerShell,
            ShellKind::PwshAuto,
            ShellKind::Cmd,
        ] {
            let mut out = eval_posix_command(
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
            assert!(out
                .stderr
                .to_string_lossy()
                .contains("[AXI: blocked_directory]"));
        }

        // Subcommand prefix blocked_rules apply across all shell modes and emit rationale.
        let mut rule_cfg = RuntimeConfig::default();
        rule_cfg
            .set_key(
                "blocked_rules",
                &serde_json::json!([
                    {
                        "pattern": ["git", "push", ["--force", "-f"]],
                        "justification": "Use --force-with-lease instead"
                    }
                ]),
                axish_core::ipc::CallerInterface::Cli,
            )
            .unwrap();
        for shell in [
            ShellKind::Auto,
            ShellKind::Bash,
            ShellKind::Pwsh,
            ShellKind::PowerShell,
            ShellKind::Cmd,
        ] {
            let mut out = eval_posix_command(
                "git push --force",
                &tmp,
                BTreeMap::new(),
                Duration::from_secs(5),
                None,
                None,
                &rule_cfg,
                shell,
            );
            assert_eq!(out.exit_code, BLOCKED_EXIT_CODE, "shell={shell:?}");
            assert_eq!(out.route, "blocked", "shell={shell:?}");
            let stderr = out.stderr.to_string_lossy();
            assert!(
                stderr.contains("[AXI: blocked_command]")
                    && stderr.contains("git push [--force|-f]")
                    && stderr.contains("Use --force-with-lease instead"),
                "shell={shell:?} stderr={stderr}"
            );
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
            let mut out = eval_posix_command(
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
                out.stderr
                    .to_string_lossy()
                    .contains("[AXI: blocked_directory]"),
                "shell={shell:?}"
            );
        }

        // Missing binary on PATH fails fast with [AXI: shell_not_found] and never falls back
        let clean_cfg = RuntimeConfig::default();
        let empty_path: BTreeMap<String, String> = [("PATH".to_string(), String::new())].into();
        for shell in [
            ShellKind::Pwsh,
            ShellKind::PowerShell,
            ShellKind::PwshAuto,
            ShellKind::Cmd,
        ] {
            let mut out = eval_posix_command(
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
            let err_text = out.stderr.to_string_lossy();
            assert!(
                err_text.contains("[AXI: shell_not_found]"),
                "shell={shell:?}: {err_text}"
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

    #[test]
    fn pipeline_handles_pipe_ops_redirections_negation_and_subshell_isolation() {
        let dir = std::env::temp_dir().join(format!("axish-pipe-sem-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(dir.join("sub")).unwrap();
        fs::write(dir.join("in.txt"), "alpha\nbeta\ngamma\n").unwrap();

        // |& routes upstream stderr into downstream stdin.
        let out = run("ls axish-nope-xyz |& wc -l", &dir);
        assert_eq!(out.exit_code, 0);
        assert_eq!(String::from_utf8_lossy(&out.stdout).trim(), "1");
        assert!(out.stderr.is_empty());

        // 2>&1 merges stderr into stdout within a stage; 1>&2 sends stdout to stderr.
        let out = run("ls axish-nope-xyz 2>&1 | wc -l", &dir);
        assert_eq!(out.exit_code, 0);
        assert_eq!(String::from_utf8_lossy(&out.stdout).trim(), "1");
        let out = run("echo to-err 1>&2", &dir);
        assert_eq!(out.exit_code, 0);
        assert!(out.stdout.is_empty());
        assert_eq!(String::from_utf8_lossy(&out.stderr).trim(), "to-err");

        // Negation flips rightmost stage exit code.
        assert_eq!(run("! false | true", &dir).exit_code, 1);
        assert_eq!(run("! true | false", &dir).exit_code, 0);

        // Subshell isolation: cd, var assignment, and exit inside a pipeline do not mutate parent.
        let out = run(
            "X=parent; cd sub | cat; X=child | cat; exit 7 | cat; echo \"$X $?\"",
            &dir,
        );
        assert_eq!(out.exit_code, 0);
        assert_eq!(String::from_utf8_lossy(&out.stdout).trim(), "parent 0");
        let pwd_out = run("cd sub | cat; cat in.txt | head -n 1", &dir);
        assert_eq!(pwd_out.exit_code, 0);
        assert_eq!(String::from_utf8_lossy(&pwd_out.stdout).trim(), "alpha");

        // Streaming file redirections: <, >, >>, &>, and mixed builtin + external pipelines.
        let out = run(
            "grep a < in.txt > out.txt && echo delta >> out.txt && cat out.txt | findstr a | wc -l",
            &dir,
        );
        assert_eq!(out.exit_code, 0);
        assert_eq!(String::from_utf8_lossy(&out.stdout).trim(), "4");

        let out = run("ls axish-nope-xyz &> merged.txt; wc -l < merged.txt", &dir);
        assert_eq!(out.exit_code, 0);
        assert_eq!(String::from_utf8_lossy(&out.stdout).trim(), "1");

        // External-to-builtin and external-to-external pipelines complete cleanly without EOF deadlock.
        let out = run("cmd //c 'echo ext-ok' | findstr ext | wc -l", &dir);
        assert_eq!(out.exit_code, 0);
        assert_eq!(String::from_utf8_lossy(&out.stdout).trim(), "1");

        // Verify last_pipestatus records per-stage exit codes in pipeline order.
        let list = parse_line("false | true | false").unwrap_or_else(|e| panic!("{e}"));
        let mut ctx = ShellEnv::new(&dir, std::env::vars().collect(), Duration::from_secs(10));
        let (code, _, _) = eval_list(&list, &mut ctx, None);
        assert_eq!(code, 1);
        assert_eq!(ctx.last_pipestatus, vec![1, 0, 1]);

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn redirected_write_errors_are_reported() {
        let dir = std::env::temp_dir().join(format!("axish-redirect-lock-{}", std::process::id()));
        fs::create_dir_all(&dir).unwrap();
        let path = dir.join("locked.txt");
        let held = OpenOptions::new()
            .create(true)
            .truncate(false)
            .read(true)
            .write(true)
            .open(&path)
            .unwrap();
        held.lock().unwrap();
        for command in [
            "echo hello > locked.txt",
            "echo hello >> locked.txt",
            "cd missing 2> locked.txt",
            "cd missing 2>> locked.txt",
            r#"python -c 'import sys; sys.stdout.write("hello")' > locked.txt"#,
            r#"python -c 'import sys; sys.stderr.write("hello")' 2>> locked.txt"#,
        ] {
            let out = run(command, &dir);
            assert_ne!(out.exit_code, 0, "{command}");
            assert!(
                String::from_utf8_lossy(&out.stderr).contains("locked.txt"),
                "{command}: {}",
                String::from_utf8_lossy(&out.stderr)
            );
        }
        held.unlock().unwrap();
        drop(held);
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn substitution_stderr_keeps_prior_command_order() {
        let dir = std::env::temp_dir();
        let mut ctx = ShellEnv::new(&dir, std::env::vars().collect(), Duration::from_secs(5));
        let list =
            parse_line("ls nope1; echo $(ls nope2)").unwrap_or_else(|err| panic!("parse: {err}"));
        let (code, _, mut stderr) = eval_list(&list, &mut ctx, None);
        let stderr = stderr.to_string_lossy();
        assert_eq!(code, 0);
        assert!(
            stderr.find("nope1").unwrap() < stderr.find("nope2").unwrap(),
            "{stderr}"
        );
    }

    #[test]
    fn file_search_output_is_sorted() {
        let dir = std::env::temp_dir().join(format!("axish-search-order-{}", std::process::id()));
        fs::create_dir_all(&dir).unwrap();
        for name in ["zeta.txt", "alpha.txt", "middle.txt"] {
            fs::write(dir.join(name), b"needle\n").unwrap();
        }
        for command in [
            "fd -t f .",
            "rg needle .",
            "rg -l needle .",
            "rg -c needle .",
            "rg --files .",
        ] {
            let out = run(command, &dir);
            assert_eq!(
                out.exit_code,
                0,
                "{command}: {}",
                String::from_utf8_lossy(&out.stderr)
            );
            let text = String::from_utf8_lossy(&out.stdout);
            let alpha = text.find("alpha.txt").unwrap();
            let middle = text.find("middle.txt").unwrap();
            let zeta = text.find("zeta.txt").unwrap();
            assert!(alpha < middle && middle < zeta, "{command}: {text}");
        }
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn binary_grep_stdin_matches_git() {
        let dir = std::env::temp_dir().join(format!("axish-binary-grep-{}", std::process::id()));
        fs::create_dir_all(&dir).unwrap();
        fs::write(dir.join("data"), b"match\nzero\0tail\n").unwrap();
        // GNU grep 3.5 moved this notice from stdout to stderr, so the installed grep is the reference.
        let grep = gitbash::git_root().unwrap().join("usr/bin/grep.exe");
        for args in ["match", "-v nomatch"] {
            let expected = std::process::Command::new(&grep)
                .args(args.split(' '))
                .stdin(fs::File::open(dir.join("data")).unwrap())
                .output()
                .unwrap();
            assert!(
                !expected.stdout.is_empty() || !expected.stderr.is_empty(),
                "{args}"
            );
            let out = run(&format!("cat data | grep {args}"), &dir);
            assert_eq!(out.exit_code, 0, "{args}");
            let text = |bytes: &[u8]| String::from_utf8_lossy(bytes).into_owned();
            assert_eq!(text(&out.stdout), text(&expected.stdout), "{args}");
            assert_eq!(
                text(&out.stderr).contains("binary file matches"),
                text(&expected.stderr).contains("binary file matches"),
                "{args}"
            );
        }
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn pipeline_preserves_neighbor_and_unblocks_builtins() {
        let dir = std::env::temp_dir();
        let started = Instant::now();
        let out = run(
            r#"timeout 0.2 python -c 'import time; time.sleep(3)' | python -c 'import time; time.sleep(.5); print("neighbor")'"#,
            &dir,
        );
        assert_eq!(out.exit_code, 0, "{}", String::from_utf8_lossy(&out.stderr));
        assert_eq!(String::from_utf8_lossy(&out.stdout).trim(), "neighbor");
        assert!(started.elapsed() < Duration::from_secs(3));

        let started = Instant::now();
        let out = run(
            "timeout 0.2 python -c 'import time; time.sleep(3)' | cat",
            &dir,
        );
        assert_eq!(out.exit_code, 0);
        assert!(started.elapsed() < Duration::from_secs(3));

        let dir = dir.join(format!("axish-blocked-writer-{}", std::process::id()));
        fs::create_dir_all(&dir).unwrap();
        fs::write(dir.join("large.dat"), vec![b'x'; 1_000_000]).unwrap();
        let started = Instant::now();
        let out = run("cat large.dat | python -c 'pass'", &dir);
        assert_eq!(out.exit_code, 0);
        assert!(started.elapsed() < Duration::from_secs(3));
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn pipeline_pool_fallback_keeps_stdin() {
        let dir = std::env::temp_dir();
        let pool = PythonPool::with_config(1, false, Duration::from_secs(60)).unwrap();
        let mut out = eval_posix_command(
            r#"echo alpha | python -c 'import sys; print(sys.stdin.read().strip())'"#,
            &dir,
            std::env::vars().collect(),
            Duration::from_secs(5),
            Some(&pool),
            None,
            &RuntimeConfig::default(),
            ShellKind::Auto,
        );
        assert_eq!(out.exit_code, 0, "{}", out.stderr.to_string_lossy());
        assert_eq!(out.stdout.to_string_lossy().trim(), "alpha");
        let deadline = Instant::now() + Duration::from_secs(5);
        while pool.total_warm_count() == 0 && Instant::now() < deadline {
            thread::sleep(Duration::from_millis(10));
        }
        assert!(pool.total_warm_count() > 0, "worker did not warm");
        let mut out = eval_posix_command(
            r#"echo alpha | python -c 'import sys; print(sys.stdin.read().strip())'"#,
            &dir,
            std::env::vars().collect(),
            Duration::from_secs(5),
            Some(&pool),
            None,
            &RuntimeConfig::default(),
            ShellKind::Auto,
        );
        assert_eq!(out.exit_code, 0, "{}", out.stderr.to_string_lossy());
        assert_eq!(out.stdout.to_string_lossy().trim(), "alpha");
        // The summary collapses the builtin and python-warm routes into pipeline-inproc.
        assert_eq!(out.route, "pipeline-inproc");
    }

    #[test]
    fn pipeline_timeout_and_cancellation_terminate_process_trees() {
        let dir = std::env::temp_dir();

        // Timeout on a multi-stage pipeline returns 124 even though downstream `cat` sees EOF.
        let out = eval_posix_command(
            "sleep 5 | cat",
            &dir,
            std::env::vars().collect(),
            Duration::from_millis(250),
            None,
            None,
            &RuntimeConfig::default(),
            ShellKind::Auto,
        );
        assert_eq!(out.exit_code, 124);
        assert!(out.timed_out);

        // The parent exits while its grandchild keeps the pipeline's stdout open.
        let started = Instant::now();
        let mut out = eval_posix_command(
            r#"python -c 'import subprocess,sys; p=subprocess.Popen([sys.executable, "-c", "import time; time.sleep(30)"], stdout=sys.stdout, stderr=sys.stderr); print(p.pid,flush=True)' | cat"#,
            &dir,
            std::env::vars().collect(),
            Duration::from_secs(2),
            None,
            None,
            &RuntimeConfig::default(),
            ShellKind::Auto,
        );
        assert_eq!(out.exit_code, 0, "{}", out.stderr.to_string_lossy());
        assert!(!out.timed_out);
        assert!(started.elapsed() < Duration::from_secs(2));
        let pid: u32 = out
            .stdout
            .to_string_lossy()
            .trim()
            .parse()
            .expect("grandchild pid");
        if let Some(process) = axish_win32::runner::ProcessHandle::open_for_wait(pid) {
            assert!(process.wait_ms(1_000), "grandchild remains alive");
        }

        // Cancellation on a multi-stage pipeline returns 130 promptly.
        let cancel: CancelFlag = Arc::new(AtomicBool::new(false));
        let cancel_trigger = cancel.clone();
        let trigger = thread::spawn(move || {
            thread::sleep(Duration::from_millis(150));
            cancel_trigger.store(true, Ordering::Relaxed);
        });
        let started = Instant::now();
        let out = eval_posix_command(
            "sleep 5 | cat",
            &dir,
            std::env::vars().collect(),
            Duration::from_secs(10),
            None,
            Some(cancel),
            &RuntimeConfig::default(),
            ShellKind::Auto,
        );
        trigger.join().unwrap();
        assert_eq!(out.exit_code, 130);
        assert!(out.cancelled);
        assert!(
            started.elapsed() < Duration::from_secs(3),
            "cancelled pipeline took too long: {:?}",
            started.elapsed()
        );
    }

    #[test]
    fn pipeline_early_exit_head_and_large_stream_benchmark() {
        let dir = std::env::temp_dir().join(format!("axish-pipe-bench-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();

        // Generate a ~16 MiB log file (~256k lines).
        let big = dir.join("big.log");
        {
            let mut f = File::create(&big).unwrap();
            let block = "INFO 2026-01-01T00:00:00Z worker=1 payload=0123456789abcdef0123456789\n"
                .repeat(1024);
            for _ in 0..250 {
                f.write_all(block.as_bytes()).unwrap();
            }
        }
        let expected_lines = 1024 * 250;

        // Early-exit pipeline: `cat big.log | head -n 5` stops `cat` on broken pipe immediately.
        let t_head = Instant::now();
        let out = run("cat big.log | head -n 5", &dir);
        let head_elapsed = t_head.elapsed();
        assert_eq!(out.exit_code, 0);
        assert_eq!(String::from_utf8_lossy(&out.stdout).lines().count(), 5);

        // Input-redirect + grep + early-exit head streams directly from file handle.
        let out = run("grep worker=1 < big.log | head -n 5", &dir);
        assert_eq!(out.exit_code, 0);
        assert_eq!(String::from_utf8_lossy(&out.stdout).lines().count(), 5);

        // Full streaming pipeline with output file redirection: `cat big.log | wc -l > count.txt`.
        let t_full = Instant::now();
        let out = run("cat big.log | wc -l > count.txt", &dir);
        let full_elapsed = t_full.elapsed();
        assert_eq!(out.exit_code, 0);
        let count = fs::read_to_string(dir.join("count.txt")).unwrap();
        assert_eq!(count.trim(), expected_lines.to_string());

        let _ = fs::remove_dir_all(&dir);
        assert!(
            head_elapsed < full_elapsed + Duration::from_millis(50)
                && head_elapsed < Duration::from_secs(2),
            "expected early-exit head ({head_elapsed:?}) to be fast compared to full stream ({full_elapsed:?})"
        );
    }

    #[test]
    fn pipeline_passes_complete_data_over_64kib_and_spills_foreground_stdout() {
        let dir = std::env::temp_dir().join(format!("axish-pipe-spill-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();

        // Create a 128 KiB file (> 64 KiB SpillBuffer RAM threshold) and pipe it through cat | wc -c
        // as well as cat | cat to verify both intermediate pipes and spilled foreground capture.
        let payload = "0123456789abcdef\n".repeat(8192); // 139,264 bytes (> 64 KiB)
        let input_path = dir.join("payload.txt");
        fs::write(&input_path, &payload).unwrap();

        let vars: BTreeMap<String, String> = std::env::vars().collect();
        let cfg = RuntimeConfig::default();

        // Intermediate pipe must pass complete unmodified bytes to downstream stage
        let mut count_out = eval_posix_command(
            "cat payload.txt | wc -l",
            &dir,
            vars.clone(),
            Duration::from_secs(10),
            None,
            None,
            &cfg,
            ShellKind::Auto,
        );
        assert_eq!(count_out.exit_code, 0);
        assert_eq!(count_out.stdout.to_string_lossy().trim(), "8192");

        // Final foreground pipeline output > 64 KiB must spill to disk instead of holding >64 KiB in RAM
        let mut full_out = eval_posix_command(
            "cat payload.txt | cat",
            &dir,
            vars,
            Duration::from_secs(10),
            None,
            None,
            &cfg,
            ShellKind::Auto,
        );
        assert_eq!(full_out.exit_code, 0);
        assert!(full_out.stdout.is_spilled());
        assert_eq!(full_out.stdout.in_memory_bytes(), 0);
        assert_eq!(full_out.stdout.len(), payload.len() as u64);
        assert_eq!(full_out.stdout.to_vec(), payload.as_bytes());

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn warm_python_pipeline_streams_before_eof_and_times_out_on_stalled_pipe() {
        let dir = std::env::temp_dir().join(format!("axish-py-pipe-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let vars: BTreeMap<String, String> = std::env::vars().collect();
        let cfg = RuntimeConfig::default();

        let pool = PythonPool::with_config(2, false, Duration::from_secs(60)).unwrap();
        // Warm up one worker first.
        let _ = eval_posix_command(
            "python -c 'pass'",
            &dir,
            vars.clone(),
            Duration::from_secs(5),
            Some(&pool),
            None,
            &cfg,
            ShellKind::Auto,
        );
        let deadline = Instant::now() + Duration::from_secs(5);
        while pool.total_warm_count() == 0 && Instant::now() < deadline {
            thread::sleep(Duration::from_millis(10));
        }
        assert!(pool.total_warm_count() > 0, "worker did not warm");

        // Stalled upstream pipe must time out within the configured budget and return 124.
        let started = Instant::now();
        let out = eval_posix_command(
            "sleep 5 | python -c 'import sys; sys.stdin.read()'",
            &dir,
            vars.clone(),
            Duration::from_millis(350),
            Some(&pool),
            None,
            &cfg,
            ShellKind::Auto,
        );
        assert_eq!(out.exit_code, 124);
        assert!(out.timed_out);
        assert!(
            started.elapsed() < Duration::from_secs(3),
            "stalled warm Python pipeline took too long: {:?}",
            started.elapsed()
        );

        // Wait for replacement worker before running large file redirection parity check.
        let deadline = Instant::now() + Duration::from_secs(5);
        while pool.total_warm_count() == 0 && Instant::now() < deadline {
            thread::sleep(Duration::from_millis(10));
        }

        let big_path = dir.join("big.bin");
        let block = b"0123456789abcdef\n".repeat(4096);
        {
            let mut f = File::create(&big_path).unwrap();
            for _ in 0..32 {
                f.write_all(&block).unwrap();
            }
        }
        let cmd = "python -c 'import sys, hashlib; d=sys.stdin.buffer.read(); print(len(d), hashlib.sha256(d).hexdigest())' < big.bin";
        let mut cold = eval_posix_command(
            cmd,
            &dir,
            vars.clone(),
            Duration::from_secs(15),
            None,
            None,
            &cfg,
            ShellKind::Auto,
        );
        let mut warm = eval_posix_command(
            cmd,
            &dir,
            vars,
            Duration::from_secs(15),
            Some(&pool),
            None,
            &cfg,
            ShellKind::Auto,
        );
        assert_eq!(cold.exit_code, 0, "{}", cold.stderr.to_string_lossy());
        assert_eq!(warm.exit_code, 0, "{}", warm.stderr.to_string_lossy());
        assert_eq!(warm.route, "python-warm");
        assert_eq!(warm.stdout.to_string_lossy(), cold.stdout.to_string_lossy());

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn resolve_powershell_program_prefers_pwsh_then_falls_back_to_powershell() {
        let base = std::env::temp_dir().join(format!("axish-resolve-pwsh-{}", std::process::id()));
        let _ = fs::remove_dir_all(&base);

        let both_dir = base.join("both");
        let ps_only_dir = base.join("ps-only");
        let empty_dir = base.join("empty");
        fs::create_dir_all(&both_dir).unwrap();
        fs::create_dir_all(&ps_only_dir).unwrap();
        fs::create_dir_all(&empty_dir).unwrap();

        fs::write(both_dir.join("pwsh.exe"), b"stub pwsh").unwrap();
        fs::write(both_dir.join("powershell.exe"), b"stub powershell").unwrap();
        fs::write(ps_only_dir.join("powershell.exe"), b"stub powershell").unwrap();

        let vars_with_path = |dir: &Path| {
            let mut vars = BTreeMap::new();
            vars.insert("PATH".to_string(), dir.to_string_lossy().into_owned());
            vars
        };

        let both_vars = vars_with_path(&both_dir);
        let (name, path) = resolve_powershell_program(Some(&both_vars))
            .expect("should resolve pwsh when both exist");
        assert_eq!(name, "pwsh");
        assert!(path.starts_with(&both_dir), "unexpected path: {path:?}");
        assert!(path
            .file_name()
            .and_then(|s| s.to_str())
            .is_some_and(|s| s.eq_ignore_ascii_case("pwsh.exe")));

        let ps_only_vars = vars_with_path(&ps_only_dir);
        let (name, path) = resolve_powershell_program(Some(&ps_only_vars))
            .expect("should fall back to powershell when pwsh is absent");
        assert_eq!(name, "powershell");
        assert!(path.starts_with(&ps_only_dir), "unexpected path: {path:?}");
        assert!(path
            .file_name()
            .and_then(|s| s.to_str())
            .is_some_and(|s| s.eq_ignore_ascii_case("powershell.exe")));

        let empty_vars = vars_with_path(&empty_dir);
        assert_eq!(resolve_powershell_program(Some(&empty_vars)), None);

        // ShellKind::PwshAuto plans with the resolved PathBuf and includes -NoLogo.
        let both_plan = plan_background("Get-Date", &base, both_vars, ShellKind::PwshAuto).unwrap();
        assert!(
            Path::new(&both_plan.program).starts_with(&both_dir),
            "unexpected program: {}",
            both_plan.program
        );
        assert!(both_plan.program.to_ascii_lowercase().ends_with("pwsh.exe"));
        assert_eq!(
            &both_plan.args[..4],
            &["-NoLogo", "-NoProfile", "-NonInteractive", "-Command"]
        );

        let ps_plan =
            plan_background("Get-Date", &base, ps_only_vars, ShellKind::PwshAuto).unwrap();
        assert!(
            Path::new(&ps_plan.program).starts_with(&ps_only_dir),
            "unexpected program: {}",
            ps_plan.program
        );
        assert!(ps_plan
            .program
            .to_ascii_lowercase()
            .ends_with("powershell.exe"));
        assert_eq!(
            &ps_plan.args[..4],
            &["-NoLogo", "-NoProfile", "-NonInteractive", "-Command"]
        );

        let err = plan_background("Get-Date", &base, empty_vars, ShellKind::PwshAuto).unwrap_err();
        assert!(err.contains("[AXI: shell_not_found]"), "{err}");

        let _ = fs::remove_dir_all(&base);
    }

    #[test]
    fn map_process_outcome_forwards_finished_result_and_route() {
        use axish_win32::runner::ExecResult;

        let finished = map_process_outcome(
            Ok(ProcessOutcome::Finished(ExecResult {
                exit_code: 42,
                stdout: SpillBuffer::from("out\n".to_string()),
                stderr: SpillBuffer::from("err\n".to_string()),
                timed_out: true,
                cancelled: false,
            })),
            "git-bash",
            "bash.exe",
        );
        match finished {
            ShellExecOutcome::Finished(mut out) => {
                assert_eq!(out.exit_code, 42);
                assert_eq!(out.stdout.to_string_lossy(), "out\n");
                assert_eq!(out.stderr.to_string_lossy(), "err\n");
                assert!(out.timed_out);
                assert!(!out.cancelled);
                assert_eq!(out.route, "git-bash");
            }
            ShellExecOutcome::Yielded { .. } => panic!("expected Finished outcome"),
        }

        let cancelled = map_process_outcome(
            Ok(ProcessOutcome::Finished(ExecResult {
                exit_code: CANCELLED_EXIT_CODE,
                stdout: SpillBuffer::new(),
                stderr: SpillBuffer::new(),
                timed_out: false,
                cancelled: true,
            })),
            "conpty",
            "pwsh.exe",
        );
        match cancelled {
            ShellExecOutcome::Finished(mut out) => {
                assert_eq!(out.exit_code, CANCELLED_EXIT_CODE);
                assert!(out.stdout.to_vec().is_empty());
                assert!(out.stderr.to_vec().is_empty());
                assert!(!out.timed_out);
                assert!(out.cancelled);
                assert_eq!(out.route, "conpty");
            }
            ShellExecOutcome::Yielded { .. } => panic!("expected Finished outcome"),
        }
    }

    #[test]
    fn map_process_outcome_formats_spawn_error_with_shell_not_found_exit_code() {
        let err = io::Error::new(io::ErrorKind::NotFound, "missing binary");
        let outcome = map_process_outcome(
            Err(err),
            "cmd",
            Path::new("C:\\Windows\\System32\\cmd.exe").display(),
        );
        match outcome {
            ShellExecOutcome::Finished(mut out) => {
                assert_eq!(out.exit_code, SHELL_NOT_FOUND_EXIT_CODE);
                assert!(out.stdout.to_vec().is_empty());
                assert_eq!(
                    out.stderr.to_string_lossy(),
                    "[AXI: spawn_error] C:\\Windows\\System32\\cmd.exe: missing binary\n"
                );
                assert!(!out.timed_out);
                assert!(!out.cancelled);
                assert_eq!(out.route, "spawn-error");
            }
            ShellExecOutcome::Yielded { .. } => panic!("expected Finished outcome on spawn error"),
        }
    }
}
