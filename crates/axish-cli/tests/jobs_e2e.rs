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
