//! End-to-end CLI tests for help output, exit codes, strict flag validation, and shell passthrough.

use std::path::PathBuf;
use std::process::{Command, Output};
use std::sync::atomic::{AtomicU32, Ordering};

const AXISH: &str = env!("CARGO_BIN_EXE_axish");

struct Sandbox {
    user: String,
    data: PathBuf,
    home: PathBuf,
}

impl Sandbox {
    fn new(tag: &str) -> Self {
        static SEQ: AtomicU32 = AtomicU32::new(0);
        let n = SEQ.fetch_add(1, Ordering::Relaxed);
        let user = format!("axishcli{tag}{}x{n}", std::process::id());
        let data = std::env::temp_dir().join(&user);
        let home = std::env::temp_dir().join(format!("{user}-home"));
        let _ = std::fs::remove_dir_all(&data);
        let _ = std::fs::remove_dir_all(&home);
        std::fs::create_dir_all(&data).unwrap();
        std::fs::create_dir_all(&home).unwrap();
        Self { user, data, home }
    }

    fn run(&self, args: &[&str]) -> Output {
        Command::new(AXISH)
            .args(args)
            .env("USERNAME", &self.user)
            .env("LOCALAPPDATA", &self.data)
            .env("USERPROFILE", &self.home)
            .output()
            .expect("axish binary executed")
    }
}

