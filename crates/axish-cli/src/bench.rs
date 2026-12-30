use std::env;
use std::path::Path;
use std::process::{Command, ExitCode, Stdio};
use std::thread;
use std::time::{Duration, Instant};

use axish_core::ipc::{build_id, pipe_name, DaemonRequest};
use axish_daemon::{
    current_cwd_string, current_env_map, send_rpc_on_conn, shell, shutdown_pipe_daemon,
};
use axish_win32::pipe::{connect_pipe_client, try_connect_pipe_once};

struct BenchRow {
    case: String,
    runs: usize,
    p50_ms: f64,
    p95_ms: f64,
    notes: String,
}

fn measure<F: FnMut() -> Result<String, String>>(
    case: &str,
    runs: usize,
    mut f: F,
) -> Result<BenchRow, String> {
    // 1 warmup run
    let _ = f()?;
    let mut times_ms = Vec::with_capacity(runs);
    let mut routes = std::collections::BTreeMap::<String, usize>::new();
    for _ in 0..runs {
        let t0 = Instant::now();
        let note = f()?;
        times_ms.push(t0.elapsed().as_secs_f64() * 1000.0);
        if !note.is_empty() {
            *routes.entry(note).or_insert(0) += 1;
        }
    }
    times_ms.sort_by(|a, b| a.total_cmp(b));
    let p50 = times_ms[(runs * 50) / 100];
    let p95_idx = ((runs as f64 * 0.95).floor() as usize).min(runs.saturating_sub(1));
    let p95 = times_ms[p95_idx];
    let notes = routes
        .into_iter()
        .map(|(k, v)| format!("{k}:{v}"))
        .collect::<Vec<_>>()
        .join(",");
    Ok(BenchRow {
        case: case.to_string(),
        runs,
        p50_ms: p50,
        p95_ms: p95,
        notes,
    })
}

fn run_exe(exe: &Path, args: &[&str]) -> Result<(), String> {
    let out = Command::new(exe)
        .args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .output()
        .map_err(|e| format!("{}: {e}", exe.display()))?;
    if !out.status.success() {
        return Err(format!(
            "{} exited {}: {}",
            exe.display(),
            out.status,
            String::from_utf8_lossy(&out.stderr)
        ));
    }
    Ok(())
}

