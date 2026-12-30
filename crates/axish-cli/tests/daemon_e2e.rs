//! End-to-end tests that a command sent to the daemon runs exactly once, whatever happens to that
//! daemon: an upgrade, `axish daemon stop`, or a crash.

use std::io::{BufRead, BufReader, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStdin, ChildStdout, Command, Output, Stdio};
use std::thread;
use std::time::{Duration, Instant};

use serde_json::{json, Value};

const BUILD_ID: &str = env!("AXISH_BUILD_ID");
const AXISH: &str = env!("CARGO_BIN_EXE_axish");

/// Records each execution in `runs.txt`, then keeps running for about 5 s.
const SLOW: &str = "echo run >> runs.txt && ping -n 6 127.0.0.1 && echo finished";

struct Sandbox {
    user: String,
    data: PathBuf,
}

impl Sandbox {
    fn new(tag: &str) -> Self {
        let user = format!("axishd{tag}{}", std::process::id());
        let data = std::env::temp_dir().join(&user);
        let _ = std::fs::remove_dir_all(&data);
        std::fs::create_dir_all(&data).unwrap();
        Self { user, data }
    }

    fn command(&self, exe: &Path, args: &[&str]) -> Command {
        let mut cmd = Command::new(exe);
        cmd.args(args)
            .env("USERNAME", &self.user)
            .env("LOCALAPPDATA", &self.data)
            .current_dir(&self.data)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        cmd
    }

    fn run(&self, exe: &Path, args: &[&str]) -> Output {
        self.command(exe, args).output().expect("axish ran")
    }

    fn previous_exe(&self) -> PathBuf {
        self.data.join("previous.exe")
    }

    /// Copies the binary with another build id, which is what an older release looks like.
    fn install_previous_build(&self) -> PathBuf {
        let exe = self.previous_exe();
        copy_with_build_id(b"old", &exe);
        exe
    }

    fn next_exe(&self) -> PathBuf {
        self.data.join("next.exe")
    }

    fn installed_exe(&self) -> PathBuf {
        self.data.join("axish").join("bin").join("axish.exe")
    }

    /// Runs the real `axish install` of `exe` into the sandbox.
    fn install(&self, exe: &Path) {
        let out = self
            .command(exe, &["install"])
            .env("USERPROFILE", &self.data)
            .env("APPDATA", &self.data)
            .output()
            .expect("axish ran");
        assert!(out.status.success(), "{out:?}");
    }

    fn stop_daemon(&self, exe: &Path) {
        let out = self.run(exe, &["daemon", "stop"]);
        assert!(out.status.success(), "{out:?}");
    }

    /// Starts a daemon that the test can kill.
    fn start_daemon(&self) -> Child {
        let daemon = self
            .command(Path::new(AXISH), &["--daemon"])
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .unwrap();
        wait_until("daemon ready", || {
            self.run(Path::new(AXISH), &["daemon", "status"])
                .status
                .success()
        });
        daemon
    }

    fn start_slow(&self, exe: &Path) -> Child {
        let slow = self.command(exe, &["-c", SLOW]).spawn().unwrap();
        self.wait_for_slow_start();
        slow
    }

    fn wait_for_slow_start(&self) {
        wait_until("slow command started", || self.runs() > 0);
    }

    fn runs(&self) -> usize {
        std::fs::read_to_string(self.data.join("runs.txt")).map_or(0, |s| s.lines().count())
    }

    fn assert_finished_once(&self, slow: Child) {
        let out = slow.wait_with_output().unwrap();
        assert_eq!(self.runs(), 1, "the command ran more than once: {out:?}");
        assert_eq!(out.status.code(), Some(0), "{out:?}");
        assert!(text(&out.stdout).contains("finished"), "{out:?}");
    }
}

impl Drop for Sandbox {
    fn drop(&mut self) {
        for exe in [PathBuf::from(AXISH), self.previous_exe(), self.next_exe()] {
            if exe.exists() {
                let _ = self.run(&exe, &["daemon", "stop"]);
            }
        }
        let _ = std::fs::remove_dir_all(&self.data);
    }
}

