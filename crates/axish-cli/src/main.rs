mod bench;
mod hook;
mod log;
mod mcp;

use std::env;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::time::Duration;

use axish_builtins::pwsh::translate_trivial_pwsh;
use axish_builtins::{try_run_builtin, BuiltinOutcome};
use axish_core::axi::{default_data_dir, format_axi_output, AxiPolicy};
use axish_core::ipc::{pipe_name, CallerInterface, DaemonRequest, DaemonResponse, BUILD_ID};
use axish_core::stats::TelemetryStats;
use axish_daemon::{
    current_cwd_string, current_env_map, run_daemon_server, send_or_autostart, send_rpc_on_conn,
    shell, shutdown_pipe_daemon,
};
use axish_win32::pipe::try_connect_pipe_once;
use axish_win32::runner::run_command;

fn main() -> ExitCode {
    let args: Vec<String> = env::args().collect();
    let exe_stem = Path::new(&args[0])
        .file_stem()
        .and_then(|s| s.to_str())
        .unwrap_or("axish")
        .to_ascii_lowercase();

    // 1. PATH Shim mode: invoked via hardlink/copy named rg.exe, python.exe, python3.exe
    match exe_stem.as_str() {
        "rg" => return dispatch_rg_shim(&args[1..]),
        "python" | "python3" | "py" => return dispatch_python_shim(&args[1..]),
        _ => {}
    }

    // 2. Internal control subcommands
    match args.get(1).map(String::as_str) {
        Some("--version") | Some("-V") => {
            println!("axish {}", env!("CARGO_PKG_VERSION"));
            return ExitCode::SUCCESS;
        }
        Some("--daemon") => {
            let idle_secs = env::var("AXISH_IDLE_SECS")
                .ok()
                .and_then(|s| s.parse::<u64>().ok())
                .unwrap_or(30 * 60);
            if let Err(e) = run_daemon_server(Duration::from_secs(idle_secs)) {
                // Another daemon instance already holds the pipe -> exit quietly
                if e.raw_os_error() != Some(5) {
                    eprintln!("[AXI: daemon_error] {e}");
                    return ExitCode::from(1);
                }
            }
            return ExitCode::SUCCESS;
        }
        Some("--mcp") => {
            if let Err(e) = mcp::run_mcp_server() {
                eprintln!("[AXI: mcp_error] {e}");
                return ExitCode::from(1);
            }
            return ExitCode::SUCCESS;
        }
        Some("--job-host") => {
            // Supervisor of one background job, spawned detached by the daemon.
            let (Some(dir), Some(id)) = (args.get(2), args.get(3)) else {
                return ExitCode::from(2);
            };
            return match axish_daemon::jobs::run_job_host(Path::new(dir), id) {
                Ok(()) => ExitCode::SUCCESS,
                Err(_) => ExitCode::from(1),
            };
        }
        Some("job") => return handle_job_cmd(&args[2..]),
        Some("log") => return handle_log_cmd(&args[2..]),
        Some("stats") => return handle_stats_cmd(),
        Some("bench") => return bench::run_bench(&args[2..]),
        Some("install") => return handle_install_cmd(&args[2..]),
        Some("shim") => return handle_shim_cmd(&args[2..]),
        Some("hook") => return hook::handle_hook_cmd(&args[2..]),
        Some("daemon") => return handle_daemon_cmd(&args[2..]),
        _ => {}
    }

    // 3. Shell invocation (-c, /c, -Command)
    let Some(shell_inv) = parse_shell_invocation(&args[1..]) else {
        print_usage();
        return ExitCode::from(2);
    };

    if shell_inv.is_powershell {
        if let Some(translated) = translate_trivial_pwsh(&shell_inv.command) {
            return execute_via_daemon_or_local(
                &translated,
                shell_inv.raw_output,
                shell_inv.no_daemon,
            );
        }
        return execute_pwsh_fallback(&shell_inv.command, shell_inv.raw_output);
    }

    execute_via_daemon_or_local(
        &shell_inv.command,
        shell_inv.raw_output,
        shell_inv.no_daemon,
    )
}

fn print_usage() {
    eprintln!(
        "[AXI: usage] axish -c \"<command>\" | axish -Command \"<pwsh>\" | axish --mcp | axish install [--hooks] [--shims] [--all] | axish bench | axish log <run_id> [--lines 1..200] [--pattern <regex>] [-i] | axish job list|output|kill | axish stats | axish daemon status|stop"
    );
}