pub fn run_bench(runs: usize) -> ExitCode {
    let runs = runs.max(1);

    let Ok(self_exe) = env::current_exe() else {
        eprintln!("[AXI: bench_error] cannot resolve current_exe");
        return ExitCode::from(1);
    };
    let Some((pwsh_name, pwsh_exe)) = shell::resolve_powershell_program(None) else {
        eprintln!("[AXI: bench_error] neither pwsh nor powershell found on PATH");
        return ExitCode::from(1);
    };
    let search_target = if Path::new("crates").is_dir() {
        "crates"
    } else {
        "."
    };

    // 1. Stop daemon cleanly and wait until pipe disappears for accurate cold auto-start timing
    let pipe = pipe_name();
    if try_connect_pipe_once(&pipe, 10).is_ok() {
        shutdown_pipe_daemon(&pipe);
    }

    let t_cold = Instant::now();
    if let Err(e) = run_exe(&self_exe, &["-c", "echo cold_ok"]) {
        eprintln!("[AXI: bench_error] cold start failed: {e}");
        return ExitCode::from(1);
    }
    let cold_ms = t_cold.elapsed().as_secs_f64() * 1000.0;

    let cwd = current_cwd_string();
    let env_map = current_env_map();
    let mut ipc_conn = match connect_pipe_client(&pipe, 1000) {
        Ok(c) => c,
        Err(e) => {
            eprintln!("[AXI: bench_error] IPC connect failed: {e}");
            return ExitCode::from(1);
        }
    };

    let rg_pwsh_cmd = format!("rg -n 'AxiPolicy' {search_target}");
    let rg_axish_cmd = format!("rg -n 'AxiPolicy' {search_target}");
    let py_code = "import json, re, pathlib; print(1+1)";
    let py_cmd = format!("python -c '{py_code}'");

    // Trigger lazy Python pool warmup once and give background workers ~200ms to become ready
    let _ = send_rpc_on_conn(
        &mut ipc_conn,
        build_id(),
        &DaemonRequest::ExecPython {
            args: vec!["-c".into(), py_code.into()],
            cwd: cwd.clone(),
            env: env_map.clone(),
            stdin_data: None,
            timeout_ms: 10_000,
            raw_output: false,
        },
    );
    thread::sleep(Duration::from_millis(200));

    let mut rows = vec![BenchRow {
        case: "axish -c echo (COLD auto-start)".to_string(),
        runs: 1,
        p50_ms: cold_ms,
        p95_ms: cold_ms,
        notes: "auto-start".to_string(),
    }];

    let checks: Vec<Result<BenchRow, String>> = vec![
        measure(&format!("{pwsh_name} -Command echo"), runs, || {
            run_exe(&pwsh_exe, &["-NoProfile", "-Command", "echo ok"]).map(|_| String::new())
        }),
        measure("axish -c echo (WARM)", runs, || {
            run_exe(&self_exe, &["-c", "echo ok"]).map(|_| String::new())
        }),
        measure("axishd IPC echo (MCP-like)", runs, || {
            let req = DaemonRequest::ExecShell {
                command: "echo ok".to_string(),
                cwd: cwd.clone(),
                env: env_map.clone(),
                env_overrides: std::collections::BTreeMap::new(),
                timeout_ms: 10_000,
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
                output_budget: None,
            };
            let resp =
                send_rpc_on_conn(&mut ipc_conn, build_id(), &req).map_err(|e| e.to_string())?;
            Ok(resp.route)
        }),
        measure(&format!("{pwsh_name} -Command rg -n"), runs, || {
            run_exe(&pwsh_exe, &["-NoProfile", "-Command", &rg_pwsh_cmd]).map(|_| String::new())
        }),
        measure("axish -c rg -n (WARM)", runs, || {
            run_exe(&self_exe, &["-c", &rg_axish_cmd]).map(|_| String::new())
        }),
        measure("axishd IPC ExecRg (MCP-like)", runs, || {
            let req = DaemonRequest::ExecRg {
                args: vec!["-n".into(), "AxiPolicy".into(), search_target.into()],
                cwd: cwd.clone(),
                raw_output: false,
                output_budget: None,
            };
            let resp =
                send_rpc_on_conn(&mut ipc_conn, build_id(), &req).map_err(|e| e.to_string())?;
            Ok(resp.route)
        }),
        measure(&format!("{pwsh_name} -Command python -c"), runs, || {
            run_exe(&pwsh_exe, &["-NoProfile", "-Command", &py_cmd]).map(|_| String::new())
        }),
        measure("axish -c python -c (WARM)", runs, || {
            run_exe(&self_exe, &["-c", &py_cmd]).map(|_| String::new())
        }),
        measure("axishd IPC python -c (MCP-like)", runs, || {
            let req = DaemonRequest::ExecPython {
                args: vec!["-c".into(), py_code.into()],
                cwd: cwd.clone(),
                env: env_map.clone(),
                stdin_data: None,
                timeout_ms: 10_000,
                raw_output: false,
            };
            let resp =
                send_rpc_on_conn(&mut ipc_conn, build_id(), &req).map_err(|e| e.to_string())?;
            Ok(resp.route)
        }),
    ];

    for item in checks {
        match item {
            Ok(row) => rows.push(row),
            Err(e) => {
                eprintln!("[AXI: bench_error] {e}");
                return ExitCode::from(1);
            }
        }
    }

    println!(
        "{:<34} {:>4} {:>10} {:>10}  Routes",
        "Case", "Runs", "P50_ms", "P95_ms"
    );
    println!("{}", "-".repeat(78));
    for r in rows {
        println!(
            "{:<34} {:>4} {:>10.2} {:>10.2}  {}",
            r.case, r.runs, r.p50_ms, r.p95_ms, r.notes
        );
    }
    ExitCode::SUCCESS
}