fn copy_with_build_id(tag: &[u8; 3], exe: &Path) {
    let mut bytes = std::fs::read(AXISH).unwrap();
    let id = BUILD_ID.as_bytes();
    let hits: Vec<usize> = bytes
        .windows(id.len())
        .enumerate()
        .filter(|(_, window)| *window == id)
        .map(|(at, _)| at)
        .collect();
    assert!(!hits.is_empty(), "build id not found in {AXISH}");
    for at in hits {
        bytes[at..at + 3].copy_from_slice(tag);
    }
    std::fs::write(exe, bytes).unwrap();
}

/// An `axish --mcp` session that stays open for the whole test.
struct McpSession {
    child: Child,
    stdin: ChildStdin,
    stdout: BufReader<ChildStdout>,
}

impl McpSession {
    fn open(sb: &Sandbox, exe: &Path) -> Self {
        let mut child = sb
            .command(exe, &["--mcp"])
            .stdin(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .unwrap();
        let stdin = child.stdin.take().unwrap();
        let stdout = BufReader::new(child.stdout.take().unwrap());
        Self {
            child,
            stdin,
            stdout,
        }
    }

    fn exec(&mut self, command: &str) -> Value {
        let call = json!({
            "jsonrpc": "2.0", "id": 1, "method": "tools/call",
            "params": { "name": "exec", "arguments": { "command": command } }
        });
        writeln!(self.stdin, "{call}").unwrap();
        let mut line = String::new();
        self.stdout.read_line(&mut line).unwrap();
        serde_json::from_str::<Value>(&line).unwrap()["result"].clone()
    }

    fn assert_runs(&mut self, when: &str) {
        let result = self.exec("echo alive");
        assert_eq!(result["isError"], false, "{when}: {result}");
    }
}

impl Drop for McpSession {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

fn text(bytes: &[u8]) -> String {
    String::from_utf8_lossy(bytes).into_owned()
}

fn wait_until(what: &str, mut ready: impl FnMut() -> bool) {
    let deadline = Instant::now() + Duration::from_secs(15);
    while !ready() {
        assert!(Instant::now() < deadline, "timed out: {what}");
        thread::sleep(Duration::from_millis(20));
    }
}

#[test]
fn upgrade_lets_running_commands_finish_and_serves_new_ones_from_the_new_build() {
    let sb = Sandbox::new("upgrade");
    let previous = sb.install_previous_build();
    let mut slow = sb.start_slow(&previous);
    let status = sb.run(&previous, &["daemon", "status"]);
    let previous_id = format!("old{}", &BUILD_ID[3..]);
    assert!(text(&status.stdout).contains(&previous_id), "{status:?}");

    let new = sb.run(Path::new(AXISH), &["-c", "echo new"]);
    assert_eq!(text(&new.stdout).trim(), "new", "{new:?}");
    assert!(
        slow.try_wait().unwrap().is_none(),
        "the new command waited for the old one"
    );
    let status = sb.run(Path::new(AXISH), &["daemon", "status"]);
    assert!(text(&status.stdout).contains(BUILD_ID), "{status:?}");

    sb.assert_finished_once(slow);
}

#[test]
fn daemon_stop_waits_for_the_running_command() {
    let sb = Sandbox::new("stop");
    let slow = sb.start_slow(Path::new(AXISH));
    let stop = sb.run(Path::new(AXISH), &["daemon", "stop"]);
    sb.assert_finished_once(slow);

    assert_eq!(stop.status.code(), Some(1), "{stop:?}");
    assert!(
        text(&stop.stderr).contains("commands are still running"),
        "{stop:?}"
    );
    wait_until("daemon exits after its last command", || {
        let status = sb.run(Path::new(AXISH), &["daemon", "status"]);
        text(&status.stdout).contains("axishd stopped")
    });
}

#[test]
fn cli_command_cut_by_a_dead_daemon_is_reported_and_not_repeated() {
    let sb = Sandbox::new("cut");
    let mut daemon = sb.start_daemon();
    let slow = sb.start_slow(Path::new(AXISH));
    daemon.kill().unwrap();
    daemon.wait().unwrap();

    let out = slow.wait_with_output().unwrap();
    assert_eq!(sb.runs(), 1, "the command ran more than once: {out:?}");
    assert_eq!(out.status.code(), Some(1), "{out:?}");
    assert!(
        text(&out.stderr).contains("was not run again"),
        "{}",
        text(&out.stderr)
    );
}

#[test]
fn mcp_command_cut_by_a_dead_daemon_is_reported_and_not_repeated() {
    let sb = Sandbox::new("mcpcut");
    let mut daemon = sb.start_daemon();
    let mut mcp = sb
        .command(Path::new(AXISH), &["--mcp"])
        .stdin(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    let mut stdin = mcp.stdin.take().unwrap();
    let mut stdout = BufReader::new(mcp.stdout.take().unwrap());
    let mut send = |command: &str| {
        let call = json!({
            "jsonrpc": "2.0", "id": 1, "method": "tools/call",
            "params": { "name": "exec", "arguments": { "command": command } }
        });
        writeln!(stdin, "{call}").unwrap();
    };
    let mut receive = || -> Value {
        let mut line = String::new();
        stdout.read_line(&mut line).unwrap();
        serde_json::from_str(&line).unwrap()
    };

    // The first call leaves an idle pipe connection, which the second one reuses.
    send("echo warm");
    assert_eq!(receive()["result"]["isError"], false);
    send(SLOW);
    sb.wait_for_slow_start();
    daemon.kill().unwrap();
    daemon.wait().unwrap();

    let result = receive()["result"].clone();
    let _ = mcp.kill();
    let _ = mcp.wait();
    assert_eq!(sb.runs(), 1, "the command ran more than once: {result}");
    assert_eq!(result["isError"], true, "{result}");
    assert!(
        result["content"][0]["text"]
            .as_str()
            .unwrap()
            .contains("was not run again"),
        "{result}"
    );
}

#[test]
fn mcp_session_keeps_working_after_two_upgrades() {
    let sb = Sandbox::new("keeps");
    let previous = sb.install_previous_build();
    let next = sb.next_exe();
    copy_with_build_id(b"new", &next);
    sb.install(&previous);

    let mut session = McpSession::open(&sb, &sb.installed_exe());
    session.assert_runs("before the upgrade");

    for (upgrade, build) in [("first", Path::new(AXISH)), ("second", next.as_path())] {
        sb.install(build);
        sb.stop_daemon(&previous);
        session.assert_runs(upgrade);
        let status = sb.run(&previous, &["daemon", "status"]);
        let previous_id = format!("old{}", &BUILD_ID[3..]);
        assert!(text(&status.stdout).contains(&previous_id), "{status:?}");
    }

    // Once nothing runs the old binaries, the next install removes them.
    drop(session);
    for exe in [&previous, &PathBuf::from(AXISH), &next] {
        sb.stop_daemon(exe);
    }
    let bin = sb.installed_exe().parent().unwrap().to_path_buf();
    wait_until("old binaries are removed", || {
        sb.install(&next);
        std::fs::read_dir(&bin).unwrap().count() == 1
    });
}

#[test]
fn mcp_session_asks_for_a_restart_when_its_binary_is_gone() {
    let sb = Sandbox::new("gone");
    let previous = sb.install_previous_build();
    // Windows deletes a running image only while the file keeps another name.
    let other_name = sb.data.join("keep.exe");
    std::fs::hard_link(&previous, &other_name).unwrap();

    let mut session = McpSession::open(&sb, &previous);
    session.assert_runs("before the binary is gone");
    std::fs::remove_file(&previous).unwrap();
    sb.stop_daemon(&other_name);

    let result = session.exec("echo alive");
    assert_eq!(result["isError"], true, "{result}");
    let message = result["content"][0]["text"].as_str().unwrap();
    assert!(message.contains("restart this session"), "{result}");
    assert!(message.contains("cannot start"), "{result}");
    let status = sb.run(&other_name, &["daemon", "status"]);
    assert!(
        text(&status.stdout).contains("axishd stopped"),
        "{status:?}"
    );
}