struct ShellInvocation {
    command: String,
    is_powershell: bool,
    raw_output: bool,
    no_daemon: bool,
}

fn parse_shell_invocation(args: &[String]) -> Option<ShellInvocation> {
    let mut raw_output = false;
    let mut no_daemon = false;
    let mut i = 0;
    while i < args.len() {
        let lower = args[i].to_ascii_lowercase();
        match lower.as_str() {
            "--raw" => raw_output = true,
            "--no-daemon" => no_daemon = true,
            "-c" | "/c" => {
                if i + 1 >= args.len() {
                    return None;
                }
                return Some(ShellInvocation {
                    command: args[i + 1..].join(" "),
                    is_powershell: false,
                    raw_output,
                    no_daemon,
                });
            }
            "-command" => {
                if i + 1 >= args.len() {
                    return None;
                }
                return Some(ShellInvocation {
                    command: args[i + 1..].join(" "),
                    is_powershell: true,
                    raw_output,
                    no_daemon,
                });
            }
            "-noprofile" | "-noninteractive" | "-nologo" => {}
            "-executionpolicy" => {
                i += 1;
            }
            _ => {}
        }
        i += 1;
    }
    None
}

fn execute_via_daemon_or_local(cmd_line: &str, raw_output: bool, no_daemon: bool) -> ExitCode {
    let timeout_ms = env::var("AXISH_TIMEOUT_MS")
        .ok()
        .and_then(|s| s.parse::<u64>().ok())
        .unwrap_or(120_000);
    let cwd = current_cwd_string();
    let env_map = current_env_map();

    if !no_daemon {
        let req = DaemonRequest::ExecShell {
            command: cmd_line.to_string(),
            cwd: cwd.clone(),
            env: env_map.clone(),
            timeout_ms,
            raw_output,
            request_key: None,
            // CLI jobs (`axish -c "cmd &"`) behave like `nohup`: no owning session.
            owner_pid: None,
        };
        if let Ok(resp) = send_or_autostart(&req) {
            return emit_daemon_response(resp);
        }
    }

    // Direct in-process fallback (used if --no-daemon or pipe unavailable)
    let out = shell::eval_posix_command(
        cmd_line,
        Path::new(&cwd),
        env_map,
        Duration::from_millis(timeout_ms),
        None,
        None,
    );
    emit_raw_buffers(
        out.exit_code,
        &out.stdout,
        &out.stderr,
        out.timed_out,
        raw_output,
    )
}

fn execute_pwsh_fallback(cmd_line: &str, raw_output: bool) -> ExitCode {
    let timeout_ms = env::var("AXISH_TIMEOUT_MS")
        .ok()
        .and_then(|s| s.parse::<u64>().ok())
        .unwrap_or(120_000);
    let args = vec![
        "-NoProfile".to_string(),
        "-NonInteractive".to_string(),
        "-Command".to_string(),
        cmd_line.to_string(),
    ];
    match run_command(
        "pwsh",
        &args,
        None,
        None,
        None,
        Duration::from_millis(timeout_ms),
    ) {
        Ok(r) => emit_raw_buffers(r.exit_code, &r.stdout, &r.stderr, r.timed_out, raw_output),
        Err(e) => {
            eprintln!("[AXI: pwsh_spawn_error] {e}");
            ExitCode::from(1)
        }
    }
}

fn dispatch_rg_shim(args: &[String]) -> ExitCode {
    let cwd = current_cwd_string();
    // Run rg directly in-process inside the shim client without even waiting for daemon IPC,
    // or route through daemon? Running `ignore::WalkParallel` directly in-process has 0 IPC hop!
    let env_empty = Default::default();
    match try_run_builtin("rg", args, Path::new(&cwd), &env_empty, &[]) {
        BuiltinOutcome::Handled {
            exit_code,
            stdout,
            stderr,
            ..
        } => {
            use std::io::Write;
            let _ = std::io::stdout().write_all(&stdout);
            let _ = std::io::stderr().write_all(&stderr);
            ExitCode::from(exit_code as u8)
        }
        BuiltinOutcome::Fallback => match run_command(
            "rg",
            args,
            Some(Path::new(&cwd)),
            None,
            None,
            Duration::from_secs(120),
        ) {
            Ok(r) => {
                use std::io::Write;
                let _ = std::io::stdout().write_all(&r.stdout);
                let _ = std::io::stderr().write_all(&r.stderr);
                ExitCode::from(r.exit_code as u8)
            }
            Err(e) => {
                eprintln!("[AXI: rg_fallback_error] {e}");
                ExitCode::from(2)
            }
        },
    }
}

