"""Help, exit codes, strict flags, configuration, installation and shell passthrough of the CLI."""
import json
import os
import unittest

from .harness import Sandbox

SUBCOMMANDS = ["job", "log", "stats", "bench", "install", "uninstall", "shim", "hook", "daemon", "config", "doctor"]


def read(path):
    with open(path, encoding="utf-8", newline="") as f:
        return f.read()


def write(path, content):
    os.makedirs(os.path.dirname(path), exist_ok=True)
    with open(path, "w", encoding="utf-8", newline="") as f:
        f.write(content)


class Cli(unittest.TestCase):
    maxDiff = None

    def sandbox(self, tag):
        return self.enterContext(Sandbox(tag))

    def test_top_level_help_exits_zero_and_lists_all_public_commands(self):
        sb = self.sandbox("tophelp")
        for flag in ("-h", "--help", "help"):
            code, out, err = sb.run([flag])
            self.assertEqual((code, err), (0, ""), flag)
            for token in ["-c", "/c", "-Command", "--raw", "--no-daemon", "--version", "-V", "--mcp", *SUBCOMMANDS]:
                self.assertIn(token, out)

    def test_every_subcommand_help_exits_zero_on_stdout_without_side_effects(self):
        sb = self.sandbox("subhelp")
        for sub in SUBCOMMANDS:
            for args in ([sub, "--help"], [sub, "-h"], ["help", sub]):
                code, out, err = sb.run(args)
                self.assertEqual((code, err), (0, ""), args)
                self.assertIn(f"axish {sub}", out)
        self.assertEqual(sb.run(["daemon", "status"])[0], 1, "help started a daemon")
        self.assertFalse(os.path.exists(os.path.join(sb.data, "axish", "logs")))

    def test_invalid_flags_and_arguments_exit_two_with_axi_usage(self):
        sb = self.sandbox("invalid")
        for args in ([], ["bench", "notanumber"], ["bench", "0"], ["log", "abc", "--lines", "bad"],
                     ["log", "abc", "--lines", "10..5"], ["stats", "--unknown"], ["--unknown", "-c", "echo hi"],
                     ["help", "unknown"]):
            code, _, err = sb.run(args)
            self.assertEqual(code, 2, args)
            self.assertIn("[AXI: usage]", err, args)
        self.assertEqual(sb.run(["daemon", "status"])[0], 1, "a refused bench started a daemon")

    def test_shell_invocation_forwards_help_flags_to_inner_command(self):
        sb = self.sandbox("shellpass")
        for flag in ("-c", "-Command"):
            code, out, _ = sb.run(["--no-daemon", flag, "echo --help"])
            self.assertEqual((code, out.strip()), (0, "--help"), flag)

    def test_config_cli_persists_and_blocklist_rejects_before_spawn(self):
        sb = self.sandbox("cfg")
        code, out, _ = sb.run(["config", "get"])
        self.assertEqual(code, 0)
        values = json.loads(out)
        self.assertEqual((values["max_lines"], values["allow_mcp_security_edits"]), (180, False))

        for args in (["--no-daemon", "-c", "diskpart /?"],
                     ["-Command", "reg /?"]):
            code, _, err = sb.run(args)
            self.assertNotEqual(code, 0, args)
            self.assertIn("[AXI: blocked_command]", err, args)

        self.assertEqual(sb.run(["config", "set", "max_lines", "300"])[0], 0)
        self.assertEqual(sb.run(["config", "get", "max_lines"])[1].strip(), "300")
        self.assertEqual(sb.run(["config", "reset"])[0], 0)
        self.assertEqual(sb.run(["config", "get", "max_lines"])[1].strip(), "180")

        # A file that cannot be loaded is reported and never overwritten.
        path = os.path.join(sb.data, "axish", "config.json")
        broken = '{"max_lines": 250,}'
        write(path, broken)
        _, out, get_err = sb.run(["config", "get", "max_lines"])
        self.assertEqual(out.strip(), "180")
        code, _, set_err = sb.run(["config", "set", "max_lines", "300"])
        self.assertEqual(code, 1)
        for err in (get_err, set_err):
            self.assertIn("[AXI: config_load_error]", err)
        self.assertEqual(read(path), broken)

    def test_config_file_fixed_under_a_running_daemon_reloads_and_clears_error(self):
        sb = self.sandbox("cfgfix")
        path = os.path.join(sb.data, "axish", "config.json")
        write(path, r'{"allowed_directories": ["C:\\work"],}')
        self.assertEqual(sb.run(["daemon", "start"])[0], 0)
        self.assertIn("[AXI: config_load_error]", sb.run(["daemon", "status"])[1])

        write(path, r'{"allowed_directories": ["C:\\work"], "head_lines": 40}')
        code, out, err = sb.run(["config", "get"])
        self.assertEqual((code, err), (0, ""))
        values = json.loads(out)
        self.assertEqual((values["allowed_directories"], values["head_lines"]), ([r"C:\work"], 40))

        code, out, err = sb.run(["daemon", "status"])
        self.assertEqual((code, err), (0, ""))
        self.assertNotIn("[AXI: config_load_error]", out)

        code, out, err = sb.run(["config", "set", "max_lines", "300"])
        self.assertEqual((code, err), (0, ""), out)
        saved = json.loads(read(path))
        self.assertEqual((saved["max_lines"], saved["head_lines"], saved["allowed_directories"]),
                         (300, 40, [r"C:\work"]))

        # Repairing config.json and going straight to config set reloads before applying the edit.
        sb2 = self.sandbox("cfgfixset")
        path2 = os.path.join(sb2.data, "axish", "config.json")
        write(path2, r'{"allowed_directories": ["C:\\work"],}')
        self.assertEqual(sb2.run(["daemon", "start"])[0], 0)
        write(path2, r'{"allowed_directories": ["C:\\work"], "head_lines": 40}')

        code, out, err = sb2.run(["config", "set", "max_lines", "300"])
        self.assertEqual((code, err), (0, ""), out)
        saved2 = json.loads(read(path2))
        self.assertEqual((saved2["max_lines"], saved2["head_lines"], saved2["allowed_directories"]),
                         (300, 40, [r"C:\work"]))

    def test_config_set_does_not_persist_daemon_env_overrides(self):
        sb = self.sandbox("cfgenv")
        path = os.path.join(sb.data, "axish", "config.json")
        code, out, err = sb.run(["daemon", "start"], env={"AXISH_TIMEOUT_MS": "5000", "AXISH_IDLE_SECS": "60"})
        self.assertEqual(code, 0, out + err)

        code, out, err = sb.run(["config", "get"])
        self.assertEqual((code, err), (0, ""))
        live = json.loads(out)
        self.assertEqual((live["default_timeout_ms"], live["idle_secs"]), (5000, 60))

        code, out, err = sb.run(["config", "set", "max_lines", "300"])
        self.assertEqual((code, err), (0, ""), out)
        saved = json.loads(read(path))
        self.assertEqual((saved["max_lines"], saved["default_timeout_ms"], saved["idle_secs"]), (300, 120000, 1800))

        live = json.loads(sb.run(["config", "get"])[1])
        self.assertEqual((live["max_lines"], live["default_timeout_ms"], live["idle_secs"]), (300, 5000, 60))

        # Explicitly setting an overridden key clears its startup env override.
        code, out, err = sb.run(["config", "set", "default_timeout_ms", "9000"])
        self.assertEqual((code, err), (0, ""), out)
        saved = json.loads(read(path))
        live = json.loads(sb.run(["config", "get"])[1])
        self.assertEqual((saved["default_timeout_ms"], saved["idle_secs"]), (9000, 1800))
        self.assertEqual((live["default_timeout_ms"], live["idle_secs"]), (9000, 60))

    def test_install_mcp_dry_run_and_full_lifecycle_with_uninstall_all(self):
        sb = self.sandbox("mcplife")
        codex = os.path.join(sb.home, ".codex", "config.toml")
        write(codex, '# User codex comment\n[mcp_servers.other]\ncommand = "other"\nargs = []\n')
        installed = os.path.join(sb.data, "axish", "bin", "axish.exe")
        shim = os.path.join(sb.data, "axish", "shims", "rg.exe")

        self.assertEqual(sb.run(["install", "--mcp=all", "--shims", "--dry-run"])[0], 0)
        self.assertFalse(os.path.exists(installed))
        for name in (".claude.json", ".gemini", ".claude"):
            self.assertFalse(os.path.exists(os.path.join(sb.home, name)), name)

        settings = os.path.join(sb.home, ".claude", "settings.json")
        write(settings, '{"model":"x","hooks":{"PreToolUse":[{"matcher":"Bash","hooks":[{"type":"command",'
                        '"command":"\\"C:/axish/bin/axish.exe\\" hook claude"}]}]}}')
        code, out, err = sb.run(["install", "--mcp=claude,codex,gemini,antigravity", "--shims"])
        self.assertEqual(code, 0, out + err)
        for path in (installed, shim, os.path.join(sb.home, ".claude.json"),
                     os.path.join(sb.home, ".gemini", "settings.json"),
                     os.path.join(sb.home, ".gemini", "config", "mcp_config.json")):
            self.assertTrue(os.path.isfile(path), path)
        self.assertEqual(json.loads(read(settings)), {"model": "x"}, "the hook of older versions stays")
        after = read(codex)
        for part in ("# User codex comment", "[mcp_servers.other]", "[mcp_servers.axish]"):
            self.assertIn(part, after)

        code, out, _ = sb.run(["install", "--mcp=all"])
        self.assertEqual(code, 0)
        self.assertIn("already up to date", out)

        self.assertEqual(sb.run(["uninstall", "--all", "--dry-run"])[0], 0)
        self.assertTrue(os.path.isfile(installed))
        self.assertIn("[mcp_servers.axish]", read(codex))

        code, out, err = sb.run(["uninstall", "--all"])
        self.assertEqual(code, 0, out + err)
        self.assertFalse(os.path.exists(installed))
        self.assertFalse(os.path.exists(shim))
        final = read(codex)
        self.assertIn("# User codex comment", final)
        self.assertIn("[mcp_servers.other]", final)
        self.assertNotIn("axish", final)

    def test_invalid_mcp_config_causes_nonzero_exit_and_leaves_file_untouched(self):
        sb = self.sandbox("mcpcorrupt")
        path = os.path.join(sb.home, ".claude.json")
        write(path, "{ invalid json")
        code, _, err = sb.run(["install", "--mcp=claude", "--dry-run"])
        self.assertNotEqual(code, 0)
        self.assertIn(".claude.json", err)
        self.assertEqual(read(path), "{ invalid json")

    def test_command_falls_back_to_windows_powershell_when_pwsh_is_absent(self):
        sb = self.sandbox("psfallback")
        folder = os.path.join(os.environ["SystemRoot"], r"System32\WindowsPowerShell\v1.0")
        self.assertTrue(os.path.isfile(os.path.join(folder, "powershell.exe")))
        self.assertFalse(os.path.exists(os.path.join(folder, "pwsh.exe")))
        code, out, err = sb.run(["-Command", "$x = 'ps_fallback_ok'; Write-Output $x"], env={"PATH": folder})
        self.assertEqual((code, out.strip()), (0, "ps_fallback_ok"), err)
        self.assertEqual(sb.run(["daemon", "status"])[0], 0, "-Command did not go through the daemon")

        empty = os.path.join(sb.data, "empty-path")
        os.makedirs(empty)
        for extra in ([], ["--no-daemon"]):
            code, _, err = sb.run([*extra, "-Command", "$x = 'missing'; Write-Output $x"], env={"PATH": empty})
            self.assertEqual(code, 127, extra)
            self.assertIn("[AXI: shell_not_found]", err, extra)

        # bench finds out before it starts a daemon.
        bench = self.sandbox("benchmissing")
        code, _, err = bench.run(["bench", "1"], env={"PATH": empty})
        self.assertEqual(code, 1)
        self.assertIn("[AXI: bench_error]", err)
        self.assertEqual(bench.run(["daemon", "status"])[0], 1)

    def test_command_honors_no_daemon_timeout_and_overrides_default_shell(self):
        limit = {"AXISH_TIMEOUT_MS": "250"}
        local = self.sandbox("pwshlocal")
        code, out, err = local.run(["--no-daemon", "-NoLogo", "-NoProfile", "-NonInteractive", "-Command",
                                    "$v = 2 + 3; Write-Output $v"])
        self.assertEqual((code, out.strip()), (0, "5"), err)
        self.assertEqual(local.run(["daemon", "status"])[0], 1, "--no-daemon started a daemon")
        code, _, err = local.run(["--no-daemon", "-Command", "Start-Sleep -Seconds 5"], env=limit)
        self.assertNotEqual(code, 0)
        self.assertIn("[AXI: timeout", err)

        served = self.sandbox("pwshdaemon")
        self.assertEqual(served.run(["config", "set", "default_shell", "cmd"])[0], 0)
        code, out, err = served.run(["-Command", "$v = 'from_pwsh'; Write-Output $v"])
        self.assertEqual((code, out.strip()), (0, "from_pwsh"), err)
        self.assertEqual(served.run(["daemon", "status"])[0], 0)
        code, _, err = served.run(["-Command", "Start-Sleep -Seconds 5"], env=limit)
        self.assertNotEqual(code, 0)
        self.assertIn("[AXI: timeout", err)

    def test_file_commands_lose_nothing_that_the_real_ones_keep(self):
        sb = self.sandbox("keepfiles")
        write(os.path.join(sb.work, "d", "keep", "k2"), "file")
        os.makedirs(os.path.join(sb.work, "k2"))
        for name in ("a.txt", "b.txt"):
            write(os.path.join(sb.work, name), name)
        # A folder over a file, a file into a folder that is not there, a star that is text, a file over itself.
        for line in ("mv k2 d/keep", "mv a.txt nodir/", "rm \\*.txt", "mv a.txt ./A.TXT/", "cp a.txt a.txt"):
            code, out, err = sb.run(["-c", line], cwd=sb.work)
            self.assertNotEqual(code, 0, (line, out, err))
        self.assertEqual(read(os.path.join(sb.work, "d", "keep", "k2")), "file")
        self.assertEqual(sorted(os.listdir(sb.work)), ["a.txt", "b.txt", "d", "k2"])

    def test_a_wrong_number_in_the_settings_unblocks_nothing(self):
        sb = self.sandbox("badnumber")
        write(os.path.join(sb.data, "axish", "config.json"), '{"max_lines": 1, "blocked_commands": ["danger"]}')
        code, out, err = sb.run(["-c", "danger"])
        self.assertEqual(code, 126, (out, err))

    def test_allowed_directories_blocks_external_shell_fallbacks(self):
        sb = self.sandbox("alloweddir")
        allowed = os.path.join(sb.work, "in")
        sub = os.path.join(allowed, "sub")
        os.makedirs(sub)
        self.assertEqual(sb.run(["config", "set", "allowed_directories", allowed])[0], 0)

        # CLI (daemon and --no-daemon): parse-error bash and PowerShell cmdlets must return BLOCKED (126).
        for command in ("if true; then cd ..; pwd; fi", "Set-Location .."):
            for extra in ([], ["--no-daemon"]):
                code, out, err = sb.run([*extra, "-c", command], cwd=allowed)
                self.assertEqual(code, 126, (extra, command, out, err))
                self.assertIn("[AXI: blocked_directory]", err, (extra, command, out, err))

        # Trailing `&` routed through Core.start_job -> plan_background.
        code, out, err = sb.run(["-c", "echo hi | cat &"], cwd=allowed)
        self.assertEqual(code, 126, (out, err))
        self.assertIn("[AXI: blocked_directory]", err, (out, err))

        # MCP: all four fallback categories (parse-error, cmdlet, background/trailing-&, tty=true) and intermediate cd.
        session = sb.mcp()
        for command, kwargs in [
            ("if true; then cd ..; pwd; fi", {}),
            ("Set-Location ..", {}),
            ("cd ..; pwd", {"background": True, "wait_ms": 4000}),
            ("echo hi | cat", {"background": True, "wait_ms": 4000}),
            ("echo hi | cat &", {}),
            ('cd .. && cd in && python -c "print(1)"', {"background": True, "wait_ms": 4000}),
            ("echo a; echo b", {"tty": True}),
            ("echo hi | cat", {"tty": True}),
            ("if true; then cd ..; pwd; fi", {"tty": True}),
            ("Set-Location ..", {"tty": True}),
            ('cd .. && cd in && python -c "print(1)"', {"tty": True}),
        ]:
            reply, is_error = session.call("exec", command=command, cwd=allowed, **kwargs)
            self.assertTrue(is_error, (command, kwargs, reply))
            self.assertIn("[AXI: blocked_directory]", reply, (command, kwargs, reply))
            if not kwargs.get("background"):
                self.assertIn("[AXI: exit 126]", reply, (command, kwargs, reply))

        # Legitimate single-program background and ConPTY launches inside allowed_directories still work.
        bg_reply, bg_err = session.call("exec", command='cd sub && python -c "print(\'bg-ok\')"',
                                        cwd=allowed, background=True, wait_ms=10000)
        self.assertFalse(bg_err, bg_reply)
        self.assertIn("bg-ok", bg_reply)
        tty_reply, tty_err = session.call("exec", command='cd sub && python -c "print(\'tty-ok\')"',
                                          cwd=allowed, tty=True)
        self.assertFalse(tty_err, tty_reply)
        self.assertIn("tty-ok", tty_reply)

    def test_doctor_stopped_daemon_is_read_only_and_exits_zero(self):
        sb = self.sandbox("docstop")
        code, out, err = sb.run(["doctor"], env={"AXISH_SECRET_TOKEN": "super-secret-value-123"})
        self.assertEqual((code, err), (0, ""), out + err)
        for domain in ("binary:", "daemon:", "config:", "shells:", "mcp:", "hooks:", "shims:"):
            self.assertIn(domain, out)
        self.assertIn("axishd stopped", out)
        self.assertIn("axish daemon start", out)
        self.assertNotIn("super-secret-value-123", out)
        # Strictly read-only: must not start axishd or create config/logs/bin files.
        self.assertEqual(sb.run(["daemon", "status"])[0], 1, "doctor started a daemon")
        self.assertFalse(os.path.exists(os.path.join(sb.data, "axish")))

        # JSON output is valid and structured.
        code, jout, jerr = sb.run(["doctor", "--json"], env={"AXISH_SECRET_TOKEN": "super-secret-value-123"})
        self.assertEqual((code, jerr), (0, ""), jout + jerr)
        self.assertNotIn("super-secret-value-123", jout)
        report = json.loads(jout)
        self.assertIn(report["status"], ("pass", "warn"))
        names = [c["name"] for c in report["checks"]]
        self.assertEqual(names, ["binary", "daemon", "config", "shells", "mcp", "hooks", "shims"])
        for check in report["checks"]:
            self.assertIn(check["status"], ("pass", "warn", "fail"))
            self.assertIn("details", check)
            self.assertIn("remediation", check)

    def test_doctor_reports_invalid_config_malformed_mcp_stale_bin_hooks_and_shims(self):
        sb = self.sandbox("docfail")
        cfg_path = os.path.join(sb.data, "axish", "config.json")
        broken_cfg = '{"max_lines": 0}'
        write(cfg_path, broken_cfg)

        # Malformed JSONC for Cursor, stale binary for Claude, valid TOML for Codex, retired hook for Claude.
        cursor_path = os.path.join(sb.home, ".cursor", "mcp.json")
        write(cursor_path, "{ broken jsonc")
        claude_path = os.path.join(sb.home, ".claude.json")
        write(claude_path, json.dumps({
            "mcpServers": {
                "axish": {
                    "type": "stdio",
                    "command": os.path.join(sb.root, "missing", "axish.exe"),
                    "args": ["--mcp"],
                }
            }
        }))
        codex_path = os.path.join(sb.home, ".codex", "config.toml")
        write(codex_path, f'[mcp_servers.axish]\ncommand = {json.dumps(sb.exe)}\nargs = ["--mcp"]\n')
        settings_path = os.path.join(sb.home, ".claude", "settings.json")
        write(settings_path, '{"hooks":{"PreToolUse":[{"matcher":"Bash","hooks":[{"type":"command",'
                             '"command":"\\"C:/axish/bin/axish.exe\\" hook claude"}]}]}}')
        shim_dir = os.path.join(sb.data, "axish", "shims")
        write(os.path.join(shim_dir, ".axish-shim-dir"), "axish-shims\n")

        code, out, err = sb.run(["doctor"])
        self.assertEqual((code, err), (1, ""), out + err)
        self.assertIn(cfg_path, out)
        self.assertIn("axish config reset", out)
        self.assertIn(cursor_path, out)
        self.assertIn("axish install --mcp=cursor", out)
        self.assertIn(claude_path, out)
        self.assertIn("stale axish binary path", out)
        self.assertIn("axish install --mcp=claude", out)
        self.assertIn("axish hook uninstall", out)
        self.assertIn("axish shim install", out)
        # Never modifies files on disk.
        self.assertEqual(read(cfg_path), broken_cfg)
        self.assertEqual(read(cursor_path), "{ broken jsonc")

        code, jout, jerr = sb.run(["doctor", "--json"])
        self.assertEqual((code, jerr), (1, ""), jout + jerr)
        report = json.loads(jout)
        self.assertEqual(report["status"], "fail")
        by_name = {c["name"]: c for c in report["checks"]}
        self.assertEqual(by_name["config"]["status"], "fail")
        self.assertEqual(by_name["config"]["path"], cfg_path)
        self.assertEqual(by_name["mcp"]["status"], "fail")
        self.assertEqual(by_name["hooks"]["status"], "warn")
        self.assertEqual(by_name["hooks"]["remediation"], "axish hook uninstall")
        self.assertEqual(by_name["shims"]["status"], "warn")
        self.assertEqual(by_name["shims"]["remediation"], "axish shim install")

    def test_doctor_reports_running_daemon_diagnostics(self):
        sb = self.sandbox("docrun")
        self.assertEqual(sb.run(["daemon", "start"])[0], 0)
        code, jout, jerr = sb.run(["doctor", "--json"])
        self.assertEqual((code, jerr), (0, ""), jout + jerr)
        report = json.loads(jout)
        by_name = {c["name"]: c for c in report["checks"]}
        self.assertEqual(by_name["daemon"]["status"], "pass")
        self.assertIn("axishd running", by_name["daemon"]["details"])
        self.assertIn("pypool=", by_name["daemon"]["details"])
        self.assertIn("active_jobs=", by_name["daemon"]["details"])
        self.assertEqual(by_name["shells"]["status"], "pass")
        self.assertIn("(daemon)", by_name["shells"]["details"])
