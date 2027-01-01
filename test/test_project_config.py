"""Layered project configuration (.axish/config.json, .axish/config.local.json) and local trust gate."""
import json
import os
import unittest

from .harness import Sandbox


def write(path, content):
    os.makedirs(os.path.dirname(path), exist_ok=True)
    with open(path, "w", encoding="utf-8", newline="") as f:
        f.write(content)


def make_repo(base, name):
    repo = os.path.join(base, name)
    os.makedirs(os.path.join(repo, ".git"), exist_ok=True)
    return repo


class ProjectConfig(unittest.TestCase):
    maxDiff = None

    def sandbox(self, tag):
        return self.enterContext(Sandbox(tag))

    def test_untrusted_repo_ignores_project_config_until_trusted_and_reverts_on_untrust(self):
        sb = self.sandbox("trustgate")
        repo = make_repo(sb.work, "untrusted_repo")
        proj_cfg = os.path.join(repo, ".axish", "config.json")
        write(proj_cfg, json.dumps({"max_lines": 250, "default_timeout_ms": 300000}))

        mcp = sb.mcp()
        # Untrusted: effective config must remain global defaults and report ignored_files.
        raw, err = mcp.call("get_config", cwd=repo)
        self.assertFalse(err, raw)
        snap = json.loads(raw)
        self.assertEqual(snap["config"]["max_lines"], 180)
        self.assertEqual(snap["config"]["default_timeout_ms"], 120000)
        self.assertFalse(snap["trust"]["trusted"])
        self.assertEqual(len(snap["sources"]), 1)
        self.assertEqual(len(snap["trust"]["ignored_files"]), 1)

        # CLI config get reports effective values and untrusted status.
        code, out, _ = sb.run(["config", "get"], cwd=repo)
        self.assertEqual(code, 0)
        cli_cfg = json.loads(out)
        self.assertEqual(cli_cfg["max_lines"], 180)
        self.assertFalse(cli_cfg["trust"]["trusted"])

        # Trust locally via CLI; running daemon picks it up without restart.
        code, out, stderr = sb.run(["config", "trust"], cwd=repo)
        self.assertEqual(code, 0, out + stderr)
        self.assertEqual(len(json.loads(out)["trusted"]), 1)

        raw, err = mcp.call("get_config", cwd=repo)
        self.assertFalse(err, raw)
        snap = json.loads(raw)
        self.assertTrue(snap["trust"]["trusted"])
        self.assertEqual(snap["config"]["max_lines"], 250)
        self.assertEqual(snap["config"]["default_timeout_ms"], 300000)
        self.assertEqual(len(snap["sources"]), 2)
        self.assertTrue(snap["sources"][1].lower().endswith(os.path.join(".axish", "config.json")))

        # Untrust immediately reverts to global config without daemon restart.
        code, out, stderr = sb.run(["config", "untrust"], cwd=repo)
        self.assertEqual(code, 0, out + stderr)
        self.assertEqual(json.loads(out)["trusted"], [])

        raw, err = mcp.call("get_config", cwd=repo)
        self.assertFalse(err, raw)
        snap = json.loads(raw)
        self.assertFalse(snap["trust"]["trusted"])
        self.assertEqual(snap["config"]["max_lines"], 180)

    def test_layered_precedence_and_concurrent_workspace_isolation(self):
        sb = self.sandbox("layers")
        repo_a = make_repo(sb.work, "repo_a")
        sub_a = os.path.join(repo_a, "pkg", "sub")
        os.makedirs(sub_a, exist_ok=True)
        repo_b = make_repo(sb.work, "repo_b")

        write(os.path.join(repo_a, ".axish", "config.json"),
              json.dumps({"max_lines": 220, "head_lines": 2, "tail_lines": 2, "default_timeout_ms": 250000}))
        write(os.path.join(sub_a, ".axish", "config.json"),
              json.dumps({"max_lines": 6, "head_lines": 2, "tail_lines": 2}))
        write(os.path.join(repo_a, ".axish", "config.local.json"),
              json.dumps({"max_lines": 8, "default_shell": "cmd"}))
        write(os.path.join(repo_b, ".axish", "config.json"),
              json.dumps({"max_lines": 500, "default_timeout_ms": 180000}))

        self.assertEqual(sb.run(["config", "trust", repo_a])[0], 0)
        self.assertEqual(sb.run(["config", "trust", repo_b])[0], 0)

        mcp = sb.mcp()
        # repo_a/pkg/sub merges: global < repo_a/config.json < sub_a/config.json < repo_a/config.local.json.
        raw_a, err = mcp.call("get_config", cwd=sub_a)
        self.assertFalse(err, raw_a)
        snap_a = json.loads(raw_a)
        self.assertEqual(snap_a["config"]["max_lines"], 8)
        self.assertEqual(snap_a["config"]["head_lines"], 2)
        self.assertEqual(snap_a["config"]["tail_lines"], 2)
        self.assertEqual(snap_a["config"]["default_timeout_ms"], 250000)
        self.assertEqual(snap_a["config"]["default_shell"], "cmd")
        self.assertEqual(len(snap_a["sources"]), 4)

        # repo_b resolves independently on the same daemon.
        raw_b, err = mcp.call("get_config", cwd=repo_b)
        self.assertFalse(err, raw_b)
        snap_b = json.loads(raw_b)
        self.assertEqual(snap_b["config"]["max_lines"], 500)
        self.assertEqual(snap_b["config"]["default_timeout_ms"], 180000)
        self.assertEqual(snap_b["config"]["default_shell"], "auto")

        # ExecShell in sub_a uses its tight max_lines=8 truncation while repo_b does not truncate 12 lines.
        gen = "for /L %i in (1,1,12) do @echo line%i"
        out_a, err_a = mcp.call("exec", command=gen, cwd=sub_a)
        self.assertFalse(err_a, out_a)
        self.assertIn("truncated", out_a.lower())

        out_b, err_b = mcp.call("exec", command=gen, cwd=repo_b, shell="cmd")
        self.assertFalse(err_b, out_b)
        self.assertNotIn("truncated", out_b.lower())

        # Search (ExecRg) in sub_a also honors sub_a's truncation limits.
        write(os.path.join(sub_a, "many.txt"), "\n".join(f"needle {i}" for i in range(25)) + "\n")
        rg_out, rg_err = mcp.call("search", pattern="needle", cwd=sub_a)
        self.assertFalse(rg_err, rg_out)
        self.assertIn("run_id", rg_out)

    def test_cli_and_mcp_scoped_set_reset_and_security_restrictions(self):
        sb = self.sandbox("scoped")
        repo = make_repo(sb.work, "scoped_repo")
        untrusted = make_repo(sb.work, "other_untrusted")

        # Daemon-only keys are rejected in --project and --local.
        for scope_flag in ("--project", "--local"):
            for key, val in (("idle_secs", "900"), ("allow_mcp_security_edits", "true")):
                code, _, err = sb.run(["config", "set", scope_flag, key, val], cwd=repo)
                self.assertNotEqual(code, 0, (scope_flag, key))
                self.assertIn("daemon-wide", err)

        # SECURITY_KEYS are rejected in project config unless --allow-security-keys is enabled.
        code, _, err = sb.run(["config", "set", "--project", "blocked_commands", "[]"], cwd=repo)
        self.assertNotEqual(code, 0)
        self.assertIn("permission_denied", err)

        # Non-security key can be written via CLI --local and read back after trusting.
        code, out, err = sb.run(["config", "set", "--local", "max_lines", "400"], cwd=repo)
        self.assertEqual(code, 0, out + err)
        self.assertEqual(json.loads(out), {"max_lines": 400})
        self.assertEqual(sb.run(["config", "trust", repo])[0], 0)
        self.assertEqual(sb.run(["config", "get", "max_lines"], cwd=repo)[1].strip(), "400")

        mcp = sb.mcp()
        # MCP set_config in trusted repo works for non-security keys.
        out, is_err = mcp.call("set_config", key="max_bytes", value=32768, scope="local", cwd=repo)
        self.assertFalse(is_err, out)
        self.assertEqual(json.loads(out)["max_bytes"], 32768)

        # MCP set_config in untrusted repo is refused.
        out, is_err = mcp.call("set_config", key="max_lines", value=300, scope="project", cwd=untrusted)
        self.assertTrue(is_err, out)
        self.assertIn("permission_denied", out)

        # MCP set_config for SECURITY_KEYS is still refused even in trusted repo.
        out, is_err = mcp.call("set_config", key="blocked_commands", value=[], scope="project", cwd=repo)
        self.assertTrue(is_err, out)
        self.assertIn("permission_denied", out)

        # Resetting --local removes .axish/config.local.json and restores global default.
        code, out, err = sb.run(["config", "reset", "--local"], cwd=repo)
        self.assertEqual(code, 0, out + err)
        self.assertFalse(os.path.exists(os.path.join(repo, ".axish", "config.local.json")))
        self.assertEqual(sb.run(["config", "get", "max_lines"], cwd=repo)[1].strip(), "180")

    def test_malformed_project_config_does_not_crash_or_weaken_global_guardrails(self):
        sb = self.sandbox("malformed")
        repo = make_repo(sb.work, "broken_repo")
        write(os.path.join(repo, ".axish", "config.json"), '{"max_lines": 200, "blocked_commands": [],}')
        self.assertEqual(sb.run(["config", "trust", repo])[0], 0)

        mcp = sb.mcp()
        raw, is_err = mcp.call("get_config", cwd=repo)
        self.assertFalse(is_err, raw)
        snap = json.loads(raw)
        self.assertEqual(snap["config"]["max_lines"], 180)
        self.assertIn("diskpart", snap["config"]["blocked_commands"])
        self.assertTrue(len(snap["trust"].get("errors", [])) >= 1)

        # Global blocklist remains enforced.
        out, is_err = mcp.call("exec", command="diskpart /?", cwd=repo)
        self.assertTrue(is_err, out)
        self.assertIn("[AXI: blocked_command]", out)

    def test_get_config_bypasses_discovery_ttl_and_scoped_edits_invalidate_cache(self):
        sb = self.sandbox("ttl_invalidation")
        repo = make_repo(sb.work, "ttl_repo")
        sub = os.path.join(repo, "a", "b", "c")
        os.makedirs(sub, exist_ok=True)
        self.assertEqual(sb.run(["config", "trust", repo])[0], 0)

        mcp = sb.mcp()
        # Warm the discovery cache for `sub` while no .axish/config.json exists yet.
        out, is_err = mcp.call("exec", command="echo warm", cwd=sub)
        self.assertFalse(is_err, out)

        # Immediately create .axish/config.json on disk (well within discovery TTL).
        write(os.path.join(repo, ".axish", "config.json"), json.dumps({"max_lines": 275}))

        # Explicit get_config must bypass discovery TTL and reflect the new file immediately.
        raw, is_err = mcp.call("get_config", cwd=sub)
        self.assertFalse(is_err, raw)
        snap = json.loads(raw)
        self.assertEqual(snap["config"]["max_lines"], 275)
        self.assertEqual(len(snap["sources"]), 2)

        # set_config via MCP invalidates affected discovery + overlay entries immediately.
        out, is_err = mcp.call("set_config", key="max_lines", value=325, scope="local", cwd=sub)
        self.assertFalse(is_err, out)
        raw, is_err = mcp.call("get_config", cwd=sub)
        self.assertFalse(is_err, raw)
        self.assertEqual(json.loads(raw)["config"]["max_lines"], 325)

        # reset --local immediately invalidates cached discovery and overlay entries.
        code, out, err = sb.run(["config", "reset", "--local"], cwd=sub)
        self.assertEqual(code, 0, out + err)
        raw, is_err = mcp.call("get_config", cwd=sub)
        self.assertFalse(is_err, raw)
        self.assertEqual(json.loads(raw)["config"]["max_lines"], 275)

    def test_concurrent_requests_across_deep_directories(self):
        import concurrent.futures

        sb = self.sandbox("concurrent_deep")
        repo_a = make_repo(sb.work, "deep_a")
        repo_b = make_repo(sb.work, "deep_b")
        deep_a = os.path.join(repo_a, "d1", "d2", "d3", "d4", "d5", "d6")
        deep_b = os.path.join(repo_b, "d1", "d2", "d3", "d4", "d5", "d6")
        os.makedirs(deep_a, exist_ok=True)
        os.makedirs(deep_b, exist_ok=True)

        write(os.path.join(repo_a, ".axish", "config.json"),
              json.dumps({"max_lines": 6, "head_lines": 2, "tail_lines": 2, "default_timeout_ms": 210000}))
        write(os.path.join(repo_b, ".axish", "config.json"),
              json.dumps({"max_lines": 400, "default_timeout_ms": 220000}))
        write(os.path.join(deep_a, "sample.txt"), "alpha_needle\n")
        write(os.path.join(deep_b, "sample.txt"), "beta_needle\n")

        self.assertEqual(sb.run(["config", "trust", repo_a])[0], 0)
        self.assertEqual(sb.run(["config", "trust", repo_b])[0], 0)

        # Warm the daemon.
        self.assertEqual(sb.run(["-c", "echo ready"], cwd=deep_a)[0], 0)

        def worker(idx):
            cwd = deep_a if idx % 2 == 0 else deep_b
            expected_lines = 6 if idx % 2 == 0 else 400
            needle = "alpha_needle" if idx % 2 == 0 else "beta_needle"
            for _ in range(5):
                code, out, err = sb.run(["-c", f"rg -n {needle}"], cwd=cwd)
                if code != 0 or needle not in out:
                    return f"rg failed in {cwd}: code={code} out={out!r} err={err!r}"
                code, out, err = sb.run(["config", "get", "max_lines"], cwd=cwd)
                if code != 0 or out.strip() != str(expected_lines):
                    return f"config mismatch in {cwd}: got {out!r}, expected {expected_lines}"
            return None

        with concurrent.futures.ThreadPoolExecutor(max_workers=6) as pool:
            results = list(pool.map(worker, range(6)))
        failures = [r for r in results if r is not None]
        self.assertEqual(failures, [])