fn dispatch_python_shim(args: &[String]) -> ExitCode {
    let timeout_ms = env::var("AXISH_TIMEOUT_MS")
        .ok()
        .and_then(|s| s.parse::<u64>().ok())
        .unwrap_or(120_000);
    let cwd = current_cwd_string();
    let env_map = current_env_map();

    let req = DaemonRequest::ExecPython {
        args: args.to_vec(),
        cwd: cwd.clone(),
        env: env_map.clone(),
        stdin_data: None,
        timeout_ms,
        raw_output: true,
    };

    if let Ok(resp) = send_or_autostart(&req) {
        return emit_daemon_response(resp);
    }

    match run_command(
        "python",
        args,
        Some(Path::new(&cwd)),
        Some(&env_map),
        None,
        Duration::from_millis(timeout_ms),
    ) {
        Ok(r) => {
            use std::io::Write;
            let _ = std::io::stdout().write_all(&r.stdout);
            let _ = std::io::stderr().write_all(&r.stderr);
            ExitCode::from(r.exit_code as u8)
        }
        Err(e) => {
            eprintln!("[AXI: python_fallback_error] {e}");
            ExitCode::from(1)
        }
    }
}

fn emit_daemon_response(resp: DaemonResponse) -> ExitCode {
    if !resp.stdout.is_empty() {
        print!("{}", resp.stdout);
    }
    if !resp.stderr.is_empty() {
        eprint!("{}", resp.stderr);
    }
    if resp.timed_out {
        eprintln!(
            "[AXI: timeout after {}ms — process tree terminated]",
            resp.duration_ms
        );
    }
    ExitCode::from((resp.exit_code.clamp(0, 255)) as u8)
}

fn emit_raw_buffers(
    exit_code: i32,
    stdout: &[u8],
    stderr: &[u8],
    timed_out: bool,
    raw_output: bool,
) -> ExitCode {
    let policy = AxiPolicy::default();
    if !stdout.is_empty() {
        if raw_output {
            use std::io::Write;
            let _ = std::io::stdout().write_all(stdout);
        } else if let Ok(f) = format_axi_output(stdout, &policy, CallerInterface::Cli) {
            print!("{}", f.text);
        }
    }
    if !stderr.is_empty() {
        if raw_output {
            use std::io::Write;
            let _ = std::io::stderr().write_all(stderr);
        } else if let Ok(f) = format_axi_output(stderr, &policy, CallerInterface::Cli) {
            eprint!("{}", f.text);
        }
    }
    if timed_out {
        eprintln!("[AXI: timeout — process tree terminated]");
    }
    ExitCode::from((exit_code.clamp(0, 255)) as u8)
}

#[derive(Debug, PartialEq, Eq)]
struct LogCmdArgs {
    run_id: String,
    start: usize,
    end: Option<usize>,
    pattern: Option<String>,
    ignore_case: bool,
}

fn parse_lines_range(spec: &str) -> Result<(usize, usize), String> {
    let Some((a, b)) = spec.split_once("..") else {
        return Err(format!(
            "invalid --lines range '{spec}' (expected <start>..<end>)"
        ));
    };
    let start = a
        .parse::<usize>()
        .map_err(|_| format!("invalid start line '{a}' in --lines {spec}"))?;
    let end = b
        .parse::<usize>()
        .map_err(|_| format!("invalid end line '{b}' in --lines {spec}"))?;
    Ok((start, end))
}

