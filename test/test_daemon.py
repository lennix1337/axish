"""A command sent to the daemon runs exactly once, whatever happens to that daemon: an upgrade,
`axish daemon stop` or a crash."""
import json
import os
import subprocess
import threading
import time
import unittest

from .harness import AXISH, Sandbox, build_id, copy_with_build_id, text, wait_until

# Records each execution, then keeps running for about 5 s.
SLOW = "echo run >> runs.txt && ping -n 6 127.0.0.1 && echo finished"


class Daemon(unittest.TestCase):
    maxDiff = None

    @classmethod
    def setUpClass(cls):
        with Sandbox("id") as sb:
            cls.build = build_id(sb)

    def sandbox(self, tag):
        sb = self.enterContext(Sandbox(tag))
        # `install` writes to the profile of the sandbox only.
        sb.env.update(USERPROFILE=sb.data, APPDATA=sb.data)
        return sb

    def other_build(self, sb, tag, name):
        path = os.path.join(sb.data, name)
        identity = copy_with_build_id(self.build, tag, path)
        sb.exes.append(path)
        return path, identity

    def wait(self, what, ready):
        self.assertTrue(wait_until(15, ready, 0.02), "timed out: " + what)

    def runs(self, sb):
        try:
            with open(os.path.join(sb.work, "runs.txt")) as f:
                return len(f.readlines())
        except OSError:
            return 0

    def start_slow(self, sb, exe=AXISH):
        slow = sb.popen(["-c", SLOW], exe=exe)
        self.wait("slow command started", lambda: self.runs(sb) > 0)
        return slow

    def assert_finished_once(self, sb, slow):
        out, err = map(text, slow.communicate(timeout=30))
        self.assertEqual(self.runs(sb), 1, "the command ran more than once: " + out + err)
        self.assertEqual(slow.returncode, 0, out + err)
        self.assertIn("finished", out)

    def start_daemon(self, sb, env=None):
        daemon = sb.popen(["--daemon"], env=env, stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL)
        self.wait("daemon ready", lambda: sb.run(["daemon", "status"])[0] == 0)
        return daemon

    def stop_daemon(self, sb, exe):
        code, out, err = sb.run(["daemon", "stop"], exe=exe)
        self.assertEqual(code, 0, out + err)

    def install(self, sb, exe):
        code, out, err = sb.run(["install"], exe=exe)
        self.assertEqual(code, 0, out + err)

    def assert_alive(self, session, when):
        output, is_error = session.call("exec", command="echo alive")
        self.assertFalse(is_error, when + ": " + output)

    def test_upgrade_lets_running_commands_finish_and_serves_new_ones_from_the_new_build(self):
        sb = self.sandbox("upgrade")
        previous, previous_id = self.other_build(sb, "old", "previous.exe")
        slow = self.start_slow(sb, previous)
        self.assertIn(previous_id, sb.run(["daemon", "status"], exe=previous)[1])
        self.assertEqual(sb.run(["-c", "echo new"])[1].strip(), "new")
        self.assertIsNone(slow.poll(), "the new command waited for the old one")
        self.assertIn(self.build, sb.run(["daemon", "status"])[1])
        self.assert_finished_once(sb, slow)

    def test_daemon_stop_waits_for_the_running_command(self):
        sb = self.sandbox("stop")
        slow = self.start_slow(sb)
        code, _, err = sb.run(["daemon", "stop"])
        self.assert_finished_once(sb, slow)
        self.assertEqual(code, 1)
        self.assertIn("commands are still running", err)
        self.wait("daemon exits after its last command",
                  lambda: "axishd stopped" in sb.run(["daemon", "status"])[1])

    def test_cli_command_cut_by_a_dead_daemon_is_reported_and_not_repeated(self):
        sb = self.sandbox("cut")
        daemon = self.start_daemon(sb)
        slow = self.start_slow(sb)
        daemon.kill()
        daemon.wait()
        _, err = slow.communicate(timeout=30)
        self.assertEqual(self.runs(sb), 1, "the command ran more than once")
        self.assertEqual(slow.returncode, 1)
        self.assertIn("was not run again", text(err))

    def test_mcp_command_cut_by_a_dead_daemon_is_reported_and_not_repeated(self):
        sb = self.sandbox("mcpcut")
        daemon = self.start_daemon(sb)
        session = sb.mcp()
        # The first call leaves an idle pipe connection, which the second one reuses.
        self.assert_alive(session, "warm")
        call = session.start("exec", command=SLOW)
        self.wait("slow command started", lambda: self.runs(sb) > 0)
        daemon.kill()
        daemon.wait()
        result = session.result(call)
        self.assertEqual(self.runs(sb), 1, "the command ran more than once")
        self.assertIs(result["isError"], True)
        self.assertIn("was not run again", result["content"][0]["text"])

    def test_mcp_session_keeps_working_after_two_upgrades(self):
        sb = self.sandbox("keeps")
        previous, previous_id = self.other_build(sb, "old", "previous.exe")
        following, _ = self.other_build(sb, "new", "next.exe")
        self.install(sb, previous)
        installed = os.path.join(sb.data, "axish", "bin", "axish.exe")
        session = sb.mcp(exe=installed)
        self.assert_alive(session, "before the upgrade")

        for upgrade, build in (("first", AXISH), ("second", following)):
            self.install(sb, build)
            self.stop_daemon(sb, previous)
            self.assert_alive(session, upgrade)
            self.assertIn(previous_id, sb.run(["daemon", "status"], exe=previous)[1])

        # Once nothing runs the old binaries, the next install removes them.
        session.close()
        for exe in (previous, AXISH, following):
            self.stop_daemon(sb, exe)

        def only_the_new_one():
            self.install(sb, following)
            return len(os.listdir(os.path.dirname(installed))) == 1

        self.wait("old binaries are removed", only_the_new_one)

    def test_mcp_session_asks_for_a_restart_when_its_binary_is_gone(self):
        sb = self.sandbox("gone")
        previous, _ = self.other_build(sb, "old", "previous.exe")
        # Windows deletes a running image only while the file keeps another name.
        other_name = os.path.join(sb.data, "keep.exe")
        os.link(previous, other_name)
        session = sb.mcp(exe=previous)
        self.assert_alive(session, "before the binary is gone")
        os.remove(previous)
        self.stop_daemon(sb, other_name)

        message, is_error = session.call("exec", command="echo alive")
        self.assertTrue(is_error, message)
        self.assertIn("restart this session", message)
        self.assertIn("cannot start", message)
        self.assertIn("axishd stopped", sb.run(["daemon", "status"], exe=other_name)[1])

    def test_inputs_that_once_ended_the_daemon(self):
        sb = self.sandbox("robust")
        mcp = sb.mcp()
        nested = "[" * 200 + "a" + "]" * 200
        for line in (f"echo a | rg '{nested}'", "ls " + "a/" * 12000 + "*", "ls " + "**/" * 500 + "zz*"):
            self.assertNotIn("lost the connection", mcp.call("exec", command=line)[0], line[:40])
        reply = mcp.call("exec", command="ping -n 2 127.0.0.1", timeout_ms=2**64 - 1, yield_ms=100)[0]
        self.assertIn("running", reply)
        for _ in range(40):
            calls = [mcp.start("exec", command="sleep 20", timeout_ms=30000) for _ in range(16)]
            mcp.send_raw("".join(json.dumps({"jsonrpc": "2.0", "method": "notifications/cancelled", "params": {"requestId": c}}) + "\n" for c in calls))
            self.assertIn("ping", mcp.call("exec", command="echo ping")[0])

    def test_concurrent_rg_and_fd_across_two_repos_under_churn(self):
        sb = self.sandbox("concurrent_cache")
        repo_a = os.path.join(sb.work, "repo_a")
        repo_b = os.path.join(sb.work, "repo_b")
        for repo in (repo_a, repo_b):
            os.makedirs(os.path.join(repo, ".git"), exist_ok=True)
        for i in range(40):
            with open(os.path.join(repo_a, f"a_{i}.txt"), "w", encoding="utf-8") as f:
                f.write(f"alpha_static_marker_{i}\n")
            with open(os.path.join(repo_b, f"b_{i}.txt"), "w", encoding="utf-8") as f:
                f.write(f"beta_gen_0_{i}\n")

        # Warm the daemon caches for both repositories.
        for repo, pattern in ((repo_a, "alpha_static_marker_17"), (repo_b, "beta_gen_0_5")):
            code, out, err = sb.run(["-c", f"rg -n {pattern}"], cwd=repo)
            self.assertEqual(code, 0, out + err)
            self.assertIn(pattern, out)
            code, out, err = sb.run(["-c", "fd ."], cwd=repo)
            self.assertEqual(code, 0, out + err)

        errors = []
        stop = threading.Event()

        def read_repo_a():
            try:
                for _ in range(15):
                    code, out, err = sb.run(["-c", "rg -n alpha_static_marker_17"], cwd=repo_a)
                    self.assertEqual(code, 0, out + err)
                    self.assertIn("alpha_static_marker_17", out)
                    code, out, err = sb.run(["-c", "fd a_17"], cwd=repo_a)
                    self.assertEqual(code, 0, out + err)
                    self.assertIn("a_17.txt", out)
            except BaseException as exc:
                errors.append(("repo_a", exc))

        def churn_and_read_repo_b():
            try:
                target = os.path.join(repo_b, "b_5.txt")
                extra = os.path.join(repo_b, "extra_churn.txt")
                for gen in range(1, 13):
                    with open(target, "w", encoding="utf-8") as f:
                        f.write(f"beta_gen_{gen}_5\n")
                    if gen % 2 == 1:
                        with open(extra, "w", encoding="utf-8") as f:
                            f.write(f"extra_gen_{gen}\n")
                    elif os.path.exists(extra):
                        os.remove(extra)

                    code, out, err = sb.run(["-c", "rg -n beta_gen_"], cwd=repo_b)
                    self.assertEqual(code, 0, out + err)
                    self.assertIn(f"beta_gen_{gen}_5", out)
                    self.assertNotIn(f"beta_gen_{gen - 1}_5", out)

                    code, out, err = sb.run(["-c", "fd extra_churn"], cwd=repo_b)
                    if gen % 2 == 1:
                        self.assertEqual(code, 0, out + err)
                        self.assertIn("extra_churn.txt", out)
                    else:
                        self.assertNotIn("extra_churn.txt", out)
            except BaseException as exc:
                errors.append(("repo_b", exc))
            finally:
                stop.set()

        threads = [
            threading.Thread(target=read_repo_a),
            threading.Thread(target=read_repo_a),
            threading.Thread(target=churn_and_read_repo_b),
        ]
        for t in threads:
            t.start()
        for t in threads:
            t.join(timeout=60)
            self.assertFalse(t.is_alive(), "concurrent search thread timed out")
        self.assertEqual(errors, [], f"concurrent cache errors: {errors}")

    def test_config_reset_updates_daemon_idle_timeout(self):
        sb = self.sandbox("resetidleenv")
        daemon = self.start_daemon(sb, env={"AXISH_IDLE_SECS": "2", "AXISH_TIMEOUT_MS": "5000"})
        code, out, err = sb.run(["config", "reset"])
        self.assertEqual((code, err), (0, ""), out)
        live = json.loads(sb.run(["config", "get"])[1])
        self.assertEqual((live["default_timeout_ms"], live["idle_secs"]), (120000, 1800))
        time.sleep(3.5)
        self.assertIsNone(daemon.poll(), "daemon exited under stale AXISH_IDLE_SECS after config reset")
        self.assertEqual(sb.run(["daemon", "status"])[0], 0)
        self.stop_daemon(sb, AXISH)
        daemon.wait(timeout=15)

        sb2 = self.sandbox("resetidleset")
        daemon2 = self.start_daemon(sb2)
        code, out, err = sb2.run(["config", "set", "idle_secs", "2"])
        self.assertEqual((code, err), (0, ""), out)
        code, out, err = sb2.run(["config", "reset"])
        self.assertEqual((code, err), (0, ""), out)
        time.sleep(3.5)
        self.assertIsNone(daemon2.poll(), "daemon exited under stale idle_secs after config reset")
        self.assertEqual(sb2.run(["daemon", "status"])[0], 0)

        code, out, err = sb2.run(["config", "set", "idle_secs", "1"])
        self.assertEqual((code, err), (0, ""), out)
        self.wait("daemon exits after updated idle_secs", lambda: daemon2.poll() is not None)
