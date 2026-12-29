mod bench;
mod cli;
mod hook;
mod jsonc_edit;
mod log;
mod mcp;
mod mcp_setup;

use std::collections::BTreeMap;
use std::env;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::time::Duration;

use crate::cli::{
    CliAction, ConfigCmd, DaemonCmd, InstallCmd, JobCmd, LogCmd, ShimCmd, UninstallCmd,
};

use axish_builtins::pwsh::translate_trivial_pwsh;
use axish_builtins::{try_run_builtin, BuiltinOutcome};
use axish_core::axi::{
    default_data_dir, format_axi_output_reader, format_spill_error_fallback, AxiFormatted,
    AxiPolicy,
};
use axish_core::config::{
    format_blocked_command_error, format_config_load_error, ConfigSnapshot, DaemonDiagnostics,
    RuntimeConfig, ShellKind,
};
use axish_core::ipc::{pipe_name, CallerInterface, DaemonRequest, DaemonResponse, BUILD_ID};
use axish_core::stats::TelemetryStats;
use axish_daemon::{
    current_cwd_string, current_env_map, run_daemon_server, send_or_autostart, send_rpc_on_conn,
    shell, shutdown_pipe_daemon_with_force, RpcError, ShutdownOutcome,
};
use axish_win32::pipe::try_connect_pipe_once;
use axish_win32::runner::run_command;
use axish_win32::SpillBuffer;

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

    // 2. Parse CLI flags, subcommands, and shell invocations
    let action = match cli::parse(&args[1..]) {
        Ok(action) => action,
        Err(err) => {
            eprintln!("{err}");
            return ExitCode::from(2);
        }
    };

    match action {
        CliAction::Help(text) => {
            print!("{text}");
            ExitCode::SUCCESS
        }
        CliAction::Version => {
            println!("axish {}", env!("CARGO_PKG_VERSION"));
            ExitCode::SUCCESS
        }
        CliAction::DaemonServe => {
            let cfg = RuntimeConfig::load_with_env(&RuntimeConfig::default_path());
            if let Err(e) = run_daemon_server(Duration::from_secs(cfg.idle_secs)) {
                // Another daemon instance already holds the pipe -> exit quietly
                if e.raw_os_error() != Some(5) {
                    eprintln!("[AXI: daemon_error] {e}");
                    return ExitCode::from(1);
                }
            }
            ExitCode::SUCCESS
        }
        CliAction::McpServe => {
            if let Err(e) = mcp::run_mcp_server() {
                eprintln!("[AXI: mcp_error] {e}");
                return ExitCode::from(1);
            }
            ExitCode::SUCCESS
        }
        CliAction::JobHost { dir, id } => {
            // Supervisor of one background job, spawned detached by the daemon.
            match axish_daemon::jobs::run_job_host(&dir, &id) {
                Ok(()) => ExitCode::SUCCESS,
                Err(_) => ExitCode::from(1),
            }
        }
        CliAction::Job(cmd) => handle_job_cmd(cmd),
        CliAction::Log(cmd) => handle_log_cmd(cmd),
        CliAction::Stats => handle_stats_cmd(),
        CliAction::Bench { runs } => bench::run_bench(runs),
        CliAction::Install(cmd) => handle_install_cmd(cmd),
        CliAction::Uninstall(cmd) => handle_uninstall_cmd(cmd),
        CliAction::Shim(cmd) => handle_shim_cmd(cmd),
        CliAction::Hook(cmd) => hook::handle_hook_cmd(cmd),
        CliAction::Daemon(cmd) => handle_daemon_cmd(cmd),
        CliAction::Config(cmd) => handle_config_cmd(cmd),
        CliAction::Shell(mut shell_inv) => {
            if shell_inv.command == "-" {
                shell_inv.command = match read_script_from_stdin() {
                    Ok(script) => script,
                    Err(e) => {
                        eprintln!("[AXI: stdin_error] {e}");
                        return ExitCode::from(2);
                    }
                };
            }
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
    }
}

/// The script of `-c -` and `-Command -`. It never passes through a caller's quoting, so
/// `ssh pc axish -c - <<'EOF'` runs exactly what was written.
fn read_script_from_stdin() -> std::io::Result<String> {
    use std::io::{Error, ErrorKind, IsTerminal};
    let stdin = std::io::stdin();
    if stdin.is_terminal() {
        return Err(Error::new(
            ErrorKind::InvalidInput,
            "'-' reads the script from stdin; pipe one in",
        ));
    }
    let text = std::io::read_to_string(stdin)?.replace("\r\n", "\n");
    let script = text.trim_start_matches('\u{feff}');
    if script.trim().is_empty() {
        return Err(Error::new(
            ErrorKind::InvalidInput,
            "the script on stdin is empty",
        ));
    }
    Ok(script.to_string())
}

/// Runs `req` in the daemon. `None` means that it never started, so the caller may run it
/// in-process; a command that may have started is reported and never repeated.
fn run_in_daemon(req: &DaemonRequest) -> Option<ExitCode> {
    match send_or_autostart(req) {
        Ok(resp) => Some(emit_daemon_response(resp)),
        Err(RpcError::NotStarted(_)) => None,
        Err(e @ RpcError::MaybeStarted(_)) => {
            eprintln!("[AXI: daemon_error] {e}");
            Some(ExitCode::from(1))
        }
    }
}