fn parse_log_args(args: &[String]) -> Result<LogCmdArgs, String> {
    let Some(run_id) = args.first() else {
        return Err("missing <run_id>".to_string());
    };
    if run_id.starts_with('-') {
        return Err(format!("expected <run_id>, got flag '{run_id}'"));
    }

    let mut start = 1usize;
    let mut end: Option<usize> = None;
    let mut pattern: Option<String> = None;
    let mut ignore_case = false;

    let mut i = 1;
    while i < args.len() {
        let arg = args[i].as_str();
        if arg == "--lines" {
            let Some(val) = args.get(i + 1) else {
                return Err("--lines requires <start>..<end>".to_string());
            };
            let (s, e) = parse_lines_range(val)?;
            start = s;
            end = Some(e);
            i += 2;
        } else if let Some(val) = arg.strip_prefix("--lines=") {
            let (s, e) = parse_lines_range(val)?;
            start = s;
            end = Some(e);
            i += 1;
        } else if arg == "--pattern" {
            let Some(val) = args.get(i + 1) else {
                return Err("--pattern requires <regex>".to_string());
            };
            pattern = Some(val.clone());
            i += 2;
        } else if let Some(val) = arg.strip_prefix("--pattern=") {
            pattern = Some(val.to_string());
            i += 1;
        } else if arg == "-i" || arg == "--ignore-case" {
            ignore_case = true;
            i += 1;
        } else {
            return Err(format!("unknown argument '{arg}'"));
        }
    }

    Ok(LogCmdArgs {
        run_id: run_id.clone(),
        start,
        end,
        pattern,
        ignore_case,
    })
}

fn handle_log_cmd(args: &[String]) -> ExitCode {
    let parsed = match parse_log_args(args) {
        Ok(p) => p,
        Err(msg) => {
            eprintln!(
                "[AXI: usage] {msg}\n  axish log <run_id> [--lines <start>..<end>] [--pattern <regex>] [-i|--ignore-case]"
            );
            return ExitCode::from(2);
        }
    };

    let policy = AxiPolicy::default();
    match log::read_log_filtered(
        &policy.log_dir,
        &parsed.run_id,
        parsed.start,
        parsed.end,
        parsed.pattern.as_deref(),
        parsed.ignore_case,
        CallerInterface::Cli,
    ) {
        Ok(text) => {
            if !text.is_empty() {
                print!("{text}");
                if !text.ends_with('\n') {
                    println!();
                }
            }
            ExitCode::SUCCESS
        }
        Err(log::ReadLogError::InvalidPattern(e)) => {
            eprintln!("[AXI: invalid_pattern] {e}");
            ExitCode::from(2)
        }
        Err(log::ReadLogError::Io(e)) => {
            eprintln!("[AXI: log_not_found] {}: {e}", parsed.run_id);
            ExitCode::from(1)
        }
    }
}

fn parse_job_cmd(args: &[String]) -> Result<DaemonRequest, String> {
    match args.first().map(String::as_str) {
        None => Ok(DaemonRequest::JobList),
        Some("list") => {
            if args.len() > 1 {
                return Err(format!("unexpected argument '{}' for job list", args[1]));
            }
            Ok(DaemonRequest::JobList)
        }
        Some("kill") => {
            let Some(id) = args.get(1) else {
                return Err("job kill requires <id|all>".to_string());
            };
            if args.len() > 2 {
                return Err(format!("unexpected argument '{}' for job kill", args[2]));
            }
            Ok(DaemonRequest::JobKill { id: id.clone() })
        }
        Some("output") => {
            let Some(id) = args.get(1) else {
                return Err("job output requires <id>".to_string());
            };
            if id.starts_with('-') {
                return Err(format!("expected job <id>, got flag '{id}'"));
            }
            let mut since_line: Option<usize> = None;
            let mut tail: Option<usize> = None;
            let mut i = 2;
            while i < args.len() {
                let arg = args[i].as_str();
                if arg == "--since-line" {
                    let Some(val) = args.get(i + 1) else {
                        return Err("--since-line requires a non-negative integer".to_string());
                    };
                    let n = val
                        .parse::<usize>()
                        .map_err(|_| format!("invalid --since-line value '{val}'"))?;
                    since_line = Some(n);
                    i += 2;
                } else if let Some(val) = arg.strip_prefix("--since-line=") {
                    let n = val
                        .parse::<usize>()
                        .map_err(|_| format!("invalid --since-line value '{val}'"))?;
                    since_line = Some(n);
                    i += 1;
                } else if let Some(val) = arg.strip_prefix("since_line=") {
                    let n = val
                        .parse::<usize>()
                        .map_err(|_| format!("invalid since_line value '{val}'"))?;
                    since_line = Some(n);
                    i += 1;
                } else if arg == "--tail" {
                    let Some(val) = args.get(i + 1) else {
                        return Err("--tail requires a non-negative integer".to_string());
                    };
                    let n = val
                        .parse::<usize>()
                        .map_err(|_| format!("invalid --tail value '{val}'"))?;
                    tail = Some(n);
                    i += 2;
                } else if let Some(val) = arg.strip_prefix("--tail=") {
                    let n = val
                        .parse::<usize>()
                        .map_err(|_| format!("invalid --tail value '{val}'"))?;
                    tail = Some(n);
                    i += 1;
                } else if !arg.starts_with('-') && tail.is_none() {
                    let n = arg
                        .parse::<usize>()
                        .map_err(|_| format!("invalid argument '{arg}'"))?;
                    tail = Some(n);
                    i += 1;
                } else {
                    return Err(format!("unexpected argument '{arg}'"));
                }
            }
            Ok(DaemonRequest::JobOutput {
                id: id.clone(),
                since_line,
                tail,
            })
        }
        Some(other) => Err(format!("unknown job subcommand '{other}'")),
    }
}

