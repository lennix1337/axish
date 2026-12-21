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
    let dry = sb.run(&["install", "--mcp=all", "--hooks", "--shims", "--dry-run"]);
    assert_eq!(dry.status.code(), Some(0));
    assert!(!sb.data.join("axish").join("bin").join("axish.exe").exists());
    assert!(!sb.home.join(".claude.json").exists());
    assert!(!sb.home.join(".gemini").exists());
    assert!(!sb.home.join(".claude").exists());

    // 2. Real install across all four MCP clients + hooks + shims
    let inst = sb.run(&[
        "install",
        "--mcp=claude,codex,gemini,antigravity",
        "--hooks",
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
    assert!(sb.home.join(".claude").join("settings.json").is_file());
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

    // 5. Real uninstall --all removes axish entries, hooks, shims, and binary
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
fn malformed_config_warns_and_blocks_offline_set_without_force() {
    let sb = Sandbox::new("cfgcorrupt");
    let cfg_dir = sb.data.join("axish");
    std::fs::create_dir_all(&cfg_dir).unwrap();
    let cfg_path = cfg_dir.join("config.json");
    let broken = "{ invalid json";
    std::fs::write(&cfg_path, broken).unwrap();

    // 1. config get warns on stderr while emitting default JSON on stdout
    let get_out = sb.run(&["config", "get"]);
    assert_eq!(get_out.status.code(), Some(0));
    let get_stderr = String::from_utf8_lossy(&get_out.stderr);
    assert!(
        get_stderr.contains("[AXI: config_warning]") && get_stderr.contains("parse_error"),
        "stderr: {get_stderr}"
    );
    let get_json: serde_json::Value =
        serde_json::from_slice(&get_out.stdout).expect("valid config json");
    assert_eq!(get_json["max_lines"], 180);

    // 2. --no-daemon warns on stderr while still executing with defaults
    let shell_out = sb.run(&["--no-daemon", "-c", "echo ok"]);
    assert_eq!(shell_out.status.code(), Some(0));
    let shell_stderr = String::from_utf8_lossy(&shell_out.stderr);
    assert!(
        shell_stderr.contains("[AXI: config_warning]"),
        "stderr: {shell_stderr}"
    );

    // 3. Offline config set without --force refuses and leaves config.json untouched
    let set_refused = sb.run(&["config", "set", "max_lines", "300"]);
    assert_ne!(set_refused.status.code(), Some(0));
    let set_stderr = String::from_utf8_lossy(&set_refused.stderr);
    assert!(
        set_stderr.contains("[AXI: config_load_error]") && set_stderr.contains("--force"),
        "stderr: {set_stderr}"
    );
    assert_eq!(std::fs::read_to_string(&cfg_path).unwrap(), broken);

    // 4. Offline config set with --force overwrites with updated defaults
    let set_forced = sb.run(&["config", "set", "--force", "max_lines", "300"]);
    assert_eq!(
        set_forced.status.code(),
        Some(0),
        "stderr: {}",
        String::from_utf8_lossy(&set_forced.stderr)
    );
    let after: serde_json::Value =
        serde_json::from_str(&std::fs::read_to_string(&cfg_path).unwrap()).unwrap();
    assert_eq!(after["max_lines"], 300);
}

#[test]
fn config_add_and_remove_update_safety_lists_incrementally() {
    let sb = Sandbox::new("cfglist");

    // Remove only 'reg' from default blocked_commands (preserves other 8 entries)
    let rm_out = sb.run(&["config", "remove", "blocked_commands", "reg"]);
    assert_eq!(
        rm_out.status.code(),
        Some(0),
        "stderr: {}",
        String::from_utf8_lossy(&rm_out.stderr)
    );
    let after_rm: serde_json::Value = serde_json::from_slice(&rm_out.stdout).unwrap();
    let blocked = after_rm["blocked_commands"].as_array().unwrap();
    assert_eq!(blocked.len(), 8);
    assert!(!blocked.iter().any(|v| v == "reg"));
    assert!(blocked.iter().any(|v| v == "diskpart"));

    // Add two allowed_directories entries incrementally without erasing the first
    let add1 = sb.run(&["config", "add", "allowed_directories", r"C:\existing"]);
    assert_eq!(add1.status.code(), Some(0));
    let add2 = sb.run(&["config", "add", "allowed_directories", r"C:\work"]);
    assert_eq!(add2.status.code(), Some(0));
    let after_add: serde_json::Value = serde_json::from_slice(&add2.stdout).unwrap();
    assert_eq!(
        after_add["allowed_directories"],
        serde_json::json!([r"C:\existing", r"C:\work"])
    );
}
