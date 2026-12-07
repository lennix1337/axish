pub mod shell;

use std::collections::BTreeMap;
use std::env;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use axish_builtins::{try_run_builtin, BuiltinOutcome};
use axish_core::axi::{format_axi_output, AxiPolicy};
use axish_core::ipc::{pipe_name, read_frame, write_frame, DaemonRequest, DaemonResponse};
use axish_core::stats::TelemetryStats;
use axish_pypool::{parse_python_fastpath, PythonPool};
use axish_win32::pipe::{
    connect_pipe_client, create_pipe_server, disconnect_client, try_connect_pipe_once,
    wait_for_client,
};
use axish_win32::runner::{run_command, spawn_detached_no_inherit};

pub struct DaemonCore {
    pypool: Option<PythonPool>,
    policy: AxiPolicy,
    stats_path: PathBuf,
    stats: Mutex<TelemetryStats>,
    last_activity: Mutex<Instant>,
    active_requests: AtomicUsize,
    shutdown: AtomicBool,
}

impl DaemonCore {
    pub fn new() -> Self {
        let stats_path = TelemetryStats::default_path();
        let stats = TelemetryStats::load(&stats_path);
        let pypool = PythonPool::with_default_size().ok();
        Self {
            pypool,
            policy: AxiPolicy::default(),
            stats_path,
            stats: Mutex::new(stats),
            last_activity: Mutex::new(Instant::now()),
            active_requests: AtomicUsize::new(0),
            shutdown: AtomicBool::new(false),
        }
    }

    pub fn policy(&self) -> &AxiPolicy {
        &self.policy
    }

    pub fn save_stats(&self) {
        let guard = self.stats.lock().unwrap();
        let _ = guard.save(&self.stats_path);
    }

    pub fn handle(&self, req: DaemonRequest) -> DaemonResponse {
        *self.last_activity.lock().unwrap() = Instant::now();
        self.active_requests.fetch_add(1, Ordering::SeqCst);
        let res = self.handle_inner(req);
        self.active_requests.fetch_sub(1, Ordering::SeqCst);
        *self.last_activity.lock().unwrap() = Instant::now();
        res
    }