fn handle_job_cmd(args: &[String]) -> ExitCode {
    let req = match parse_job_cmd(args) {
        Ok(r) => r,
        Err(msg) => {
            eprintln!(
                "[AXI: usage] {msg}\n  axish job list | axish job output <id> [--since-line <n>] [--tail <n>] | axish job kill <id|all>"
            );
            return ExitCode::from(2);
        }
    };
    match send_or_autostart(&req) {
        Ok(resp) => emit_daemon_response(resp),
        Err(e) => {
            eprintln!("[AXI: job_error] {e}");
            ExitCode::from(1)
        }
    }
}

fn handle_stats_cmd() -> ExitCode {
    let stats: TelemetryStats = match send_or_autostart(&DaemonRequest::Stats) {
        Ok(resp) => serde_json::from_str(&resp.stdout).unwrap_or_default(),
        Err(_) => TelemetryStats::load(&TelemetryStats::default_path()),
    };
    println!(
        "calls={} rg_fast={} py_warm={} builtins={} external={} fallbacks={} truncations={} bytes_saved={} est_ms_saved={}",
        stats.total_calls,
        stats.fast_rg_calls,
        stats.fast_python_calls,
        stats.fast_builtin_calls,
        stats.external_calls,
        stats.fallback_calls,
        stats.truncations,
        stats.bytes_saved(),
        stats.estimated_ms_saved
    );
    ExitCode::SUCCESS
}

fn stop_daemon_if_running() -> Result<bool, String> {
    let pipe = pipe_name();
    if try_connect_pipe_once(&pipe, 50).is_err() {
        return Ok(false);
    }
    shutdown_pipe_daemon(&pipe);
    std::thread::sleep(Duration::from_millis(40));
    Ok(true)
}

fn handle_daemon_cmd(args: &[String]) -> ExitCode {
    match args.first().map(String::as_str) {
        Some("status") => match try_connect_pipe_once(&pipe_name(), 50) {
            Ok(mut conn) => {
                if let Ok(resp) = send_rpc_on_conn(&mut conn, BUILD_ID, &DaemonRequest::Ping) {
                    println!("axishd running ({}, build {})", resp.stdout, resp.build_id);
                    return ExitCode::SUCCESS;
                }
                eprintln!("axishd unavailable");
                ExitCode::from(1)
            }
            Err(_) => {
                println!("axishd stopped");
                ExitCode::from(1)
            }
        },
        Some("start") => match send_or_autostart(&DaemonRequest::Ping) {
            Ok(resp) => {
                println!("axishd running ({})", resp.stdout);
                ExitCode::SUCCESS
            }
            Err(e) => {
                eprintln!("axishd start failed: {e}");
                ExitCode::from(1)
            }
        },
        Some("stop") => match stop_daemon_if_running() {
            Ok(true) => {
                println!("axishd stopped");
                let live = axish_daemon::jobs::JobRegistry::new().live_count();
                if live > 0 {
                    println!(
                        "{live} background job(s) still running (they outlive the daemon): axish job list | axish job kill all"
                    );
                }
                ExitCode::SUCCESS
            }
            Ok(false) => {
                println!("axishd not running");
                ExitCode::SUCCESS
            }
            Err(e) => {
                eprintln!("axishd stop failed: {e}");
                ExitCode::from(1)
            }
        },
        _ => {
            eprintln!("[AXI: usage] axish daemon status|start|stop");
            ExitCode::from(2)
        }
    }
}

