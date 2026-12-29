mod bashpool;
mod fastline;
mod gitbash;
mod heredoc;
pub mod jobs;
pub mod prompt;
mod pwshpool;
pub mod shell;

use std::borrow::Cow;
use std::collections::{BTreeMap, HashMap};
use std::env;
use std::fmt;
use std::fs::File;
use std::io::{self, Read, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, RwLock};
use std::thread;
use std::time::{Duration, Instant};

use axish_builtins::{try_run_builtin_stream, StreamBuiltinOutcome};
use axish_core::axi::{
    default_data_dir, format_axi_output_again, format_axi_output_reader,
    format_rg_axi_output_reader_with_mode, format_spill_error_fallback, maybe_gc_spill_logs,
    AxiFormatted, AxiPolicy, OutputBudget, RgAxiStreamWriter, RgOutputMode, MAX_FORMATTED_INPUT,
};
use axish_core::config::{
    format_blocked_command_error, format_config_load_error, ConfigError, ConfigSnapshot,
    DaemonDiagnostics, PyPoolDiagnostics, RuntimeConfig, ShellKind,
};
use axish_core::env_policy::validate_env_overrides;
use axish_core::ipc::{
    pipe_name, read_frame, write_frame, CallerInterface, DaemonRequest, DaemonResponse,
    IpcEnvelope, TimeoutPolicy, BUILD_ID, REQUEST_STARTED,
};
use axish_core::stats::TelemetryStats;
use axish_pypool::{parse_python_fastpath, PythonPool};
use axish_win32::pipe::{
    connect_pipe_client, create_pipe_server, try_connect_pipe_once, verify_pipe_client_identity,
    wait_for_client,
};
use axish_win32::runner::{
    resolve_real_binary, run_command, running_exe, spawn_detached_no_inherit,
};
use axish_win32::SpillBuffer;
use jobs::{JobOutputOptions, JobRegistry};
pub use jobs::{DEFAULT_JOB_INPUT_WAIT_MS, DEFAULT_JOB_OUTPUT_WAIT_FOR_MS};
use shell::{
    CancelFlag, EvalOptions, ShellExecOutcome, BLOCKED_EXIT_CODE, SHELL_NOT_FOUND_EXIT_CODE,
};

pub struct DaemonCore {
    build_id: String,
    config_path: PathBuf,
    config: RwLock<RuntimeConfig>,
    /// Why `config` started from defaults instead of `config.json`. Fixing the file does not clear
    /// it, because this daemon never reads the file again; a restart or `ResetConfig` does.
    startup_config_error: Mutex<Option<String>>,
    idle_secs_override: AtomicBool,
    log_dir: PathBuf,
    pypool: Option<PythonPool>,
    pypool_error: Option<String>,
    detected_shells: BTreeMap<String, Option<String>>,
    stats_path: PathBuf,
    stats: Mutex<TelemetryStats>,
    last_activity: Mutex<Instant>,
    /// Requests from before their `REQUEST_STARTED` byte until after their response is written.
    /// `None` once the daemon decided to exit: from then on no request starts.
    active_requests: Mutex<Option<usize>>,
    /// A client asked the daemon to stop. It exits when `active_requests` reaches zero.
    shutdown: AtomicBool,
    /// Cancel flags by request key. `Cancel` may arrive before its `ExecShell` (they travel on
    /// different connections), so it inserts a raised flag that the command then picks up.
    inflight: Mutex<HashMap<String, (CancelFlag, Instant)>>,
    jobs: JobRegistry,
}

/// Binaries probed at daemon startup for live diagnostics.
const PROBED_BINARIES: &[&str] = &["pwsh", "powershell", "cmd", "python", "rg"];

fn probe_shells() -> BTreeMap<String, Option<String>> {
    let mut shells: BTreeMap<String, Option<String>> = PROBED_BINARIES
        .iter()
        .map(|&name| {
            let found = resolve_real_binary(name).map(|p| p.to_string_lossy().into_owned());
            (name.to_string(), found)
        })
        .collect();
    shells.insert(
        "bash".to_string(),
        gitbash::bash_path().map(|p| p.to_string_lossy().into_owned()),
    );
    shells
}

fn resolve_effective_shell(
    requested: Option<&str>,
    config: &RuntimeConfig,
) -> Result<ShellKind, ConfigError> {
    match requested {
        Some(raw) => ShellKind::parse_request(raw),
        None => ShellKind::parse(&config.default_shell),
    }
}

/// Resolves `(wait_ms, detach_on_timeout, hard_timeout_ms)` for a foreground `ExecShell` call.
fn resolve_exec_timing(
    timeout_ms: u64,
    default_timeout_ms: u64,
    yield_ms: Option<u64>,
    on_timeout: Option<TimeoutPolicy>,
) -> Result<(u64, bool, Option<u64>), String> {
    let policy = on_timeout.unwrap_or(if yield_ms.is_some() {
        TimeoutPolicy::Detach
    } else {
        TimeoutPolicy::Kill
    });
    let effective_timeout_ms = if timeout_ms == 0 {
        default_timeout_ms
    } else {
        timeout_ms
    }
    .max(1);

    match (policy, yield_ms) {
        (TimeoutPolicy::Detach, Some(y)) => {
            let y = y.max(1);
            if timeout_ms > 0 && y >= timeout_ms {
                Err(format!(
                    "[AXI: invalid_config] 'yield_ms' ({y}) must be less than 'timeout_ms' ({timeout_ms}) when on_timeout=\"detach\""
                ))
            } else {
                let hard_ceiling = (timeout_ms > 0).then_some(timeout_ms);
                Ok((y, true, hard_ceiling))
            }
        }
        (TimeoutPolicy::Detach, None) => Ok((effective_timeout_ms, true, None)),
        (TimeoutPolicy::Kill, Some(y)) => Ok((y.max(1).min(effective_timeout_ms), false, None)),
        (TimeoutPolicy::Kill, None) => Ok((effective_timeout_ms, false, None)),
    }
}

/// How long the daemon keeps searched contents, and warm workers, without a request.
const CACHES_IDLE: Duration = Duration::from_secs(5);
const WORKERS_IDLE: Duration = Duration::from_secs(45);

/// How long a `Cancel` for a not-yet-started command stays armed.
const PRE_CANCEL_TTL: Duration = Duration::from_secs(60);

/// Default wait after starting a background job when no `wait_for` pattern is given.
pub const DEFAULT_JOB_WAIT_MS: u64 = 2_000;

impl DaemonCore {
    pub fn new() -> Self {
        Self::with_build_id(BUILD_ID.to_string())
    }

    pub fn with_build_id(build_id: String) -> Self {
        Self::with_config_and_log_dir(
            build_id,
            RuntimeConfig::default_path(),
            default_data_dir().join("logs"),
        )
    }

    pub fn with_config_and_log_dir(
        build_id: String,
        config_path: PathBuf,
        log_dir: PathBuf,
    ) -> Self {
        let stats_path = TelemetryStats::default_path();
        let stats = TelemetryStats::load(&stats_path);
        let (mut config, startup_config_error) = match RuntimeConfig::try_load(&config_path) {
            Ok(config) => (config, None),
            Err(err) => (RuntimeConfig::default(), Some(err)),
        };
        config.apply_env_overrides(|k| std::env::var(k).ok());
        let (pypool, pypool_error) =
            match PythonPool::with_default_size_and_policy(config.to_env_policy()) {
                Ok(pool) => (Some(pool), None),
                Err(err) => (None, Some(err.to_string())),
            };
        let detected_shells = probe_shells();

        // Trigger coalesced async spill log GC on daemon startup
        maybe_gc_spill_logs(&log_dir);

        Self {
            build_id,
            config_path,
            config: RwLock::new(config),
            startup_config_error: Mutex::new(startup_config_error),
            idle_secs_override: AtomicBool::new(false),
            log_dir,
            pypool,
            pypool_error,
            detected_shells,
            stats_path,
            stats: Mutex::new(stats),
            last_activity: Mutex::new(Instant::now()),
            active_requests: Mutex::new(Some(0)),
            shutdown: AtomicBool::new(false),
            inflight: Mutex::new(HashMap::new()),
            jobs: JobRegistry::new(),
        }
    }

    pub fn active_policy(&self) -> AxiPolicy {
        self.config
            .read()
            .unwrap()
            .to_axi_policy_with_log_dir(self.log_dir.clone())
    }

    /// Why this daemon is not running on `config.json`, if so. While this is set, saving `config`
    /// would replace settings that the user wrote and the daemon never read.
    fn config_error(&self) -> Option<String> {
        if let Err(err) = RuntimeConfig::try_load(&self.config_path) {
            return Some(err);
        }
        let err = self.startup_config_error.lock().unwrap().clone()?;
        Some(format!(
            "the daemon started with defaults because of: {err}"
        ))
    }

    pub fn diagnostics(&self) -> DaemonDiagnostics {
        let pypool = match &self.pypool {
            Some(pool) => PyPoolDiagnostics {
                status: "ready".to_string(),
                warm_workers: pool.total_warm_count(),
                error: None,
            },
            None => PyPoolDiagnostics {
                status: "error".to_string(),
                warm_workers: 0,
                error: self.pypool_error.clone(),
            },
        };
        DaemonDiagnostics {
            build_id: self.build_id.clone(),
            config_path: self.config_path.display().to_string(),
            config_error: self.config_error(),
            pypool,
            active_jobs: self.jobs.live_count(),
            shells: self.detected_shells.clone(),
        }
    }

    fn effective_idle_timeout(&self, initial: Duration) -> Duration {
        if self.idle_secs_override.load(Ordering::SeqCst) {
            Duration::from_secs(self.config.read().unwrap().idle_secs)
        } else {
            initial
        }
    }

    /// Gives back what is only kept to answer the next request sooner: contents, indexes and
    /// results after [`CACHES_IDLE`], and warm workers, which cost more to start again, after
    /// [`WORKERS_IDLE`].
    fn release_when_idle(&self) {
        let (mut caches, mut workers) = (None, None);
        while !self.is_closed() {
            thread::sleep(CACHES_IDLE / 5);
            let last = *self.last_activity.lock().unwrap();
            let idle = *self.active_requests.lock().unwrap() == Some(0)
                && self.jobs.in_daemon_live_count() == 0;
            if !idle {
                continue;
            }
            let mut released = false;
            if caches != Some(last) && last.elapsed() >= CACHES_IDLE {
                caches = Some(last);
                released = true;
                axish_builtins::walk_cache::release();
                axish_core::axi::release_formatted();
            }
            if workers != Some(last) && last.elapsed() >= WORKERS_IDLE {
                workers = Some(last);
                released = true;
                if let Some(pool) = &self.pypool {
                    pool.release();
                }
                bashpool::clear();
                pwshpool::clear();
            }
            if released {
                // The contents are dropped on the thread of the oplocks.
                thread::sleep(Duration::from_millis(200));
                axish_win32::memory::release_unused();
            }
        }
    }

    pub fn save_stats(&self) {
        let guard = self.stats.lock().unwrap();
        let _ = guard.save(&self.stats_path);
    }

    /// Registers a request that is about to run. Returns false when the daemon is exiting.
    fn begin_request(&self) -> bool {
        let mut active = self.active_requests.lock().unwrap();
        *active = active.map(|n| n + 1);
        active.is_some()
    }

    /// Unregisters a finished request. Returns true when it was the last one before a requested
    /// shutdown and no in-daemon promoted jobs remain, so the daemon is now closed and must exit.
    fn end_request(&self) -> bool {
        {
            let mut active = self.active_requests.lock().unwrap();
            *active = active.map(|n| n - 1);
        }
        self.shutdown.load(Ordering::SeqCst)
            && self.jobs.in_daemon_live_count() == 0
            && self.try_close()
    }

    /// Closes the daemon to new requests, unless one is running or in-daemon promoted jobs are live.
    fn try_close(&self) -> bool {
        let mut active = self.active_requests.lock().unwrap();
        let idle = *active == Some(0) && self.jobs.in_daemon_live_count() == 0;
        if idle {
            *active = None;
        }
        idle
    }

    fn is_closed(&self) -> bool {
        self.active_requests.lock().unwrap().is_none()
    }

    pub fn handle_envelope(&self, env: IpcEnvelope) -> DaemonResponse {
        if !env.build_id.is_empty()
            && env.build_id != self.build_id
            && !matches!(env.request, DaemonRequest::Shutdown { .. })
        {
            return DaemonResponse::version_mismatch(&self.build_id);
        }
        let mut resp = self.handle_for(env.request, env.caller);
        resp.build_id = self.build_id.clone();
        resp
    }

    pub fn handle(&self, req: DaemonRequest) -> DaemonResponse {
        self.handle_for(req, CallerInterface::Cli)
    }

    pub fn handle_for(&self, req: DaemonRequest, caller: CallerInterface) -> DaemonResponse {
        *self.last_activity.lock().unwrap() = Instant::now();
        let res = self.handle_inner(req, caller);
        *self.last_activity.lock().unwrap() = Instant::now();
        res
    }

