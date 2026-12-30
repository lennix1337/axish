//! End-to-end tests of background jobs through the real `axish.exe --mcp` binary.
//!
//! Each test isolates its daemon pipe (`USERNAME`) and data directory (`LOCALAPPDATA`) so it
//! never touches the developer's own daemon, logs, or jobs.

use std::io::{BufRead, BufReader, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStdin, ChildStdout, Command, Stdio};
use std::sync::atomic::{AtomicU32, Ordering};
use std::thread;
use std::time::{Duration, Instant};

use serde_json::{json, Value};

const AXISH: &str = env!("CARGO_BIN_EXE_axish");

struct Sandbox {
    user: String,
    data: PathBuf,
}

impl Sandbox {
    fn new(tag: &str) -> Self {
        static SEQ: AtomicU32 = AtomicU32::new(0);
        let n = SEQ.fetch_add(1, Ordering::Relaxed);
        let user = format!("axishe2e{tag}{}x{n}", std::process::id());
        let data = std::env::temp_dir().join(&user);
        let _ = std::fs::remove_dir_all(&data);
        std::fs::create_dir_all(&data).unwrap();
        Self { user, data }
    }

    fn command(&self, args: &[&str]) -> Command {
        let mut cmd = Command::new(AXISH);
        cmd.args(args)
            .env("USERNAME", &self.user)
            .env("LOCALAPPDATA", &self.data);
        cmd
    }

    fn cli(&self, args: &[&str]) -> String {
        let out = self.command(args).output().expect("axish cli ran");
        String::from_utf8_lossy(&out.stdout).into_owned()
    }

    fn mcp(&self) -> Mcp {
        self.mcp_with_env(&[])
    }

    fn mcp_with_env(&self, extra_env: &[(&str, &str)]) -> Mcp {
        let mut cmd = self.command(&["--mcp"]);
        cmd.envs(extra_env.iter().copied());
        let mut child = cmd
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .expect("axish --mcp started");
        let stdin = child.stdin.take().unwrap();
        let stdout = BufReader::new(child.stdout.take().unwrap());
        Mcp {
            child,
            stdin,
            stdout,
            next_id: 1,
        }
    }
}

impl Drop for Sandbox {
    fn drop(&mut self) {
        let _ = self.cli(&["job", "kill", "all"]);
        let _ = self.cli(&["daemon", "stop"]);
        let _ = std::fs::remove_dir_all(&self.data);
    }
}

struct Mcp {
    child: Child,
    stdin: ChildStdin,
    stdout: BufReader<ChildStdout>,
    next_id: u64,
}

impl Mcp {
    fn call(&mut self, tool: &str, args: Value) -> (String, bool) {
        let id = self.next_id;
        self.next_id += 1;
        let req = json!({
            "jsonrpc": "2.0", "id": id, "method": "tools/call",
            "params": { "name": tool, "arguments": args }
        });
        writeln!(self.stdin, "{req}").unwrap();
        self.stdin.flush().unwrap();
        loop {
            let mut line = String::new();
            assert!(self.stdout.read_line(&mut line).unwrap() > 0, "mcp closed");
            let v: Value = serde_json::from_str(&line).expect("stdout carries only JSON-RPC");
            if v["id"] == id {
                let result = &v["result"];
                return (
                    result["content"][0]["text"]
                        .as_str()
                        .unwrap_or_default()
                        .to_string(),
                    result["isError"].as_bool().unwrap_or(false),
                );
            }
        }
    }
}