fn handle_install_cmd(args: &[String]) -> ExitCode {
    let mut with_hooks = false;
    let mut with_shims = false;
    let mut custom_dir: Option<PathBuf> = None;

    for a in args {
        match a.as_str() {
            "--hooks" => with_hooks = true,
            "--shims" => with_shims = true,
            "--all" => {
                with_hooks = true;
                with_shims = true;
            }
            "-h" | "--help" => {
                println!("axish install [target_dir] [--hooks] [--shims] [--all]");
                return ExitCode::SUCCESS;
            }
            s if s.starts_with('-') => {
                eprintln!("[AXI: usage] axish install [target_dir] [--hooks] [--shims] [--all]");
                return ExitCode::from(2);
            }
            s if custom_dir.is_none() => custom_dir = Some(PathBuf::from(s)),
            _ => {
                eprintln!("[AXI: usage] axish install [target_dir] [--hooks] [--shims] [--all]");
                return ExitCode::from(2);
            }
        }
    }

    let bin_dir = custom_dir.unwrap_or_else(|| default_data_dir().join("bin"));

    let Ok(src_exe) = env::current_exe() else {
        eprintln!("[AXI: install_error] cannot resolve current_exe");
        return ExitCode::from(1);
    };

    if let Err(e) = stop_daemon_if_running() {
        eprintln!("[AXI: install_warn] stop daemon: {e}");
    }

    let msg = match install_binary_to(&src_exe, &bin_dir, &["--version"]) {
        Ok(m) => m,
        Err(e) => {
            eprintln!("[AXI: install_error] {e}");
            return ExitCode::from(1);
        }
    };
    println!("{msg}");

    let dst_exe = bin_dir.join("axish.exe");

    if with_hooks {
        let Some(home) = env::var_os("USERPROFILE").map(PathBuf::from) else {
            eprintln!(
                "[AXI: install_error] USERPROFILE not set; cannot locate ~/.claude/settings.json"
            );
            return ExitCode::from(1);
        };
        let settings_path = home.join(".claude").join("settings.json");
        match hook::install_claude_hook(&dst_exe, &settings_path) {
            Ok(m) => println!("{m}"),
            Err(e) => {
                eprintln!("[AXI: install_error] {e}");
                return ExitCode::from(1);
            }
        }
    }

    if with_shims {
        let shim_dir = default_data_dir().join("shims");
        if let Err(e) = install_shims_to(&dst_exe, &shim_dir) {
            eprintln!("[AXI: shim_error] {e}");
            return ExitCode::from(1);
        }
    }

    if !with_hooks && !with_shims {
        println!(
            "Optional interception: 'axish install --hooks' (Claude Code PreToolUse) | 'axish install --shims' (rg/python PATH shims) | '--all'"
        );
    }

    ExitCode::SUCCESS
}

fn cleanup_stale_old_binaries(bin_dir: &Path) {
    if let Ok(entries) = fs::read_dir(bin_dir) {
        for entry in entries.flatten() {
            let name = entry.file_name();
            if name.to_string_lossy().starts_with("axish.exe.old") {
                let _ = fs::remove_file(entry.path());
            }
        }
    }
}

fn move_locked_binary_aside(dst_exe: &Path, bin_dir: &Path) -> Result<(), String> {
    let primary_old = bin_dir.join("axish.exe.old");
    if !primary_old.exists() && fs::rename(dst_exe, &primary_old).is_ok() {
        return Ok(());
    }
    let fallback_old = bin_dir.join(format!("axish.exe.old.{}", std::process::id()));
    fs::rename(dst_exe, &fallback_old).map_err(|e| {
        format!(
            "rename locked {} to {}: {e}",
            dst_exe.display(),
            fallback_old.display()
        )
    })
}

