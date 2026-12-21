//! End-to-end CLI tests for help output, exit codes, strict flag validation, and shell passthrough.

use std::path::PathBuf;
use std::process::{Command, Output};
use std::sync::atomic::{AtomicU32, Ordering};

const AXISH: &str = env!("CARGO_BIN_EXE_axish");

struct Sandbox {
    user: String,
    data: PathBuf,
}

impl Sandbox {
    fn new(tag: &str) -> Self {
        static SEQ: AtomicU32 = AtomicU32::new(0);
        let n = SEQ.fetch_add(1, Ordering::Relaxed);
        let user = format!("axishcli{tag}{}x{n}", std::process::id());
        let data = std::env::temp_dir().join(&user);
        let _ = std::fs::remove_dir_all(&data);
        std::fs::create_dir_all(&data).unwrap();
        Self { user, data }
    }

    fn run(&self, args: &[&str]) -> Output {
        Command::new(AXISH)
            .args(args)
            .env("USERNAME", &self.user)
            .env("LOCALAPPDATA", &self.data)
            .output()
            .expect("axish binary executed")
    }
}

impl Drop for Sandbox {
    fn drop(&mut self) {
        let _ = self.run(&["daemon", "stop"]);
        let _ = std::fs::remove_dir_all(&self.data);
    }
}

#[test]
fn top_level_help_exits_zero_and_lists_all_public_commands() {
    let sb = Sandbox::new("tophelp");
    for args in [&["-h"][..], &["--help"], &["help"]] {
        let out = sb.run(args);
        assert_eq!(out.status.code(), Some(0), "args={args:?}");
        assert!(
            out.stderr.is_empty(),
            "stderr not empty for {args:?}: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        let stdout = String::from_utf8_lossy(&out.stdout);
        for token in [
            "-c",
            "/c",
            "-Command",
            "--raw",
            "--no-daemon",
            "--version",
            "-V",
            "--mcp",
            "job",
            "log",
            "stats",
            "bench",
            "install",
            "shim",
            "hook",
            "daemon",
            "config",
        ] {
            assert!(
                stdout.contains(token),
                "missing '{token}' in help output for {args:?}:\n{stdout}"
            );
        }
    }
}

#[test]
fn every_subcommand_help_exits_zero_on_stdout_without_side_effects() {
    let sb = Sandbox::new("subhelp");
    for sub in [
        "job", "log", "stats", "bench", "install", "shim", "hook", "daemon", "config",
    ] {
        for args in [vec![sub, "--help"], vec![sub, "-h"], vec!["help", sub]] {
            let out = sb.run(&args);
            assert_eq!(out.status.code(), Some(0), "args={args:?}");
            assert!(
                out.stderr.is_empty(),
                "stderr not empty for {args:?}: {}",
                String::from_utf8_lossy(&out.stderr)
            );
            let stdout = String::from_utf8_lossy(&out.stdout);
            assert!(
                stdout.contains(&format!("axish {sub}")),
                "missing subcommand header for {args:?}:\n{stdout}"
            );
        }
    }

    // Verify bench --help and log --help did not start a daemon or create log dirs
    let status = sb.run(&["daemon", "status"]);
    assert_eq!(status.status.code(), Some(1));
    assert!(!sb.data.join("axish").join("logs").exists());
}

#[test]
fn invalid_flags_and_arguments_exit_two_with_axi_usage() {
    let sb = Sandbox::new("invalid");
    let cases: &[&[&str]] = &[
        &[],
        &["bench", "notanumber"],
        &["bench", "0"],
        &["log", "abc", "--lines", "bad"],
        &["log", "abc", "--lines", "10..5"],
        &["stats", "--unknown"],
        &["--unknown", "-c", "echo hi"],
        &["help", "unknown"],
    ];
    for args in cases {
        let out = sb.run(args);
        assert_eq!(out.status.code(), Some(2), "args={args:?}");
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert!(
            stderr.contains("[AXI: usage]"),
            "missing [AXI: usage] for {args:?}: {stderr}"
        );
    }

    // Verify bench notanumber did not start a daemon
    let status = sb.run(&["daemon", "status"]);
    assert_eq!(status.status.code(), Some(1));
}

#[test]
fn shell_invocation_forwards_help_flags_to_inner_command() {
    let sb = Sandbox::new("shellpass");
    let out = sb.run(&["--no-daemon", "-c", "echo --help"]);
    assert_eq!(out.status.code(), Some(0));
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert_eq!(stdout.trim(), "--help");

    let out_pwsh = sb.run(&["--no-daemon", "-Command", "echo --help"]);
    assert_eq!(out_pwsh.status.code(), Some(0));
    let stdout_pwsh = String::from_utf8_lossy(&out_pwsh.stdout);
    assert_eq!(stdout_pwsh.trim(), "--help");
}

#[test]
fn config_cli_persists_and_blocklist_rejects_before_spawn() {
    let sb = Sandbox::new("cfg");

    // 1. Default config get succeeds and includes diskpart in blocked_commands
    let get_out = sb.run(&["config", "get"]);
    assert_eq!(get_out.status.code(), Some(0));
    let get_json: serde_json::Value =
        serde_json::from_slice(&get_out.stdout).expect("valid config json");
    assert_eq!(get_json["max_lines"], 180);
    assert_eq!(get_json["allow_mcp_security_edits"], false);

    // 2. Blocked commands fail before spawn via -c and -Command
    for args in [
        &["--no-daemon", "-c", "diskpart /s script.txt"][..],
        &["-Command", "reg delete HKCU\\Software\\NonExistent"][..],
    ] {
        let out = sb.run(args);
        assert_ne!(out.status.code(), Some(0), "args={args:?}");
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert!(
            stderr.contains("[AXI: blocked_command]"),
            "args={args:?} stderr={stderr}"
        );
    }

    // 3. CLI config set persists atomically and config reset restores defaults
    let set_out = sb.run(&["config", "set", "max_lines", "300"]);
    assert_eq!(set_out.status.code(), Some(0));
    let key_out = sb.run(&["config", "get", "max_lines"]);
    assert_eq!(String::from_utf8_lossy(&key_out.stdout).trim(), "300");

    let reset_out = sb.run(&["config", "reset"]);
    assert_eq!(reset_out.status.code(), Some(0));
    let key_after = sb.run(&["config", "get", "max_lines"]);
    assert_eq!(String::from_utf8_lossy(&key_after.stdout).trim(), "180");
}
