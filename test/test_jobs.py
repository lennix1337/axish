"""Background jobs, interactive jobs and pseudoconsoles through `axish --mcp`."""
import os
import subprocess
import time
import unittest

from .harness import Sandbox, header_pid, process_alive, processes, wait_until

READY_SERVER = ("python -u -c \"import time; print('booting', flush=True); time.sleep(0.3); "
                "print('READY on 4000', flush=True); time.sleep(120)\"")
PING = "ping -n 60 127.0.0.1"
REPL = {"command": "python -u -i", "background": True, "interactive": True, "wait_ms": 1500}
TTY_REPL = {"command": "python", "background": True, "interactive": True, "tty": True, "wait_for": ">>>",
            "wait_ms": 10000}
TTY_SIZE = "sz = os.get_terminal_size(); print(f'{}SZ={{sz.columns}}x{{sz.lines}}')\n"


class Jobs(unittest.TestCase):
    maxDiff = None

    def sandbox(self, tag):
        return self.enterContext(Sandbox(tag))

    def ok(self, session, tool, **arguments):
        reply, is_error = session.call(tool, **arguments)
        self.assertFalse(is_error, reply)
        return reply

    def refused(self, session, tool, **arguments):
        reply, is_error = session.call(tool, **arguments)
        self.assertTrue(is_error, reply)
        return reply

    def type(self, session, keys, wait_for):
        reply = self.ok(session, "job", action="input", id="j1", input=keys, wait_for=wait_for, wait_ms=5000)
        self.assertIn(wait_for, reply)
        # The report of a wait that ran out repeats the pattern.
        self.assertNotIn("not matched", reply)
        return reply

    def assert_live(self, reply, job):
        self.assertRegex(reply, rf"\[AXI: job {job} · (running|waiting_for_input)")

    def assert_gone(self, pid, limit=3):
        self.assertTrue(wait_until(limit, lambda: not process_alive(pid)), f"process {pid} survived")

    def assert_ends(self, session, job, ending):
        last = ""

        def ended():
            nonlocal last
            last = self.ok(session, "job", action="output", id=job)
            return ending in last

        self.assertTrue(wait_until(10, ended), last)
        return last

    def assert_not_on_disk(self, sb, secret):
        for path in sb.files():
            try:
                with open(path, "rb") as f:
                    self.assertNotIn(secret.encode(), f.read(), path)
            except OSError:
                pass  # locked by its owner

    def test_background_job_waits_for_ready_pattern_then_kill_stops_tree(self):
        session = self.sandbox("ready").mcp()
        begin = time.monotonic()
        started = self.ok(session, "exec", command=READY_SERVER, background=True, wait_for=r"READY on \d+")
        self.assertLess(time.monotonic() - begin, 20)
        self.assertIn("[AXI: job j1 · running", started)
        self.assertIn("[AXI: ready — matched: READY on 4000]", started)
        lines = session.call("job", action="output", id="j1", since_line=1)[0].split("\n")[1:]
        self.assertIn("READY on 4000", lines)
        self.assertNotIn("booting", lines)
        pid = header_pid(started)
        self.assertTrue(process_alive(pid))
        self.assertIn("· killed ·", session.call("job", action="kill", id="j1")[0])
        self.assert_gone(pid)
        self.refused(session, "job", action="output", id="j9")

    def test_background_job_survives_daemon_restart(self):
        sb = self.sandbox("restart")
        session = sb.mcp()
        started = self.ok(session, "exec", command=READY_SERVER, background=True, wait_for="READY")
        self.assertIn("· running ·", started)
        pid = header_pid(started)
        # Stopping the daemon, as an upgrade does, must not stop the job.
        self.assertIn("axishd stopped", sb.run(["daemon", "stop"])[1])
        time.sleep(0.3)
        self.assertTrue(process_alive(pid), "the job died with the daemon")
        self.assertIn("j1 · running", session.call("job", action="list")[0])
        self.assertIn("· killed ·", session.call("job", action="kill", id="j1")[0])
        self.assert_gone(pid)

    def test_job_that_exits_reports_exit_code_and_trailing_ampersand_starts_job(self):
        sb = self.sandbox("exit")
        session = sb.mcp()
        done = session.call("exec", command="python -c \"import sys; print('bye'); sys.exit(7)\"",
                            background=True, wait_ms=10000)[0]
        self.assertIn("· exited 7 ·", done)
        self.assertIn("bye", done)
        begin = time.monotonic()
        started = session.call("exec", command=PING + " &")[0]
        self.assertLess(time.monotonic() - begin, 10)
        self.assertIn("j2 · running", started)
        listed = sb.run(["job", "list"])[1]
        self.assertIn("j1 · exited 7", listed)
        self.assertIn("j2 · running", listed)
        self.assertIn("j2 · killed", sb.run(["job", "kill", "all"])[1])

    def test_lost_supervisor_is_reported_and_its_tree_is_gone(self):
        sb = self.sandbox("lost")
        session = sb.mcp()
        pid = header_pid(session.call("exec", command=PING, background=True)[0])
        # Its Job Object closes with the supervisor and takes the tree with it.
        found = processes()
        host = found[pid][0]
        self.assertEqual(found[host][1].lower(), os.path.basename(sb.exe).lower())
        subprocess.run(["taskkill", "/F", "/PID", str(host)], capture_output=True)
        self.assert_gone(pid)
        self.assertIn("j1 · lost", session.call("job", action="list")[0])

    def test_job_environment_reaches_the_job_but_never_touches_disk(self):
        sb = self.sandbox("env")
        secret = f"s3cr3t-{os.getpid()}-{len(sb.user) * 7919}"
        session = sb.mcp(env={"AXISH_E2E_SECRET": secret})
        started = session.call("exec", background=True, wait_for="secret_len", command=(
            "python -u -c \"import os, time; v = os.environ['AXISH_E2E_SECRET']; "
            "print('secret_len', len(v), flush=True); time.sleep(60)\""))[0]
        self.assertIn(f"secret_len {len(secret)}", started)
        self.assert_not_on_disk(sb, secret)

    def test_job_ends_with_its_mcp_session_unless_persist(self):
        sb = self.sandbox("owner")
        session = sb.mcp()
        owned = session.call("exec", command=PING, background=True)[0]
        kept = session.call("exec", command=PING, background=True, persist=True)[0]
        self.assertIn("j1 · running", owned)
        self.assertIn("j2 · running", kept)
        session.close()
        self.assert_gone(header_pid(owned))
        self.assertTrue(process_alive(header_pid(kept)), "the persist job died with the session")
        listed = sb.run(["job", "list"])[1]
        self.assertIn("j1 · killed (session ended)", listed)
        self.assertIn("j2 · running", listed)

    def test_cli_and_mcp_emit_native_job_hints_and_cli_supports_since_line_and_validation(self):
        sb = self.sandbox("hints")
        started = self.ok(sb.mcp(), "exec", command=READY_SERVER, background=True, wait_for=r"READY on \d+")
        self.assertIn('job(action="output", id="j1", since_line=<n>)', started)
        self.assertIn('job(action="kill", id="j1")', started)
        self.assertNotIn("axish ", started)
        self.assertNotIn("job output", started)
        for since in (["--since-line", "1"], ["since_line=1"]):
            code, out, err = sb.run(["job", "output", "j1", *since])
            self.assertEqual(code, 0, err)
            self.assertIn("READY on 4000", out.splitlines()[1:])
            self.assertNotIn("booting", out.splitlines()[1:])
        started = sb.run(["-c", PING + " &"])[1]
        self.assertIn("axish job output j2 --since-line <n>", started)
        self.assertIn("axish job kill j2", started)
        self.assertNotIn("read_log", started)
        code, _, err = sb.run(["job", "output", "j1", "notanumber"])
        self.assertEqual(code, 2)
        self.assertIn("[AXI: usage]", err)

    def test_cli_log_pattern_filtering_matches_salient_hint_and_validates_args(self):
        sb = self.sandbox("logpat")
        # More than 20 error lines in the omitted middle.
        out = sb.run(["-c", "python -c \"print('\\n'.join(['head']*70 + [f'Error: boom {i}' if i % 2 == 0 else "
                            "f'error: fail {i}' for i in range(1, 35)] + ['tail']*110))\""])[1]
        self.assertIn("--pattern <regex>", out)
        self.assertNotIn("read_log", out)
        self.assertIn("axish log ", out)
        run = out.split("axish log ")[1].split()[0]
        code, exact, _ = sb.run(["log", run, "--pattern", "^error: fail"])
        self.assertEqual(code, 0)
        self.assertIn("error: fail 1", exact)
        self.assertNotIn("Error: boom", exact)
        code, both, _ = sb.run(["log", run, "--pattern", "^error:", "-i"])
        self.assertEqual(code, 0)
        self.assertIn("Error: boom 2", both)
        self.assertIn("error: fail 1", both)
        code, _, err = sb.run(["log", run, "--lines", "invalid"])
        self.assertEqual(code, 2)
        self.assertIn("[AXI: usage]", err)

    def test_interactive_python_repl_accepts_multiple_inputs_and_exits_cleanly_on_eof(self):
        sb = self.sandbox("irepl")
        session = sb.mcp()
        started = self.ok(session, "exec", **REPL)
        self.assert_live(started, "j1")
        self.assertIn('job(action="input", id="j1"', started)
        # One string in each print: `python -u` writes the parts one by one, and the prompt on stderr can
        # come between them.
        self.type(session, "print(f'ans1 {6 * 7}')\n", "ans1 42")
        secret = "secret-stdin-payload-9f8e"
        second = self.type(session, f"s = '{secret}'; print(f'ans2 {{len(s)}}')\n", f"ans2 {len(secret)}")
        self.assertNotIn("ans1 42", second, "expected only the new output")
        self.assertIn("· exited 0 ·", self.ok(session, "job", action="input", id="j1", eof=True, wait_ms=5000))
        self.assert_not_on_disk(sb, secret)
        self.assertIn("[AXI: job_error]", self.refused(session, "job", action="input", id="j1", input="1\n"))

    def test_interactive_job_survives_daemon_restart_and_supports_cli_piped_input(self):
        sb = self.sandbox("irestart")
        session = sb.mcp()
        started = self.ok(session, "exec", **REPL, persist=True)
        self.assert_live(started, "j1")
        pid = header_pid(started)
        self.assertIn("axishd stopped", sb.run(["daemon", "stop"])[1])
        time.sleep(0.3)
        self.assertTrue(process_alive(pid), "the interactive job died with the daemon")
        self.type(session, "print('after_restart_ok')\n", "after_restart_ok")
        code, out, err = sb.run(["job", "input", "j1", "--wait-for", "cli_pipe_ok", "--wait-ms", "5000"],
                                input=b"print('cli_pipe_ok')\n")
        self.assertEqual(code, 0, err)
        self.assertIn("cli_pipe_ok", out)
        self.assertIn("· killed ·", self.ok(session, "job", action="kill", id="j1"))
        self.assert_gone(pid)

    def test_interactive_job_rejects_non_interactive_and_cleans_up_on_session_end(self):
        sb = self.sandbox("iclean")
        session = sb.mcp()
        self.ok(session, "exec", command=PING, background=True)
        rejected = self.refused(session, "job", action="input", id="j1", input="y\n")
        self.assertIn("[AXI: job_error]", rejected)
        self.assertIn("interactive=true", rejected)
        started = self.ok(session, "exec", **REPL)
        self.assert_live(started, "j2")
        session.close()
        self.assert_gone(header_pid(started))
        self.assertIn("j2 · killed (session ended)", sb.run(["job", "list"])[1])

    def test_exec_yield_ms_promotes_to_job_streams_output_and_reports_exit_code(self):
        session = self.sandbox("yield").mcp()
        begin = time.monotonic()
        handed = self.ok(session, "exec", yield_ms=500, command=(
            "python -u -c \"import sys, time; print('part1', flush=True); time.sleep(1.5); "
            "print('part2', flush=True); sys.exit(4)\""))
        self.assertLess(time.monotonic() - begin, 5)
        for part in ("[AXI: job j1 · running", "part1", 'job(action="output", id="j1"'):
            self.assertIn(part, handed)
        # The job header echoes the command, so count whole output lines only.
        lines = self.assert_ends(session, "j1", "· exited 4 ·").splitlines()
        self.assertEqual((lines.count("part1"), lines.count("part2")), (1, 1), lines)

    def test_exec_yield_ms_runs_the_rest_of_the_command_line_after_promotion(self):
        session = self.sandbox("yieldchain").mcp()
        handed = self.ok(session, "exec", yield_ms=500,
                         command='python -c "import time; time.sleep(1.5)" && echo after-handoff')
        self.assertIn("[AXI: job j1 · running", handed)
        self.assertIn("after-handoff", self.assert_ends(session, "j1", "· exited 0 ·").splitlines())

    def test_exec_yield_ms_with_timeout_ms_enforces_hard_ceiling_and_session_cleanup(self):
        sb = self.sandbox("ceiling")
        session = sb.mcp()
        handed = self.ok(session, "exec", command=PING, yield_ms=400, timeout_ms=1500)
        self.assertIn("[AXI: job j1 · running", handed)
        self.assertIn("timeout ceiling 1500ms", handed)
        self.assert_ends(session, "j1", "killed (timeout after 1500ms)")
        self.assert_gone(header_pid(handed))
        # A promoted job without persist ends with its session.
        handed = self.ok(session, "exec", command=PING, yield_ms=400)
        self.assertIn("[AXI: job j2 · running", handed)
        session.close()
        self.assert_gone(header_pid(handed), 4)
        self.assertIn("j2 · killed (session ended)", sb.run(["job", "list"])[1])

    def test_exec_on_timeout_detach_with_interactive_allows_job_input_after_handoff(self):
        session = self.sandbox("idetach").mcp()
        handed = self.ok(session, "exec", timeout_ms=500, on_timeout="detach", interactive=True, command=(
            "python -u -c \"import sys; sys.stdout.write('Confirm [y/n]: '); sys.stdout.flush(); "
            "ans = sys.stdin.readline().strip(); print('ANSWERED:' + ans, flush=True)\""))
        self.assertIn("[AXI: job j1 · waiting_for_input (prompt: Confirm [y/n]:)", handed)
        self.assertIn('job(action="input", id="j1"', handed)
        reply = self.ok(session, "job", action="input", id="j1", input="yes\n", wait_ms=3000)
        self.assertIn("ANSWERED:yes", reply)
        # `input` answers once the output is quiet, which can be before the process has exited.
        self.assert_ends(session, "j1", "· exited 0 ·")

    def use_the_tty(self, session, pid):
        self.type(session, "import os, sys; " + TTY_SIZE.format("ISATTY={sys.stdout.isatty()} "),
                  "ISATTY=True SZ=100x32")
        self.assertIn("resized to 110x42", self.ok(session, "job", action="resize", id="j1", cols=110, rows=42))
        self.type(session, TTY_SIZE.format("RE"), "RESZ=110x42")
        self.ok(session, "job", action="input", id="j1", wait_for="SLEEPING", wait_ms=5000,
                input="import time; print('SLEEPING', flush=True); time.sleep(60)\n")
        self.type(session, "\x03", "KeyboardInterrupt")
        # Ctrl+C stops the statement, not the REPL.
        self.type(session, "print('STILL_' + 'ALIVE')\n", "STILL_ALIVE")
        self.assertIn("· killed ·", self.ok(session, "job", action="kill", id="j1"))
        self.assert_gone(pid)

    def test_tty_conpty_python_repl_supports_prompt_input_resize_ctrl_c_and_kill(self):
        session = self.sandbox("ttypy").mcp()
        started = self.ok(session, "exec", **TTY_REPL, cols=100, rows=32)
        self.assert_live(started, "j1")
        self.assertIn(">>>", started)
        self.use_the_tty(session, header_pid(started))

    def test_tty_conpty_rejects_resize_on_non_tty_and_cleans_up_on_session_end(self):
        sb = self.sandbox("ttyclean")
        session = sb.mcp()
        self.ok(session, "exec", **REPL)
        rejected = self.refused(session, "job", action="resize", id="j1", cols=100, rows=40)
        self.assertIn("[AXI: job_error]", rejected)
        self.assertIn("tty=true", rejected)
        started = self.ok(session, "exec", **TTY_REPL)
        self.assert_live(started, "j2")
        session.close()
        self.assert_gone(header_pid(started))
        self.assertIn("j2 · killed (session ended)", sb.run(["job", "list"])[1])

    def test_foreground_tty_conpty_completes_inline_with_requested_size(self):
        session = self.sandbox("fgtty").mcp()
        out = self.ok(session, "exec", tty=True, cols=100, rows=32, yield_ms=10000, command=(
            "python -c \"import os, sys; sz = os.get_terminal_size(); "
            "print(f'ISATTY={sys.stdout.isatty()} SZ={sz.columns}x{sz.lines}')\""))
        self.assertIn("ISATTY=True SZ=100x32", out)
        self.assertNotIn("[AXI: job ", out)
        self.assertNotIn("j1", self.ok(session, "job", action="list"))

    def test_foreground_tty_conpty_yield_promotion_supports_input_resize_ctrl_c_and_kill(self):
        session = self.sandbox("fgttyyield").mcp()
        promoted = self.ok(session, "exec", command="python", tty=True, cols=100, rows=32, yield_ms=800)
        self.assert_live(promoted, "j1")
        self.assertIn("yielded after ", promoted)
        self.assertIn('job(action="input", id="j1"', promoted)
        self.use_the_tty(session, header_pid(promoted))

    def test_foreground_tty_conpty_timeout_kill_cleans_up_without_deadlock_or_job(self):
        session = self.sandbox("fgttykill").mcp()
        self.assertIn("[AXI: invalid_config]", self.refused(session, "exec", command="echo hi", cols=100))
        begin = time.monotonic()
        out = self.refused(session, "exec", command=PING, tty=True, cols=100, rows=30, timeout_ms=500,
                           on_timeout="kill")
        self.assertIn("[AXI: timeout after", out)
        self.assertLess(time.monotonic() - begin, 5, "ClosePseudoConsole waited")
        self.assertNotIn("j1", self.ok(session, "job", action="list"))

    def test_cancelling_job_start_trailing_ampersand_and_job_input_waits_keeps_jobs(self):
        session = self.sandbox("cancelwait").mcp()
        # Warm up the daemon before timing cancellations.
        self.ok(session, "job", action="list")

        # 1. JobStart wait cancellation
        start_call = session.start("exec", command=PING, background=True, wait_for="NEVER", wait_ms=30_000)
        self.assertTrue(wait_until(4, lambda: "j1" in self.ok(session, "job", action="list")))
        session.send({"jsonrpc": "2.0", "method": "notifications/cancelled", "params": {"requestId": start_call}})
        begin = time.monotonic()
        listed = self.ok(session, "job", action="list")
        self.assertLess(time.monotonic() - begin, 4)
        self.assert_live(listed, "j1")
        self.assertEqual(session.lines.qsize() + (start_call in session.kept), 0)

        # 2. Trailing '&' startup wait cancellation
        amp_call = session.start("exec", command=PING + " &")
        self.assertTrue(wait_until(4, lambda: "j2" in self.ok(session, "job", action="list")))
        session.send({"jsonrpc": "2.0", "method": "notifications/cancelled", "params": {"requestId": amp_call}})
        begin = time.monotonic()
        listed = self.ok(session, "job", action="list")
        self.assertLess(time.monotonic() - begin, 4)
        self.assert_live(listed, "j2")
        self.assertEqual(session.lines.qsize() + (amp_call in session.kept), 0)

        # 3. JobInput wait cancellation
        started = self.ok(session, "exec", **REPL)
        self.assert_live(started, "j3")
        input_call = session.start("job", action="input", id="j3", input="x = 1\n", wait_for="NEVER", wait_ms=30_000)
        time.sleep(0.3)
        session.send({"jsonrpc": "2.0", "method": "notifications/cancelled", "params": {"requestId": input_call}})
        begin = time.monotonic()
        listed = self.ok(session, "job", action="list")
        self.assertLess(time.monotonic() - begin, 4)
        self.assert_live(listed, "j3")
        self.assertEqual(session.lines.qsize() + (input_call in session.kept), 0)

        # Closing stdin must exit promptly; if any cancelled wait stayed blocked for 30s, wait() would time out.
        begin = time.monotonic()
        session.process.stdin.close()
        self.assertEqual(session.process.wait(timeout=4), 0)
        self.assertLess(time.monotonic() - begin, 4)
        self.assertIsNone(session.receive(timeout=1))
        self.assertEqual(len(session.kept), 0)