pub(crate) fn install_binary_to(
    src_exe: &Path,
    bin_dir: &Path,
    validate_args: &[&str],
) -> Result<String, String> {
    fs::create_dir_all(bin_dir).map_err(|e| format!("create {}: {e}", bin_dir.display()))?;

    cleanup_stale_old_binaries(bin_dir);

    let dst_exe = bin_dir.join("axish.exe");
    if let (Ok(canon_src), Ok(canon_dst)) = (fs::canonicalize(src_exe), fs::canonicalize(&dst_exe))
    {
        if canon_src == canon_dst {
            return Ok(format!("Already running from {}", dst_exe.display()));
        }
    }

    if fs::copy(src_exe, &dst_exe).is_err() {
        if dst_exe.exists() {
            move_locked_binary_aside(&dst_exe, bin_dir)?;
        }
        fs::copy(src_exe, &dst_exe).map_err(|e| format!("copy to {}: {e}", dst_exe.display()))?;
    }

    let out = std::process::Command::new(&dst_exe)
        .args(validate_args)
        .output()
        .map_err(|e| format!("validate {}: {e}", dst_exe.display()))?;
    if !out.status.success() {
        return Err(format!("validation failed with status {}", out.status));
    }
    let ver = String::from_utf8_lossy(&out.stdout)
        .lines()
        .next()
        .unwrap_or("")
        .trim()
        .to_string();
    Ok(format!("Installed {} ({ver})", dst_exe.display()))
}

fn handle_shim_cmd(args: &[String]) -> ExitCode {
    if args.first().map(String::as_str) != Some("install") {
        eprintln!("[AXI: usage] axish shim install [target_dir]");
        return ExitCode::from(2);
    }

    let dir = args
        .get(1)
        .map(PathBuf::from)
        .unwrap_or_else(|| default_data_dir().join("shims"));
    let Ok(exe) = env::current_exe() else {
        eprintln!("[AXI: shim_error] cannot resolve current_exe");
        return ExitCode::from(1);
    };

    match install_shims_to(&exe, &dir) {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            eprintln!("[AXI: shim_error] {e}");
            ExitCode::from(1)
        }
    }
}

