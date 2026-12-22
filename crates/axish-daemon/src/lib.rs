mod gitbash;
mod heredoc;
pub mod jobs;
pub mod shell;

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

use axish_builtins::{try_run_builtin, BuiltinOutcome};
use axish_core::axi::{
    cleanup_spill_logs, default_data_dir, format_axi_output, format_rg_axi_output, AxiPolicy,
    DEFAULT_SPILL_MAX_AGE, DEFAULT_SPILL_MAX_BYTES,
};
use axish_core::config::{
    format_blocked_command_error, format_config_load_error, ConfigSnapshot, DaemonDiagnostics,
    PyPoolDiagnostics, RuntimeConfig,
};
use axish_core::history::{ToolHistory, ToolHistoryFilter};
use axish_core::ipc::{
    pipe_name, read_frame, write_frame, CallerInterface, DaemonRequest, DaemonResponse,
    IpcEnvelope, BUILD_ID, REQUEST_STARTED,
};
use axish_core::stats::TelemetryStats;
use axish_pypool::{parse_python_fastpath, PythonPool};
use axish_win32::pipe::{
    connect_pipe_client, create_pipe_server, try_connect_pipe_once, verify_pipe_client_identity,
    wait_for_client,
};
use axish_win32::runner::{resolve_real_binary, run_command, spawn_detached_no_inherit};
use jobs::JobRegistry;
pub use jobs::DEFAULT_JOB_INPUT_WAIT_MS;
use shell::{CancelFlag, BLOCKED_EXIT_CODE};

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
    history: Mutex<ToolHistory>,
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
const PROBED_BINARIES: &[&str] = &["pwsh", "powershell", "python", "rg"];