impl Drop for Sandbox {
    fn drop(&mut self) {
        let _ = self.run(&["daemon", "stop"]);
        let _ = std::fs::remove_dir_all(&self.data);
        let _ = std::fs::remove_dir_all(&self.home);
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
            "uninstall",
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
        "job",
        "log",
        "stats",
        "bench",
        "install",
        "uninstall",
        "shim",
        "hook",
        "daemon",
        "config",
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

    // 3b. Default blocked_rules apply out of the box (including flags after positional args),
    // custom rules persist, dry-run via check-command, and block with rationale.
    let check_default = sb.run(&["config", "check-command", "git push origin main --force"]);
    assert_eq!(check_default.status.code(), Some(0));
    let check_default_json: serde_json::Value =
        serde_json::from_slice(&check_default.stdout).expect("valid default check-command json");
    assert_eq!(check_default_json["allowed"], false);
    assert_eq!(check_default_json["source"], "blocked_rules");
    assert_eq!(check_default_json["matched"], "git push [--force|-f]");

    let rules_arg = r#"[{"pattern":["git","push",["--force","-f"]],"justification":"Use --force-with-lease instead"}]"#;
    let set_rules = sb.run(&["config", "set", "blocked_rules", rules_arg]);
    assert_eq!(set_rules.status.code(), Some(0));

    let check_blocked = sb.run(&["config", "check-command", "git push origin main --force"]);
    assert_eq!(check_blocked.status.code(), Some(0));
    let check_blocked_json: serde_json::Value =
        serde_json::from_slice(&check_blocked.stdout).expect("valid check-command json");
    assert_eq!(check_blocked_json["allowed"], false);
    assert_eq!(check_blocked_json["source"], "blocked_rules");
    assert_eq!(check_blocked_json["matched"], "git push [--force|-f]");
    assert_eq!(
        check_blocked_json["justification"],
        "Use --force-with-lease instead"
    );

    let check_allowed = sb.run(&["config", "check-command", "git push origin main"]);
    assert_eq!(check_allowed.status.code(), Some(0));
    let check_allowed_json: serde_json::Value =
        serde_json::from_slice(&check_allowed.stdout).expect("valid check-command json");
    assert_eq!(check_allowed_json["allowed"], true);

    for args in [
        &["--no-daemon", "-c", "git.exe push origin main -f"][..],
        &["-Command", "git push origin main --force"][..],
    ] {
        let out = sb.run(args);
        assert_ne!(out.status.code(), Some(0), "args={args:?}");
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert!(
            stderr.contains("[AXI: blocked_command]")
                && stderr.contains("git push [--force|-f]")
                && stderr.contains("Use --force-with-lease instead"),
            "args={args:?} stderr={stderr}"
        );
    }

    let reset_rules = sb.run(&["config", "reset"]);
    assert_eq!(reset_rules.status.code(), Some(0));

    // 4. A config.json that cannot be loaded is reported and never overwritten by config set
    let cfg_path = sb.data.join("axish").join("config.json");
    let broken = r#"{"max_lines": 250,}"#;
    std::fs::write(&cfg_path, broken).unwrap();
    let get_bad = sb.run(&["config", "get", "max_lines"]);
    assert_eq!(String::from_utf8_lossy(&get_bad.stdout).trim(), "180");
    let set_bad = sb.run(&["config", "set", "max_lines", "300"]);
    assert_eq!(set_bad.status.code(), Some(1));
    for out in [&get_bad, &set_bad] {
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert!(stderr.contains("[AXI: config_load_error]"), "{stderr}");
    }
    assert_eq!(std::fs::read_to_string(&cfg_path).unwrap(), broken);
}

#[test]
fn config_file_fixed_under_a_running_daemon_is_still_reported_and_kept() {
    let sb = Sandbox::new("cfgfix");
    let cfg_path = sb.data.join("axish").join("config.json");
    std::fs::create_dir_all(cfg_path.parent().unwrap()).unwrap();
    std::fs::write(&cfg_path, r#"{"allowed_directories": ["C:\\work"],}"#).unwrap();
    assert_eq!(sb.run(&["daemon", "start"]).status.code(), Some(0));
    let fixed = r#"{"allowed_directories": ["C:\\work"]}"#;
    std::fs::write(&cfg_path, fixed).unwrap();

    let status = sb.run(&["daemon", "status"]);
    let stdout = String::from_utf8_lossy(&status.stdout);
    assert!(stdout.contains("[AXI: config_load_error]"), "{stdout}");
    let get = sb.run(&["config", "get"]);
    let set = sb.run(&["config", "set", "max_lines", "300"]);
    assert_ne!(set.status.code(), Some(0));
    for out in [&get, &set] {
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert!(stderr.contains("[AXI: config_load_error]"), "{stderr}");
    }
    assert_eq!(std::fs::read_to_string(&cfg_path).unwrap(), fixed);
}

#[test]
fn install_mcp_dry_run_and_full_lifecycle_with_uninstall_all() {
    let sb = Sandbox::new("mcplife");

    // Seed existing Codex TOML with comment & sibling server
    let codex_dir = sb.home.join(".codex");
    std::fs::create_dir_all(&codex_dir).unwrap();
    let codex_path = codex_dir.join("config.toml");
    std::fs::write(
        &codex_path,
        "# User codex comment\n[mcp_servers.other]\ncommand = \"other\"\nargs = []\n",
    )
    .unwrap();

    // 1. Dry-run install must make zero filesystem changes
    let dry = sb.run(&["install", "--mcp=all", "--shims", "--dry-run"]);
    assert_eq!(dry.status.code(), Some(0));
    assert!(!sb.data.join("axish").join("bin").join("axish.exe").exists());
    assert!(!sb.home.join(".claude.json").exists());
    assert!(!sb.home.join(".gemini").exists());
    assert!(!sb.home.join(".claude").exists());

    // 2. Real install across all four MCP clients + shims removes the hook of older versions
    let settings = sb.home.join(".claude").join("settings.json");
    std::fs::create_dir_all(settings.parent().unwrap()).unwrap();
    std::fs::write(
        &settings,
        r#"{"model":"x","hooks":{"PreToolUse":[{"matcher":"Bash","hooks":[{"type":"command","command":"\"C:/axish/bin/axish.exe\" hook claude"}]}]}}"#,
    )
    .unwrap();
    let inst = sb.run(&[
        "install",
        "--mcp=claude,codex,gemini,antigravity",
        "--shims",
    ]);
    assert_eq!(
        inst.status.code(),
        Some(0),
        "install failed: {}",
        String::from_utf8_lossy(&inst.stderr)
    );
    let installed_exe = sb.data.join("axish").join("bin").join("axish.exe");
    assert!(installed_exe.is_file());
    assert!(sb.home.join(".claude.json").is_file());
    assert!(sb.home.join(".gemini").join("settings.json").is_file());
    assert!(sb
        .home
        .join(".gemini")
        .join("config")
        .join("mcp_config.json")
        .is_file());
    let kept: serde_json::Value =
        serde_json::from_slice(&std::fs::read(&settings).unwrap()).unwrap();
    assert_eq!(kept, serde_json::json!({ "model": "x" }));
    assert!(sb.data.join("axish").join("shims").join("rg.exe").is_file());

    let codex_after = std::fs::read_to_string(&codex_path).unwrap();
    assert!(codex_after.contains("# User codex comment"));
    assert!(codex_after.contains("[mcp_servers.other]"));
    assert!(codex_after.contains("[mcp_servers.axish]"));

    // 3. Second install is idempotent
    let inst2 = sb.run(&["install", "--mcp=all"]);
    assert_eq!(inst2.status.code(), Some(0));
    let inst2_stdout = String::from_utf8_lossy(&inst2.stdout);
    assert!(inst2_stdout.contains("already up to date"));

    // 4. Dry-run uninstall makes zero filesystem changes
    let udry = sb.run(&["uninstall", "--all", "--dry-run"]);
    assert_eq!(udry.status.code(), Some(0));
    assert!(installed_exe.is_file());
    assert!(std::fs::read_to_string(&codex_path)
        .unwrap()
        .contains("[mcp_servers.axish]"));

    // 5. Real uninstall --all removes axish entries, shims, and binary
    let uninst = sb.run(&["uninstall", "--all"]);
    assert_eq!(
        uninst.status.code(),
        Some(0),
        "uninstall failed: {}",
        String::from_utf8_lossy(&uninst.stderr)
    );
    assert!(!installed_exe.exists());
    assert!(!sb.data.join("axish").join("shims").join("rg.exe").exists());

    let codex_final = std::fs::read_to_string(&codex_path).unwrap();
    assert!(codex_final.contains("# User codex comment"));
    assert!(codex_final.contains("[mcp_servers.other]"));
    assert!(!codex_final.contains("axish"));
}

#[test]
fn invalid_mcp_config_causes_nonzero_exit_and_leaves_file_untouched() {
    let sb = Sandbox::new("mcpcorrupt");
    let claude_path = sb.home.join(".claude.json");
    let broken = "{ invalid json";
    std::fs::write(&claude_path, broken).unwrap();

    let out = sb.run(&["install", "--mcp=claude", "--dry-run"]);
    assert_ne!(out.status.code(), Some(0));
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(stderr.contains(".claude.json"), "stderr: {stderr}");
    assert_eq!(std::fs::read_to_string(&claude_path).unwrap(), broken);
}

#[test]
fn command_falls_back_to_windows_powershell_when_pwsh_is_absent() {
    let sb = Sandbox::new("psfallback");

    let ps_dir = std::env::var_os("PATH")
        .and_then(|path| {
            std::env::split_paths(&path)
                .find(|dir| dir.join("powershell.exe").is_file() && !dir.join("pwsh.exe").exists())
        })
        .unwrap_or_else(|| {
            let root = std::env::var("SystemRoot").unwrap_or_else(|_| r"C:\Windows".into());
            PathBuf::from(root).join(r"System32\WindowsPowerShell\v1.0")
        });
    assert!(
        ps_dir.join("powershell.exe").is_file(),
        "powershell.exe not found in {}",
        ps_dir.display()
    );
    assert!(
        !ps_dir.join("pwsh.exe").exists(),
        "unexpected pwsh.exe alongside powershell.exe in {}",
        ps_dir.display()
    );

    let out = Command::new(AXISH)
        .args(["-Command", "$x = 'ps_fallback_ok'; Write-Output $x"])
        .env("USERNAME", &sb.user)
        .env("LOCALAPPDATA", &sb.data)
        .env("USERPROFILE", &sb.home)
        .env("PATH", &ps_dir)
        .output()
        .expect("axish binary executed");
    assert_eq!(
        out.status.code(),
        Some(0),
        "stderr={}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert_eq!(
        String::from_utf8_lossy(&out.stdout).trim(),
        "ps_fallback_ok"
    );

    // Non-trivial -Command routes through axishd when --no-daemon is omitted.
    let status_after_cmd = sb.run(&["daemon", "status"]);
    assert_eq!(
        status_after_cmd.status.code(),
        Some(0),
        "expected -Command to start/route through axishd: stdout={} stderr={}",
        String::from_utf8_lossy(&status_after_cmd.stdout),
        String::from_utf8_lossy(&status_after_cmd.stderr)
    );

    // When neither pwsh nor powershell is on PATH, both daemon and --no-daemon -Command runs
    // emit [AXI: shell_not_found] and exit with code 127.
    let empty_dir = sb.data.join("empty-path");
    std::fs::create_dir_all(&empty_dir).unwrap();

    for extra_args in [&[][..], &["--no-daemon"][..]] {
        let mut args = extra_args.to_vec();
        args.extend(["-Command", "$x = 'missing'; Write-Output $x"]);
        let missing_cmd = Command::new(AXISH)
            .args(&args)
            .env("USERNAME", &sb.user)
            .env("LOCALAPPDATA", &sb.data)
            .env("USERPROFILE", &sb.home)
            .env("PATH", &empty_dir)
            .output()
            .expect("axish binary executed");
        assert_eq!(missing_cmd.status.code(), Some(127), "args={args:?}");
        let missing_cmd_stderr = String::from_utf8_lossy(&missing_cmd.stderr);
        assert!(
            missing_cmd_stderr.contains("[AXI: shell_not_found]"),
            "args={args:?} stderr={missing_cmd_stderr}"
        );
    }

    // Verify bench reports [AXI: bench_error] before starting a daemon.
    let bench_sb = Sandbox::new("benchmissing");
    let bench_empty = bench_sb.data.join("empty-path");
    std::fs::create_dir_all(&bench_empty).unwrap();
    let missing_bench = Command::new(AXISH)
        .args(["bench", "1"])
        .env("USERNAME", &bench_sb.user)
        .env("LOCALAPPDATA", &bench_sb.data)
        .env("USERPROFILE", &bench_sb.home)
        .env("PATH", &bench_empty)
        .output()
        .expect("axish binary executed");
    assert_eq!(missing_bench.status.code(), Some(1));
    let missing_bench_stderr = String::from_utf8_lossy(&missing_bench.stderr);
    assert!(
        missing_bench_stderr.contains("[AXI: bench_error]"),
        "stderr={missing_bench_stderr}"
    );
    let status = bench_sb.run(&["daemon", "status"]);
    assert_eq!(status.status.code(), Some(1));
}

#[test]
fn command_honors_no_daemon_timeout_and_overrides_default_shell() {
    // 1. --no-daemon -Command runs locally without starting axishd, and honors AXISH_TIMEOUT_MS.
    let local_sb = Sandbox::new("pwshlocal");
    let local_ok = local_sb.run(&[
        "--no-daemon",
        "-NoLogo",
        "-NoProfile",
        "-NonInteractive",
        "-Command",
        "$v = 2 + 3; Write-Output $v",
    ]);
    assert_eq!(
        local_ok.status.code(),
        Some(0),
        "stderr={}",
        String::from_utf8_lossy(&local_ok.stderr)
    );
    assert_eq!(String::from_utf8_lossy(&local_ok.stdout).trim(), "5");
    assert_eq!(
        local_sb.run(&["daemon", "status"]).status.code(),
        Some(1),
        "--no-daemon -Command must not start axishd"
    );

    let local_timeout = Command::new(AXISH)
        .args(["--no-daemon", "-Command", "Start-Sleep -Seconds 5"])
        .env("USERNAME", &local_sb.user)
        .env("LOCALAPPDATA", &local_sb.data)
        .env("USERPROFILE", &local_sb.home)
        .env("AXISH_TIMEOUT_MS", "250")
        .output()
        .expect("axish binary executed");
    assert_ne!(local_timeout.status.code(), Some(0));
    let local_timeout_stderr = String::from_utf8_lossy(&local_timeout.stderr);
    assert!(
        local_timeout_stderr.contains("[AXI: timeout"),
        "stderr={local_timeout_stderr}"
    );

    // 2. Daemon -Command overrides default_shell=cmd and honors AXISH_TIMEOUT_MS.
    let daemon_sb = Sandbox::new("pwshdaemon");
    assert_eq!(
        daemon_sb
            .run(&["config", "set", "default_shell", "cmd"])
            .status
            .code(),
        Some(0)
    );
    let daemon_ok = daemon_sb.run(&["-Command", "$v = 'from_pwsh'; Write-Output $v"]);
    assert_eq!(
        daemon_ok.status.code(),
        Some(0),
        "stderr={}",
        String::from_utf8_lossy(&daemon_ok.stderr)
    );
    assert_eq!(
        String::from_utf8_lossy(&daemon_ok.stdout).trim(),
        "from_pwsh"
    );
    assert_eq!(daemon_sb.run(&["daemon", "status"]).status.code(), Some(0));

    let daemon_timeout = Command::new(AXISH)
        .args(["-Command", "Start-Sleep -Seconds 5"])
        .env("USERNAME", &daemon_sb.user)
        .env("LOCALAPPDATA", &daemon_sb.data)
        .env("USERPROFILE", &daemon_sb.home)
        .env("AXISH_TIMEOUT_MS", "250")
        .output()
        .expect("axish binary executed");
    assert_ne!(daemon_timeout.status.code(), Some(0));
    let daemon_timeout_stderr = String::from_utf8_lossy(&daemon_timeout.stderr);
    assert!(
        daemon_timeout_stderr.contains("[AXI: timeout"),
        "stderr={daemon_timeout_stderr}"
    );
}