fn install_shims_to(exe: &Path, dir: &Path) -> Result<(), String> {
    fs::create_dir_all(dir).map_err(|e| format!("create {}: {e}", dir.display()))?;
    let _ = fs::write(dir.join(".axish-shim-dir"), b"axish-shims\n");

    for name in ["rg.exe", "python.exe", "python3.exe"] {
        let dst = dir.join(name);
        let _ = fs::remove_file(&dst);
        if fs::hard_link(exe, &dst).is_err() {
            fs::copy(exe, &dst).map_err(|e| format!("{}: {e}", dst.display()))?;
        }
    }

    println!("Shims installed in {}", dir.display());
    println!(
        "Prepend to PATH: $env:PATH = \"{};$env:PATH\"",
        dir.display()
    );
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::windows::fs::OpenOptionsExt;

    #[test]
    fn install_replaces_in_use_binary_via_old_rename_and_cleans_up_later() {
        let bin_dir = std::env::temp_dir().join(format!("axish-inst-test-{}", std::process::id()));
        let _ = fs::remove_dir_all(&bin_dir);
        fs::create_dir_all(&bin_dir).unwrap();

        let src_exe = env::current_exe().unwrap();
        let dst_exe = bin_dir.join("axish.exe");
        fs::copy(&src_exe, &dst_exe).unwrap();

        // Simulate Windows mapped executable lock: FILE_SHARE_READ (1) | FILE_SHARE_DELETE (4), no write share
        let running_lock = fs::OpenOptions::new()
            .read(true)
            .share_mode(1 | 4)
            .open(&dst_exe)
            .unwrap();

        let res = install_binary_to(&src_exe, &bin_dir, &["--help"]);
        assert!(res.is_ok(), "install while locked failed: {res:?}");
        assert!(dst_exe.is_file());
        assert!(bin_dir.join("axish.exe.old").is_file());

        // Release old lock, then a second install must clean up axish.exe.old
        drop(running_lock);

        let res2 = install_binary_to(&src_exe, &bin_dir, &["--help"]);
        assert!(res2.is_ok(), "second install failed: {res2:?}");
        assert!(!bin_dir.join("axish.exe.old").exists());

        let _ = fs::remove_dir_all(&bin_dir);
    }

    fn strs(items: &[&str]) -> Vec<String> {
        items.iter().map(|s| s.to_string()).collect()
    }

    #[test]
    fn parse_job_cmd_supports_since_line_tail_and_rejects_invalid_args() {
        assert!(matches!(
            parse_job_cmd(&strs(&[])),
            Ok(DaemonRequest::JobList)
        ));
        assert!(matches!(
            parse_job_cmd(&strs(&["list"])),
            Ok(DaemonRequest::JobList)
        ));
        assert!(matches!(
            parse_job_cmd(&strs(&["kill", "j1"])),
            Ok(DaemonRequest::JobKill { ref id }) if id == "j1"
        ));

        match parse_job_cmd(&strs(&["output", "j1", "--since-line", "42"])).unwrap() {
            DaemonRequest::JobOutput {
                id,
                since_line,
                tail,
            } => {
                assert_eq!(id, "j1");
                assert_eq!(since_line, Some(42));
                assert_eq!(tail, None);
            }
            other => panic!("unexpected: {other:?}"),
        }

        match parse_job_cmd(&strs(&["output", "j1", "since_line=15"])).unwrap() {
            DaemonRequest::JobOutput {
                id,
                since_line,
                tail,
            } => {
                assert_eq!(id, "j1");
                assert_eq!(since_line, Some(15));
                assert_eq!(tail, None);
            }
            other => panic!("unexpected: {other:?}"),
        }

        match parse_job_cmd(&strs(&["output", "j1", "--tail", "25"])).unwrap() {
            DaemonRequest::JobOutput {
                id,
                since_line,
                tail,
            } => {
                assert_eq!(id, "j1");
                assert_eq!(since_line, None);
                assert_eq!(tail, Some(25));
            }
            other => panic!("unexpected: {other:?}"),
        }

        match parse_job_cmd(&strs(&["output", "j1", "30"])).unwrap() {
            DaemonRequest::JobOutput {
                id,
                since_line,
                tail,
            } => {
                assert_eq!(id, "j1");
                assert_eq!(since_line, None);
                assert_eq!(tail, Some(30));
            }
            other => panic!("unexpected: {other:?}"),
        }

        // Invalid invocations must fail fast
        for bad in [
            &["output"][..],
            &["output", "--since-line", "10"][..],
            &["output", "j1", "notanumber"][..],
            &["output", "j1", "--since-line"][..],
            &["output", "j1", "--since-line", "abc"][..],
            &["output", "j1", "since_line=abc"][..],
            &["output", "j1", "--tail", "-1"][..],
            &["output", "j1", "--unknown"][..],
            &["output", "j1", "10", "20"][..],
            &["kill"][..],
            &["bogus"][..],
        ] {
            assert!(
                parse_job_cmd(&strs(bad)).is_err(),
                "expected error for {bad:?}"
            );
        }
    }

    #[test]
    fn parse_log_args_supports_lines_pattern_ignore_case_and_rejects_invalid() {
        assert_eq!(
            parse_log_args(&strs(&["run1"])).unwrap(),
            LogCmdArgs {
                run_id: "run1".to_string(),
                start: 1,
                end: None,
                pattern: None,
                ignore_case: false,
            }
        );

        assert_eq!(
            parse_log_args(&strs(&[
                "run1",
                "--lines",
                "10..50",
                "--pattern",
                "error",
                "-i"
            ]))
            .unwrap(),
            LogCmdArgs {
                run_id: "run1".to_string(),
                start: 10,
                end: Some(50),
                pattern: Some("error".to_string()),
                ignore_case: true,
            }
        );

        assert_eq!(
            parse_log_args(&strs(&[
                "run1",
                "--pattern=WARN",
                "--ignore-case",
                "--lines=5..20"
            ]))
            .unwrap(),
            LogCmdArgs {
                run_id: "run1".to_string(),
                start: 5,
                end: Some(20),
                pattern: Some("WARN".to_string()),
                ignore_case: true,
            }
        );

        for bad in [
            &[][..],
            &["--pattern", "err"][..],
            &["run1", "--lines"][..],
            &["run1", "--lines", "bad"][..],
            &["run1", "--lines", "1..abc"][..],
            &["run1", "--pattern"][..],
            &["run1", "--bogus"][..],
        ] {
            assert!(
                parse_log_args(&strs(bad)).is_err(),
                "expected error for {bad:?}"
            );
        }
    }
}