    fn handle_inner(&self, req: DaemonRequest) -> DaemonResponse {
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
            DaemonRequest::ExecShell {
                command,
                cwd,
                env,
                timeout_ms,
                raw_output,
            } => {
                let cwd_path = PathBuf::from(&cwd);
                let out = shell::eval_posix_command(
                    &command,
                    &cwd_path,
                    env,
                    Duration::from_millis(timeout_ms.max(1)),
                    self.pypool.as_ref(),
                );
                self.finalize_response(
                    out.exit_code,
                    &out.stdout,
                    &out.stderr,
                    out.timed_out,
                    &out.route,
                    out.fallback_used,
                    raw_output,
                    start.elapsed().as_millis() as u64,
                )
            }
            DaemonRequest::ExecRg {
                args,
                cwd,
                raw_output,
            } => {
                let cwd_path = PathBuf::from(&cwd);
                let env_empty = BTreeMap::new();
                match try_run_builtin("rg", &args, &cwd_path, &env_empty, &[]) {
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
                        false,
                        raw_output,
                        start.elapsed().as_millis() as u64,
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
                                true,
                                raw_output,
                                start.elapsed().as_millis() as u64,
                            ),
                            Err(e) => DaemonResponse {
                                exit_code: 2,
                                stdout: String::new(),
                                stderr: format!("[AXI: rg_fallback_error] {e}\n"),
                                timed_out: false,
                                route: "fallback".to_string(),
                                duration_ms: start.elapsed().as_millis() as u64,
                                bytes_saved: 0,
                                fallback_to_external: true,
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
                let timeout = Duration::from_millis(timeout_ms.max(1));
                if let Some(ref pool) = self.pypool {
                    if let Some(job_spec) = parse_python_fastpath(&args) {
                        if let Some(res) = pool.try_execute(
                            &job_spec,
                            &cwd_path,
                            &env,
                            stdin_data.as_deref(),
                            timeout,
                        ) {
                            return self.finalize_response(
                                res.exit_code,
                                res.stdout.as_bytes(),
                                res.stderr.as_bytes(),
                                res.timed_out,
                                "python-warm",
                                false,
                                raw_output,
                                start.elapsed().as_millis() as u64,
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
                        true,
                        raw_output,
                        start.elapsed().as_millis() as u64,
                    ),
                    Err(e) => DaemonResponse {
                        exit_code: 1,
                        stdout: String::new(),
                        stderr: format!("[AXI: python_fallback_error] {e}\n"),
                        timed_out: false,
                        route: "fallback".to_string(),
                        duration_ms: start.elapsed().as_millis() as u64,
                        bytes_saved: 0,
                        fallback_to_external: true,
                    },
                }
            }
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn finalize_response(
        &self,
        exit_code: i32,
        raw_out: &[u8],
        raw_err: &[u8],
        timed_out: bool,
        route: &str,
        fallback_to_external: bool,
        raw_output: bool,
        duration_ms: u64,
    ) -> DaemonResponse {
        let (stdout, out_raw_b, out_emit_b, out_trunc) = if raw_output {
            let s = String::from_utf8_lossy(raw_out).into_owned();
            let len = s.len();
            (s, len, len, false)
        } else {
            match format_axi_output(raw_out, &self.policy) {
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
            match format_axi_output(raw_err, &self.policy) {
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
            if stats.total_calls % 10 == 0 {
                let _ = stats.save(&self.stats_path);
            }
        }

        DaemonResponse {
            exit_code,
            stdout,
            stderr,
            timed_out,
            route: route.to_string(),
            duration_ms,
            bytes_saved,
            fallback_to_external,
        }
    }
}

impl Default for DaemonCore {
    fn default() -> Self {
        Self::new()
    }
}

pub fn run_daemon_server(idle_timeout: Duration) -> io::Result<()> {
    run_daemon_server_on(&pipe_name(), idle_timeout, None)
}

pub fn run_daemon_server_on(
    pipe: &str,
    idle_timeout: Duration,
    ready_tx: Option<std::sync::mpsc::Sender<()>>,
) -> io::Result<()> {
    // Claim first instance atomically and pre-create spare BEFORE heavy init so clients connect immediately.
    let first_pipe = create_pipe_server(pipe, true)?;
    let mut spare_pipe = create_pipe_server(pipe, false)?;
    if let Some(tx) = ready_tx {
        let _ = tx.send(());
    }
    let core = Arc::new(DaemonCore::new());

    // Idle watchdog thread
    {
        let core = core.clone();
        let pipe_wake = pipe.to_string();
        thread::spawn(move || loop {
            thread::sleep(Duration::from_secs(15));
            if core.shutdown.load(Ordering::SeqCst) {
                break;
            }
            let idle = core.last_activity.lock().unwrap().elapsed();
            if idle >= idle_timeout && core.active_requests.load(Ordering::SeqCst) == 0 {
                core.save_stats();
                core.shutdown.store(true, Ordering::SeqCst);
                let _ = connect_pipe_client(&pipe_wake, 50);
                break;
            }
        });
    }

    let mut current_pipe = first_pipe;
    loop {
        if wait_for_client(&current_pipe).is_err() {
            if core.shutdown.load(Ordering::SeqCst) {
                break;
            }
            current_pipe = spare_pipe;
            spare_pipe = create_pipe_server(pipe, false)?;
            continue;
        }

        if core.shutdown.load(Ordering::SeqCst) {
            disconnect_client(&current_pipe);
            break;
        }

        let connected = current_pipe;
        current_pipe = spare_pipe;
        spare_pipe = create_pipe_server(pipe, false)?;

        let core_ref = core.clone();
        let pipe_wake = pipe.to_string();
        thread::spawn(move || {
            let mut reader = connected;
            while let Ok(req) = read_frame::<_, DaemonRequest>(&mut reader) {
                let is_shutdown = matches!(req, DaemonRequest::Shutdown);
                let resp = core_ref.handle(req);
                if write_frame(&mut reader, &resp).is_err() {
                    break;
                }
                if is_shutdown {
                    let _ = connect_pipe_client(&pipe_wake, 50);
                    break;
                }
            }
            // Drop handle cleanly without DisconnectNamedPipe so buffered bytes remain readable by client.
        });

        if core.shutdown.load(Ordering::SeqCst) {
            break;
        }
    }

    core.save_stats();
    Ok(())
}

pub fn send_or_autostart(req: &DaemonRequest) -> io::Result<DaemonResponse> {
    let pipe = pipe_name();
    match try_connect_pipe_once(&pipe, 50) {
        Ok(mut conn) => {
            write_frame(&mut conn, req)?;
            read_frame(&mut conn)
        }
        Err(_) => {
            spawn_daemon_detached()?;
            let mut conn = connect_pipe_client(&pipe, 1500)?;
            write_frame(&mut conn, req)?;
            read_frame(&mut conn)
        }
    }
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
        rx.recv_timeout(Duration::from_secs(5)).expect("server ready");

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
                };
                write_frame(&mut conn, &req).unwrap();
                let resp: DaemonResponse = read_frame(&mut conn).unwrap();
                assert_eq!(resp.exit_code, 0);
                assert_eq!(resp.stdout.trim(), format!("worker-{i}"));
            }));
        }

        for c in clients {
            c.join().expect("client thread succeeded");
        }

        let mut shutdown_conn = connect_pipe_client(&test_pipe, 1000).unwrap();
        write_frame(&mut shutdown_conn, &DaemonRequest::Shutdown).unwrap();
        let _: DaemonResponse = read_frame(&mut shutdown_conn).unwrap();
        let _ = srv_handle.join();
    }

    #[test]
    fn python_timeout_kills_parent_and_grandchild_tree() {
        let dir = std::env::temp_dir().join(format!("axish-pytimeout-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let pid_file = dir.join("grandchild.pid");

        let py_code = format!(
            "import subprocess, sys, time; \
             p = subprocess.Popen([sys.executable, '-c', 'import time; time.sleep(60)']); \
             open(r'{}', 'w').write(str(p.pid)); \
             time.sleep(60)",
            pid_file.display()
        );

        let core = DaemonCore::new();
        // Wait briefly for warm pool or run directly via fallback (both use JobGuard!)
        let resp = core.handle(DaemonRequest::ExecPython {
            args: vec!["-u".into(), "-c".into(), py_code],
            cwd: dir.to_string_lossy().into_owned(),
            env: current_env_map(),
            stdin_data: None,
            timeout_ms: 600,
            raw_output: true,
        });

        assert!(resp.timed_out, "expected timeout, got exit_code={}", resp.exit_code);
        assert!(resp.duration_ms < 5000, "took too long: {}ms", resp.duration_ms);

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
        assert_eq!(check.exit_code, 0, "grandchild python PID {gc_pid} survived timeout!");
    }
}