fn probe_shells() -> BTreeMap<String, Option<String>> {
    PROBED_BINARIES
        .iter()
        .map(|&name| {
            let found = resolve_real_binary(name).map(|p| p.to_string_lossy().into_owned());
            (name.to_string(), found)
        })
        .collect()
}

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
        let data_dir = config_path
            .parent()
            .map(Path::to_path_buf)
            .unwrap_or_else(default_data_dir);
        let stats_path = data_dir.join("stats.json");
        let stats = TelemetryStats::load(&stats_path);
        let history = ToolHistory::load(data_dir.join("tool-history.jsonl"));
        let (mut config, startup_config_error) = match RuntimeConfig::try_load(&config_path) {
            Ok(config) => (config, None),
            Err(err) => (RuntimeConfig::default(), Some(err)),
        };
        config.apply_env_overrides(|k| std::env::var(k).ok());
        let (pypool, pypool_error) = match PythonPool::with_default_size() {
            Ok(pool) => (Some(pool), None),
            Err(err) => (None, Some(err.to_string())),
        };
        let detected_shells = probe_shells();

        // One-time async spill log GC on daemon startup
        let gc_log_dir = log_dir.clone();
        thread::spawn(move || {
            let _ = cleanup_spill_logs(&gc_log_dir, DEFAULT_SPILL_MAX_AGE, DEFAULT_SPILL_MAX_BYTES);
        });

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
            history: Mutex::new(history),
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
    /// shutdown, so the daemon is now closed and must exit.
    fn end_request(&self) -> bool {
        {
            let mut active = self.active_requests.lock().unwrap();
            *active = active.map(|n| n - 1);
        }
        self.shutdown.load(Ordering::SeqCst) && self.try_close()
    }

    /// Closes the daemon to new requests, unless one is running.
    fn try_close(&self) -> bool {
        let mut active = self.active_requests.lock().unwrap();
        let idle = *active == Some(0);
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
            && !matches!(env.request, DaemonRequest::Shutdown)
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
            DaemonRequest::Shutdown => {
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
            DaemonRequest::GetToolHistory {
                max_results,
                tool_name,
                since,
            } => {
                let filter = ToolHistoryFilter {
                    max_results,
                    tool_name,
                    since,
                };
                match self.history.lock().unwrap().query(&filter) {
                    Ok(resp) => {
                        let json = serde_json::to_string_pretty(&resp).unwrap_or_default();
                        DaemonResponse::ok_msg("history", json)
                    }
                    Err(err) => DaemonResponse::error_msg(
                        "history",
                        format!("[AXI: history_error] {err}\n"),
                    ),
                }
            }
            DaemonRequest::RecordToolCall { record } => {
                // History write failures must never fail callers.
                let _ = self.history.lock().unwrap().record(record);
                DaemonResponse::ok_msg("history", "ok".to_string())
            }
            DaemonRequest::ExecShell {
                command,
                cwd,
                env,
                timeout_ms,
                raw_output,
                request_key,
                owner_pid,
            } => {
                // `cmd &` asks for a background process: start a job instead of blocking.
                if let Some(bg) = shell::strip_single_async(&command) {
                    return self.start_job(
                        &bg,
                        &cwd,
                        env,
                        None,
                        DEFAULT_JOB_WAIT_MS,
                        owner_pid,
                        false,
                        caller,
                    );
                }
                let cfg = self.config.read().unwrap().clone();
                let effective_timeout_ms = if timeout_ms == 0 {
                    cfg.default_timeout_ms
                } else {
                    timeout_ms
                };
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
                let out = shell::eval_posix_command(
                    &command,
                    &cwd_path,
                    env,
                    Duration::from_millis(effective_timeout_ms.max(1)),
                    self.pypool.as_ref(),
                    Some(cancel),
                    &cfg,
                );
                if let Some(ref key) = request_key {
                    self.inflight.lock().unwrap().remove(key);
                }
                let mut resp = self.finalize_response(
                    out.exit_code,
                    &out.stdout,
                    &out.stderr,
                    out.timed_out,
                    &out.route,
                    raw_output,
                    start.elapsed().as_millis() as u64,
                    caller,
                );
                resp.cancelled = out.cancelled;
                resp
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
                DaemonResponse::ok_msg("cancel", "cancelled".to_string())
            }
            DaemonRequest::JobStart {
                command,
                cwd,
                env,
                wait_for,
                wait_ms,
                owner_pid,
                interactive,
            } => self.start_job(
                &command,
                &cwd,
                env,
                wait_for.as_deref(),
                wait_ms,
                owner_pid,
                interactive,
                caller,
            ),
            DaemonRequest::JobOutput {
                id,
                since_line,
                tail,
            } => job_response(self.jobs.output(&id, since_line, tail, caller)),
            DaemonRequest::JobInput {
                id,
                input,
                eof,
                wait_for,
                wait_ms,
            } => job_response(self.jobs.input(
                &id,
                input.as_deref(),
                eof,
                wait_for.as_deref(),
                Duration::from_millis(wait_ms.unwrap_or(DEFAULT_JOB_INPUT_WAIT_MS)),
                caller,
            )),
            DaemonRequest::JobKill { id } => job_response(self.jobs.kill(&id, caller)),
            DaemonRequest::JobList => DaemonResponse::ok_msg("job", self.jobs.list()),
            DaemonRequest::ExecRg {
                args,
                cwd,
                raw_output,
            } => {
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
                match try_run_builtin("rg", &args, &cwd_path, &env_empty, None) {
                    BuiltinOutcome::Handled {
                        exit_code,
                        stdout,
                        stderr,
                        route,
                    } => self.finalize_response(
                        exit_code,
                        &stdout,
                        &stderr,
                        false,
                        route,
                        raw_output,
                        start.elapsed().as_millis() as u64,
                        caller,
                    ),
                    BuiltinOutcome::Fallback => {
                        match run_command(
                            "rg",
                            &args,
                            Some(&cwd_path),
                            None,
                            None,
                            Duration::from_secs(120),
                        ) {
                            Ok(r) => self.finalize_response(
                                r.exit_code,
                                &r.stdout,
                                &r.stderr,
                                r.timed_out,
                                "fallback",
                                raw_output,
                                start.elapsed().as_millis() as u64,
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
                        if let Some(res) = pool.try_execute(
                            &job_spec,
                            &cwd_path,
                            &env,
                            stdin_data.as_deref(),
                            timeout,
                            None,
                        ) {
                            return self.finalize_response(
                                res.exit_code,
                                &res.stdout,
                                &res.stderr,
                                res.timed_out,
                                "python-warm",
                                raw_output,
                                start.elapsed().as_millis() as u64,
                                caller,
                            );
                        }
                    }
                }

                match run_command(
                    "python",
                    &args,
                    Some(&cwd_path),
                    Some(&env),
                    stdin_data.as_deref(),
                    timeout,
                ) {
                    Ok(r) => self.finalize_response(
                        r.exit_code,
                        &r.stdout,
                        &r.stderr,
                        r.timed_out,
                        "fallback",
                        raw_output,
                        start.elapsed().as_millis() as u64,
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
        wait_for: Option<&str>,
        wait_ms: u64,
        owner_pid: Option<u32>,
        interactive: bool,
        caller: CallerInterface,
    ) -> DaemonResponse {
        let cfg = self.config.read().unwrap().clone();
        if let Err(msg) = cfg.check_allowed_directory(Path::new(cwd)) {
            return blocked_daemon_response(msg, &self.build_id);
        }
        if let Some(matched) = cfg.find_blocked_in_command_line(command) {
            return blocked_daemon_response(format_blocked_command_error(&matched), &self.build_id);
        }
        let plan = shell::plan_background(command, Path::new(cwd), env);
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
            owner_pid,
            interactive,
            caller,
        ))
    }

    #[allow(clippy::too_many_arguments)]
    fn finalize_response(
        &self,
        exit_code: i32,
        raw_out: &[u8],
        raw_err: &[u8],
        timed_out: bool,
        route: &str,
        raw_output: bool,
        duration_ms: u64,
        caller: CallerInterface,
    ) -> DaemonResponse {
        let policy = self.active_policy();
        let (stdout, out_raw_b, out_emit_b, out_trunc) = if raw_output {
            let s = String::from_utf8_lossy(raw_out).into_owned();
            let len = s.len();
            (s, len, len, false)
        } else {
            let fmt_res = if route == "rg-inproc" {
                format_rg_axi_output(raw_out, &policy, caller)
            } else {
                format_axi_output(raw_out, &policy, caller)
            };
            match fmt_res {
                Ok(f) => (f.text, f.raw_bytes, f.emitted_bytes, f.truncated),
                Err(_) => {
                    let s = String::from_utf8_lossy(raw_out).into_owned();
                    let len = s.len();
                    (s, len, len, false)
                }
            }
        };

        let (stderr, err_raw_b, err_emit_b, err_trunc) = if raw_output {
            let s = String::from_utf8_lossy(raw_err).into_owned();
            let len = s.len();
            (s, len, len, false)
        } else {
            match format_axi_output(raw_err, &policy, caller) {
                Ok(f) => (f.text, f.raw_bytes, f.emitted_bytes, f.truncated),
                Err(_) => {
                    let s = String::from_utf8_lossy(raw_err).into_owned();
                    let len = s.len();
                    (s, len, len, false)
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
    run_daemon_server_inner(pipe, idle_timeout, build_id, None, ready_tx)
}

pub fn run_daemon_server_with_data_dir(
    pipe: &str,
    idle_timeout: Duration,
    build_id: String,
    data_dir: PathBuf,
    ready_tx: Option<std::sync::mpsc::Sender<()>>,
) -> io::Result<()> {
    run_daemon_server_inner(pipe, idle_timeout, build_id, Some(data_dir), ready_tx)
}

fn run_daemon_server_inner(
    pipe: &str,
    idle_timeout: Duration,
    build_id: String,
    data_dir: Option<PathBuf>,
    ready_tx: Option<std::sync::mpsc::Sender<()>>,
) -> io::Result<()> {
    let first_pipe = create_pipe_server(pipe, true)?;
    let mut spare_pipe = create_pipe_server(pipe, false)?;
    if let Some(tx) = ready_tx {
        let _ = tx.send(());
    }
    let core = Arc::new(match data_dir {
        Some(dir) => {
            DaemonCore::with_config_and_log_dir(build_id, dir.join("config.json"), dir.join("logs"))
        }
        None => DaemonCore::with_build_id(build_id),
    });

    {
        let core = core.clone();
        let pipe_wake = pipe.to_string();
        let check_every =
            (idle_timeout / 4).clamp(Duration::from_millis(25), Duration::from_secs(15));
        thread::spawn(move || loop {
            thread::sleep(check_every);
            if core.shutdown.load(Ordering::SeqCst) {
                break;
            }
            let idle = core.last_activity.lock().unwrap().elapsed();
            let current_idle_limit = core.effective_idle_timeout(idle_timeout);
            // Background jobs run under their own supervisors, so they do not keep the daemon up.
            if idle >= current_idle_limit && core.try_close() {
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
            while let Ok(env) = read_frame::<_, IpcEnvelope>(&mut reader) {
                // Hanging up without `REQUEST_STARTED` tells the client to go to another daemon.
                if !core_ref.begin_request() {
                    break;
                }
                let answered = reader.write_all(&[REQUEST_STARTED]).is_ok()
                    && write_frame(&mut reader, &core_ref.handle_envelope(env)).is_ok();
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
        request: req.clone(),
    };
    write_frame(conn, &env)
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

/// Asks the daemon on `pipe` to stop, which it does after its running requests finish. Waits up to
/// 2 s and returns whether it is gone.
pub fn shutdown_pipe_daemon(pipe: &str) -> bool {
    if let Ok(mut conn) = try_connect_pipe_once(pipe, 50) {
        let _ = send_rpc_on_conn(&mut conn, "", &DaemonRequest::Shutdown);
    }
    let deadline = Instant::now() + Duration::from_secs(2);
    loop {
        match try_connect_pipe_once(pipe, 5) {
            Err(e) if e.kind() == io::ErrorKind::NotFound => return true,
            _ if Instant::now() >= deadline => return false,
            _ => thread::sleep(Duration::from_millis(5)),
        }
    }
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
    spawn_daemon_detached().map_err(RpcError::NotStarted)?;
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
    let exe = env::current_exe()?;
    spawn_detached_no_inherit(&exe, &["--daemon"])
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
                    timeout_ms: 5000,
                    raw_output: true,
                    request_key: None,
                    owner_pid: None,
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
        let _ = send_rpc_on_conn(&mut shutdown_conn, BUILD_ID, &DaemonRequest::Shutdown).unwrap();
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
            timeout_ms: 60_000,
            raw_output: true,
            request_key: Some("early".into()),
            owner_pid: None,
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
                wait_for: None,
                wait_ms: 100,
                owner_pid: None,
                interactive: false,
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
    fn daemon_tool_history_records_filters_redacts_and_persists_across_restarts() {
        use axish_core::history::{format_utc_timestamp_ms, ToolCallRecord, ToolHistoryResponse};

        let dir = std::env::temp_dir().join(format!("axish-dhist-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let cfg_path = dir.join("config.json");
        let log_dir = dir.join("logs");

        let core = DaemonCore::with_config_and_log_dir(
            BUILD_ID.to_string(),
            cfg_path.clone(),
            log_dir.clone(),
        );

        let rec1 = ToolCallRecord {
            timestamp: format_utc_timestamp_ms(1_700_000_001_000),
            timestamp_ms: 1_700_000_001_000,
            tool_name: "exec".to_string(),
            arguments: r#"{"command":"echo Bearer secret_token_12345"}"#.to_string(),
            exit_code: Some(0),
            is_error: false,
            route: "builtin".to_string(),
            duration_ms: 3,
            output_preview: "ok\n".to_string(),
        };
        let rec2 = ToolCallRecord {
            timestamp: format_utc_timestamp_ms(1_700_000_002_000),
            timestamp_ms: 1_700_000_002_000,
            tool_name: "read_log".to_string(),
            arguments: r#"{"run_id":"r1"}"#.to_string(),
            exit_code: None,
            is_error: false,
            route: "local".to_string(),
            duration_ms: 1,
            output_preview: "1: line one\n".to_string(),
        };
        let rec_self = ToolCallRecord {
            timestamp: format_utc_timestamp_ms(1_700_000_003_000),
            timestamp_ms: 1_700_000_003_000,
            tool_name: "get_recent_tool_calls".to_string(),
            arguments: "{}".to_string(),
            exit_code: Some(0),
            is_error: false,
            route: "history".to_string(),
            duration_ms: 1,
            output_preview: "[]".to_string(),
        };

        assert_eq!(
            core.handle_for(
                DaemonRequest::RecordToolCall { record: rec1 },
                CallerInterface::Mcp
            )
            .exit_code,
            0
        );
        assert_eq!(
            core.handle_for(
                DaemonRequest::RecordToolCall { record: rec2 },
                CallerInterface::Mcp
            )
            .exit_code,
            0
        );
        assert_eq!(
            core.handle_for(
                DaemonRequest::RecordToolCall { record: rec_self },
                CallerInterface::Mcp
            )
            .exit_code,
            0
        );

        // Restart daemon against the same directory and verify persistence, redaction, and filtering.
        drop(core);
        let restarted =
            DaemonCore::with_config_and_log_dir(BUILD_ID.to_string(), cfg_path, log_dir);

        let all_resp = restarted.handle_for(
            DaemonRequest::GetToolHistory {
                max_results: None,
                tool_name: None,
                since: None,
            },
            CallerInterface::Mcp,
        );
        assert_eq!(all_resp.exit_code, 0);
        let parsed: ToolHistoryResponse = serde_json::from_str(&all_resp.stdout).unwrap();
        assert_eq!(parsed.total_stored, 2);
        assert_eq!(parsed.returned, 2);
        assert_eq!(parsed.entries[0].tool_name, "exec");
        assert!(!parsed.entries[0].arguments.contains("secret_token_12345"));
        assert!(parsed.entries[0].arguments.contains("[REDACTED]"));
        assert_eq!(parsed.entries[1].tool_name, "read_log");

        let filtered = restarted.handle_for(
            DaemonRequest::GetToolHistory {
                max_results: Some(5),
                tool_name: Some("read_log".to_string()),
                since: Some(format_utc_timestamp_ms(1_700_000_002_000)),
            },
            CallerInterface::Mcp,
        );
        assert_eq!(filtered.exit_code, 0);
        let filtered_parsed: ToolHistoryResponse = serde_json::from_str(&filtered.stdout).unwrap();
        assert_eq!(filtered_parsed.returned, 1);
        assert_eq!(filtered_parsed.entries[0].tool_name, "read_log");

        let _ = std::fs::remove_dir_all(&dir);
    }
}