    fn handle_inner(&self, req: DaemonRequest, caller: CallerInterface) -> DaemonResponse {
        let start = Instant::now();
        match req {
            DaemonRequest::Ping => DaemonResponse::ok_msg("ping", "pong".to_string()),
            DaemonRequest::Shutdown { force } => {
                let in_daemon = self.jobs.in_daemon_live_count();
                if in_daemon > 0 && !force {
                    let detached = self.jobs.live_count().saturating_sub(in_daemon);
                    let mut msg = format!(
                        "{in_daemon} promoted job(s) are still supervised by axishd and keep it alive"
                    );
                    if detached > 0 {
                        msg.push_str(&format!(
                            " ({detached} detached background job(s) also running and will outlive the daemon)"
                        ));
                    }
                    msg.push_str(
                        "; wait for them to finish, stop them with 'axish job list' / 'axish job kill all', or run 'axish daemon stop --force' to terminate promoted jobs and stop axishd\n",
                    );
                    return DaemonResponse::error_msg("shutdown", msg);
                }
                if force && in_daemon > 0 {
                    let (_, drained) = self.jobs.stop_in_daemon_jobs(Duration::from_secs(5));
                    if !drained {
                        let remaining = self.jobs.in_daemon_live_count();
                        return DaemonResponse::error_msg(
                            "shutdown",
                            format!(
                                "timed out waiting for {remaining} promoted job(s) to terminate; retry 'axish daemon stop --force'\n"
                            ),
                        );
                    }
                }
                self.save_stats();
                self.shutdown.store(true, Ordering::SeqCst);
                DaemonResponse::ok_msg("shutdown", "ok".to_string())
            }
            DaemonRequest::Stats => {
                let s = self.stats.lock().unwrap().clone();
                let json = serde_json::to_string_pretty(&s).unwrap_or_default();
                DaemonResponse::ok_msg("stats", json)
            }
            DaemonRequest::GetConfig => {
                let config = self.config.read().unwrap().clone();
                let snapshot = ConfigSnapshot {
                    config_path: self.config_path.display().to_string(),
                    config,
                    diagnostics: self.diagnostics(),
                };
                let json = serde_json::to_string_pretty(&snapshot).unwrap_or_default();
                DaemonResponse::ok_msg("config", json)
            }
            DaemonRequest::SetConfig { key, value } => {
                let mut guard = self.config.write().unwrap();
                let mut candidate = guard.clone();
                if let Err(err) = candidate.set_key(&key, &value, caller) {
                    return DaemonResponse::error_msg("config", format!("{}\n", err.format_axi()));
                }
                if let Some(err) = self.config_error() {
                    return DaemonResponse::error_msg(
                        "config",
                        format_config_load_error(&self.config_path, &err),
                    );
                }
                if let Err(err) = candidate.save(&self.config_path) {
                    return DaemonResponse::error_msg(
                        "config",
                        format!(
                            "[AXI: config_save_error] {}: {err}\n",
                            self.config_path.display()
                        ),
                    );
                }
                if key == "idle_secs" {
                    self.idle_secs_override.store(true, Ordering::SeqCst);
                }
                if RuntimeConfig::is_env_policy_key(&key) {
                    if let Some(ref pool) = self.pypool {
                        pool.update_env_policy(candidate.to_env_policy());
                    }
                }
                *guard = candidate;
                let json = serde_json::to_string_pretty(&*guard).unwrap_or_default();
                DaemonResponse::ok_msg("config", json)
            }
            DaemonRequest::ResetConfig => {
                let mut guard = self.config.write().unwrap();
                if caller == CallerInterface::Mcp && !guard.allow_mcp_security_edits {
                    return DaemonResponse::error_msg(
                        "config",
                        "[AXI: permission_denied] MCP cannot reset config while allow_mcp_security_edits is false; run 'axish config reset' locally\n".to_string(),
                    );
                }
                let fresh = RuntimeConfig::default();
                if let Err(err) = fresh.save(&self.config_path) {
                    return DaemonResponse::error_msg(
                        "config",
                        format!(
                            "[AXI: config_save_error] {}: {err}\n",
                            self.config_path.display()
                        ),
                    );
                }
                if let Some(ref pool) = self.pypool {
                    pool.update_env_policy(fresh.to_env_policy());
                }
                *guard = fresh;
                *self.startup_config_error.lock().unwrap() = None;
                let json = serde_json::to_string_pretty(&*guard).unwrap_or_default();
                DaemonResponse::ok_msg("config", json)
            }
            DaemonRequest::Diagnostics => {
                let diag = self.diagnostics();
                let json = serde_json::to_string_pretty(&diag).unwrap_or_default();
                DaemonResponse::ok_msg("diagnostics", json)
            }
            DaemonRequest::ExecShell {
                command,
                cwd,
                env,
                env_overrides,
                timeout_ms,
                raw_output,
                request_key,
                owner_pid,
                shell,
                yield_ms,
                on_timeout,
                interactive,
                tty,
                cols,
                rows,
                output_budget,
            } => {
                if let Some(budget) = output_budget {
                    if let Err(msg) = budget.validate() {
                        return DaemonResponse::error_msg("config", format!("{msg}\n"));
                    }
                    if raw_output && !budget.is_empty() {
                        return DaemonResponse::error_msg(
                            "config",
                            "[AXI: invalid_config] max_output_lines and max_output_bytes cannot be used with raw=true\n"
                                .to_string(),
                        );
                    }
                }
                if !tty && (cols.is_some() || rows.is_some()) {
                    return DaemonResponse::error_msg(
                        "config",
                        "[AXI: invalid_config] 'cols' and 'rows' require tty=true\n".to_string(),
                    );
                }
                let cfg = self.config.read().unwrap().clone();
                let effective_shell = match resolve_effective_shell(shell.as_deref(), &cfg) {
                    Ok(s) => s,
                    Err(err) => {
                        return DaemonResponse::error_msg(
                            "config",
                            format!("{}\n", err.format_axi()),
                        );
                    }
                };
                // `cmd &` asks for a background process: start a job instead of blocking.
                // `pwsh-auto` (CLI `-Command`) hands the whole script to PowerShell.
                if effective_shell != ShellKind::PwshAuto {
                    if let Some(bg) = shell::strip_single_async(&command) {
                        if yield_ms.is_some()
                            || on_timeout.is_some()
                            || output_budget.is_some_and(|b| !b.is_empty())
                        {
                            let mut conflicts = Vec::new();
                            if yield_ms.is_some() {
                                conflicts.push("yield_ms");
                            }
                            if on_timeout.is_some() {
                                conflicts.push("on_timeout");
                            }
                            if let Some(budget) = output_budget {
                                if budget.max_lines.is_some() {
                                    conflicts.push("max_output_lines");
                                }
                                if budget.max_bytes.is_some() {
                                    conflicts.push("max_output_bytes");
                                }
                            }
                            return DaemonResponse::error_msg(
                                "config",
                                format!(
                                    "[AXI: invalid_config] {} cannot be used with a trailing '&' background command\n",
                                    conflicts.join(", ")
                                ),
                            );
                        }
                        return self.start_job(
                            &bg,
                            &cwd,
                            env,
                            env_overrides,
                            shell.as_deref(),
                            None,
                            DEFAULT_JOB_WAIT_MS,
                            None,
                            owner_pid,
                            interactive,
                            tty,
                            cols,
                            rows,
                            caller,
                        );
                    }
                }
                if let Err(err) = validate_env_overrides(&env_overrides) {
                    return DaemonResponse::error_msg("config", format!("{}\n", err.format_axi()));
                }
                let (effective_cols, effective_rows) = if tty {
                    let c = cols.unwrap_or(axish_win32::conpty::DEFAULT_CONPTY_COLS);
                    let r = rows.unwrap_or(axish_win32::conpty::DEFAULT_CONPTY_ROWS);
                    if let Err(e) = axish_win32::conpty::validate_size(c, r) {
                        return DaemonResponse::error_msg(
                            "config",
                            format!("[AXI: invalid_config] {e}\n"),
                        );
                    }
                    if let Err(e) = axish_win32::conpty::check_available() {
                        return DaemonResponse::error_msg(
                            "conpty",
                            format!("[AXI: conpty_error] {e}\n"),
                        );
                    }
                    (Some(c), Some(r))
                } else {
                    (None, None)
                };
                let effective_env = cfg.to_env_policy().apply(&env, Some(&env_overrides));
                if let Some(0) = yield_ms {
                    return DaemonResponse::error_msg(
                        "config",
                        "[AXI: invalid_config] 'yield_ms' expects a positive integer (milliseconds)\n"
                            .to_string(),
                    );
                }
                let (wait_ms, detach_on_timeout, hard_timeout_ms) = match resolve_exec_timing(
                    timeout_ms,
                    cfg.default_timeout_ms,
                    yield_ms,
                    on_timeout,
                ) {
                    Ok(timing) => timing,
                    Err(msg) => return DaemonResponse::error_msg("config", format!("{msg}\n")),
                };
                let effective_interactive = detach_on_timeout && (interactive || tty);
                let cwd_path = PathBuf::from(&cwd);
                let cancel: CancelFlag = match request_key {
                    Some(ref key) => self
                        .inflight
                        .lock()
                        .unwrap()
                        .entry(key.clone())
                        .or_insert_with(|| (Arc::new(AtomicBool::new(false)), Instant::now()))
                        .0
                        .clone(),
                    None => Arc::new(AtomicBool::new(false)),
                };
                let outcome = shell::eval_posix_command_with_options(
                    &command,
                    &cwd_path,
                    effective_env,
                    Duration::from_millis(wait_ms.max(1)),
                    self.pypool.as_ref(),
                    Some(cancel),
                    &cfg,
                    effective_shell,
                    EvalOptions {
                        detach_on_timeout,
                        interactive: effective_interactive,
                        tty,
                        cols: effective_cols,
                        rows: effective_rows,
                    },
                );
                if let Some(ref key) = request_key {
                    self.inflight.lock().unwrap().remove(key);
                }
                match outcome {
                    ShellExecOutcome::Finished(mut out) => {
                        let mut resp = self.finalize_response(
                            out.exit_code,
                            &mut out.stdout,
                            &mut out.stderr,
                            out.timed_out,
                            &out.route,
                            raw_output,
                            start.elapsed().as_millis() as u64,
                            output_budget,
                            caller,
                        );
                        resp.cancelled = out.cancelled;
                        resp
                    }
                    ShellExecOutcome::Yielded {
                        yielded,
                        mut prefix_stdout,
                        mut prefix_stderr,
                        ..
                    } => {
                        let elapsed_ms = start.elapsed().as_millis() as u64;
                        let hard_timeout = hard_timeout_ms
                            .map(|total| (start + Duration::from_millis(total), total));
                        let mut resp = job_response(self.jobs.promote(
                            &command,
                            &cwd_path,
                            yielded,
                            &mut prefix_stdout,
                            &mut prefix_stderr,
                            owner_pid,
                            effective_interactive,
                            tty,
                            effective_cols,
                            effective_rows,
                            elapsed_ms,
                            hard_timeout,
                            output_budget,
                            caller,
                        ));
                        resp.duration_ms = elapsed_ms;
                        resp
                    }
                }
            }
            DaemonRequest::Cancel { request_key } => {
                let mut inflight = self.inflight.lock().unwrap();
                // Drop raised flags whose command never arrived (or finished long ago).
                inflight.retain(|_, (flag, at)| {
                    !flag.load(Ordering::SeqCst) || at.elapsed() < PRE_CANCEL_TTL
                });
                let (flag, _) = inflight
                    .entry(request_key)
                    .or_insert_with(|| (Arc::new(AtomicBool::new(false)), Instant::now()));
                flag.store(true, Ordering::SeqCst);
                drop(inflight);
                self.jobs.notify_waiters();
                DaemonResponse::ok_msg("cancel", "cancelled".to_string())
            }
            DaemonRequest::JobStart {
                command,
                cwd,
                env,
                env_overrides,
                wait_for,
                wait_ms,
                wait_for_prompt,
                owner_pid,
                interactive,
                tty,
                cols,
                rows,
                shell,
            } => self.start_job(
                &command,
                &cwd,
                env,
                env_overrides,
                shell.as_deref(),
                wait_for.as_deref(),
                wait_ms,
                wait_for_prompt,
                owner_pid,
                interactive,
                tty,
                cols,
                rows,
                caller,
            ),
            DaemonRequest::JobOutput {
                id,
                since_line,
                tail,
                wait_for,
                wait_ms,
                wait_for_prompt,
                pattern,
                ignore_case,
                request_key,
                output_budget,
            } => {
                if let Some(budget) = output_budget {
                    if let Err(msg) = budget.validate() {
                        return DaemonResponse::error_msg("config", format!("{msg}\n"));
                    }
                }
                let will_wait = wait_for.is_some() || wait_ms.is_some_and(|ms| ms > 0);
                let cancel: Option<CancelFlag> = if will_wait {
                    request_key.as_ref().map(|key| {
                        self.inflight
                            .lock()
                            .unwrap()
                            .entry(key.clone())
                            .or_insert_with(|| (Arc::new(AtomicBool::new(false)), Instant::now()))
                            .0
                            .clone()
                    })
                } else {
                    None
                };
                let result = self.jobs.output_with_options(
                    &id,
                    JobOutputOptions {
                        since_line,
                        tail,
                        wait_for: wait_for.as_deref(),
                        wait_ms,
                        wait_for_prompt,
                        pattern: pattern.as_deref(),
                        ignore_case,
                        cancel: cancel.as_deref(),
                        output_budget,
                    },
                    caller,
                );
                if will_wait {
                    if let Some(ref key) = request_key {
                        self.inflight.lock().unwrap().remove(key);
                    }
                }
                match result {
                    Ok(res) => {
                        let mut resp = DaemonResponse::ok_msg("job", res.text);
                        resp.cancelled = res.cancelled;
                        resp
                    }
                    Err(e) => DaemonResponse::error_msg("job", format!("[AXI: job_error] {e}\n")),
                }
            }
            DaemonRequest::JobInput {
                id,
                input,
                eof,
                wait_for,
                wait_ms,
                wait_for_prompt,
                output_budget,
            } => {
                if let Some(budget) = output_budget {
                    if let Err(msg) = budget.validate() {
                        return DaemonResponse::error_msg("config", format!("{msg}\n"));
                    }
                }
                job_response(self.jobs.input(
                    &id,
                    input.as_deref(),
                    eof,
                    wait_for.as_deref(),
                    Duration::from_millis(wait_ms.unwrap_or(DEFAULT_JOB_INPUT_WAIT_MS)),
                    wait_for_prompt,
                    output_budget,
                    caller,
                ))
            }
            DaemonRequest::JobResize { id, cols, rows } => {
                job_response(self.jobs.resize(&id, cols, rows, caller))
            }
            DaemonRequest::JobKill { id } => job_response(self.jobs.kill(&id, caller)),
            DaemonRequest::JobList => DaemonResponse::ok_msg("job", self.jobs.list()),
            DaemonRequest::ExecRg {
                args,
                cwd,
                raw_output,
                output_budget,
            } => {
                if let Some(budget) = output_budget {
                    if let Err(msg) = budget.validate() {
                        return DaemonResponse::error_msg("config", format!("{msg}\n"));
                    }
                    if raw_output && !budget.is_empty() {
                        return DaemonResponse::error_msg(
                            "config",
                            "[AXI: invalid_config] max_output_lines and max_output_bytes cannot be used with raw=true\n"
                                .to_string(),
                        );
                    }
                }
                let cwd_path = PathBuf::from(&cwd);
                let cfg = self.config.read().unwrap().clone();
                if let Err(msg) = cfg.check_allowed_directory(&cwd_path) {
                    return blocked_daemon_response(msg, &self.build_id);
                }
                if let Some(matched) = cfg.find_blocked_program("rg") {
                    return blocked_daemon_response(
                        format_blocked_command_error(&matched),
                        &self.build_id,
                    );
                }
                let env_empty = BTreeMap::new();
                let never_stop = || false;
                let mut err_buf = SpillBuffer::new();
                if raw_output {
                    let mut out_buf = SpillBuffer::new();
                    match try_run_builtin_stream(
                        "rg",
                        &args,
                        &cwd_path,
                        &env_empty,
                        None,
                        &mut out_buf,
                        &mut err_buf,
                        &never_stop,
                    ) {
                        StreamBuiltinOutcome::Handled { exit_code, route } => self
                            .finalize_response(
                                exit_code,
                                &mut out_buf,
                                &mut err_buf,
                                false,
                                route,
                                true,
                                start.elapsed().as_millis() as u64,
                                output_budget,
                                caller,
                            ),
                        StreamBuiltinOutcome::Fallback => self.run_rg_fallback(
                            &args,
                            &cwd_path,
                            raw_output,
                            start,
                            output_budget,
                            caller,
                        ),
                    }
                } else {
                    let rg_mode = detect_rg_output_mode(&args);
                    let policy = self.active_policy().with_budget_overrides(output_budget);
                    let mut out_writer =
                        RgAxiStreamWriter::with_mode(rg_mode, policy.clone(), caller);
                    match try_run_builtin_stream(
                        "rg",
                        &args,
                        &cwd_path,
                        &env_empty,
                        None,
                        &mut out_writer,
                        &mut err_buf,
                        &never_stop,
                    ) {
                        StreamBuiltinOutcome::Handled { exit_code, route } => {
                            let formatted_out = out_writer.finish_or_fallback();
                            self.finalize_formatted_stdout_response(
                                exit_code,
                                formatted_out,
                                &mut err_buf,
                                false,
                                route,
                                false,
                                start.elapsed().as_millis() as u64,
                                &policy,
                                caller,
                            )
                        }
                        StreamBuiltinOutcome::Fallback => {
                            drop(out_writer);
                            self.run_rg_fallback(
                                &args,
                                &cwd_path,
                                raw_output,
                                start,
                                output_budget,
                                caller,
                            )
                        }
                    }
                }
            }
            DaemonRequest::ExecPython {
                args,
                cwd,
                env,
                stdin_data,
                timeout_ms,
                raw_output,
            } => {
                let cwd_path = PathBuf::from(&cwd);
                let cfg = self.config.read().unwrap().clone();
                if let Err(msg) = cfg.check_allowed_directory(&cwd_path) {
                    return blocked_daemon_response(msg, &self.build_id);
                }
                if let Some(matched) = cfg.find_blocked_program("python") {
                    return blocked_daemon_response(
                        format_blocked_command_error(&matched),
                        &self.build_id,
                    );
                }
                let effective_env = cfg.to_env_policy().apply(&env, None);
                let effective_timeout_ms = if timeout_ms == 0 {
                    cfg.default_timeout_ms
                } else {
                    timeout_ms
                };
                let timeout = Duration::from_millis(effective_timeout_ms.max(1));
                if let Some(ref pool) = self.pypool {
                    if let Some(job_spec) =
                        parse_python_fastpath("python", &args, stdin_data.is_some())
                    {
                        if let Ok(mut res) = pool.try_execute(
                            &job_spec,
                            &cwd_path,
                            &effective_env,
                            axish_pypool::PythonStdin::from_slice(stdin_data.as_deref()),
                            timeout,
                            None,
                        ) {
                            return self.finalize_response(
                                res.exit_code,
                                &mut res.stdout,
                                &mut res.stderr,
                                res.timed_out,
                                "python-warm",
                                raw_output,
                                start.elapsed().as_millis() as u64,
                                None,
                                caller,
                            );
                        }
                    }
                }

                match run_command(
                    "python",
                    &args,
                    Some(&cwd_path),
                    Some(&effective_env),
                    stdin_data.as_deref(),
                    timeout,
                ) {
                    Ok(mut r) => self.finalize_response(
                        r.exit_code,
                        &mut r.stdout,
                        &mut r.stderr,
                        r.timed_out,
                        "fallback",
                        raw_output,
                        start.elapsed().as_millis() as u64,
                        None,
                        caller,
                    ),
                    Err(e) => DaemonResponse {
                        exit_code: 1,
                        stdout: String::new(),
                        stderr: format!("[AXI: python_fallback_error] {e}\n"),
                        timed_out: false,
                        cancelled: false,
                        route: "fallback".to_string(),
                        duration_ms: start.elapsed().as_millis() as u64,
                        bytes_saved: 0,
                        build_id: self.build_id.clone(),
                    },
                }
            }
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn start_job(
        &self,
        command: &str,
        cwd: &str,
        env: BTreeMap<String, String>,
        env_overrides: BTreeMap<String, String>,
        shell: Option<&str>,
        wait_for: Option<&str>,
        wait_ms: u64,
        wait_for_prompt: Option<bool>,
        owner_pid: Option<u32>,
        interactive: bool,
        tty: bool,
        cols: Option<u16>,
        rows: Option<u16>,
        caller: CallerInterface,
    ) -> DaemonResponse {
        if let Err(err) = validate_env_overrides(&env_overrides) {
            return DaemonResponse::error_msg("config", format!("{}\n", err.format_axi()));
        }
        let cfg = self.config.read().unwrap().clone();
        let effective_env = cfg.to_env_policy().apply(&env, Some(&env_overrides));
        if let Err(msg) = cfg.check_allowed_directory(Path::new(cwd)) {
            return blocked_daemon_response(msg, &self.build_id);
        }
        let effective_shell = match resolve_effective_shell(shell, &cfg) {
            Ok(s) => s,
            Err(err) => {
                return DaemonResponse::error_msg("config", format!("{}\n", err.format_axi()));
            }
        };
        if let Err(msg) = shell::check_shell_guardrails(&cfg, command, effective_shell) {
            return blocked_daemon_response(msg, &self.build_id);
        }
        let plan =
            match shell::plan_background(command, Path::new(cwd), effective_env, effective_shell) {
                Ok(plan) => plan,
                Err(stderr) => {
                    let route = if stderr.contains("[AXI: shell_not_found]") {
                        "shell-not-found"
                    } else {
                        "job"
                    };
                    return DaemonResponse {
                        exit_code: SHELL_NOT_FOUND_EXIT_CODE,
                        stderr,
                        build_id: self.build_id.clone(),
                        ..DaemonResponse::ok_msg(route, String::new())
                    };
                }
            };
        if let Err(msg) = cfg.check_allowed_directory(&plan.cwd) {
            return blocked_daemon_response(msg, &self.build_id);
        }
        if let Some(matched) = cfg.find_blocked_in_invocation(&plan.program, &plan.args) {
            return blocked_daemon_response(format_blocked_command_error(&matched), &self.build_id);
        }
        job_response(self.jobs.start(
            command,
            &plan,
            wait_for,
            Duration::from_millis(wait_ms),
            wait_for_prompt,
            owner_pid,
            interactive,
            tty,
            cols,
            rows,
            caller,
        ))
    }

    fn run_rg_fallback(
        &self,
        args: &[String],
        cwd_path: &Path,
        raw_output: bool,
        start: Instant,
        output_budget: Option<OutputBudget>,
        caller: CallerInterface,
    ) -> DaemonResponse {
        match run_command(
            "rg",
            args,
            Some(cwd_path),
            None,
            None,
            Duration::from_secs(120),
        ) {
            Ok(mut r) => self.finalize_response(
                r.exit_code,
                &mut r.stdout,
                &mut r.stderr,
                r.timed_out,
                "fallback",
                raw_output,
                start.elapsed().as_millis() as u64,
                output_budget,
                caller,
            ),
            Err(e) => DaemonResponse {
                exit_code: 2,
                stdout: String::new(),
                stderr: format!("[AXI: rg_fallback_error] {e}\n"),
                timed_out: false,
                cancelled: false,
                route: "fallback".to_string(),
                duration_ms: start.elapsed().as_millis() as u64,
                bytes_saved: 0,
                build_id: self.build_id.clone(),
            },
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn finalize_response(
        &self,
        exit_code: i32,
        raw_out: &mut SpillBuffer,
        raw_err: &mut SpillBuffer,
        timed_out: bool,
        route: &str,
        raw_output: bool,
        duration_ms: u64,
        output_budget: Option<OutputBudget>,
        caller: CallerInterface,
    ) -> DaemonResponse {
        self.finalize_response_with_rg_mode(
            exit_code,
            raw_out,
            raw_err,
            timed_out,
            route,
            None,
            raw_output,
            duration_ms,
            output_budget,
            caller,
        )
    }

    #[allow(clippy::too_many_arguments)]
    fn finalize_response_with_rg_mode(
        &self,
        exit_code: i32,
        raw_out: &mut SpillBuffer,
        raw_err: &mut SpillBuffer,
        timed_out: bool,
        route: &str,
        rg_mode: Option<RgOutputMode>,
        raw_output: bool,
        duration_ms: u64,
        output_budget: Option<OutputBudget>,
        caller: CallerInterface,
    ) -> DaemonResponse {
        let policy = if raw_output {
            self.active_policy()
        } else {
            self.active_policy().with_budget_overrides(output_budget)
        };
        let formatted_out = if raw_output {
            let s = raw_out.to_string_lossy();
            let len = s.len();
            AxiFormatted {
                text: s,
                truncated: false,
                run_id: None,
                raw_bytes: len,
                emitted_bytes: len,
            }
        } else {
            let effective_rg_mode = if route == "rg-inproc" {
                Some(rg_mode.unwrap_or(RgOutputMode::Content))
            } else {
                None
            };
            // An output that is small enough to compare may have been formatted before.
            let fmt_res = if raw_out.len() <= MAX_FORMATTED_INPUT as u64 {
                let raw = match raw_out.as_slice() {
                    Some(slice) => Cow::Borrowed(slice),
                    None => Cow::Owned(raw_out.to_vec_capped(MAX_FORMATTED_INPUT)),
                };
                format_axi_output_again(raw, effective_rg_mode, &policy, caller)
            } else {
                raw_out
                    .reader()
                    .and_then(|mut reader| match effective_rg_mode {
                        Some(mode) => format_rg_axi_output_reader_with_mode(
                            &mut reader,
                            mode,
                            &policy,
                            caller,
                        ),
                        None => format_axi_output_reader(&mut reader, &policy, caller),
                    })
            };
            match fmt_res {
                Ok(f) => f,
                Err(err) => {
                    let preview = raw_out.to_vec_capped(policy.max_bytes);
                    let raw_bytes = usize::try_from(raw_out.len()).unwrap_or(usize::MAX);
                    format_spill_error_fallback(&preview, raw_bytes, &err, &policy)
                }
            }
        };

        self.finalize_formatted_stdout_response(
            exit_code,
            formatted_out,
            raw_err,
            timed_out,
            route,
            raw_output,
            duration_ms,
            &policy,
            caller,
        )
    }

    #[allow(clippy::too_many_arguments)]
    fn finalize_formatted_stdout_response(
        &self,
        exit_code: i32,
        formatted_out: AxiFormatted,
        raw_err: &mut SpillBuffer,
        timed_out: bool,
        route: &str,
        raw_output: bool,
        duration_ms: u64,
        policy: &AxiPolicy,
        caller: CallerInterface,
    ) -> DaemonResponse {
        let AxiFormatted {
            text: stdout,
            truncated: out_trunc,
            raw_bytes: out_raw_b,
            emitted_bytes: out_emit_b,
            ..
        } = formatted_out;

        let (stderr, err_raw_b, err_emit_b, err_trunc) = if raw_output {
            let s = raw_err.to_string_lossy();
            let len = s.len();
            (s, len, len, false)
        } else {
            let fmt_res = raw_err
                .reader()
                .and_then(|mut reader| format_axi_output_reader(&mut reader, policy, caller));
            match fmt_res {
                Ok(f) => (f.text, f.raw_bytes, f.emitted_bytes, f.truncated),
                Err(err) => {
                    let preview = raw_err.to_vec_capped(policy.max_bytes);
                    let raw_bytes = usize::try_from(raw_err.len()).unwrap_or(usize::MAX);
                    let f = format_spill_error_fallback(&preview, raw_bytes, &err, policy);
                    (f.text, f.raw_bytes, f.emitted_bytes, f.truncated)
                }
            }
        };

        let raw_total = (out_raw_b + err_raw_b) as u64;
        let emit_total = (out_emit_b + err_emit_b) as u64;
        let bytes_saved = raw_total.saturating_sub(emit_total);
        let any_trunc = out_trunc || err_trunc;

        {
            let mut stats = self.stats.lock().unwrap();
            stats.record(route, raw_total, emit_total, any_trunc);
            if stats.total_calls.is_multiple_of(10) {
                let _ = stats.save(&self.stats_path);
            }
        }

        DaemonResponse {
            exit_code,
            stdout,
            stderr,
            timed_out,
            cancelled: false,
            route: route.to_string(),
            duration_ms,
            bytes_saved,
            build_id: self.build_id.clone(),
        }
    }
}

fn blocked_daemon_response(stderr: String, build_id: &str) -> DaemonResponse {
    DaemonResponse {
        exit_code: BLOCKED_EXIT_CODE,
        stdout: String::new(),
        stderr,
        timed_out: false,
        cancelled: false,
        route: "blocked".to_string(),
        duration_ms: 0,
        bytes_saved: 0,
        build_id: build_id.to_string(),
    }
}

fn job_response(res: Result<String, String>) -> DaemonResponse {
    match res {
        Ok(text) => DaemonResponse::ok_msg("job", text),
        Err(e) => DaemonResponse::error_msg("job", format!("[AXI: job_error] {e}\n")),
    }
}

/// Detects the effective ripgrep output mode from `args`, respecting `--` and skipping values of
/// flags that take a separate argument so pattern/glob values are never misread as mode flags.
fn detect_rg_output_mode(args: &[String]) -> RgOutputMode {
    let mut files_only = false;
    let mut files_with_matches = false;
    let mut count = false;
    let mut i = 0;

    while i < args.len() {
        let a = &args[i];
        if a == "--" {
            break;
        }
        if a.starts_with("--") {
            let (flag, has_eq_val) = match a.split_once('=') {
                Some((f, _)) => (f, true),
                None => (a.as_str(), false),
            };
            match flag {
                "--files" => files_only = true,
                "--files-with-matches" => files_with_matches = true,
                "--count" => count = true,
                "--regexp" | "--file" | "--glob" | "--iglob" | "--type" | "--type-not"
                | "--max-count" | "--after-context" | "--before-context" | "--context"
                | "--color"
                    if !has_eq_val =>
                {
                    i += 1;
                }
                _ => {}
            }
            i += 1;
            continue;
        }
        if a.starts_with('-') && a.len() > 1 {
            let bytes = a.as_bytes();
            let mut j = 1;
            while j < bytes.len() {
                match bytes[j] {
                    b'l' => files_with_matches = true,
                    b'c' => count = true,
                    b'e' | b'f' | b'g' | b't' | b'T' | b'm' | b'A' | b'B' | b'C' => {
                        if j + 1 == bytes.len() {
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
    }

    if files_only || files_with_matches {
        RgOutputMode::Files
    } else if count {
        RgOutputMode::Count
    } else {
        RgOutputMode::Content
    }
}

impl Default for DaemonCore {
    fn default() -> Self {
        Self::new()
    }
}

pub fn run_daemon_server(idle_timeout: Duration) -> io::Result<()> {
    run_daemon_server_with_build_id(&pipe_name(), idle_timeout, BUILD_ID.to_string(), None)
}

pub fn run_daemon_server_on(
    pipe: &str,
    idle_timeout: Duration,
    ready_tx: Option<std::sync::mpsc::Sender<()>>,
) -> io::Result<()> {
    run_daemon_server_with_build_id(pipe, idle_timeout, BUILD_ID.to_string(), ready_tx)
}

pub fn run_daemon_server_with_build_id(
    pipe: &str,
    idle_timeout: Duration,
    build_id: String,
    ready_tx: Option<std::sync::mpsc::Sender<()>>,
) -> io::Result<()> {
    let first_pipe = create_pipe_server(pipe, true)?;
    let mut spare_pipe = create_pipe_server(pipe, false)?;
    if let Some(tx) = ready_tx {
        let _ = tx.send(());
    }
    let core = Arc::new(DaemonCore::with_build_id(build_id));
    axish_builtins::walk_cache::enable();
    bashpool::enable();
    pwshpool::enable();

    {
        let core = core.clone();
        thread::spawn(move || core.release_when_idle());
    }

    {
        let core = core.clone();
        let pipe_wake = pipe.to_string();
        let check_every =
            (idle_timeout / 4).clamp(Duration::from_millis(25), Duration::from_secs(15));
        thread::spawn(move || loop {
            thread::sleep(check_every);
            if core.is_closed() {
                break;
            }
            if core.shutdown.load(Ordering::SeqCst) {
                if core.try_close() {
                    let _ = connect_pipe_client(&pipe_wake, 50);
                    break;
                }
                continue;
            }
            let idle = core.last_activity.lock().unwrap().elapsed();
            let current_idle_limit = core.effective_idle_timeout(idle_timeout);
            // Detached jobs run under their own supervisors, but promoted foreground jobs are
            // supervised in-daemon and must keep the daemon alive until they finish.
            if idle >= current_idle_limit
                && core.jobs.in_daemon_live_count() == 0
                && core.try_close()
            {
                let _ = connect_pipe_client(&pipe_wake, 50);
                break;
            }
        });
    }

    let mut current_pipe = first_pipe;
    loop {
        if wait_for_client(&current_pipe).is_err() {
            if core.is_closed() {
                break;
            }
            current_pipe = spare_pipe;
            spare_pipe = create_pipe_server(pipe, false)?;
            continue;
        }

        if core.is_closed() {
            break;
        }

        let connected = current_pipe;
        current_pipe = spare_pipe;
        spare_pipe = create_pipe_server(pipe, false)?;

        let core_ref = core.clone();
        let pipe_wake = pipe.to_string();
        thread::spawn(move || {
            let mut reader = connected;
            if verify_pipe_client_identity(&reader).is_err() {
                return;
            }
            let mut last_env = BTreeMap::new();
            while let Ok(mut env) = read_frame::<_, IpcEnvelope>(&mut reader) {
                if let DaemonRequest::ExecShell { env: vars, .. } = &mut env.request {
                    if env.same_env {
                        vars.clone_from(&last_env);
                    } else {
                        last_env.clone_from(vars);
                    }
                }
                // Hanging up without `REQUEST_STARTED` tells the client to go to another daemon.
                if !core_ref.begin_request() {
                    break;
                }
                let answered = {
                    let _answering = axish_win32::file_cache::Answering::start();
                    reader.write_all(&[REQUEST_STARTED]).is_ok()
                        && write_frame(&mut reader, &core_ref.handle_envelope(env)).is_ok()
                };
                // What only serves later commands waits for the reply to be on its way.
                axish_builtins::walk_cache::run_deferred();
                if core_ref.end_request() {
                    // Wake the accept loop so that it sees the closed daemon and exits.
                    let _ = connect_pipe_client(&pipe_wake, 50);
                    break;
                }
                if !answered {
                    break;
                }
            }
        });
    }

    core.save_stats();
    bashpool::clear();
    pwshpool::clear();
    Ok(())
}

/// A request without a response, split by the only question that matters for a retry.
#[derive(Debug)]
pub enum RpcError {
    /// The daemon did not execute the request, so it is safe to send or run it again.
    NotStarted(io::Error),
    /// The connection broke after the daemon started the request. Never repeat it.
    MaybeStarted(io::Error),
}

impl fmt::Display for RpcError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::NotStarted(e) => write!(f, "request not started: {e}"),
            Self::MaybeStarted(e) => write!(
                f,
                "lost the connection to axishd after the request started ({e}). It may have run \
                 completely or in part and was not run again; check its effects before repeating it"
            ),
        }
    }
}

pub fn send_rpc_on_conn(
    conn: &mut File,
    build_id: &str,
    req: &DaemonRequest,
) -> Result<DaemonResponse, RpcError> {
    send_rpc_on_conn_as(conn, build_id, CallerInterface::Cli, req)
}

pub fn send_rpc_on_conn_as(
    conn: &mut File,
    build_id: &str,
    caller: CallerInterface,
    req: &DaemonRequest,
) -> Result<DaemonResponse, RpcError> {
    let env = IpcEnvelope {
        build_id: build_id.to_string(),
        caller,
        same_env: false,
        request: req.clone(),
    };
    send_envelope(conn, &env)
}

/// Sends an envelope that the caller built, and reads its response.
pub fn send_envelope(conn: &mut File, env: &IpcEnvelope) -> Result<DaemonResponse, RpcError> {
    write_frame(conn, env)
        .and_then(|()| conn.read_exact(&mut [0u8; 1]))
        .map_err(RpcError::NotStarted)?;
    let resp: DaemonResponse = read_frame(conn).map_err(RpcError::MaybeStarted)?;
    if resp.route == "version-mismatch" {
        return Err(RpcError::NotStarted(io::Error::other(format!(
            "axishd runs another build ({})",
            resp.build_id
        ))));
    }
    Ok(resp)
}

/// Outcome of asking a daemon on `pipe` to shut down.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ShutdownOutcome {
    /// The daemon stopped and its pipe is gone.
    Stopped,
    /// No daemon was listening on `pipe`.
    NotRunning,
    /// The daemon refused shutdown (for example, in-daemon promoted jobs are active without `force`).
    Refused(String),
    /// Shutdown was accepted, but active requests are still draining after the wait window.
    StillRunning,
}

/// Asks the daemon on `pipe` to stop, waiting up to 2 s for it to exit.
/// When `force` is `false`, active in-daemon promoted jobs cause `ShutdownOutcome::Refused`.
/// When `force` is `true`, active in-daemon promoted jobs are terminated before stopping.
pub fn shutdown_pipe_daemon_with_force(pipe: &str, force: bool) -> ShutdownOutcome {
    match try_connect_pipe_once(pipe, 50) {
        Ok(mut conn) => {
            if let Ok(resp) = send_rpc_on_conn(&mut conn, "", &DaemonRequest::Shutdown { force }) {
                if resp.exit_code != 0 {
                    let msg = resp.stderr.trim();
                    return ShutdownOutcome::Refused(if msg.is_empty() {
                        "shutdown refused by axishd".to_string()
                    } else {
                        msg.to_string()
                    });
                }
            }
        }
        Err(e) if e.kind() == io::ErrorKind::NotFound => return ShutdownOutcome::NotRunning,
        Err(_) => {}
    }
    let deadline = Instant::now() + Duration::from_secs(2);
    loop {
        match try_connect_pipe_once(pipe, 5) {
            Err(e) if e.kind() == io::ErrorKind::NotFound => return ShutdownOutcome::Stopped,
            _ if Instant::now() >= deadline => return ShutdownOutcome::StillRunning,
            _ => thread::sleep(Duration::from_millis(5)),
        }
    }
}

/// Asks the daemon on `pipe` to stop, which it does after its running requests finish. Waits up to
/// 2 s and returns whether it is gone.
pub fn shutdown_pipe_daemon(pipe: &str) -> bool {
    matches!(
        shutdown_pipe_daemon_with_force(pipe, false),
        ShutdownOutcome::Stopped | ShutdownOutcome::NotRunning
    )
}

pub fn send_or_autostart(req: &DaemonRequest) -> Result<DaemonResponse, RpcError> {
    send_or_autostart_as(CallerInterface::Cli, req)
}

/// Sends `req` to the daemon of this build and starts that daemon when there is none. Sends the
/// request again only when the previous attempt certainly did not start it.
pub fn send_or_autostart_as(
    caller: CallerInterface,
    req: &DaemonRequest,
) -> Result<DaemonResponse, RpcError> {
    let pipe = pipe_name();
    let deadline = Instant::now() + Duration::from_millis(1500);
    loop {
        match try_connect_pipe_once(&pipe, 50) {
            Ok(mut conn) => match send_rpc_on_conn_as(&mut conn, BUILD_ID, caller, req) {
                // The daemon is exiting: its pipe disappears within a few milliseconds.
                Err(RpcError::NotStarted(_)) if Instant::now() < deadline => {
                    thread::sleep(Duration::from_millis(5));
                }
                res => return res,
            },
            Err(e) if e.kind() == io::ErrorKind::PermissionDenied => {
                return Err(RpcError::NotStarted(io::Error::new(
                    io::ErrorKind::PermissionDenied,
                    format!("refusing to connect to daemon pipe {pipe}: {e}"),
                )));
            }
            Err(_) => break,
        }
    }
    spawn_daemon_detached().map_err(|e| {
        RpcError::NotStarted(io::Error::new(
            e.kind(),
            format!("axishd {BUILD_ID} cannot start ({e}); restart this session"),
        ))
    })?;
    let mut conn = connect_pipe_client(&pipe, 1500).map_err(|e| {
        RpcError::NotStarted(io::Error::new(
            e.kind(),
            format!(
                "axishd {BUILD_ID} is not available ({e}); if axish was upgraded, restart this session"
            ),
        ))
    })?;
    send_rpc_on_conn_as(&mut conn, BUILD_ID, caller, req)
}

fn spawn_daemon_detached() -> io::Result<()> {
    spawn_detached_no_inherit(&running_exe()?, &["--daemon"])
}

pub fn current_env_map() -> BTreeMap<String, String> {
    env::vars().collect()
}

pub fn current_cwd_string() -> String {
    env::current_dir()
        .unwrap_or_else(|_| Path::new(".").to_path_buf())
        .to_string_lossy()
        .into_owned()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn named_pipe_handles_8_concurrent_requests() {
        let test_pipe = format!(r"\\.\pipe\axishd-test-{}", std::process::id());
        let (tx, rx) = std::sync::mpsc::channel();
        let pipe_srv = test_pipe.clone();
        let srv_handle = thread::spawn(move || {
            let _ = run_daemon_server_on(&pipe_srv, Duration::from_secs(30), Some(tx));
        });
        rx.recv_timeout(Duration::from_secs(5))
            .expect("server ready");

        let mut clients = Vec::new();
        for i in 0..8 {
            let p = test_pipe.clone();
            clients.push(thread::spawn(move || {
                let mut conn = connect_pipe_client(&p, 2000).expect("client connected");
                let req = DaemonRequest::ExecShell {
                    command: format!("echo worker-{i}"),
                    cwd: current_cwd_string(),
                    env: current_env_map(),
                    env_overrides: BTreeMap::new(),
                    timeout_ms: 5000,
                    raw_output: true,
                    request_key: None,
                    owner_pid: None,
                    shell: None,
                    yield_ms: None,
                    on_timeout: None,
                    interactive: false,
                    tty: false,
                    cols: None,
                    rows: None,
                    output_budget: None,
                };
                let resp = send_rpc_on_conn(&mut conn, BUILD_ID, &req).unwrap();
                assert_eq!(resp.exit_code, 0);
                assert_eq!(resp.stdout.trim(), format!("worker-{i}"));
            }));
        }

        for c in clients {
            c.join().expect("client thread succeeded");
        }

        let mut shutdown_conn = connect_pipe_client(&test_pipe, 1000).unwrap();
        let _ = send_rpc_on_conn(
            &mut shutdown_conn,
            BUILD_ID,
            &DaemonRequest::Shutdown { force: false },
        )
        .unwrap();
        let _ = srv_handle.join();
    }

    #[test]
    fn python_timeout_kills_parent_and_grandchild_tree() {
        let dir = std::env::temp_dir().join(format!("axish-pytimeout-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let pid_file = dir.join("grandchild.pid");

        let py_code = format!(
            "import os, subprocess, sys, time; \
             p = subprocess.Popen([sys.executable, '-c', 'import time; time.sleep(60)']); \
             f = open(r'{}', 'w'); f.write(str(p.pid)); f.flush(); os.fsync(f.fileno()); f.close(); \
             time.sleep(60)",
            pid_file.display()
        );

        let core = DaemonCore::new();
        let resp = core.handle(DaemonRequest::ExecPython {
            args: vec!["-u".into(), "-c".into(), py_code],
            cwd: dir.to_string_lossy().into_owned(),
            env: current_env_map(),
            stdin_data: None,
            timeout_ms: 2500,
            raw_output: true,
        });

        assert!(
            resp.timed_out,
            "expected timeout, got exit_code={} stderr={}",
            resp.exit_code, resp.stderr
        );
        assert!(
            resp.duration_ms < 15_000,
            "took too long: {}ms",
            resp.duration_ms
        );

        let gc_pid: u32 = std::fs::read_to_string(&pid_file)
            .expect("grandchild pid file written")
            .trim()
            .parse()
            .expect("valid pid");

        thread::sleep(Duration::from_millis(150));
        let check = run_command(
            "pwsh",
            &[
                "-NoProfile".into(),
                "-Command".into(),
                format!("if (Get-Process -Id {gc_pid} -ErrorAction SilentlyContinue) {{ exit 1 }} else {{ exit 0 }}"),
            ],
            None,
            None,
            None,
            Duration::from_secs(5),
        )
        .unwrap();
        let _ = std::fs::remove_dir_all(&dir);
        assert_eq!(
            check.exit_code, 0,
            "grandchild python PID {gc_pid} survived timeout!"
        );
    }

    #[test]
    fn cancel_that_arrives_before_exec_still_stops_the_command() {
        let core = DaemonCore::new();
        core.handle(DaemonRequest::Cancel {
            request_key: "early".into(),
        });
        let t0 = Instant::now();
        let resp = core.handle(DaemonRequest::ExecShell {
            command: "ping -n 30 127.0.0.1".into(),
            cwd: current_cwd_string(),
            env: current_env_map(),
            env_overrides: BTreeMap::new(),
            timeout_ms: 60_000,
            raw_output: true,
            request_key: Some("early".into()),
            owner_pid: None,
            shell: None,
            yield_ms: None,
            on_timeout: None,
            interactive: false,
            tty: false,
            cols: None,
            rows: None,
            output_budget: None,
        });
        assert!(
            resp.cancelled,
            "exit={} stderr={}",
            resp.exit_code, resp.stderr
        );
        assert!(t0.elapsed() < Duration::from_secs(2), "{:?}", t0.elapsed());
        assert!(core.inflight.lock().unwrap().is_empty());
    }

    #[test]
    fn version_mismatch_triggers_handshake_rejection_and_shutdown() {
        let test_pipe = format!(r"\\.\pipe\axishd-vertest-{}", std::process::id());
        let (tx, rx) = std::sync::mpsc::channel();
        let pipe_srv = test_pipe.clone();
        let srv_handle = thread::spawn(move || {
            let _ = run_daemon_server_with_build_id(
                &pipe_srv,
                Duration::from_secs(30),
                "0.0.0-stale".to_string(),
                Some(tx),
            );
        });
        rx.recv_timeout(Duration::from_secs(5))
            .expect("server ready");

        let mut conn = connect_pipe_client(&test_pipe, 1000).unwrap();
        match send_rpc_on_conn(&mut conn, BUILD_ID, &DaemonRequest::Ping) {
            Err(RpcError::NotStarted(e)) => assert!(e.to_string().contains("0.0.0-stale"), "{e}"),
            other => panic!("a mismatched daemon must refuse the request: {other:?}"),
        }

        drop(conn);
        assert!(shutdown_pipe_daemon(&test_pipe));
        srv_handle.join().expect("stale daemon exited");
    }

    #[test]
    fn broken_connection_is_retryable_only_before_the_request_started() {
        for started in [false, true] {
            let pipe = format!(r"\\.\pipe\axishd-ack-{started}-{}", std::process::id());
            let mut server = create_pipe_server(&pipe, true).unwrap();
            let srv = thread::spawn(move || {
                wait_for_client(&server).unwrap();
                let _: IpcEnvelope = read_frame(&mut server).unwrap();
                if started {
                    server.write_all(&[REQUEST_STARTED]).unwrap();
                }
            });
            let mut conn = connect_pipe_client(&pipe, 1000).unwrap();
            let err = send_rpc_on_conn(&mut conn, BUILD_ID, &DaemonRequest::Ping).unwrap_err();
            assert_eq!(matches!(err, RpcError::MaybeStarted(_)), started, "{err:?}");
            srv.join().unwrap();
        }
    }

    #[test]
    fn daemon_closes_only_when_idle_and_then_refuses_requests() {
        let core = DaemonCore::new();
        assert!(core.begin_request());
        assert!(!core.try_close(), "closed with a request running");
        core.shutdown.store(true, Ordering::SeqCst);
        assert!(core.begin_request(), "a stopping daemon still serves");
        assert!(!core.end_request());
        assert!(core.end_request(), "the last request closes the daemon");
        assert!(core.is_closed());
        assert!(!core.begin_request(), "a closed daemon started a request");
    }

    #[test]
    fn daemon_shuts_down_after_idle_timeout() {
        let test_pipe = format!(r"\\.\pipe\axishd-idletest-{}", std::process::id());
        let (tx, rx) = std::sync::mpsc::channel();
        let pipe_srv = test_pipe.clone();
        let srv_handle = thread::spawn(move || {
            let _ = run_daemon_server_with_build_id(
                &pipe_srv,
                Duration::from_millis(120),
                BUILD_ID.to_string(),
                Some(tx),
            );
        });
        rx.recv_timeout(Duration::from_secs(5))
            .expect("server ready");
        srv_handle.join().expect("daemon exited cleanly on idle");
    }

    #[test]
    fn daemon_config_updates_live_and_enforces_mcp_security_guardrails() {
        let dir = std::env::temp_dir().join(format!("axish-dcfg-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let cfg_path = dir.join("config.json");
        let log_dir = dir.join("logs");
        let core =
            DaemonCore::with_config_and_log_dir(BUILD_ID.to_string(), cfg_path.clone(), log_dir);

        // Diagnostics reports build_id, config_path, pypool, and probed shells
        let diag_resp = core.handle(DaemonRequest::Diagnostics);
        assert_eq!(diag_resp.exit_code, 0);
        let diag: DaemonDiagnostics = serde_json::from_str(&diag_resp.stdout).unwrap();
        assert_eq!(diag.build_id, BUILD_ID);
        assert_eq!(diag.config_path, cfg_path.display().to_string());
        for bin in PROBED_BINARIES {
            assert!(diag.shells.contains_key(*bin), "missing shell probe: {bin}");
        }
        for shell_name in ["pwsh", "powershell", "cmd", "bash"] {
            assert!(
                diag.shells.contains_key(shell_name),
                "missing selectable shell probe: {shell_name}"
            );
        }

        // MCP can update default_shell and it persists and applies live without restart
        let set_shell = core.handle_for(
            DaemonRequest::SetConfig {
                key: "default_shell".to_string(),
                value: serde_json::json!("cmd"),
            },
            CallerInterface::Mcp,
        );
        assert_eq!(set_shell.exit_code, 0, "{}", set_shell.stderr);
        assert_eq!(RuntimeConfig::load(&cfg_path).default_shell, "cmd");

        let mut cmd_env = current_env_map();
        cmd_env.retain(|key, _| !key.eq_ignore_ascii_case("AX_TEST"));
        let cmd_out = core.handle_for(
            DaemonRequest::ExecShell {
                command: "set AX_TEST=42 && echo %AX_TEST%".to_string(),
                cwd: current_cwd_string(),
                env: cmd_env,
                env_overrides: BTreeMap::new(),
                timeout_ms: 15_000,
                raw_output: true,
                request_key: None,
                owner_pid: None,
                shell: None,
                yield_ms: None,
                on_timeout: None,
                interactive: false,
                tty: false,
                cols: None,
                rows: None,
                output_budget: None,
            },
            CallerInterface::Mcp,
        );
        assert_eq!(cmd_out.exit_code, 0, "{}", cmd_out.stderr);
        assert_eq!(cmd_out.route, "cmd");
        assert_eq!(cmd_out.stdout.trim(), "%AX_TEST%");

        // Unknown per-call shell returns [AXI: invalid_config]
        let bad_shell = core.handle_for(
            DaemonRequest::ExecShell {
                command: "echo hi".to_string(),
                cwd: current_cwd_string(),
                env: current_env_map(),
                env_overrides: BTreeMap::new(),
                timeout_ms: 5_000,
                raw_output: true,
                request_key: None,
                owner_pid: None,
                shell: Some("zsh".to_string()),
                yield_ms: None,
                on_timeout: None,
                interactive: false,
                tty: false,
                cols: None,
                rows: None,
                output_budget: None,
            },
            CallerInterface::Mcp,
        );
        assert_ne!(bad_shell.exit_code, 0);
        assert!(
            bad_shell.stderr.contains("[AXI: invalid_config]"),
            "{}",
            bad_shell.stderr
        );

        // Restore default_shell to auto
        let reset_shell = core.handle_for(
            DaemonRequest::SetConfig {
                key: "default_shell".to_string(),
                value: serde_json::json!("auto"),
            },
            CallerInterface::Mcp,
        );
        assert_eq!(reset_shell.exit_code, 0, "{}", reset_shell.stderr);

        // MCP cannot edit blocked_commands by default
        let deny = core.handle_for(
            DaemonRequest::SetConfig {
                key: "blocked_commands".to_string(),
                value: serde_json::json!([]),
            },
            CallerInterface::Mcp,
        );
        assert_ne!(deny.exit_code, 0);
        assert!(
            deny.stderr.contains("[AXI: permission_denied]"),
            "{}",
            deny.stderr
        );

        // MCP can update max_lines and it persists atomically to config.json
        let ok = core.handle_for(
            DaemonRequest::SetConfig {
                key: "max_lines".to_string(),
                value: serde_json::json!(320),
            },
            CallerInterface::Mcp,
        );
        assert_eq!(ok.exit_code, 0, "{}", ok.stderr);
        assert_eq!(core.active_policy().max_lines, 320);
        assert_eq!(RuntimeConfig::load(&cfg_path).max_lines, 320);

        // CLI can update blocked_commands
        let cli_ok = core.handle_for(
            DaemonRequest::SetConfig {
                key: "blocked_commands".to_string(),
                value: serde_json::json!(["diskpart", "custom_danger"]),
            },
            CallerInterface::Cli,
        );
        assert_eq!(cli_ok.exit_code, 0, "{}", cli_ok.stderr);

        // Background job rejects blocked command before spawning supervisor
        let job_blocked = core.handle_for(
            DaemonRequest::JobStart {
                command: "custom_danger --now".to_string(),
                cwd: current_cwd_string(),
                env: BTreeMap::new(),
                env_overrides: BTreeMap::new(),
                wait_for: None,
                wait_ms: 100,
                wait_for_prompt: None,
                owner_pid: None,
                interactive: false,
                tty: false,
                cols: None,
                rows: None,
                shell: None,
            },
            CallerInterface::Mcp,
        );
        assert_eq!(job_blocked.exit_code, BLOCKED_EXIT_CODE);
        assert_eq!(job_blocked.route, "blocked");
        assert!(
            job_blocked.stderr.contains("[AXI: blocked_command]"),
            "{}",
            job_blocked.stderr
        );

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn set_config_never_overwrites_a_config_file_it_cannot_load() {
        let dir = std::env::temp_dir().join(format!("axish-dcfg-bad-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let cfg_path = dir.join("config.json");
        let broken = r#"{"allowed_directories": ["C:\\work"],}"#;
        std::fs::write(&cfg_path, broken).unwrap();
        let core = DaemonCore::with_config_and_log_dir(
            BUILD_ID.to_string(),
            cfg_path.clone(),
            dir.join("logs"),
        );
        let set = || {
            core.handle(DaemonRequest::SetConfig {
                key: "max_lines".to_string(),
                value: serde_json::json!(320),
            })
        };

        let refused = set();
        assert_ne!(refused.exit_code, 0);
        assert!(
            refused.stderr.contains("[AXI: config_load_error]"),
            "{}",
            refused.stderr
        );
        assert_eq!(std::fs::read_to_string(&cfg_path).unwrap(), broken);
        assert!(core.diagnostics().config_error.is_some());

        // An explicit reset replaces the file and unblocks later edits.
        assert_eq!(core.handle(DaemonRequest::ResetConfig).exit_code, 0);
        assert_eq!(core.diagnostics().config_error, None);
        assert_eq!(set().exit_code, 0);
        assert_eq!(RuntimeConfig::load(&cfg_path).max_lines, 320);

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn config_file_fixed_after_a_broken_startup_keeps_its_settings() {
        let dir = std::env::temp_dir().join(format!("axish-dcfg-fixed-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let cfg_path = dir.join("config.json");
        let start = || {
            DaemonCore::with_config_and_log_dir(
                BUILD_ID.to_string(),
                cfg_path.clone(),
                dir.join("logs"),
            )
        };
        let set = |core: &DaemonCore| {
            core.handle(DaemonRequest::SetConfig {
                key: "max_lines".to_string(),
                value: serde_json::json!(320),
            })
        };

        std::fs::write(&cfg_path, r#"{"allowed_directories": ["C:\\work"],}"#).unwrap();
        let core = start();
        let fixed = r#"{"allowed_directories": ["C:\\work"]}"#;
        std::fs::write(&cfg_path, fixed).unwrap();

        // This daemon still runs on defaults, so it keeps reporting that and must not save them.
        assert!(core.diagnostics().config_error.is_some());
        let refused = set(&core);
        assert_ne!(refused.exit_code, 0);
        assert!(
            refused.stderr.contains("[AXI: config_load_error]")
                && refused.stderr.contains("axish daemon stop"),
            "{}",
            refused.stderr
        );
        assert_eq!(std::fs::read_to_string(&cfg_path).unwrap(), fixed);

        // A restarted daemon reads the fixed file, and later edits keep its settings.
        let restarted = start();
        assert_eq!(restarted.diagnostics().config_error, None);
        assert_eq!(set(&restarted).exit_code, 0);
        let saved = RuntimeConfig::load(&cfg_path);
        assert_eq!(saved.max_lines, 320);
        assert_eq!(saved.allowed_directories, [r"C:\work"]);

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn daemon_pipe_rejects_duplicate_first_instance_with_permission_denied() {
        let test_pipe = format!(r"\\.\pipe\axishd-acl-dup-{}", std::process::id());
        let _first = create_pipe_server(&test_pipe, true).expect("first instance created");
        let err = create_pipe_server(&test_pipe, true)
            .expect_err("duplicate first instance must fail with access denied");
        assert_eq!(err.kind(), io::ErrorKind::PermissionDenied);
    }

    #[test]
    fn resolve_exec_timing_handles_yield_detach_and_ceiling_combinations() {
        // Default: omit yield_ms and on_timeout -> kill at timeout_ms (or default).
        assert_eq!(
            resolve_exec_timing(0, 120_000, None, None),
            Ok((120_000, false, None))
        );
        assert_eq!(
            resolve_exec_timing(5_000, 120_000, None, None),
            Ok((5_000, false, None))
        );

        // yield_ms without timeout_ms -> detach at yield_ms, no hard ceiling.
        assert_eq!(
            resolve_exec_timing(0, 120_000, Some(500), None),
            Ok((500, true, None))
        );

        // yield_ms with larger timeout_ms -> detach at yield_ms, hard ceiling at timeout_ms.
        assert_eq!(
            resolve_exec_timing(1_500, 120_000, Some(500), None),
            Ok((500, true, Some(1_500)))
        );

        // yield_ms >= timeout_ms under detach mode -> rejected with [AXI: invalid_config].
        for (timeout_ms, yield_ms, policy) in [
            (1_000, 2_000, None),
            (1_000, 1_000, None),
            (1_000, 2_000, Some(TimeoutPolicy::Detach)),
            (1_000, 1_000, Some(TimeoutPolicy::Detach)),
        ] {
            let err = resolve_exec_timing(timeout_ms, 120_000, Some(yield_ms), policy)
                .expect_err("yield_ms >= timeout_ms under detach must be rejected");
            assert!(
                err.contains("[AXI: invalid_config]")
                    && err.contains("yield_ms")
                    && err.contains("timeout_ms"),
                "{err}"
            );
        }

        // on_timeout=detach without yield_ms -> detach at timeout_ms, no post-detach ceiling.
        assert_eq!(
            resolve_exec_timing(1_000, 120_000, None, Some(TimeoutPolicy::Detach)),
            Ok((1_000, true, None))
        );

        // Explicit on_timeout=kill overrides yield_ms default detach.
        assert_eq!(
            resolve_exec_timing(5_000, 120_000, Some(500), Some(TimeoutPolicy::Kill)),
            Ok((500, false, None))
        );
    }

    #[test]
    fn exec_shell_rejects_yield_ms_and_on_timeout_with_trailing_ampersand() {
        let core = DaemonCore::new();
        for (yield_ms, on_timeout, expected) in [
            (Some(500), None, "yield_ms"),
            (None, Some(TimeoutPolicy::Detach), "on_timeout"),
            (Some(500), Some(TimeoutPolicy::Kill), "yield_ms"),
        ] {
            let resp = core.handle(DaemonRequest::ExecShell {
                command: "echo hi &".into(),
                cwd: current_cwd_string(),
                env: current_env_map(),
                env_overrides: BTreeMap::new(),
                timeout_ms: 5_000,
                raw_output: false,
                request_key: None,
                owner_pid: None,
                shell: None,
                yield_ms,
                on_timeout,
                interactive: false,
                tty: false,
                cols: None,
                rows: None,
                output_budget: None,
            });
            assert_ne!(resp.exit_code, 0, "{resp:?}");
            assert!(
                resp.stderr.contains("[AXI: invalid_config]") && resp.stderr.contains(expected),
                "{}",
                resp.stderr
            );
        }
    }

    #[test]
    fn shutdown_guard_blocks_close_while_in_daemon_promoted_jobs_are_live() {
        let core = DaemonCore::new();
        let counter = core.jobs.in_daemon_jobs_counter();
        counter.store(2, Ordering::SeqCst);

        assert!(
            !core.try_close(),
            "daemon must not close while promoted jobs are live"
        );
        assert!(core.begin_request());
        let refused = core.handle(DaemonRequest::Shutdown { force: false });
        assert_ne!(refused.exit_code, 0, "{refused:?}");
        assert!(
            refused.stderr.contains("2 promoted job(s)") && refused.stderr.contains("--force"),
            "{}",
            refused.stderr
        );
        assert!(!core.shutdown.load(Ordering::SeqCst));
        assert!(
            !core.end_request(),
            "end_request must not close daemon when shutdown was refused"
        );
        assert!(!core.is_closed());

        // Even if shutdown flag is armed while a promoted job is live, end_request refuses close.
        assert!(core.begin_request());
        core.shutdown.store(true, Ordering::SeqCst);
        assert!(!core.end_request());
        assert!(!core.is_closed());

        // Once promoted jobs finish, try_close succeeds.
        counter.store(0, Ordering::SeqCst);
        assert!(core.try_close());
        assert!(core.is_closed());
    }

    #[test]
    fn forced_shutdown_terminates_promoted_job_with_daemon_stopped_reason() {
        let core = DaemonCore::new();
        let promoted = core.handle(DaemonRequest::ExecShell {
            command: "ping -n 30 127.0.0.1".into(),
            cwd: current_cwd_string(),
            env: current_env_map(),
            env_overrides: BTreeMap::new(),
            timeout_ms: 0,
            raw_output: false,
            request_key: None,
            owner_pid: None,
            shell: None,
            yield_ms: Some(250),
            on_timeout: Some(TimeoutPolicy::Detach),
            interactive: false,
            tty: false,
            cols: None,
            rows: None,
            output_budget: None,
        });
        assert_eq!(promoted.exit_code, 0, "{promoted:?}");
        assert_eq!(promoted.route, "job", "{promoted:?}");
        assert!(
            core.jobs.in_daemon_live_count() >= 1,
            "expected promoted job to be supervised in-daemon"
        );

        let job_id = promoted
            .stdout
            .split("background job ")
            .nth(1)
            .and_then(|s| s.split(|c: char| !c.is_ascii_alphanumeric()).next())
            .expect("promoted output contains job id")
            .to_string();

        // Non-forced shutdown must refuse and leave the promoted job running.
        let refused = core.handle(DaemonRequest::Shutdown { force: false });
        assert_ne!(refused.exit_code, 0, "{refused:?}");
        assert!(
            refused.stderr.contains("promoted job(s)") && refused.stderr.contains("--force"),
            "{}",
            refused.stderr
        );
        assert!(core.jobs.in_daemon_live_count() >= 1);

        // Forced shutdown terminates the promoted job cleanly and records "daemon stopped".
        let forced = core.handle(DaemonRequest::Shutdown { force: true });
        assert_eq!(forced.exit_code, 0, "{forced:?}");
        assert_eq!(core.jobs.in_daemon_live_count(), 0);
        assert!(core.shutdown.load(Ordering::SeqCst));

        let output = core
            .jobs
            .output(&job_id, None, Some(10), CallerInterface::Cli)
            .expect("job output readable after forced shutdown");
        assert!(
            output.contains("killed (daemon stopped)"),
            "expected killed (daemon stopped), got:\n{output}"
        );
    }

    #[test]
    fn cancel_is_destructive_even_when_detach_on_timeout_is_enabled() {
        let core = DaemonCore::new();
        core.handle(DaemonRequest::Cancel {
            request_key: "detach-cancel".into(),
        });
        let t0 = Instant::now();
        let resp = core.handle(DaemonRequest::ExecShell {
            command: "ping -n 30 127.0.0.1".into(),
            cwd: current_cwd_string(),
            env: current_env_map(),
            env_overrides: BTreeMap::new(),
            timeout_ms: 60_000,
            raw_output: true,
            request_key: Some("detach-cancel".into()),
            owner_pid: None,
            shell: None,
            yield_ms: Some(10_000),
            on_timeout: Some(TimeoutPolicy::Detach),
            interactive: false,
            tty: false,
            cols: None,
            rows: None,
            output_budget: None,
        });
        assert!(resp.cancelled, "expected cancel, got {resp:?}");
        assert_ne!(resp.route, "job");
        assert!(t0.elapsed() < Duration::from_secs(2), "{:?}", t0.elapsed());
    }

    #[test]
    fn exec_shell_rejects_tty_dims_without_tty_or_invalid_dimensions() {
        let core = DaemonCore::new();
        for (tty, cols, rows) in [
            (false, Some(100), None),
            (false, None, Some(40)),
            (true, Some(0), Some(30)),
            (true, Some(120), Some(0)),
            (true, Some(i16::MAX as u16 + 1), Some(30)),
        ] {
            let resp = core.handle(DaemonRequest::ExecShell {
                command: "echo hi".into(),
                cwd: current_cwd_string(),
                env: current_env_map(),
                timeout_ms: 5_000,
                raw_output: false,
                request_key: None,
                owner_pid: None,
                shell: None,
                yield_ms: None,
                on_timeout: None,
                interactive: false,
                tty,
                cols,
                rows,
                env_overrides: Default::default(),
                output_budget: None,
            });
            assert_ne!(resp.exit_code, 0, "{resp:?}");
            assert!(
                resp.stderr.contains("[AXI: invalid_config]"),
                "tty={tty} cols={cols:?} rows={rows:?}: {}",
                resp.stderr
            );
        }
    }

    #[test]
    fn foreground_conpty_cancel_stops_process_without_deadlock() {
        let core = DaemonCore::new();
        core.handle(DaemonRequest::Cancel {
            request_key: "tty-cancel".into(),
        });
        let t0 = Instant::now();
        let resp = core.handle(DaemonRequest::ExecShell {
            command: "ping -n 30 127.0.0.1".into(),
            cwd: current_cwd_string(),
            env: current_env_map(),
            timeout_ms: 60_000,
            raw_output: true,
            request_key: Some("tty-cancel".into()),
            owner_pid: None,
            shell: None,
            yield_ms: None,
            on_timeout: Some(TimeoutPolicy::Kill),
            interactive: false,
            tty: true,
            cols: Some(100),
            rows: Some(30),
            env_overrides: Default::default(),
            output_budget: None,
        });
        assert!(resp.cancelled, "expected cancel, got {resp:?}");
        assert!(t0.elapsed() < Duration::from_secs(3), "{:?}", t0.elapsed());
        assert_eq!(core.jobs.in_daemon_live_count(), 0);
    }

    #[test]
    fn finalize_response_falls_back_with_banner_and_records_truncated_on_spill_error() {
        let dir = std::env::temp_dir().join(format!("axish-dfallback-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let cfg_path = dir.join("config.json");
        // Point log_dir to an existing regular file so spill-log creation deterministically fails.
        let blocker = dir.join("logs-blocker");
        std::fs::write(&blocker, b"not-a-dir").unwrap();

        let core = DaemonCore::with_config_and_log_dir(BUILD_ID.to_string(), cfg_path, blocker);
        let payload = "stdout-line\n".repeat(5_000);
        let mut raw_out = SpillBuffer::from_vec(payload.as_bytes().to_vec());
        let mut raw_err = SpillBuffer::new();
        // The stats file is the user's own, so only the difference is this call's.
        let truncations_before = core.stats.lock().unwrap().truncations;

        let resp = core.finalize_response(
            0,
            &mut raw_out,
            &mut raw_err,
            false,
            "exec",
            false,
            5,
            None,
            CallerInterface::Mcp,
        );
        assert!(resp.stdout.contains("stdout-line"), "{}", resp.stdout);
        assert!(
            resp.stdout.contains("[AXI: spill_format_error"),
            "{}",
            resp.stdout
        );
        assert!(
            resp.stdout.len() <= core.active_policy().max_bytes + 256,
            "stdout len={}",
            resp.stdout.len()
        );
        assert_eq!(
            core.stats.lock().unwrap().truncations,
            truncations_before + 1
        );

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn env_policy_strips_secrets_and_merges_per_call_overrides() {
        let dir = std::env::temp_dir().join(format!("axish-denv-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let cfg_path = dir.join("config.json");
        let log_dir = dir.join("logs");
        std::fs::write(&cfg_path, r#"{"env_ignore_default_excludes": false}"#).unwrap();

        let core = DaemonCore::with_config_and_log_dir(BUILD_ID.to_string(), cfg_path, log_dir);
        let mut host_env = current_env_map();
        host_env.insert("OPENAI_API_KEY".to_string(), "sk-leaked".to_string());
        host_env.insert("GITHUB_TOKEN".to_string(), "ghp-leaked".to_string());
        host_env.insert(
            "AWS_SECRET_ACCESS_KEY".to_string(),
            "aws-leaked".to_string(),
        );
        host_env.insert("SAFE_HOST_VAR".to_string(), "visible".to_string());

        let resp = core.handle_for(
            DaemonRequest::ExecShell {
                command: "echo \"$OPENAI_API_KEY|$GITHUB_TOKEN|$AWS_SECRET_ACCESS_KEY|$SAFE_HOST_VAR|$FOO\"".to_string(),
                cwd: current_cwd_string(),
                env: host_env.clone(),
                env_overrides: BTreeMap::from([("FOO".to_string(), "bar".to_string())]),
                timeout_ms: 10_000,
                raw_output: true,
                request_key: None,
                owner_pid: None,
                shell: None,
                yield_ms: None,
                on_timeout: None,
                interactive: false,
                tty: false,
                cols: None,
                rows: None,
                output_budget: None,
            },
            CallerInterface::Mcp,
        );
        assert_eq!(resp.exit_code, 0, "{}", resp.stderr);
        assert_eq!(resp.stdout.trim(), "|||visible|bar");

        // Invalid override key returns [AXI: invalid_config]
        let bad = core.handle_for(
            DaemonRequest::ExecShell {
                command: "echo hi".to_string(),
                cwd: current_cwd_string(),
                env: host_env,
                env_overrides: BTreeMap::from([("BAD=NAME".to_string(), "1".to_string())]),
                timeout_ms: 10_000,
                raw_output: true,
                request_key: None,
                owner_pid: None,
                shell: None,
                yield_ms: None,
                on_timeout: None,
                interactive: false,
                tty: false,
                cols: None,
                rows: None,
                output_budget: None,
            },
            CallerInterface::Mcp,
        );
        assert_ne!(bad.exit_code, 0);
        assert!(
            bad.stderr.contains("[AXI: invalid_config]"),
            "{}",
            bad.stderr
        );

        // MCP cannot relax env_inherit when allow_mcp_security_edits is false
        let denied = core.handle_for(
            DaemonRequest::SetConfig {
                key: "env_ignore_default_excludes".to_string(),
                value: serde_json::json!(true),
            },
            CallerInterface::Mcp,
        );
        assert_ne!(denied.exit_code, 0);
        assert!(
            denied.stderr.contains("[AXI: permission_denied]"),
            "{}",
            denied.stderr
        );

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn finalize_response_applies_per_call_output_budget_and_rejects_invalid() {
        let dir = std::env::temp_dir().join(format!("axish-dbudget-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let cfg_path = dir.join("config.json");
        let log_dir = dir.join("logs");
        let core = DaemonCore::with_config_and_log_dir(BUILD_ID.to_string(), cfg_path, log_dir);

        // 220 lines (> default 180): default policy truncates, expanded per-call budget does not.
        let payload: String = (1..=220).map(|i| format!("row-{i:03}\n")).collect();
        let mut raw_default = SpillBuffer::from_vec(payload.as_bytes().to_vec());
        let mut raw_err = SpillBuffer::new();
        let default_resp = core.finalize_response(
            0,
            &mut raw_default,
            &mut raw_err,
            false,
            "exec",
            false,
            1,
            None,
            CallerInterface::Mcp,
        );
        assert!(
            default_resp.stdout.contains("read_log"),
            "{}",
            default_resp.stdout
        );

        let mut raw_expanded = SpillBuffer::from_vec(payload.as_bytes().to_vec());
        let mut raw_err2 = SpillBuffer::new();
        let expanded_resp = core.finalize_response(
            0,
            &mut raw_expanded,
            &mut raw_err2,
            false,
            "exec",
            false,
            1,
            Some(OutputBudget {
                max_lines: Some(250),
                max_bytes: Some(64 * 1024),
            }),
            CallerInterface::Mcp,
        );
        assert!(
            !expanded_resp.stdout.contains("read_log"),
            "{}",
            expanded_resp.stdout
        );
        assert!(expanded_resp.stdout.contains("row-001"));
        assert!(expanded_resp.stdout.contains("row-220"));

        // Smaller per-call cap truncates a 30-line output and emits read_log hint.
        let small_payload: String = (1..=30).map(|i| format!("small-{i:02}\n")).collect();
        let mut raw_tight = SpillBuffer::from_vec(small_payload.as_bytes().to_vec());
        let mut raw_err3 = SpillBuffer::new();
        let tight_resp = core.finalize_response(
            0,
            &mut raw_tight,
            &mut raw_err3,
            false,
            "exec",
            false,
            1,
            Some(OutputBudget {
                max_lines: Some(10),
                max_bytes: None,
            }),
            CallerInterface::Mcp,
        );
        assert!(
            tight_resp.stdout.contains("read_log"),
            "{}",
            tight_resp.stdout
        );

        // Zero budget and raw_output conflict are rejected with [AXI: invalid_config].
        let zero_exec = core.handle_for(
            DaemonRequest::ExecShell {
                command: "echo hi".into(),
                cwd: current_cwd_string(),
                env: current_env_map(),
                env_overrides: BTreeMap::new(),
                timeout_ms: 5_000,
                raw_output: false,
                request_key: None,
                owner_pid: None,
                shell: None,
                yield_ms: None,
                on_timeout: None,
                interactive: false,
                tty: false,
                cols: None,
                rows: None,
                output_budget: Some(OutputBudget {
                    max_lines: Some(0),
                    max_bytes: None,
                }),
            },
            CallerInterface::Mcp,
        );
        assert_ne!(zero_exec.exit_code, 0);
        assert!(
            zero_exec.stderr.contains("[AXI: invalid_config]"),
            "{}",
            zero_exec.stderr
        );

        let raw_conflict = core.handle_for(
            DaemonRequest::ExecRg {
                args: vec!["-n".into(), "foo".into()],
                cwd: current_cwd_string(),
                raw_output: true,
                output_budget: Some(OutputBudget {
                    max_lines: Some(50),
                    max_bytes: None,
                }),
            },
            CallerInterface::Mcp,
        );
        assert_ne!(raw_conflict.exit_code, 0);
        assert!(
            raw_conflict.stderr.contains("[AXI: invalid_config]"),
            "{}",
            raw_conflict.stderr
        );

        // Over-ceiling output budget values are rejected with [AXI: invalid_config].
        let over_lines = core.handle_for(
            DaemonRequest::ExecShell {
                command: "echo hi".into(),
                cwd: current_cwd_string(),
                env: current_env_map(),
                env_overrides: BTreeMap::new(),
                timeout_ms: 5_000,
                raw_output: false,
                request_key: None,
                owner_pid: None,
                shell: None,
                yield_ms: None,
                on_timeout: None,
                interactive: false,
                tty: false,
                cols: None,
                rows: None,
                output_budget: Some(OutputBudget {
                    max_lines: Some(axish_core::axi::MAX_PER_CALL_OUTPUT_LINES + 1),
                    max_bytes: None,
                }),
            },
            CallerInterface::Mcp,
        );
        assert_ne!(over_lines.exit_code, 0);
        assert!(
            over_lines.stderr.contains("[AXI: invalid_config]"),
            "{}",
            over_lines.stderr
        );

        let over_bytes = core.handle_for(
            DaemonRequest::ExecRg {
                args: vec!["-n".into(), "foo".into()],
                cwd: current_cwd_string(),
                raw_output: false,
                output_budget: Some(OutputBudget {
                    max_lines: None,
                    max_bytes: Some(axish_core::axi::MAX_PER_CALL_OUTPUT_BYTES + 1),
                }),
            },
            CallerInterface::Mcp,
        );
        assert_ne!(over_bytes.exit_code, 0);
        assert!(
            over_bytes.stderr.contains("[AXI: invalid_config]"),
            "{}",
            over_bytes.stderr
        );

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn yielded_exec_applies_output_budget_on_running_and_early_exit_paths() {
        let core = DaemonCore::new();
        let noisy_cmd =
            "(for /L %i in (1,1,20) do @echo promoted-line-%i-0123456789) & ping -n 30 127.0.0.1 >NUL";

        // Running promotion path: honors max_output_lines on initial promoted preview.
        let running = core.handle_for(
            DaemonRequest::ExecShell {
                command: noisy_cmd.into(),
                cwd: current_cwd_string(),
                env: current_env_map(),
                env_overrides: BTreeMap::new(),
                timeout_ms: 0,
                raw_output: false,
                request_key: None,
                owner_pid: None,
                shell: Some("cmd".into()),
                yield_ms: Some(1_000),
                on_timeout: Some(TimeoutPolicy::Detach),
                interactive: false,
                tty: false,
                cols: None,
                rows: None,
                output_budget: Some(OutputBudget {
                    max_lines: Some(3),
                    max_bytes: None,
                }),
            },
            CallerInterface::Mcp,
        );
        assert_eq!(running.exit_code, 0, "{running:?}");
        assert_eq!(running.route, "job", "{running:?}");
        let running_payload_lines: Vec<&str> = running
            .stdout
            .lines()
            .filter(|l| l.starts_with("promoted-line-"))
            .collect();
        assert_eq!(
            running_payload_lines.len(),
            3,
            "expected 3 payload lines on running promote, got:\n{}",
            running.stdout
        );
        assert!(
            running.stdout.contains("promoted-line-20-0123456789"),
            "expected newest line in running promote preview:\n{}",
            running.stdout
        );

        // Early-exit promotion path (dead owner_pid): honors max_output_bytes on killed preview.
        let early_exit = core.handle_for(
            DaemonRequest::ExecShell {
                command: noisy_cmd.into(),
                cwd: current_cwd_string(),
                env: current_env_map(),
                env_overrides: BTreeMap::new(),
                timeout_ms: 0,
                raw_output: false,
                request_key: None,
                owner_pid: Some(u32::MAX - 4),
                shell: Some("cmd".into()),
                yield_ms: Some(1_000),
                on_timeout: Some(TimeoutPolicy::Detach),
                interactive: false,
                tty: false,
                cols: None,
                rows: None,
                output_budget: Some(OutputBudget {
                    max_lines: None,
                    max_bytes: Some(80),
                }),
            },
            CallerInterface::Mcp,
        );
        assert_eq!(early_exit.exit_code, 0, "{early_exit:?}");
        assert_eq!(early_exit.route, "job", "{early_exit:?}");
        let early_payload_lines: Vec<&str> = early_exit
            .stdout
            .lines()
            .filter(|l| l.starts_with("promoted-line-"))
            .collect();
        assert_eq!(
            early_payload_lines.len(),
            2,
            "expected 2 payload lines under 80-byte budget on early-exit promote, got:\n{}",
            early_exit.stdout
        );
        assert!(
            early_exit.stdout.contains("promoted-line-20-0123456789"),
            "expected newest line in early-exit promote preview:\n{}",
            early_exit.stdout
        );
        assert!(
            early_exit
                .stdout
                .contains("[AXI: output capped at 80 bytes"),
            "expected byte-cap footer on early-exit promote preview:\n{}",
            early_exit.stdout
        );
        assert!(
            early_exit.stdout.contains("killed (session ended)"),
            "expected early-exit session ended status:\n{}",
            early_exit.stdout
        );

        let _ = core.handle(DaemonRequest::Shutdown { force: true });
    }

    #[test]
    fn detect_rg_output_mode_handles_flags_values_and_double_dash() {
        let s = |items: &[&str]| items.iter().map(|v| (*v).to_string()).collect::<Vec<_>>();
        assert_eq!(
            detect_rg_output_mode(&s(&["-n", "-e", "foo"])),
            RgOutputMode::Content
        );
        assert_eq!(detect_rg_output_mode(&s(&["--files"])), RgOutputMode::Files);
        assert_eq!(
            detect_rg_output_mode(&s(&["-n", "-l", "-e", "foo"])),
            RgOutputMode::Files
        );
        assert_eq!(
            detect_rg_output_mode(&s(&["--files-with-matches", "-e", "foo"])),
            RgOutputMode::Files
        );
        assert_eq!(
            detect_rg_output_mode(&s(&["-c", "-e", "foo"])),
            RgOutputMode::Count
        );
        assert_eq!(
            detect_rg_output_mode(&s(&["--count", "-e", "foo"])),
            RgOutputMode::Count
        );
        // Bundled short flags.
        assert_eq!(
            detect_rg_output_mode(&s(&["-ic", "foo"])),
            RgOutputMode::Count
        );
        assert_eq!(
            detect_rg_output_mode(&s(&["-cl", "foo"])),
            RgOutputMode::Files
        );
        // Flag-like values after `-e` or `--` must not alter the detected mode.
        assert_eq!(
            detect_rg_output_mode(&s(&["-n", "-e", "-c", "--", "--files"])),
            RgOutputMode::Content
        );
        assert_eq!(
            detect_rg_output_mode(&s(&["-g", "-l", "-e", "--count"])),
            RgOutputMode::Content
        );
    }

    #[test]
    fn exec_rg_supports_files_count_word_asymmetric_context_type_not_and_multi_glob() {
        let dir = std::env::temp_dir().join(format!("axish-exec-rg-modes-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let repo = dir.join("repo");
        std::fs::create_dir_all(repo.join("src")).unwrap();
        std::fs::create_dir_all(repo.join("skip")).unwrap();

        std::fs::write(
            repo.join("src").join("alpha.rs"),
            "before_1\nbefore_2\nfn foo() {}\nafter_1\nafter_2\nlet foobar = 1;\nfoo();\n",
        )
        .unwrap();
        std::fs::write(repo.join("src").join("beta.txt"), "foo in txt\n").unwrap();
        std::fs::write(repo.join("skip").join("ignored.rs"), "foo in skip\n").unwrap();

        let cfg_path = dir.join("config.json");
        let log_dir = dir.join("logs");
        let core = DaemonCore::with_config_and_log_dir(BUILD_ID.to_string(), cfg_path, log_dir);
        let cwd = repo.to_string_lossy().to_string();

        // 1. --files with repeated -g globs and -T type-not.
        let files_resp = core.handle_for(
            DaemonRequest::ExecRg {
                args: vec![
                    "--files".into(),
                    "-g".into(),
                    "*.rs".into(),
                    "-g".into(),
                    "!skip/**".into(),
                    "-T".into(),
                    "txt".into(),
                ],
                cwd: cwd.clone(),
                raw_output: false,
                output_budget: None,
            },
            CallerInterface::Mcp,
        );
        assert_eq!(files_resp.exit_code, 0, "stderr: {}", files_resp.stderr);
        assert_eq!(files_resp.route, "rg-inproc");
        assert!(
            files_resp.stdout.contains("alpha.rs"),
            "{}",
            files_resp.stdout
        );
        assert!(
            !files_resp.stdout.contains("ignored.rs"),
            "{}",
            files_resp.stdout
        );
        assert!(
            !files_resp.stdout.contains("beta.txt"),
            "{}",
            files_resp.stdout
        );

        // 2. -c with -w (word regexp) matches `foo` twice in alpha.rs, ignoring `foobar`.
        let count_resp = core.handle_for(
            DaemonRequest::ExecRg {
                args: vec![
                    "-c".into(),
                    "-w".into(),
                    "-T".into(),
                    "txt".into(),
                    "-g".into(),
                    "!skip/**".into(),
                    "-e".into(),
                    "foo".into(),
                ],
                cwd: cwd.clone(),
                raw_output: false,
                output_budget: None,
            },
            CallerInterface::Mcp,
        );
        assert_eq!(count_resp.exit_code, 0, "stderr: {}", count_resp.stderr);
        assert_eq!(count_resp.route, "rg-inproc");
        assert!(
            count_resp.stdout.contains("alpha.rs:2"),
            "{}",
            count_resp.stdout
        );
        assert!(
            !count_resp.stdout.contains("beta.txt"),
            "{}",
            count_resp.stdout
        );
        assert!(
            !count_resp.stdout.contains("ignored.rs"),
            "{}",
            count_resp.stdout
        );

        // 3. Asymmetric context (-B 1 -A 2) after -C 0 overrides symmetric context, with -w.
        let ctx_resp = core.handle_for(
            DaemonRequest::ExecRg {
                args: vec![
                    "-n".into(),
                    "-w".into(),
                    "-C".into(),
                    "0".into(),
                    "-B".into(),
                    "1".into(),
                    "-A".into(),
                    "2".into(),
                    "-g".into(),
                    "*.rs".into(),
                    "-g".into(),
                    "!skip/**".into(),
                    "-e".into(),
                    "foo".into(),
                ],
                cwd: cwd.clone(),
                raw_output: false,
                output_budget: None,
            },
            CallerInterface::Mcp,
        );
        assert_eq!(ctx_resp.exit_code, 0, "stderr: {}", ctx_resp.stderr);
        assert_eq!(ctx_resp.route, "rg-inproc");
        assert!(ctx_resp.stdout.contains("before_2"), "{}", ctx_resp.stdout);
        assert!(!ctx_resp.stdout.contains("before_1"), "{}", ctx_resp.stdout);
        assert!(ctx_resp.stdout.contains("after_1"), "{}", ctx_resp.stdout);
        assert!(ctx_resp.stdout.contains("after_2"), "{}", ctx_resp.stdout);

        // 4. Truncated --files uses Files spill formatting (no `(1 matches):` headers).
        for i in 1..=8 {
            std::fs::write(repo.join("src").join(format!("extra_{i:02}.rs")), "x\n").unwrap();
        }
        let spill_files = core.handle_for(
            DaemonRequest::ExecRg {
                args: vec!["--files".into(), "-g".into(), "*.rs".into()],
                cwd: cwd.clone(),
                raw_output: false,
                output_budget: Some(OutputBudget {
                    max_lines: Some(5),
                    max_bytes: None,
                }),
            },
            CallerInterface::Mcp,
        );
        assert_eq!(spill_files.exit_code, 0);
        assert_eq!(spill_files.route, "rg-inproc");
        assert!(
            spill_files.stdout.contains("[AXI: rg listed "),
            "{}",
            spill_files.stdout
        );
        assert!(
            spill_files.stdout.contains("read_log"),
            "{}",
            spill_files.stdout
        );
        assert!(
            !spill_files.stdout.contains("matches):"),
            "{}",
            spill_files.stdout
        );

        // 5. Truncated -c uses Count spill formatting.
        let spill_count = core.handle_for(
            DaemonRequest::ExecRg {
                args: vec![
                    "-c".into(),
                    "-g".into(),
                    "*.rs".into(),
                    "-e".into(),
                    "x".into(),
                ],
                cwd,
                raw_output: false,
                output_budget: Some(OutputBudget {
                    max_lines: Some(5),
                    max_bytes: None,
                }),
            },
            CallerInterface::Mcp,
        );
        assert_eq!(spill_count.exit_code, 0);
        assert_eq!(spill_count.route, "rg-inproc");
        assert!(
            spill_count.stdout.contains("[AXI: rg counted "),
            "{}",
            spill_count.stdout
        );
        assert!(
            spill_count.stdout.contains("read_log"),
            "{}",
            spill_count.stdout
        );
        assert!(
            !spill_count.stdout.contains("(1 matches):"),
            "{}",
            spill_count.stdout
        );

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn exec_shell_pwsh_auto_overrides_default_shell_skips_posix_async_and_returns_127_when_missing()
    {
        let mut cfg = RuntimeConfig::default();
        for default_shell in ["bash", "cmd"] {
            cfg.default_shell = default_shell.to_string();
            assert_eq!(
                resolve_effective_shell(Some(axish_core::config::PWSH_AUTO_SHELL), &cfg).unwrap(),
                ShellKind::PwshAuto
            );
        }

        let dir = std::env::temp_dir().join(format!("axish-pwsh-auto-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let core = DaemonCore::with_config_and_log_dir(
            "test-build".to_string(),
            dir.join("config.json"),
            dir.join("logs"),
        );

        // Even with a trailing '&' and default_shell=cmd, pwsh-auto skips POSIX async stripping
        // and reports [AXI: shell_not_found] with exit code 127 when PATH has no PowerShell.
        let set_resp = core.handle_for(
            DaemonRequest::SetConfig {
                key: "default_shell".to_string(),
                value: serde_json::json!("cmd"),
            },
            CallerInterface::Cli,
        );
        assert_eq!(set_resp.exit_code, 0, "{}", set_resp.stderr);

        let empty_path: BTreeMap<String, String> = [("PATH".to_string(), String::new())].into();
        let resp = core.handle_for(
            DaemonRequest::ExecShell {
                command: "Get-Date &".to_string(),
                cwd: dir.to_string_lossy().into_owned(),
                env: empty_path,
                env_overrides: BTreeMap::new(),
                timeout_ms: 5_000,
                raw_output: false,
                request_key: None,
                owner_pid: None,
                shell: Some(axish_core::config::PWSH_AUTO_SHELL.to_string()),
                yield_ms: None,
                on_timeout: None,
                interactive: false,
                tty: false,
                cols: None,
                rows: None,
                output_budget: None,
            },
            CallerInterface::Cli,
        );
        assert_eq!(resp.exit_code, SHELL_NOT_FOUND_EXIT_CODE);
        assert_eq!(resp.route, "shell-not-found");
        assert!(
            resp.stderr.contains("[AXI: shell_not_found]"),
            "{}",
            resp.stderr
        );

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn exec_rg_streams_directly_to_axi_without_temp_spill_and_preserves_raw_and_fallback() {
        let dir = std::env::temp_dir().join(format!("axish-execrg-stream-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let fixture_dir = dir.join("fixture");
        std::fs::create_dir_all(&fixture_dir).unwrap();

        // Generate > 256 KiB of rg match output (> DEFAULT_SPILL_RAM_THRESHOLD = 64 KiB) across 4 files.
        let mut expected_lines = 0usize;
        for f in 1..=4 {
            let mut content = String::with_capacity(80 * 1024);
            for line in 1..=1000 {
                content.push_str(&format!(
                    "const NEEDLE_MATCH_{f}_{line:04}: &str = \"payload_padding_0123456789abcdef_0123456789abcdef\";\n"
                ));
                expected_lines += 1;
            }
            std::fs::write(fixture_dir.join(format!("file_{f}.rs")), content).unwrap();
        }

        let cfg_path = dir.join("config.json");
        let log_dir = dir.join("logs");
        let core =
            DaemonCore::with_config_and_log_dir(BUILD_ID.to_string(), cfg_path, log_dir.clone());

        // 1. Formatted ExecRg (raw_output: false) streams directly to RgAxiStreamWriter without temp spill.
        let spills_before = axish_win32::spill::thread_spill_files_created();
        let resp = core.handle_for(
            DaemonRequest::ExecRg {
                args: vec!["-n".into(), "NEEDLE_MATCH_".into(), ".".into()],
                cwd: fixture_dir.to_string_lossy().into_owned(),
                raw_output: false,
                output_budget: None,
            },
            CallerInterface::Mcp,
        );
        let spills_after = axish_win32::spill::thread_spill_files_created();

        assert_eq!(resp.exit_code, 0, "stderr={}", resp.stderr);
        assert_eq!(resp.route, "rg-inproc");
        assert_eq!(
            spills_after, spills_before,
            "formatted ExecRg must not create axish-spill-* temp files"
        );
        assert!(
            resp.stdout.contains(&format!(
                "[AXI: rg matched {expected_lines} lines across 4 files"
            )),
            "{}",
            resp.stdout
        );
        assert!(
            resp.bytes_saved > 200 * 1024,
            "bytes_saved={}",
            resp.bytes_saved
        );

        // Extract run_id from read_log(run_id="<id>", ...) and verify <run_id>.log on disk.
        let run_id_prefix = "read_log(run_id=\"";
        let start = resp
            .stdout
            .find(run_id_prefix)
            .expect("MCP read_log hint present")
            + run_id_prefix.len();
        let end = resp.stdout[start..].find('"').expect("closing quote") + start;
        let run_id = &resp.stdout[start..end];
        let log_path = log_dir.join(format!("{run_id}.log"));
        let log_contents = std::fs::read_to_string(&log_path).expect("spill log exists");
        assert!(log_contents.len() > 256 * 1024);
        assert_eq!(log_contents.lines().count(), expected_lines);

        // Verify no axish-spill-* temp files exist for this process.
        let pid_prefix = format!("axish-spill-{}-", std::process::id());
        let leaked_spills: Vec<_> = std::fs::read_dir(std::env::temp_dir())
            .unwrap()
            .filter_map(|e| e.ok())
            .filter(|e| e.file_name().to_string_lossy().starts_with(&pid_prefix))
            .collect();
        assert!(
            leaked_spills.is_empty(),
            "unexpected axish-spill temp files: {leaked_spills:?}"
        );

        // 2. raw_output: true remains intact and returns the full unformatted output.
        let raw_resp = core.handle_for(
            DaemonRequest::ExecRg {
                args: vec!["-n".into(), "NEEDLE_MATCH_".into(), ".".into()],
                cwd: fixture_dir.to_string_lossy().into_owned(),
                raw_output: true,
                output_budget: None,
            },
            CallerInterface::Mcp,
        );
        assert_eq!(raw_resp.exit_code, 0, "stderr={}", raw_resp.stderr);
        assert_eq!(raw_resp.route, "rg-inproc");
        assert!(raw_resp.stdout.len() > 256 * 1024);
        assert!(!raw_resp.stdout.contains("[AXI: rg matched"));
        assert_eq!(raw_resp.stdout.lines().count(), expected_lines);

        // 3. Fallback path remains intact and creates no spurious <run_id>.log before fallback runs.
        let logs_before_fallback = std::fs::read_dir(&log_dir).unwrap().count();
        let fallback_resp = core.handle_for(
            DaemonRequest::ExecRg {
                args: vec![
                    "--vimgrep".into(),
                    "NO_SUCH_MATCH_PATTERN_99999".into(),
                    ".".into(),
                ],
                cwd: fixture_dir.to_string_lossy().into_owned(),
                raw_output: false,
                output_budget: None,
            },
            CallerInterface::Mcp,
        );
        let logs_after_fallback = std::fs::read_dir(&log_dir).unwrap().count();
        assert_eq!(fallback_resp.route, "fallback");
        assert_eq!(logs_after_fallback, logs_before_fallback);

        let _ = std::fs::remove_dir_all(&dir);
    }
}