fn execute_via_daemon_or_local(cmd_line: &str, raw_output: bool, no_daemon: bool) -> ExitCode {
    let env_timeout_ms = env::var("AXISH_TIMEOUT_MS")
        .ok()
        .and_then(|s| s.parse::<u64>().ok())
        .filter(|&n| n > 0);
    let cwd = current_cwd_string();
    let env_map = current_env_map();

    if !no_daemon {
        let req = DaemonRequest::ExecShell {
            command: cmd_line.to_string(),
            cwd: cwd.clone(),
            env: env_map.clone(),
            env_overrides: BTreeMap::new(),
            timeout_ms: env_timeout_ms.unwrap_or(0),
            raw_output,
            request_key: None,
            // CLI jobs (`axish -c "cmd &"`) behave like `nohup`: no owning session.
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
        if let Some(code) = run_in_daemon(&req) {
            return code;
        }
    }

    // Direct in-process fallback (used if --no-daemon or pipe unavailable)
    let cfg = RuntimeConfig::load_with_env(&RuntimeConfig::default_path());
    let filtered_env = cfg.to_env_policy().apply(&env_map, None);
    let timeout_ms = env_timeout_ms.unwrap_or(cfg.default_timeout_ms);
    let effective_shell = ShellKind::parse(&cfg.default_shell).unwrap_or(ShellKind::Auto);
    let mut out = shell::eval_posix_command(
        cmd_line,
        Path::new(&cwd),
        filtered_env,
        Duration::from_millis(timeout_ms),
        None,
        None,
        &cfg,
        effective_shell,
    );
    emit_raw_buffers(
        out.exit_code,
        &mut out.stdout,
        &mut out.stderr,
        out.timed_out,
        raw_output,
        &cfg.to_axi_policy(),
    )
}

fn execute_pwsh_fallback(cmd_line: &str, raw_output: bool) -> ExitCode {
    let cfg = RuntimeConfig::load_with_env(&RuntimeConfig::default_path());
    let cwd = current_cwd_string();
    if let Err(msg) = cfg.check_allowed_directory(Path::new(&cwd)) {
        eprint!("{msg}");
        return ExitCode::from(shell::BLOCKED_EXIT_CODE as u8);
    }
    if let Some(matched) = cfg.find_blocked_in_raw_command_line(cmd_line) {
        eprint!("{}", format_blocked_command_error(&matched));
        return ExitCode::from(shell::BLOCKED_EXIT_CODE as u8);
    }

    let filtered_env = cfg.to_env_policy().apply(&current_env_map(), None);
    let Some((program, _)) = shell::resolve_powershell_program(Some(&filtered_env)) else {
        eprintln!("[AXI: pwsh_spawn_error] neither pwsh nor powershell found on PATH");
        return ExitCode::from(1);
    };
    let timeout_ms = cfg.default_timeout_ms;
    let args = vec![
        "-NoProfile".to_string(),
        "-NonInteractive".to_string(),
        "-Command".to_string(),
        shell::pwsh_script(cmd_line),
    ];
    match run_command(
        program,
        &args,
        Some(Path::new(&cwd)),
        Some(&filtered_env),
        None,
        Duration::from_millis(timeout_ms),
    ) {
        Ok(mut r) => emit_raw_buffers(
            r.exit_code,
            &mut r.stdout,
            &mut r.stderr,
            r.timed_out,
            raw_output,
            &cfg.to_axi_policy(),
        ),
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
    match try_run_builtin("rg", args, Path::new(&cwd), &env_empty, None) {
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
            Ok(mut r) => {
                let _ = r.stdout.copy_to(&mut std::io::stdout());
                let _ = r.stderr.copy_to(&mut std::io::stderr());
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

    if let Some(code) = run_in_daemon(&req) {
        return code;
    }

    let cfg = RuntimeConfig::load_with_env(&RuntimeConfig::default_path());
    let filtered_env = cfg.to_env_policy().apply(&env_map, None);
    match run_command(
        "python",
        args,
        Some(Path::new(&cwd)),
        Some(&filtered_env),
        None,
        Duration::from_millis(timeout_ms),
    ) {
        Ok(mut r) => {
            let _ = r.stdout.copy_to(&mut std::io::stdout());
            let _ = r.stderr.copy_to(&mut std::io::stderr());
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

fn format_cli_buffer(buf: &mut SpillBuffer, policy: &AxiPolicy) -> AxiFormatted {
    match buf
        .reader()
        .and_then(|mut reader| format_axi_output_reader(&mut reader, policy, CallerInterface::Cli))
    {
        Ok(f) => f,
        Err(err) => {
            let preview = buf.to_vec_capped(policy.max_bytes);
            let raw_bytes = usize::try_from(buf.len()).unwrap_or(usize::MAX);
            format_spill_error_fallback(&preview, raw_bytes, &err, policy)
        }
    }
}

fn emit_raw_buffers(
    exit_code: i32,
    stdout: &mut SpillBuffer,
    stderr: &mut SpillBuffer,
    timed_out: bool,
    raw_output: bool,
    policy: &AxiPolicy,
) -> ExitCode {
    if !stdout.is_empty() {
        if raw_output {
            let _ = stdout.copy_to(&mut std::io::stdout());
        } else {
            let f = format_cli_buffer(stdout, policy);
            print!("{}", f.text);
        }
    }
    if !stderr.is_empty() {
        if raw_output {
            let _ = stderr.copy_to(&mut std::io::stderr());
        } else {
            let f = format_cli_buffer(stderr, policy);
            eprint!("{}", f.text);
        }
    }
    if timed_out {
        eprintln!("[AXI: timeout — process tree terminated]");
    }
    ExitCode::from((exit_code.clamp(0, 255)) as u8)
}

fn handle_log_cmd(cmd: LogCmd) -> ExitCode {
    let policy = AxiPolicy::default();
    match log::read_log_filtered(
        &policy.log_dir,
        &cmd.run_id,
        cmd.start,
        cmd.end,
        cmd.pattern.as_deref(),
        cmd.ignore_case,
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
            eprintln!("[AXI: log_not_found] {}: {e}", cmd.run_id);
            ExitCode::from(1)
        }
    }
}

fn handle_job_cmd(cmd: JobCmd) -> ExitCode {
    let req = match cmd {
        JobCmd::List => DaemonRequest::JobList,
        JobCmd::Output {
            id,
            since_line,
            tail,
            wait_for,
            wait_ms,
            pattern,
            ignore_case,
        } => DaemonRequest::JobOutput {
            id,
            since_line,
            tail,
            wait_for,
            wait_ms,
            wait_for_prompt: None,
            pattern,
            ignore_case,
            request_key: None,
            output_budget: None,
        },
        JobCmd::Input {
            id,
            text,
            eof,
            wait_for,
            wait_ms,
        } => {
            let input = match text {
                Some(t) => Some(t),
                None => {
                    use std::io::{IsTerminal, Read};
                    if !std::io::stdin().is_terminal() {
                        let mut buf = String::new();
                        if let Err(e) = std::io::stdin().read_to_string(&mut buf) {
                            eprintln!("[AXI: job_error] read stdin: {e}");
                            return ExitCode::from(1);
                        }
                        if buf.is_empty() {
                            None
                        } else {
                            Some(buf)
                        }
                    } else {
                        None
                    }
                }
            };
            if input.as_deref().unwrap_or("").is_empty() && !eof {
                eprintln!(
                    "[AXI: usage] missing [text] or --eof for 'job input' (or pipe input via stdin)"
                );
                return ExitCode::from(2);
            }
            DaemonRequest::JobInput {
                id,
                input,
                eof,
                wait_for,
                wait_ms,
                wait_for_prompt: None,
                output_budget: None,
            }
        }
        JobCmd::Resize { id, cols, rows } => DaemonRequest::JobResize { id, cols, rows },
        JobCmd::Kill { id } => DaemonRequest::JobKill { id },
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
        "calls={} rg_fast={} py_warm={} builtins={} external={} fallbacks={} errors={} truncations={} bytes_saved={} est_ms_saved={}",
        stats.total_calls,
        stats.fast_rg_calls,
        stats.fast_python_calls,
        stats.fast_builtin_calls,
        stats.external_calls,
        stats.fallback_calls,
        stats.error_calls,
        stats.truncations,
        stats.bytes_saved(),
        stats.estimated_ms_saved
    );
    ExitCode::SUCCESS
}

fn stop_daemon_if_running(force: bool) -> Result<bool, String> {
    let pipe = pipe_name();
    match shutdown_pipe_daemon_with_force(&pipe, force) {
        ShutdownOutcome::Stopped => {
            std::thread::sleep(Duration::from_millis(40));
            Ok(true)
        }
        ShutdownOutcome::NotRunning => Ok(false),
        ShutdownOutcome::Refused(reason) => Err(reason),
        ShutdownOutcome::StillRunning => {
            Err("commands are still running; axishd exits when they finish".to_string())
        }
    }
}

fn handle_daemon_cmd(cmd: DaemonCmd) -> ExitCode {
    match cmd {
        DaemonCmd::Status => match try_connect_pipe_once(&pipe_name(), 50) {
            Ok(mut conn) => {
                if let Ok(resp) = send_rpc_on_conn(&mut conn, BUILD_ID, &DaemonRequest::Diagnostics)
                {
                    if resp.exit_code == 0 {
                        if let Ok(diag) = serde_json::from_str::<DaemonDiagnostics>(&resp.stdout) {
                            println!("axishd running (pong, build {})", diag.build_id);
                            println!("config: {}", diag.config_path);
                            if let Some(err) = &diag.config_error {
                                print!(
                                    "{}",
                                    format_config_load_error(Path::new(&diag.config_path), err)
                                );
                            }
                            if let Some(err) = &diag.pypool.error {
                                println!("pypool: {} ({err})", diag.pypool.status);
                            } else {
                                println!(
                                    "pypool: {} ({} warm workers)",
                                    diag.pypool.status, diag.pypool.warm_workers
                                );
                            }
                            println!("jobs: {} active", diag.active_jobs);
                            let shells: Vec<String> = diag
                                .shells
                                .iter()
                                .map(|(name, path)| {
                                    format!("{name}={}", path.as_deref().unwrap_or("missing"))
                                })
                                .collect();
                            println!("shells: {}", shells.join(" "));
                            return ExitCode::SUCCESS;
                        }
                    }
                }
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
        DaemonCmd::Start => match send_or_autostart(&DaemonRequest::Ping) {
            Ok(resp) => {
                println!("axishd running ({})", resp.stdout);
                ExitCode::SUCCESS
            }
            Err(e) => {
                eprintln!("axishd start failed: {e}");
                ExitCode::from(1)
            }
        },
        DaemonCmd::Stop { force } => match stop_daemon_if_running(force) {
            Ok(true) => {
                println!("axishd stopped");
                // All in-daemon promoted jobs have either exited or been terminated by --force
                // before axishd closed, so any remaining live jobs are detached job-host jobs.
                let live = axish_daemon::jobs::JobRegistry::new().live_count();
                if live > 0 {
                    println!(
                        "{live} detached background job(s) still running (they outlive the daemon): axish job list | axish job kill all"
                    );
                }
                ExitCode::SUCCESS
            }
            Ok(false) => {
                println!("axishd not running");
                ExitCode::SUCCESS
            }
            Err(e) => {
                eprintln!("axishd not stopped: {e}");
                ExitCode::from(1)
            }
        },
    }
}

fn handle_config_cmd(cmd: ConfigCmd) -> ExitCode {
    let path = RuntimeConfig::default_path();
    match cmd {
        ConfigCmd::Get { key } => {
            let snapshot = try_connect_pipe_once(&pipe_name(), 50)
                .ok()
                .and_then(|mut conn| {
                    send_rpc_on_conn(&mut conn, BUILD_ID, &DaemonRequest::GetConfig).ok()
                })
                .filter(|resp| resp.exit_code == 0)
                .and_then(|resp| serde_json::from_str::<ConfigSnapshot>(&resp.stdout).ok());
            let (cfg, load_error) = match snapshot {
                Some(s) => (s.config, s.diagnostics.config_error),
                None => (
                    RuntimeConfig::load_with_env(&path),
                    RuntimeConfig::try_load(&path).err(),
                ),
            };
            if let Some(err) = load_error {
                eprint!("{}", format_config_load_error(&path, &err));
            }

            if let Some(k) = key {
                match cfg.get_key(&k) {
                    Ok(val) => {
                        println!("{}", serde_json::to_string_pretty(&val).unwrap_or_default());
                        ExitCode::SUCCESS
                    }
                    Err(err) => {
                        eprintln!("{}", err.format_axi());
                        ExitCode::from(1)
                    }
                }
            } else {
                println!("{}", serde_json::to_string_pretty(&cfg).unwrap_or_default());
                ExitCode::SUCCESS
            }
        }
        ConfigCmd::Set { key, value } => {
            let parsed = match RuntimeConfig::parse_cli_value(&key, &value) {
                Ok(v) => v,
                Err(err) => {
                    eprintln!("{}", err.format_axi());
                    return ExitCode::from(2);
                }
            };
            if let Ok(mut conn) = try_connect_pipe_once(&pipe_name(), 50) {
                let req = DaemonRequest::SetConfig {
                    key: key.clone(),
                    value: parsed.clone(),
                };
                if let Ok(resp) = send_rpc_on_conn(&mut conn, BUILD_ID, &req) {
                    return emit_daemon_response(resp);
                }
            }
            let mut cfg = match RuntimeConfig::try_load(&path) {
                Ok(cfg) => cfg,
                Err(err) => {
                    eprint!("{}", format_config_load_error(&path, &err));
                    return ExitCode::from(1);
                }
            };
            if let Err(err) = cfg.set_key(&key, &parsed, CallerInterface::Cli) {
                eprintln!("{}", err.format_axi());
                return ExitCode::from(1);
            }
            if let Err(err) = cfg.save(&path) {
                eprintln!("[AXI: config_save_error] {}: {err}", path.display());
                return ExitCode::from(1);
            }
            println!("{}", serde_json::to_string_pretty(&cfg).unwrap_or_default());
            ExitCode::SUCCESS
        }
        ConfigCmd::Reset => {
            if let Ok(mut conn) = try_connect_pipe_once(&pipe_name(), 50) {
                if let Ok(resp) = send_rpc_on_conn(&mut conn, BUILD_ID, &DaemonRequest::ResetConfig)
                {
                    return emit_daemon_response(resp);
                }
            }
            let fresh = RuntimeConfig::default();
            if let Err(err) = fresh.save(&path) {
                eprintln!("[AXI: config_save_error] {}: {err}", path.display());
                return ExitCode::from(1);
            }
            println!(
                "{}",
                serde_json::to_string_pretty(&fresh).unwrap_or_default()
            );
            ExitCode::SUCCESS
        }
        ConfigCmd::CheckCommand { command, shell } => {
            let snapshot = try_connect_pipe_once(&pipe_name(), 50)
                .ok()
                .and_then(|mut conn| {
                    send_rpc_on_conn(&mut conn, BUILD_ID, &DaemonRequest::GetConfig).ok()
                })
                .filter(|resp| resp.exit_code == 0)
                .and_then(|resp| serde_json::from_str::<ConfigSnapshot>(&resp.stdout).ok());
            let (cfg, load_error) = match snapshot {
                Some(s) => (s.config, s.diagnostics.config_error),
                None => (
                    RuntimeConfig::load_with_env(&path),
                    RuntimeConfig::try_load(&path).err(),
                ),
            };
            if let Some(err) = load_error {
                eprint!("{}", format_config_load_error(&path, &err));
            }
            let effective_shell = match shell.as_deref() {
                Some(raw) => match ShellKind::parse(raw) {
                    Ok(kind) => kind,
                    Err(err) => {
                        eprintln!("{}", err.format_axi());
                        return ExitCode::from(2);
                    }
                },
                None => ShellKind::parse(&cfg.default_shell).unwrap_or(ShellKind::Auto),
            };
            let output = match cfg.find_blocked_for_shell(&command, effective_shell) {
                Some(matched) => {
                    let message = format_blocked_command_error(&matched);
                    serde_json::json!({
                        "allowed": false,
                        "shell": effective_shell.as_str(),
                        "command": command,
                        "source": matched.source,
                        "matched": matched.matched,
                        "justification": matched.justification,
                        "message": message.trim_end(),
                    })
                }
                None => serde_json::json!({
                    "allowed": true,
                    "shell": effective_shell.as_str(),
                    "command": command,
                }),
            };
            println!(
                "{}",
                serde_json::to_string_pretty(&output).unwrap_or_default()
            );
            ExitCode::SUCCESS
        }
    }
}

#[derive(Debug, Default, Clone, PartialEq, Eq)]
struct StepOutcome {
    messages: Vec<String>,
    errors: Vec<String>,
}

impl StepOutcome {
    fn has_errors(&self) -> bool {
        !self.errors.is_empty()
    }
}

fn emit_step_outcome(
    outcome: StepOutcome,
    error_tag: &str,
    succeeded: &mut usize,
    failed: &mut usize,
) {
    for m in outcome.messages {
        println!("{m}");
        *succeeded += 1;
    }
    for e in outcome.errors {
        eprintln!("[AXI: {error_tag}] {e}");
        *failed += 1;
    }
}

fn handle_install_cmd(cmd: InstallCmd) -> ExitCode {
    let with_shims = cmd.with_shims;
    let dry_run = cmd.dry_run;
    let bin_dir = cmd
        .target_dir
        .unwrap_or_else(|| default_data_dir().join("bin"));
    let dst_exe = bin_dir.join("axish.exe");

    let Ok(src_exe) = env::current_exe() else {
        eprintln!("[AXI: install_error] cannot resolve current_exe");
        return ExitCode::from(1);
    };

    let mut succeeded = 0usize;
    let mut failed = 0usize;

    if dry_run {
        let same_path = matches!(
            (fs::canonicalize(&src_exe), fs::canonicalize(&dst_exe)),
            (Ok(a), Ok(b)) if a == b
        );
        if same_path {
            println!(
                "[dry-run] Binary already installed at {}",
                dst_exe.display()
            );
        } else {
            println!(
                "[dry-run] Would install {} -> {}",
                src_exe.display(),
                dst_exe.display()
            );
        }
        succeeded += 1;
    } else {
        if let Err(e) = stop_daemon_if_running(false) {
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
        succeeded += 1;
    }

    let home = env::var_os("USERPROFILE").map(PathBuf::from);
    let appdata = env::var_os("APPDATA")
        .filter(|v| !v.is_empty())
        .map(PathBuf::from);
    if let Some(ref mcp_target) = cmd.mcp {
        if let Some(ref home) = home {
            let roots = mcp_setup::McpRoots::new(home, appdata.as_deref());
            let outcome = mcp_setup::install_mcp_clients(&roots, &dst_exe, mcp_target, dry_run);
            for m in outcome.messages {
                println!("{m}");
                succeeded += 1;
            }
            for e in outcome.errors {
                eprintln!("[AXI: install_error] {e}");
                failed += 1;
            }
        } else {
            eprintln!(
                "[AXI: install_error] USERPROFILE not set; cannot locate user config directory"
            );
            failed += 1;
        }
    }

    // Older versions registered a hook that now only slows Claude Code down.
    if let Some(settings) = home
        .as_ref()
        .map(|h| h.join(".claude").join("settings.json"))
    {
        if hook::has_claude_hook(&settings) {
            match hook::uninstall_claude_hook_with_dry_run(&settings, dry_run) {
                Ok(m) => {
                    println!("{m}");
                    succeeded += 1;
                }
                Err(e) => eprintln!("[AXI: install_warn] remove retired hook: {e}"),
            }
        }
    }

    if with_shims {
        let shim_dir = default_data_dir().join("shims");
        if dry_run {
            println!(
                "[dry-run] Would install shims (rg.exe, python.exe, python3.exe) in {}",
                shim_dir.display()
            );
            succeeded += 1;
        } else {
            let outcome = install_shims_to(&dst_exe, &shim_dir);
            emit_step_outcome(outcome, "shim_error", &mut succeeded, &mut failed);
        }
    }

    if cmd.mcp.is_none() && !with_shims {
        println!(
            "Optional integrations: 'axish install --mcp' (MCP clients) | 'axish install --shims' (rg/python PATH shims) | '--all'"
        );
    }

    if failed > 0 {
        if succeeded > 0 {
            eprintln!(
                "[AXI: install_error] Completed with partial failures ({succeeded} succeeded, {failed} failed). Review the errors above and re-run."
            );
        }
        return ExitCode::from(1);
    }

    ExitCode::SUCCESS
}

fn handle_uninstall_cmd(cmd: UninstallCmd) -> ExitCode {
    let dry_run = cmd.dry_run;
    let bin_dir = cmd
        .target_dir
        .unwrap_or_else(|| default_data_dir().join("bin"));

    let mut succeeded = 0usize;
    let mut failed = 0usize;

    if cmd.mcp.is_some() || cmd.remove_hooks {
        if let Some(home) = env::var_os("USERPROFILE").map(PathBuf::from) {
            let appdata = env::var_os("APPDATA")
                .filter(|v| !v.is_empty())
                .map(PathBuf::from);
            if let Some(ref mcp_target) = cmd.mcp {
                let roots = mcp_setup::McpRoots::new(&home, appdata.as_deref());
                let outcome = mcp_setup::uninstall_mcp_clients(&roots, mcp_target, dry_run);
                for m in outcome.messages {
                    println!("{m}");
                    succeeded += 1;
                }
                for e in outcome.errors {
                    eprintln!("[AXI: uninstall_error] {e}");
                    failed += 1;
                }
            }

            if cmd.remove_hooks {
                let settings_path = home.join(".claude").join("settings.json");
                match hook::uninstall_claude_hook_with_dry_run(&settings_path, dry_run) {
                    Ok(m) => {
                        println!("{m}");
                        succeeded += 1;
                    }
                    Err(e) => {
                        eprintln!("[AXI: uninstall_error] {e}");
                        failed += 1;
                    }
                }
            }
        } else {
            eprintln!(
                "[AXI: uninstall_error] USERPROFILE not set; cannot locate user config directory"
            );
            failed += 1;
        }
    }

    if cmd.remove_shims {
        let shim_dir = default_data_dir().join("shims");
        let outcome = uninstall_shims_from(&shim_dir, dry_run);
        emit_step_outcome(outcome, "uninstall_error", &mut succeeded, &mut failed);
    }

    if cmd.remove_binary {
        let outcome = uninstall_binary_from(&bin_dir, dry_run);
        emit_step_outcome(outcome, "uninstall_error", &mut succeeded, &mut failed);
    }

    if failed > 0 {
        if succeeded > 0 {
            eprintln!(
                "[AXI: uninstall_error] Completed with partial failures ({succeeded} succeeded, {failed} failed). Review the errors above and re-run."
            );
        }
        return ExitCode::from(1);
    }

    ExitCode::SUCCESS
}

fn uninstall_shims_from(dir: &Path, dry_run: bool) -> StepOutcome {
    let mut outcome = StepOutcome::default();
    let prefix = if dry_run { "[dry-run] " } else { "" };
    if !dir.exists() {
        outcome
            .messages
            .push(format!("{prefix}Shims: none found in {}", dir.display()));
        return outcome;
    }

    let shim_names = ["rg.exe", "python.exe", "python3.exe"];
    let marker_path = dir.join(".axish-shim-dir");
    let mut found_shims = Vec::new();
    for name in shim_names {
        let path = dir.join(name);
        if path.exists() {
            found_shims.push(path);
        }
    }
    let has_marker = marker_path.exists();
    let total_found = found_shims.len() + usize::from(has_marker);

    if total_found == 0 {
        outcome
            .messages
            .push(format!("{prefix}Shims: none found in {}", dir.display()));
        return outcome;
    }

    if dry_run {
        outcome.messages.push(format!(
            "[dry-run] Shims: would remove {total_found} file(s) from {}",
            dir.display()
        ));
        return outcome;
    }

    let mut removed = Vec::new();
    for path in &found_shims {
        match fs::remove_file(path) {
            Ok(()) => removed.push(path.clone()),
            Err(e) => outcome.errors.push(format!(
                "remove {} (file may be locked by an active process): {e}. Close active clients/shells using this shim and retry.",
                path.display()
            )),
        }
    }

    // Only remove the anti-loop marker once all shim executables are gone.
    if has_marker && !outcome.has_errors() {
        match fs::remove_file(&marker_path) {
            Ok(()) => removed.push(marker_path),
            Err(e) => outcome
                .errors
                .push(format!("remove {}: {e}", marker_path.display())),
        }
    }

    if !outcome.has_errors() {
        let _ = fs::remove_dir(dir);
        outcome.messages.push(format!(
            "Shims: removed {} file(s) from {}",
            removed.len(),
            dir.display()
        ));
    } else {
        for path in removed {
            outcome
                .messages
                .push(format!("Shims: removed {}", path.display()));
        }
    }

    outcome
}

fn uninstall_binary_from(bin_dir: &Path, dry_run: bool) -> StepOutcome {
    let mut outcome = StepOutcome::default();
    let dst_exe = bin_dir.join("axish.exe");
    if dry_run {
        if dst_exe.exists() {
            outcome.messages.push(format!(
                "[dry-run] Binary: would stop axishd and remove {}",
                dst_exe.display()
            ));
        } else {
            outcome.messages.push(format!(
                "[dry-run] Binary: not found at {}",
                dst_exe.display()
            ));
        }
        return outcome;
    }

    match stop_daemon_if_running(false) {
        Ok(true) => outcome.messages.push("axishd stopped".to_string()),
        Ok(false) => {}
        Err(e) => eprintln!("[AXI: uninstall_warn] stop daemon: {e}"),
    }

    cleanup_stale_old_binaries(bin_dir);

    if !dst_exe.exists() {
        outcome
            .messages
            .push(format!("Binary: not found at {}", dst_exe.display()));
        return outcome;
    }

    match fs::remove_file(&dst_exe) {
        Ok(()) => {
            let _ = fs::remove_dir(bin_dir);
            outcome
                .messages
                .push(format!("Binary: removed {}", dst_exe.display()));
        }
        Err(e) => {
            outcome.errors.push(format!(
                "Could not remove {} (file may be locked by an active MCP client or this process): {e}. Close active MCP clients and retry or remove it manually.",
                dst_exe.display()
            ));
        }
    }
    outcome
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

fn handle_shim_cmd(cmd: ShimCmd) -> ExitCode {
    let ShimCmd::Install { target_dir } = cmd;
    let dir = target_dir.unwrap_or_else(|| default_data_dir().join("shims"));
    let Ok(exe) = env::current_exe() else {
        eprintln!("[AXI: shim_error] cannot resolve current_exe");
        return ExitCode::from(1);
    };

    let mut succeeded = 0usize;
    let mut failed = 0usize;
    let outcome = install_shims_to(&exe, &dir);
    emit_step_outcome(outcome, "shim_error", &mut succeeded, &mut failed);
    if failed > 0 {
        if succeeded > 0 {
            eprintln!(
                "[AXI: shim_error] Completed with partial failures ({succeeded} succeeded, {failed} failed). Review the errors above and re-run."
            );
        }
        ExitCode::from(1)
    } else {
        ExitCode::SUCCESS
    }
}

fn install_shims_to(exe: &Path, dir: &Path) -> StepOutcome {
    let mut outcome = StepOutcome::default();
    if let Err(e) = fs::create_dir_all(dir) {
        outcome
            .errors
            .push(format!("create {}: {e}", dir.display()));
        return outcome;
    }
    let _ = fs::write(dir.join(".axish-shim-dir"), b"axish-shims\n");

    let mut installed = Vec::new();
    for name in ["rg.exe", "python.exe", "python3.exe"] {
        let dst = dir.join(name);
        let _ = fs::remove_file(&dst);
        if fs::hard_link(exe, &dst).is_ok() {
            installed.push(dst);
            continue;
        }
        match fs::copy(exe, &dst) {
            Ok(_) => installed.push(dst),
            Err(e) => outcome.errors.push(format!("{}: {e}", dst.display())),
        }
    }

    if !outcome.has_errors() {
        outcome
            .messages
            .push(format!("Shims installed in {}", dir.display()));
        outcome.messages.push(format!(
            "Prepend to PATH: $env:PATH = \"{};$env:PATH\"",
            dir.display()
        ));
    } else {
        for dst in &installed {
            outcome
                .messages
                .push(format!("Shims: installed {}", dst.display()));
        }
        if !installed.is_empty() {
            outcome.messages.push(format!(
                "Prepend to PATH: $env:PATH = \"{};$env:PATH\"",
                dir.display()
            ));
        }
    }

    outcome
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

    #[test]
    fn uninstall_shims_continues_past_locked_file_and_reports_both_outcomes() {
        let shim_dir =
            std::env::temp_dir().join(format!("axish-shim-uninstall-test-{}", std::process::id()));
        let _ = fs::remove_dir_all(&shim_dir);
        fs::create_dir_all(&shim_dir).unwrap();

        for name in ["rg.exe", "python.exe", "python3.exe", ".axish-shim-dir"] {
            fs::write(shim_dir.join(name), b"test").unwrap();
        }

        // Hold python.exe with FILE_SHARE_READ (1) only so DELETE fails with sharing violation
        let locked_shim = shim_dir.join("python.exe");
        let lock = fs::OpenOptions::new()
            .read(true)
            .share_mode(1)
            .open(&locked_shim)
            .unwrap();

        let outcome = uninstall_shims_from(&shim_dir, false);
        assert!(outcome.has_errors(), "expected error for locked shim");
        assert_eq!(outcome.errors.len(), 1, "errors: {:?}", outcome.errors);
        assert!(
            outcome.errors[0].contains("python.exe"),
            "error missing locked shim path: {}",
            outcome.errors[0]
        );
        // Unlocked shims were removed and reported
        assert!(!shim_dir.join("rg.exe").exists());
        assert!(!shim_dir.join("python3.exe").exists());
        assert!(locked_shim.exists());
        // Anti-loop marker stays while a shim executable remains
        assert!(shim_dir.join(".axish-shim-dir").exists());
        assert_eq!(
            outcome.messages.len(),
            2,
            "messages: {:?}",
            outcome.messages
        );
        assert!(outcome.messages.iter().any(|m| m.contains("rg.exe")));
        assert!(outcome.messages.iter().any(|m| m.contains("python3.exe")));

        drop(lock);

        // Retry after releasing lock removes remaining shim and marker cleanly
        let retry = uninstall_shims_from(&shim_dir, false);
        assert!(
            !retry.has_errors(),
            "retry after unlock failed: {:?}",
            retry.errors
        );
        assert!(!locked_shim.exists());
        assert!(!shim_dir.join(".axish-shim-dir").exists());

        let _ = fs::remove_dir_all(&shim_dir);
    }

    #[test]
    fn install_shims_continues_past_locked_file_and_reports_both_outcomes() {
        let shim_dir =
            std::env::temp_dir().join(format!("axish-shim-install-test-{}", std::process::id()));
        let _ = fs::remove_dir_all(&shim_dir);
        fs::create_dir_all(&shim_dir).unwrap();

        let src_exe = env::current_exe().unwrap();
        let locked_shim = shim_dir.join("python.exe");
        fs::write(&locked_shim, b"locked").unwrap();

        // Hold python.exe with FILE_SHARE_READ (1) only so remove/copy both fail
        let lock = fs::OpenOptions::new()
            .read(true)
            .share_mode(1)
            .open(&locked_shim)
            .unwrap();

        let outcome = install_shims_to(&src_exe, &shim_dir);
        assert!(outcome.has_errors(), "expected error for locked shim");
        assert_eq!(outcome.errors.len(), 1, "errors: {:?}", outcome.errors);
        assert!(
            outcome.errors[0].contains("python.exe"),
            "error missing locked shim path: {}",
            outcome.errors[0]
        );
        assert!(shim_dir.join("rg.exe").is_file());
        assert!(shim_dir.join("python3.exe").is_file());
        assert!(outcome.messages.iter().any(|m| m.contains("rg.exe")));
        assert!(outcome.messages.iter().any(|m| m.contains("python3.exe")));

        drop(lock);
        let _ = fs::remove_dir_all(&shim_dir);
    }

    #[test]
    fn uninstall_binary_returns_error_when_binary_is_locked() {
        let bin_dir =
            std::env::temp_dir().join(format!("axish-uninst-bin-test-{}", std::process::id()));
        let _ = fs::remove_dir_all(&bin_dir);
        fs::create_dir_all(&bin_dir).unwrap();

        let dst_exe = bin_dir.join("axish.exe");
        fs::write(&dst_exe, b"binary").unwrap();

        // Hold axish.exe with FILE_SHARE_READ (1) only so remove_file fails
        let lock = fs::OpenOptions::new()
            .read(true)
            .share_mode(1)
            .open(&dst_exe)
            .unwrap();

        let outcome = uninstall_binary_from(&bin_dir, false);
        assert!(outcome.has_errors(), "expected error for locked binary");
        assert_eq!(outcome.errors.len(), 1, "errors: {:?}", outcome.errors);
        assert!(
            outcome.errors[0].contains("axish.exe")
                && outcome.errors[0].contains("Close active MCP clients"),
            "error missing path or recovery guidance: {}",
            outcome.errors[0]
        );
        assert!(dst_exe.exists());

        drop(lock);

        let retry = uninstall_binary_from(&bin_dir, false);
        assert!(
            !retry.has_errors(),
            "retry after unlock failed: {:?}",
            retry.errors
        );
        assert!(!dst_exe.exists());
        assert!(retry.messages.iter().any(|m| m.contains("Binary: removed")));

        let _ = fs::remove_dir_all(&bin_dir);
    }

    #[test]
    fn format_cli_buffer_falls_back_with_banner_when_spill_log_write_fails() {
        let blocker =
            std::env::temp_dir().join(format!("axish-cli-spill-blocker-{}", std::process::id()));
        let _ = fs::remove_file(&blocker);
        fs::write(&blocker, b"not-a-dir").unwrap();

        let policy = AxiPolicy {
            max_lines: 2,
            head_lines: 1,
            tail_lines: 1,
            max_bytes: 64,
            log_dir: blocker.clone(),
        };
        let payload = "line1\nline2\nline3\nline4\n".repeat(20);
        let mut buf = SpillBuffer::from_vec(payload.as_bytes().to_vec());
        let formatted = format_cli_buffer(&mut buf, &policy);

        assert!(formatted.truncated);
        assert_eq!(formatted.run_id, None);
        assert_eq!(formatted.raw_bytes, payload.len());
        assert!(formatted.text.contains("line1"), "{}", formatted.text);
        assert!(
            formatted.text.contains("[AXI: spill_format_error"),
            "{}",
            formatted.text
        );
        assert!(
            formatted.emitted_bytes <= policy.max_bytes + 256,
            "emitted_bytes={}",
            formatted.emitted_bytes
        );

        let _ = fs::remove_file(&blocker);
    }
}