impl Drop for Mcp {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

fn header_pid(text: &str) -> u32 {
    text.split("· pid ")
        .nth(1)
        .and_then(|s| s.split_whitespace().next())
        .and_then(|s| s.parse().ok())
        .unwrap_or_else(|| panic!("no pid in: {text}"))
}

fn is_live_job_header(text: &str, id: &str) -> bool {
    text.contains(&format!("[AXI: job {id} · running"))
        || text.contains(&format!("[AXI: job {id} · waiting_for_input"))
}

fn process_alive(pid: u32) -> bool {
    let out = Command::new("tasklist")
        .args(["/FI", &format!("PID eq {pid}"), "/NH"])
        .output()
        .unwrap();
    String::from_utf8_lossy(&out.stdout).contains(&pid.to_string())
}

fn wait_until(limit: Duration, mut cond: impl FnMut() -> bool) -> bool {
    let deadline = Instant::now() + limit;
    while Instant::now() < deadline {
        if cond() {
            return true;
        }
        thread::sleep(Duration::from_millis(100));
    }
    cond()
}

fn ready_server_command() -> String {
    let py = "import time; print('booting', flush=True); time.sleep(0.3); print('READY on 4000', flush=True); time.sleep(120)";
    format!("python -u -c \"{py}\"")
}

#[test]
fn background_job_waits_for_ready_pattern_then_kill_stops_tree() {
    let sb = Sandbox::new("ready");
    let mut mcp = sb.mcp();
    let t0 = Instant::now();
    let (started, is_err) = mcp.call(
        "exec",
        json!({"command": ready_server_command(), "background": true, "wait_for": "READY on \\d+"}),
    );
    assert!(!is_err, "{started}");
    assert!(t0.elapsed() < Duration::from_secs(20), "{started}");
    assert!(started.contains("[AXI: job j1 · running"), "{started}");
    assert!(
        started.contains("[AXI: ready — matched: READY on 4000]"),
        "{started}"
    );

    let (out, _) = mcp.call(
        "job",
        json!({"action": "output", "id": "j1", "since_line": 1}),
    );
    // Line 1 ("booting") is before since_line; line 0 of the text is the header.
    assert!(out.lines().skip(1).any(|l| l == "READY on 4000"), "{out}");
    assert!(!out.lines().skip(1).any(|l| l == "booting"), "{out}");

    let pid = header_pid(&started);
    assert!(process_alive(pid));
    let (killed, _) = mcp.call("job", json!({"action": "kill", "id": "j1"}));
    assert!(killed.contains("· killed ·"), "{killed}");
    assert!(
        wait_until(Duration::from_secs(3), || !process_alive(pid)),
        "job process {pid} survived kill"
    );

    let (_, is_err) = mcp.call("job", json!({"action": "output", "id": "j9"}));
    assert!(is_err);
}

#[test]
fn background_job_survives_daemon_restart() {
    let sb = Sandbox::new("restart");
    let mut mcp = sb.mcp();
    let (started, _) = mcp.call(
        "exec",
        json!({"command": ready_server_command(), "background": true, "wait_for": "READY"}),
    );
    assert!(started.contains("· running ·"), "{started}");
    let pid = header_pid(&started);

    // Stopping the daemon (as an `axish` upgrade does) must not stop the job.
    assert!(sb.cli(&["daemon", "stop"]).contains("axishd stopped"));
    thread::sleep(Duration::from_millis(300));
    assert!(process_alive(pid), "job died with the daemon");

    // A new daemon (auto-started by this call) still sees and controls the job.
    let (listed, _) = mcp.call("job", json!({"action": "list"}));
    assert!(listed.contains("j1 · running"), "{listed}");
    let (killed, _) = mcp.call("job", json!({"action": "kill", "id": "j1"}));
    assert!(killed.contains("· killed ·"), "{killed}");
    assert!(wait_until(Duration::from_secs(3), || !process_alive(pid)));
}

#[test]
fn job_that_exits_reports_exit_code_and_trailing_ampersand_starts_job() {
    let sb = Sandbox::new("exit");
    let mut mcp = sb.mcp();
    let (done, _) = mcp.call(
        "exec",
        json!({"command": "python -c \"import sys; print('bye'); sys.exit(7)\"", "background": true, "wait_ms": 10000}),
    );
    assert!(done.contains("· exited 7 ·"), "{done}");
    assert!(done.contains("bye"), "{done}");

    let t0 = Instant::now();
    let (amp, _) = mcp.call("exec", json!({"command": "ping -n 60 127.0.0.1 &"}));
    assert!(t0.elapsed() < Duration::from_secs(10), "{amp}");
    assert!(amp.contains("j2 · running"), "{amp}");

    let listed = sb.cli(&["job", "list"]);
    assert!(
        listed.contains("j1 · exited 7") && listed.contains("j2 · running"),
        "{listed}"
    );
    assert!(sb.cli(&["job", "kill", "all"]).contains("j2 · killed"));
}

#[test]
fn lost_supervisor_is_reported_and_its_tree_is_gone() {
    let sb = Sandbox::new("lost");
    let mut mcp = sb.mcp();
    let (started, _) = mcp.call(
        "exec",
        json!({"command": "ping -n 60 127.0.0.1", "background": true}),
    );
    let pid = header_pid(&started);

    // Kill the supervisor only: its Job Object closes and takes the job tree with it.
    let host = find_job_host_pid(&sb.data).expect("supervisor process found");
    Command::new("taskkill")
        .args(["/F", "/PID", &host.to_string()])
        .output()
        .unwrap();
    assert!(wait_until(Duration::from_secs(3), || !process_alive(pid)));
    let (listed, _) = mcp.call("job", json!({"action": "list"}));
    assert!(listed.contains("j1 · lost"), "{listed}");
}

/// Finds the `axish --job-host` process for this sandbox through its command line.
fn find_job_host_pid(data: &Path) -> Option<u32> {
    let script = format!(
        "Get-CimInstance Win32_Process -Filter \"Name='axish.exe'\" | Where-Object {{ $_.CommandLine -like '*--job-host*{}*' }} | Select-Object -First 1 -ExpandProperty ProcessId",
        data.file_name()?.to_string_lossy()
    );
    let out = Command::new("pwsh")
        .args(["-NoProfile", "-Command", &script])
        .output()
        .ok()?;
    String::from_utf8_lossy(&out.stdout).trim().parse().ok()
}

fn files_under(dir: &Path) -> Vec<PathBuf> {
    let mut out = Vec::new();
    for entry in std::fs::read_dir(dir).into_iter().flatten().flatten() {
        let path = entry.path();
        if path.is_dir() {
            out.extend(files_under(&path));
        } else {
            out.push(path);
        }
    }
    out
}

#[test]
fn job_environment_reaches_the_job_but_never_touches_disk() {
    let sb = Sandbox::new("env");
    let secret = format!("s3cr3t-{}-{}", std::process::id(), sb.user.len() * 7919);
    let mut mcp = sb.mcp_with_env(&[("AXISH_E2E_SECRET", &secret)]);
    let py = "import os, time; v = os.environ['AXISH_E2E_SECRET']; print('secret_len', len(v), flush=True); time.sleep(60)";
    let (started, _) = mcp.call(
        "exec",
        json!({"command": format!("python -u -c \"{py}\""), "background": true, "wait_for": "secret_len"}),
    );
    assert!(
        started.contains(&format!("secret_len {}", secret.len())),
        "{started}"
    );
    for path in files_under(&sb.data) {
        let bytes = std::fs::read(&path).unwrap_or_default();
        assert!(
            !String::from_utf8_lossy(&bytes).contains(&secret),
            "secret written to {}",
            path.display()
        );
    }
}

#[test]
fn job_ends_with_its_mcp_session_unless_persist() {
    let sb = Sandbox::new("owner");
    let (owned_pid, kept_pid) = {
        let mut mcp = sb.mcp();
        let (owned, _) = mcp.call(
            "exec",
            json!({"command": "ping -n 120 127.0.0.1", "background": true}),
        );
        let (kept, _) = mcp.call(
            "exec",
            json!({"command": "ping -n 120 127.0.0.1", "background": true, "persist": true}),
        );
        assert!(owned.contains("j1 · running") && kept.contains("j2 · running"));
        (header_pid(&owned), header_pid(&kept))
        // Dropping `mcp` kills the `axish --mcp` process: the agent session ends.
    };
    assert!(
        wait_until(Duration::from_secs(3), || !process_alive(owned_pid)),
        "session-owned job survived its session"
    );
    assert!(process_alive(kept_pid), "persist job died with the session");
    let listed = sb.cli(&["job", "list"]);
    assert!(listed.contains("j1 · killed (session ended)"), "{listed}");
    assert!(listed.contains("j2 · running"), "{listed}");
}

#[test]
fn cli_and_mcp_emit_native_job_hints_and_cli_supports_since_line_and_validation() {
    let sb = Sandbox::new("hints");

    // 1. MCP job start emits native MCP tool hints and never bare `job output` or `axish`.
    let mut mcp = sb.mcp();
    let (mcp_started, is_err) = mcp.call(
        "exec",
        json!({"command": ready_server_command(), "background": true, "wait_for": "READY on \\d+"}),
    );
    assert!(!is_err, "{mcp_started}");
    assert!(
        mcp_started.contains("job(action=\"output\", id=\"j1\", since_line=<n>)"),
        "{mcp_started}"
    );
    assert!(
        mcp_started.contains("job(action=\"kill\", id=\"j1\")"),
        "{mcp_started}"
    );
    assert!(!mcp_started.contains("axish "), "{mcp_started}");
    assert!(!mcp_started.contains("job output"), "{mcp_started}");

    // 2. CLI `axish job output j1 --since-line 1` and legacy `since_line=1` both skip line 1.
    for args in [
        &["job", "output", "j1", "--since-line", "1"][..],
        &["job", "output", "j1", "since_line=1"][..],
    ] {
        let out = sb.command(args).output().expect("axish job output ran");
        assert!(out.status.success(), "{args:?} failed: {out:?}");
        let stdout = String::from_utf8_lossy(&out.stdout);
        assert!(
            stdout.lines().skip(1).any(|l| l == "READY on 4000"),
            "{args:?}: {stdout}"
        );
        assert!(
            !stdout.lines().skip(1).any(|l| l == "booting"),
            "{args:?}: {stdout}"
        );
    }

    // 3. CLI job start via trailing `&` emits CLI hints and never `read_log`.
    let cli_started = sb.cli(&["-c", "ping -n 60 127.0.0.1 &"]);
    assert!(
        cli_started.contains("axish job output j2 --since-line <n>"),
        "{cli_started}"
    );
    assert!(cli_started.contains("axish job kill j2"), "{cli_started}");
    assert!(!cli_started.contains("read_log"), "{cli_started}");

    // 4. Malformed CLI `axish job output` arguments exit with code 2 and usage on stderr.
    let bad = sb
        .command(&["job", "output", "j1", "notanumber"])
        .output()
        .expect("axish ran");
    assert_eq!(bad.status.code(), Some(2));
    assert!(
        String::from_utf8_lossy(&bad.stderr).contains("[AXI: usage]"),
        "{}",
        String::from_utf8_lossy(&bad.stderr)
    );
}

#[test]
fn cli_log_pattern_filtering_matches_salient_hint_and_validates_args() {
    let sb = Sandbox::new("logpat");

    // Generate truncated CLI output with >20 error lines in the omitted middle.
    let py = "print('\\n'.join(['head']*70 + [f'Error: boom {i}' if i % 2 == 0 else f'error: fail {i}' for i in range(1, 35)] + ['tail']*110))";
    let cli_out = sb.cli(&["-c", &format!("python -c \"{py}\"")]);
    assert!(cli_out.contains("axish log "), "{cli_out}");
    assert!(cli_out.contains("--pattern <regex>"), "{cli_out}");
    assert!(!cli_out.contains("read_log"), "{cli_out}");

    let run_id = cli_out
        .split("axish log ")
        .nth(1)
        .and_then(|s| s.split_whitespace().next())
        .expect("run_id in CLI banner");

    // Case-sensitive `--pattern` matches only lowercase `error: fail`
    let sens = sb
        .command(&["log", run_id, "--pattern", "^error: fail"])
        .output()
        .expect("axish log ran");
    assert!(sens.status.success());
    let sens_text = String::from_utf8_lossy(&sens.stdout);
    assert!(sens_text.contains("error: fail 1"), "{sens_text}");
    assert!(!sens_text.contains("Error: boom"), "{sens_text}");

    // Case-insensitive `-i` matches both `Error: boom` and `error: fail`
    let insens = sb
        .command(&["log", run_id, "--pattern", "^error:", "-i"])
        .output()
        .expect("axish log -i ran");
    assert!(insens.status.success());
    let insens_text = String::from_utf8_lossy(&insens.stdout);
    assert!(insens_text.contains("Error: boom 2"), "{insens_text}");
    assert!(insens_text.contains("error: fail 1"), "{insens_text}");

    // Invalid `--lines` argument fails fast with exit code 2
    let bad = sb
        .command(&["log", run_id, "--lines", "invalid"])
        .output()
        .expect("axish log invalid ran");
    assert_eq!(bad.status.code(), Some(2));
    assert!(
        String::from_utf8_lossy(&bad.stderr).contains("[AXI: usage]"),
        "{}",
        String::from_utf8_lossy(&bad.stderr)
    );
}

#[test]
fn interactive_python_repl_accepts_multiple_inputs_and_exits_cleanly_on_eof() {
    let sb = Sandbox::new("irepl");
    let mut mcp = sb.mcp();
    let (started, is_err) = mcp.call(
        "exec",
        json!({
            "command": "python -u -i",
            "background": true,
            "interactive": true,
            "wait_ms": 1500
        }),
    );
    assert!(!is_err, "{started}");
    assert!(is_live_job_header(&started, "j1"), "{started}");
    assert!(
        started.contains("job(action=\"input\", id=\"j1\""),
        "{started}"
    );

    let (first, is_err) = mcp.call(
        "job",
        json!({
            "action": "input",
            "id": "j1",
            "input": "print('ans1', 6 * 7)\n",
            "wait_for": "ans1 42",
            "wait_ms": 5000
        }),
    );
    assert!(!is_err, "{first}");
    assert!(first.contains("ans1 42"), "{first}");

    let secret = "secret-stdin-payload-9f8e";
    let (second, is_err) = mcp.call(
        "job",
        json!({
            "action": "input",
            "id": "j1",
            "input": format!("s = '{secret}'; print('ans2', len(s))\n"),
            "wait_for": format!("ans2 {}", secret.len()),
            "wait_ms": 5000
        }),
    );
    assert!(!is_err, "{second}");
    assert!(
        second.contains(&format!("ans2 {}", secret.len())),
        "{second}"
    );
    assert!(
        !second.contains("ans1 42"),
        "expected incremental output: {second}"
    );

    let (closed, is_err) = mcp.call(
        "job",
        json!({
            "action": "input",
            "id": "j1",
            "eof": true,
            "wait_ms": 5000
        }),
    );
    assert!(!is_err, "{closed}");
    assert!(closed.contains("· exited 0 ·"), "{closed}");

    // Input payloads must never be persisted to disk.
    for path in files_under(&sb.data) {
        let bytes = std::fs::read(&path).unwrap_or_default();
        assert!(
            !String::from_utf8_lossy(&bytes).contains(secret),
            "input payload written to {}",
            path.display()
        );
    }

    // Sending input after exit returns a clear [AXI: job_error].
    let (after_exit, is_err) = mcp.call(
        "job",
        json!({"action": "input", "id": "j1", "input": "1\n"}),
    );
    assert!(is_err, "{after_exit}");
    assert!(after_exit.contains("[AXI: job_error]"), "{after_exit}");
}

#[test]
fn interactive_job_survives_daemon_restart_and_supports_cli_piped_input() {
    let sb = Sandbox::new("irestart");
    let mut mcp = sb.mcp();
    let (started, is_err) = mcp.call(
        "exec",
        json!({
            "command": "python -u -i",
            "background": true,
            "interactive": true,
            "persist": true,
            "wait_ms": 1500
        }),
    );
    assert!(!is_err, "{started}");
    assert!(is_live_job_header(&started, "j1"), "{started}");
    let pid = header_pid(&started);

    // Restarting axishd must not break subsequent job input or kill calls.
    assert!(sb.cli(&["daemon", "stop"]).contains("axishd stopped"));
    thread::sleep(Duration::from_millis(300));
    assert!(process_alive(pid), "interactive job died with the daemon");

    let (after, is_err) = mcp.call(
        "job",
        json!({
            "action": "input",
            "id": "j1",
            "input": "print('after_restart_ok')\n",
            "wait_for": "after_restart_ok",
            "wait_ms": 5000
        }),
    );
    assert!(!is_err, "{after}");
    assert!(after.contains("after_restart_ok"), "{after}");

    // CLI `axish job input <id>` reads from piped stdin when [text] is omitted.
    let mut cli_child = sb
        .command(&[
            "job",
            "input",
            "j1",
            "--wait-for",
            "cli_pipe_ok",
            "--wait-ms",
            "5000",
        ])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("axish job input spawned");
    cli_child
        .stdin
        .take()
        .unwrap()
        .write_all(b"print('cli_pipe_ok')\n")
        .unwrap();
    let cli_out = cli_child.wait_with_output().expect("axish job input ran");
    assert!(
        cli_out.status.success(),
        "stderr={}",
        String::from_utf8_lossy(&cli_out.stderr)
    );
    let cli_stdout = String::from_utf8_lossy(&cli_out.stdout);
    assert!(cli_stdout.contains("cli_pipe_ok"), "{cli_stdout}");

    let (killed, is_err) = mcp.call("job", json!({"action": "kill", "id": "j1"}));
    assert!(!is_err, "{killed}");
    assert!(killed.contains("· killed ·"), "{killed}");
    assert!(wait_until(Duration::from_secs(3), || !process_alive(pid)));
}

#[test]
fn interactive_job_rejects_non_interactive_and_cleans_up_on_session_end() {
    let sb = Sandbox::new("iclean");
    let pid = {
        let mut mcp = sb.mcp();
        let (non_inter, is_err) = mcp.call(
            "exec",
            json!({"command": "ping -n 60 127.0.0.1", "background": true}),
        );
        assert!(!is_err, "{non_inter}");
        let (rejected, is_err) = mcp.call(
            "job",
            json!({"action": "input", "id": "j1", "input": "y\n"}),
        );
        assert!(is_err, "{rejected}");
        assert!(rejected.contains("[AXI: job_error]"), "{rejected}");
        assert!(rejected.contains("interactive=true"), "{rejected}");

        let (inter, is_err) = mcp.call(
            "exec",
            json!({
                "command": "python -u -i",
                "background": true,
                "interactive": true,
                "wait_ms": 1500
            }),
        );
        assert!(!is_err, "{inter}");
        assert!(is_live_job_header(&inter, "j2"), "{inter}");
        header_pid(&inter)
    };
    assert!(
        wait_until(Duration::from_secs(3), || !process_alive(pid)),
        "interactive job survived MCP session end"
    );
    let listed = sb.cli(&["job", "list"]);
    assert!(listed.contains("j2 · killed (session ended)"), "{listed}");
}

#[test]
fn exec_yield_ms_promotes_to_job_streams_output_and_reports_exit_code() {
    let sb = Sandbox::new("yield");
    let mut mcp = sb.mcp();
    let py = "import sys, time; print('part1', flush=True); time.sleep(1.5); print('part2', flush=True); sys.exit(4)";
    let t0 = Instant::now();
    let (handed, is_err) = mcp.call(
        "exec",
        json!({
            "command": format!("python -u -c \"{py}\""),
            "yield_ms": 500
        }),
    );
    assert!(!is_err, "{handed}");
    assert!(t0.elapsed() < Duration::from_secs(5), "{handed}");
    assert!(handed.contains("[AXI: job j1 · running"), "{handed}");
    assert!(handed.contains("part1"), "{handed}");
    assert!(
        handed.contains("job(action=\"output\", id=\"j1\""),
        "{handed}"
    );

    let mut final_out = String::new();
    let finished = wait_until(Duration::from_secs(10), || {
        let (out, err) = mcp.call("job", json!({"action": "output", "id": "j1"}));
        assert!(!err, "{out}");
        final_out = out;
        final_out.contains("· exited 4 ·")
    });
    assert!(finished, "job did not finish with exit 4: {final_out}");
    assert!(final_out.contains("part1"), "{final_out}");
    assert!(final_out.contains("part2"), "{final_out}");
    // The job header echoes the command, so count whole output lines only.
    assert_eq!(
        final_out.lines().filter(|l| *l == "part1").count(),
        1,
        "duplicated line: {final_out}"
    );
}

#[test]
fn exec_yield_ms_runs_the_rest_of_the_command_line_after_promotion() {
    let sb = Sandbox::new("yield-chain");
    let mut mcp = sb.mcp();
    let py = "import time; time.sleep(1.5)";
    let (handed, is_err) = mcp.call(
        "exec",
        json!({
            "command": format!("python -c \"{py}\" && echo after-handoff"),
            "yield_ms": 500
        }),
    );
    assert!(!is_err, "{handed}");
    assert!(handed.contains("[AXI: job j1 · running"), "{handed}");

    let mut final_out = String::new();
    let finished = wait_until(Duration::from_secs(10), || {
        let (out, err) = mcp.call("job", json!({"action": "output", "id": "j1"}));
        assert!(!err, "{out}");
        final_out = out;
        final_out.contains("· exited 0 ·")
    });
    assert!(finished, "job did not finish: {final_out}");
    assert!(
        final_out.lines().any(|l| l == "after-handoff"),
        "rest of the line was dropped: {final_out}"
    );
}

#[test]
fn exec_yield_ms_with_timeout_ms_enforces_hard_ceiling_and_session_cleanup() {
    let sb = Sandbox::new("ceiling");
    {
        let mut mcp = sb.mcp();
        let (handed, is_err) = mcp.call(
            "exec",
            json!({
                "command": "ping -n 15 127.0.0.1",
                "yield_ms": 400,
                "timeout_ms": 1500
            }),
        );
        assert!(!is_err, "{handed}");
        assert!(handed.contains("[AXI: job j1 · running"), "{handed}");
        assert!(handed.contains("timeout ceiling 1500ms"), "{handed}");
        let pid1 = header_pid(&handed);

        let mut timed_out_out = String::new();
        let killed = wait_until(Duration::from_secs(6), || {
            let (out, _) = mcp.call("job", json!({"action": "output", "id": "j1"}));
            timed_out_out = out;
            timed_out_out.contains("killed (timeout after 1500ms)")
        });
        assert!(killed, "promoted job did not hit ceiling: {timed_out_out}");
        assert!(wait_until(Duration::from_secs(3), || !process_alive(pid1)));
    }

    // Ending the MCP session must automatically terminate promoted non-persistent jobs.
    let pid2 = {
        let mut mcp = sb.mcp();
        let (handed, is_err) = mcp.call(
            "exec",
            json!({
                "command": "ping -n 30 127.0.0.1",
                "yield_ms": 400
            }),
        );
        assert!(!is_err, "{handed}");
        assert!(handed.contains("[AXI: job j2 · running"), "{handed}");
        header_pid(&handed)
    };
    assert!(
        wait_until(Duration::from_secs(4), || !process_alive(pid2)),
        "promoted job survived MCP session end"
    );
    let listed = sb.cli(&["job", "list"]);
    assert!(listed.contains("j2 · killed (session ended)"), "{listed}");
}

#[test]
fn exec_on_timeout_detach_with_interactive_allows_job_input_after_handoff() {
    let sb = Sandbox::new("idetach");
    let mut mcp = sb.mcp();
    let py = "import sys; sys.stdout.write('Confirm [y/n]: '); sys.stdout.flush(); ans = sys.stdin.readline().strip(); print('ANSWERED:' + ans, flush=True)";
    let (handed, is_err) = mcp.call(
        "exec",
        json!({
            "command": format!("python -u -c \"{py}\""),
            "timeout_ms": 500,
            "on_timeout": "detach",
            "interactive": true
        }),
    );
    assert!(!is_err, "{handed}");
    assert!(
        handed.contains("[AXI: job j1 · waiting_for_input (prompt: Confirm [y/n]:)"),
        "{handed}"
    );
    assert!(handed.contains("Confirm [y/n]:"), "{handed}");
    assert!(
        handed.contains("job(action=\"input\", id=\"j1\""),
        "{handed}"
    );

    let (reply, is_err) = mcp.call(
        "job",
        json!({
            "action": "input",
            "id": "j1",
            "input": "yes\n",
            "wait_ms": 3000
        }),
    );
    assert!(!is_err, "{reply}");
    assert!(reply.contains("ANSWERED:yes"), "{reply}");

    // `input` answers once the output is quiet, which can be before the process has exited.
    let mut last = reply;
    let exited = wait_until(Duration::from_secs(10), || {
        let (out, err) = mcp.call("job", json!({"action": "output", "id": "j1"}));
        assert!(!err, "{out}");
        last = out;
        last.contains("· exited 0 ·")
    });
    assert!(exited, "{last}");
}

#[test]
fn tty_conpty_python_repl_supports_prompt_input_resize_ctrl_c_and_kill() {
    let sb = Sandbox::new("ttypy");
    let mut mcp = sb.mcp();

    let (started, is_err) = mcp.call(
        "exec",
        json!({
            "command": "python",
            "background": true,
            "interactive": true,
            "tty": true,
            "cols": 100,
            "rows": 32,
            "wait_for": ">>>",
            "wait_ms": 10000
        }),
    );
    assert!(!is_err, "{started}");
    assert!(is_live_job_header(&started, "j1"), "{started}");
    assert!(
        started.contains(">>>"),
        "expected immediate prompt: {started}"
    );
    let pid = header_pid(&started);

    let (check_tty, is_err) = mcp.call(
        "job",
        json!({
            "action": "input",
            "id": "j1",
            "input": "import os, sys; sz = os.get_terminal_size(); print(f'ISATTY={sys.stdout.isatty()} SZ={sz.columns}x{sz.lines}')\n",
            "wait_for": "ISATTY=True SZ=100x32",
            "wait_ms": 5000
        }),
    );
    assert!(!is_err, "{check_tty}");
    assert!(check_tty.contains("ISATTY=True SZ=100x32"), "{check_tty}");

    let (resized, is_err) = mcp.call(
        "job",
        json!({
            "action": "resize",
            "id": "j1",
            "cols": 110,
            "rows": 42
        }),
    );
    assert!(!is_err, "{resized}");
    assert!(resized.contains("resized to 110x42"), "{resized}");

    let (after_resize, is_err) = mcp.call(
        "job",
        json!({
            "action": "input",
            "id": "j1",
            "input": "sz = os.get_terminal_size(); print(f'RESIZED={sz.columns}x{sz.lines}')\n",
            "wait_for": "RESIZED=110x42",
            "wait_ms": 5000
        }),
    );
    assert!(!is_err, "{after_resize}");
    assert!(after_resize.contains("RESIZED=110x42"), "{after_resize}");

    // Start a blocking sleep inside the REPL, then interrupt it with Ctrl+C (\u0003).
    let (_sleeping, is_err) = mcp.call(
        "job",
        json!({
            "action": "input",
            "id": "j1",
            "input": "import time; print('SLEEPING', flush=True); time.sleep(60)\n",
            "wait_for": "SLEEPING",
            "wait_ms": 5000
        }),
    );
    assert!(!is_err);

    let (interrupted, is_err) = mcp.call(
        "job",
        json!({
            "action": "input",
            "id": "j1",
            "input": "\u{0003}",
            "wait_for": "KeyboardInterrupt",
            "wait_ms": 5000
        }),
    );
    assert!(!is_err, "{interrupted}");
    assert!(interrupted.contains("KeyboardInterrupt"), "{interrupted}");
    // The report of a wait that ran out repeats the pattern.
    assert!(!interrupted.contains("not matched"), "{interrupted}");

    // The REPL itself must remain alive after interrupting the foreground statement.
    let (alive, is_err) = mcp.call(
        "job",
        json!({
            "action": "input",
            "id": "j1",
            "input": "print('STILL_ALIVE')\n",
            "wait_for": "STILL_ALIVE",
            "wait_ms": 5000
        }),
    );
    assert!(!is_err, "{alive}");
    assert!(alive.contains("STILL_ALIVE"), "{alive}");
    assert!(!alive.contains("not matched"), "{alive}");

    let (killed, is_err) = mcp.call("job", json!({"action": "kill", "id": "j1"}));
    assert!(!is_err, "{killed}");
    assert!(killed.contains("· killed ·"), "{killed}");
    assert!(
        wait_until(Duration::from_secs(3), || !process_alive(pid)),
        "ConPTY job process {pid} survived kill"
    );
}

#[test]
fn tty_conpty_rejects_resize_on_non_tty_and_cleans_up_on_session_end() {
    let sb = Sandbox::new("ttyclean");
    let pid = {
        let mut mcp = sb.mcp();
        let (non_tty, is_err) = mcp.call(
            "exec",
            json!({
                "command": "python -u -i",
                "background": true,
                "interactive": true,
                "wait_ms": 1500
            }),
        );
        assert!(!is_err, "{non_tty}");

        let (rejected, is_err) = mcp.call(
            "job",
            json!({"action": "resize", "id": "j1", "cols": 100, "rows": 40}),
        );
        assert!(is_err, "{rejected}");
        assert!(rejected.contains("[AXI: job_error]"), "{rejected}");
        assert!(rejected.contains("tty=true"), "{rejected}");

        let (tty_started, is_err) = mcp.call(
            "exec",
            json!({
                "command": "python",
                "background": true,
                "interactive": true,
                "tty": true,
                "wait_for": ">>>",
                "wait_ms": 10000
            }),
        );
        assert!(!is_err, "{tty_started}");
        assert!(is_live_job_header(&tty_started, "j2"), "{tty_started}");
        header_pid(&tty_started)
    };
    assert!(
        wait_until(Duration::from_secs(3), || !process_alive(pid)),
        "ConPTY job survived MCP session end"
    );
    let listed = sb.cli(&["job", "list"]);
    assert!(listed.contains("j2 · killed (session ended)"), "{listed}");
}

#[test]
fn foreground_tty_conpty_completes_inline_with_requested_size() {
    let sb = Sandbox::new("fgtty");
    let mut mcp = sb.mcp();

    let (out, is_err) = mcp.call(
        "exec",
        json!({
            "command": "python -c \"import os, sys; sz = os.get_terminal_size(); print(f'ISATTY={sys.stdout.isatty()} SZ={sz.columns}x{sz.lines}')\"",
            "tty": true,
            "cols": 100,
            "rows": 32,
            "yield_ms": 10000
        }),
    );
    assert!(!is_err, "{out}");
    assert!(out.contains("ISATTY=True SZ=100x32"), "{out}");
    assert!(
        !out.contains("[AXI: job "),
        "fast foreground ConPTY command should complete inline without creating a job: {out}"
    );

    let (listed, is_err) = mcp.call("job", json!({"action": "list"}));
    assert!(!is_err, "{listed}");
    assert!(
        !listed.contains("j1"),
        "expected no background job for fast foreground ConPTY command: {listed}"
    );
}

#[test]
fn foreground_tty_conpty_yield_promotion_supports_input_resize_ctrl_c_and_kill() {
    let sb = Sandbox::new("fgttyyield");
    let mut mcp = sb.mcp();

    let (promoted, is_err) = mcp.call(
        "exec",
        json!({
            "command": "python",
            "tty": true,
            "cols": 100,
            "rows": 32,
            "yield_ms": 800
        }),
    );
    assert!(!is_err, "{promoted}");
    assert!(is_live_job_header(&promoted, "j1"), "{promoted}");
    assert!(promoted.contains("yielded after "), "{promoted}");
    assert!(
        promoted.contains("job(action=\"input\", id=\"j1\""),
        "{promoted}"
    );
    let pid = header_pid(&promoted);

    let (check_tty, is_err) = mcp.call(
        "job",
        json!({
            "action": "input",
            "id": "j1",
            "input": "import os, sys; sz = os.get_terminal_size(); print(f'ISATTY={sys.stdout.isatty()} SZ={sz.columns}x{sz.lines}')\n",
            "wait_for": "ISATTY=True SZ=100x32",
            "wait_ms": 5000
        }),
    );
    assert!(!is_err, "{check_tty}");
    assert!(check_tty.contains("ISATTY=True SZ=100x32"), "{check_tty}");

    let (resized, is_err) = mcp.call(
        "job",
        json!({
            "action": "resize",
            "id": "j1",
            "cols": 110,
            "rows": 42
        }),
    );
    assert!(!is_err, "{resized}");
    assert!(resized.contains("resized to 110x42"), "{resized}");

    let (after_resize, is_err) = mcp.call(
        "job",
        json!({
            "action": "input",
            "id": "j1",
            "input": "sz = os.get_terminal_size(); print(f'RESIZED={sz.columns}x{sz.lines}')\n",
            "wait_for": "RESIZED=110x42",
            "wait_ms": 5000
        }),
    );
    assert!(!is_err, "{after_resize}");
    assert!(after_resize.contains("RESIZED=110x42"), "{after_resize}");

    let (_sleeping, is_err) = mcp.call(
        "job",
        json!({
            "action": "input",
            "id": "j1",
            "input": "import time; print('SLEEPING', flush=True); time.sleep(60)\n",
            "wait_for": "SLEEPING",
            "wait_ms": 5000
        }),
    );
    assert!(!is_err);

    let (interrupted, is_err) = mcp.call(
        "job",
        json!({
            "action": "input",
            "id": "j1",
            "input": "\u{0003}",
            "wait_for": "KeyboardInterrupt",
            "wait_ms": 5000
        }),
    );
    assert!(!is_err, "{interrupted}");
    assert!(interrupted.contains("KeyboardInterrupt"), "{interrupted}");
    // The report of a wait that ran out repeats the pattern.
    assert!(!interrupted.contains("not matched"), "{interrupted}");

    let (killed, is_err) = mcp.call("job", json!({"action": "kill", "id": "j1"}));
    assert!(!is_err, "{killed}");
    assert!(killed.contains("· killed ·"), "{killed}");
    assert!(
        wait_until(Duration::from_secs(3), || !process_alive(pid)),
        "promoted ConPTY job process {pid} survived kill"
    );
}

#[test]
fn foreground_tty_conpty_timeout_kill_cleans_up_without_deadlock_or_job() {
    let sb = Sandbox::new("fgttykill");
    let mut mcp = sb.mcp();

    let (bad, is_err) = mcp.call(
        "exec",
        json!({
            "command": "echo hi",
            "cols": 100
        }),
    );
    assert!(is_err, "{bad}");
    assert!(bad.contains("[AXI: invalid_config]"), "{bad}");

    let t0 = Instant::now();
    let (out, is_err) = mcp.call(
        "exec",
        json!({
            "command": "ping -n 30 127.0.0.1",
            "tty": true,
            "cols": 100,
            "rows": 30,
            "timeout_ms": 500,
            "on_timeout": "kill"
        }),
    );
    assert!(is_err, "{out}");
    assert!(out.contains("[AXI: timeout after"), "{out}");
    assert!(
        t0.elapsed() < Duration::from_secs(5),
        "ConPTY timeout took too long (possible ClosePseudoConsole deadlock): {:?}",
        t0.elapsed()
    );

    let (listed, is_err) = mcp.call("job", json!({"action": "list"}));
    assert!(!is_err, "{listed}");
    assert!(
        !listed.contains("j1"),
        "expected no active job after on_timeout=kill: {listed}"
    );
}
