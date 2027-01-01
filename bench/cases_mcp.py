"""The MCP server, the settings, the guards and the form of the answers: mcp.rs, lib.rs of the daemon,
config.rs, env_policy.rs, axi.rs, log.rs and stats.rs."""
import json
import os
import re
import time

from side_by_side import calls, case, lines
from test.harness import wait_until

MAX_LINES, MAX_BYTES = 10_000, 4 * 1024 * 1024


def message(method, ident=1, **params):
    return json.dumps({"jsonrpc": "2.0", "id": ident, "method": method, "params": params}) + "\n"


# mcp.rs: the protocol

@case("protocol")
def handshake_and_tools(s):
    for version in ("2025-06-18", "2025-03-26", "2024-11-05", "1999-01-01", ""):
        s.timed("time", 1, lambda: s.protocol(message("initialize", protocolVersion=version, capabilities={}), f"initialize {version}"))
    s.protocol('{"jsonrpc":"2.0","id":1,"method":"initialize"}\n', "initialize without params")
    s.protocol(message("initialize", protocolVersion=5), "a version that is a number")
    s.protocol(message("tools/list"), "tools/list")
    s.protocol(message("ping", "text id") + message("ping", None) + message("ping", 1.5) + message("ping", -3), "ids", order=True)
    s.protocol(message("resources/list") + message("prompts/list") + message("logging/setLevel", level="debug") + message(""), "unknown methods", order=True)


@case("protocol")
def malformed_messages(s):
    for bad in ["not json", "{", "{}", "[]", "[1, 2]", "null", "5", '"text"', '{"jsonrpc":"2.0","id":1}', '{"id":1,"method":5}',
                '{"jsonrpc":"2.0","method":"ping"}', '{"jsonrpc":"2.0","method":"notifications/initialized"}', '{"id":1,"method":"notifications/x"}',
                '{"id":1,"method":"ping",}', '{"id":1,"method":"ping"} trailing', "{'id':1}", '{"id":1,"method":"ping"', '{"id":01}', '{"a":"\\x"}',
                '{"a":"\\ud800"}', '{"a":"tab\there"}', '{"id":1e999}', '{"id":1,"id":2,"method":"ping"}', "\ufeff" + '{"id":1,"method":"ping"}', "  ",
                '{"id":{"a":1},"method":"ping"}', "tru", '{"a" 1}', '{"a":1 "b":2}', "[" * 200]:
        s.protocol(bad + "\n" + message("ping", 99), repr(bad[:60]), order=True)
    s.protocol(b'{"id":1,"method":"\xff"}\n' + message("ping", 99).encode(), "bytes that are not UTF-8", order=True)
    s.protocol(message("ping").replace("\n", "\r\n") + "\n\n" + message("ping", 2), "CRLF and empty lines", order=True)
    s.protocol(message("ping").rstrip("\n"), "no new line at the end")
    s.protocol("", "nothing")


@case("protocol")
def calls_without_a_right_form(s):
    for params in [{}, {"name": "nope"}, {"name": 5, "arguments": {}}, {"name": "exec"}, {"name": "exec", "arguments": None}, {"name": "exec", "arguments": []},
                   {"name": "exec", "arguments": "echo"}, {"arguments": {"command": "echo a"}}, {"name": "job", "arguments": {}, "_meta": {"progressToken": 1}}]:
        s.protocol(message("tools/call", **params), json.dumps(params))
    s.protocol('{"jsonrpc":"2.0","id":7,"method":"tools/call"}\n', "no params")
    s.protocol("".join(message("tools/call", number, name="exec", arguments={"command": f"echo {number}", "cwd": s.dir}) for number in range(6)), "six calls, then the end")
    s.protocol(message("tools/call", "a", name="exec", arguments={"command": "sleep 0.5; echo done", "cwd": s.dir}), "the end during a call")


@case("protocol", own=True)
def cancelled_calls(s):
    s.exec("echo warm")
    for number, arguments in enumerate([dict(command="sleep 20"), dict(command="python -c 'import time; time.sleep(20)'"),
                                        dict(command="ping -n 20 127.0.0.1", yield_ms=15_000), dict(command="ping -n 20 127.0.0.1", tty=True),
                                        dict(command="for i in 1 2; do sleep 9; done")]):
        call = s.start("exec", cwd=s.dir, **arguments)
        time.sleep(0.4)
        s.mcp.send({"jsonrpc": "2.0", "method": "notifications/cancelled", "params": {"requestId": call, "reason": "Esc"}})
        s.timed(f"time {number}", 4, lambda: s.exec("echo after", label=f"after {number} {arguments}"))
        # The next message is the answer above: a cancelled call gives none.
        s.record("late answers", s.mcp.lines.qsize() + (call in s.mcp.kept))
    s.mcp.send({"jsonrpc": "2.0", "method": "notifications/cancelled", "params": {"requestId": 12345}})
    s.mcp.send({"jsonrpc": "2.0", "method": "notifications/cancelled"})
    s.exec("echo still here")
    s.job("list")


@case("protocol", own=True)
def cancelling_a_wait_keeps_the_job(s):
    s.quiet_job(action="list")
    s.exec("ping -n 30 127.0.0.1 > /dev/null", yield_ms=200)
    call = s.start("job", action="output", id="j1", wait_for="NEVER", wait_ms=30_000)
    time.sleep(0.3)
    s.mcp.send({"jsonrpc": "2.0", "method": "notifications/cancelled", "params": {"requestId": call}})
    s.timed("time", 4, lambda: s.job("list"))
    s.record("late answers", s.mcp.lines.qsize() + (call in s.mcp.kept))
    s.job("kill", id="j1")


@case("protocol", own=True)
def cancelling_a_job_start_keeps_the_job(s):
    s.quiet_job(action="list")
    call = s.start("exec", command="ping -n 30 127.0.0.1 > /dev/null", cwd=s.dir, background=True, wait_for="NEVER", wait_ms=30_000)
    wait_until(4, lambda: "j1" in s.quiet_job(action="list"))
    s.mcp.send({"jsonrpc": "2.0", "method": "notifications/cancelled", "params": {"requestId": call}})
    s.timed("time", 4, lambda: s.job("list"))
    s.record("late answers", s.mcp.lines.qsize() + (call in s.mcp.kept))
    s.job("kill", id="j1")


@case("protocol", own=True)
def cancelling_a_trailing_ampersand_keeps_the_job(s):
    s.quiet_job(action="list")
    call = s.start("exec", command="ping -n 30 127.0.0.1 > /dev/null &", cwd=s.dir)
    wait_until(4, lambda: "j1" in s.quiet_job(action="list"))
    s.mcp.send({"jsonrpc": "2.0", "method": "notifications/cancelled", "params": {"requestId": call}})
    s.timed("time", 4, lambda: s.job("list"))
    s.record("late answers", s.mcp.lines.qsize() + (call in s.mcp.kept))
    s.job("kill", id="j1")


@case("protocol", own=True)
def cancelling_a_job_input_keeps_the_job(s):
    s.quiet_job(action="list")
    s.exec("python -u -i", background=True, interactive=True, wait_ms=1500)
    call = s.start("job", action="input", id="j1", input="x = 1\n", wait_for="NEVER", wait_ms=30_000)
    time.sleep(0.3)
    s.mcp.send({"jsonrpc": "2.0", "method": "notifications/cancelled", "params": {"requestId": call}})
    s.timed("time", 4, lambda: s.job("list"))
    s.record("late answers", s.mcp.lines.qsize() + (call in s.mcp.kept))
    s.job("kill", id="j1")


@case("protocol")
def fast_calls_do_not_wait_for_slow_ones(s):
    slow = [s.start("exec", command="sleep 2; echo slow", cwd=s.dir) for _ in range(2)]
    s.timed("fast", 1.5, lambda: s.exec("echo fast"))
    s.timed("both", 3.5, lambda: [s.answer(call, "slow") for call in slow])


# mcp.rs: the arguments

E = {"command": "echo hi"}
calls("arguments", "exec", [("exec", arguments) for arguments in [
    {}, {"command": None}, {"command": ["echo", "hi"]}, {"command": ""}, {"command": "  "}, *({**E, **more} for more in [
        {"shell": "zsh"}, {"shell": r"C:\Windows\System32\cmd.exe"}, {"shell": 42}, {"shell": "PWSH"}, {"shell": "pwsh-auto"}, {"shell": ""}, {"shell": None},
        {"yield_ms": 0}, {"yield_ms": -5}, {"yield_ms": "500"}, {"on_timeout": "ignore"}, {"on_timeout": 123}, {"on_timeout": "DETACH"},
        {"background": True, "yield_ms": 500}, {"background": True, "on_timeout": "detach"}, {"background": True, "raw": True},
        {"background": True, "timeout_ms": 5000}, {"background": False, "wait_for": "ready"}, {"wait_ms": 1000}, {"wait_for_prompt": True}, {"cols": 100},
        {"rows": 40}, {"cols": 100, "rows": 40}, {"background": True, "rows": 40}, {"tty": True, "cols": 0}, {"tty": True, "wait_for": "ready"},
        {"background": True, "tty": True, "cols": 0}, {"tty": True, "cols": 32768}, {"tty": True, "rows": -1}, {"tty": True, "rows": "30"},
        {"tty": True, "cols": 1.5}, {"cwd": 123}, {"cwd": r"C:\axish-nowhere"}, {"cwd": ""}, {"cwd": None}, {"background": "true"}, {"tty": "true"}, {"raw": 1},
        {"persist": "yes"}, {"interactive": "false"}, {"interactive": True}, {"background": True, "wait_for": 123}, {"background": True, "wait_ms": "1000"},
        {"background": True, "wait_ms": -1}, {"background": True, "wait_for": "[bad"}, {"timeout_ms": "5000"}, {"timeout_ms": -5}, {"timeout_ms": 1.5},
        {"timeout_ms": 0}, {"timeout_ms": 5000.0}, {"timeout_ms": 2 ** 70}, {"unknown": 1}, {"workdir": r"C:\repo"}, {"run_in_background": True},
        {"workdir": r"C:\repo", "run_in_background": True}, {"workdir": None}, {"env": "not-an-object"}, {"env": {"": "v"}}, {"env": {"A=B": "v"}},
        {"env": {"A\0B": "v"}}, {"env": {"A": "v\0al"}}, {"env": {"A": 123}}, {"env": {"A": None}}, {"env": None}, {"env": {}}, {"env": []},
        *({name: value} for name, top in (("max_output_lines", MAX_LINES), ("max_output_bytes", MAX_BYTES)) for value in (0, -5, "10", 1.5, top, top + 1, 2 ** 64 - 1, None)),
        {"raw": True, "max_output_lines": 50}, {"raw": True, "max_output_bytes": 1024}, {"background": True, "max_output_lines": 50},
        {"background": True, "max_output_bytes": 1024}, {key: None for key in ("cwd", "shell", "tty", "raw", "timeout_ms", "yield_ms", "on_timeout", "cols", "wait_for")}]),
    {"command": "sleep 5 &", "yield_ms": 500}, {"command": "sleep 5 &", "on_timeout": "detach"}, {"command": "sleep 5 &", "yield_ms": 500, "on_timeout": "kill"},
    {"command": "sleep 5", "yield_ms": 1000, "timeout_ms": 1000}, {"command": "sleep 5", "yield_ms": 2000, "timeout_ms": 1000, "on_timeout": "detach"},
    {"command": "echo hi &", "max_output_lines": 50}]], own=True)

OUTPUT, INPUT = {"action": "output", "id": "j1"}, {"action": "input", "id": "j1", "input": "hi\n"}
calls("arguments", "job", [("job", arguments) for arguments in [
    {}, {"action": 123}, {"action": "pause"}, {"action": None}, {"action": "input", "input": "hi\n"}, {"action": "input", "id": "j1"},
    {"action": "resize", "cols": 100, "rows": 40}, {"action": "resize", "id": "j1"}, {"action": "resize", "id": "j1", "cols": 0, "rows": 40},
    {"action": "resize", "id": "j1", "cols": 80}, {"action": "kill"}, {"action": "output"}, {"action": "list", "id": "j1"},
    *({"action": action, "id": 99} for action in ("output", "input", "resize", "kill")), *({"action": action, "id": "j1"} for action in ("output", "kill")),
    *({**OUTPUT, **more} for more in [
        {"since_line": 5, "tail": 10}, {"since_line": -1}, {"since_line": "5"}, {"tail": -3}, {"tail": "10"}, {"tail": 0}, {"wait_ms": -100}, {"wait_ms": "1000"},
        {"wait_for": 123}, {"pattern": True}, {"ignore_case": "yes"}, {"wait_for_prompt": "yes"}, {"max_output_lines": 0}, {"max_output_lines": MAX_LINES + 1},
        {"max_output_bytes": -1}]),
    *({**INPUT, **more} for more in [{"input": 42}, {"eof": "true"}, {"wait_for": False}, {"wait_ms": -5}, {"wait_ms": "500"}, {"input": "", "eof": False}, {"max_output_lines": "1"}]),
    *({"action": action, "id": "j1", "cols": 80, "rows": 24, "max_output_lines": 20} for action in ("list", "resize", "kill")),
    {"action": "list", "max_output_bytes": 9, "max_output_lines": 20}, {"action": "list", "job_id": "j1"}]], own=True)

F = {"pattern": "fn"}
calls("arguments", "search", [("search", arguments) for arguments in [
    {}, {"mode": "count"}, {"pattern": 42}, {"pattern": ""}, *({**F, **more} for more in [
        {"mode": "bogus"}, {"mode": 123}, {"path": ["src"]}, {"cwd": 123}, {"glob": []}, {"glob": ["*.rs", 1]}, {"glob": 42}, {"type": 1}, {"type_not": 1}, {"type": "nope"},
        {"fixed_strings": "true"}, {"word_regexp": "true"}, {"ignore_case": "yes"}, {"context": "2"}, {"context": -1}, {"context_before": "2"}, {"context_before": -1},
        {"context_after": "2"}, {"context_after": -1}, {"max_count": "10"}, {"max_count": -5}, {"files_only": 1}, {"hidden": "true"}, {"hidden": 1}, {"no_ignore": "true"},
        {"no_ignore": 1}, {"multiline": "true"}, {"multiline": 1}, {"multiline_dotall": "true"}, {"multiline_dotall": 1}, {"multiline_dotall": True},
        {"multiline": False, "multiline_dotall": True}, {"offset": -1}, {"offset": "2"}, {"offset": 1.5}, {"head_limit": 0}, {"head_limit": -1}, {"head_limit": "5"}, {"head_limit": 1.5},
        {"mode": "files"}, {"mode": "count", "files_only": True}, {"mode": "count", "context": 2}, {"mode": "count", "context_before": 1},
        {"mode": "count", "context_after": 1}, {"max_output_bytes": 0}, {"max_output_bytes": MAX_BYTES + 1}, {"max_output_lines": "3"}, {"workdir": r"C:\repo"}]),
    *({"mode": "files", name: value} for name, value in [("ignore_case", True), ("fixed_strings", True), ("word_regexp", True), ("files_only", True), ("multiline", True),
                                                         ("multiline_dotall", True), ("context", 2), ("context_before", 1), ("context_after", 1), ("max_count", 5)])]])

calls("arguments", "read_log_and_config", [
    *(("read_log", arguments) for arguments in [
        {}, {"run_id": 123}, *({"run_id": "abc", **more} for more in [
            {}, {"start_line": "1"}, {"start_line": -1}, {"start_line": 0}, {"end_line": "10"}, {"end_line": -5}, {"end_line": 0}, {"pattern": 123}, {"ignore_case": "true"},
            {"start_line": 200, "end_line": 100}, {"pattern": "[unclosed"}, {"pattern": "(?<=a)b"}, {"pattern": "x"}]), {"run_id": "../secret"}, {"run_id": ""}, {"run_id": "a/b"},
        {"run_id": "C:\\x"}, {"run_id": "abc", "limit": 10}]),
    *(("set_config", arguments) for arguments in [
        {}, {"value": 100}, {"key": 123, "value": 100}, {"key": "max_lines"}, {"key": "max_lines", "value": None}, {"key": "nope", "value": 1},
        *({"key": "max_lines", "value": value} for value in (0, -1, "300", 1.5, 120, 2 ** 70, [])), {"key": "max_bytes", "value": 0}, {"key": "idle_secs", "value": 0},
        {"key": "default_timeout_ms", "value": 0}, {"key": "head_lines", "value": 100}, {"key": "tail_lines", "value": 1000},
        *({"key": "default_shell", "value": value} for value in ("zsh", "sh", "pwsh-auto", "", r"C:\Windows\System32\cmd.exe", "/usr/bin/bash", 123, True, " CMD ", "auto")),
        *({"key": key, "value": value} for key, value in [
            ("blocked_commands", []), ("allowed_directories", []), ("allow_mcp_security_edits", True), ("env_inherit", "core"), ("env_ignore_default_excludes", True),
            ("env_exclude", []), ("env_include_only", []), ("env_set", {"FOO": "bar"})]), {"key": "max_lines", "value": 200, "target": "global"}]),
    ("get_config", {}), ("get_config", {"extra": 1}), ("get_config", {"extra": None}), ("get_config", {"workdir": r"C:\repo"})], own=True)

SEARCH_FILES = {
    "repo/src/alpha.rs": "before_1\nbefore_2\nfn foo() {}\nafter_1\nafter_2\nlet foobar = 1;\nfoo();\n", "repo/src/beta.txt": "foo in txt\n", "repo/skip/ignored.rs": "foo in skip\n",
    "hid/.git/HEAD": "", "hid/.gitignore": "ignored.txt\n.hidden_ignored.txt\n", "hid/visible.txt": "NEEDLE visible\n", "hid/.hidden.txt": "NEEDLE hidden\n",
    "hid/ignored.txt": "NEEDLE ignored\n", "hid/.hidden_ignored.txt": "NEEDLE both\n", "lit.rs": "Mutex<HashMap<String, X>>\n\"--no-daemon\"\n-flag\n",
    "multi/block.rs": "fn multi(\n    arg: i32,\n) -> i32 {\n    arg + 1\n}\n",
    **{f"many/extra_{i:02}.rs": "x\nx\n" for i in range(1, 9)}}


@case("search", files=SEARCH_FILES)
def modes_filters_and_context(s):
    repo, hid = s.path("repo"), s.path("hid")
    for arguments in [
            dict(mode="files", glob=["*.rs", "!skip/**"], type_not="txt", cwd=repo), dict(mode="files", cwd=repo), dict(mode="files", glob="*.txt", cwd=repo),
            dict(mode="files", type="rust", path="src", cwd=repo), dict(mode="count", pattern="foo", word_regexp=True, type_not="txt", glob="!skip/**", cwd=repo),
            dict(pattern="foo", word_regexp=True, context=0, context_before=1, context_after=2, glob=["*.rs", "!skip/**"], cwd=repo), dict(pattern="foo", context=1, cwd=repo),
            dict(pattern="FOO", ignore_case=True, cwd=repo), dict(pattern="foo", files_only=True, cwd=repo), dict(pattern="foo", max_count=1, cwd=repo),
            dict(pattern="zzz", cwd=repo), dict(pattern="foo", path="nope", cwd=repo), dict(pattern="foo(", cwd=repo), dict(pattern="foo(", fixed_strings=True, cwd=repo),
            dict(pattern="foo", path="src/alpha.rs", cwd=repo), dict(pattern="foo", path=s.path("repo", "src"), cwd=repo), dict(pattern="foo", type="md", cwd=repo),
            *(dict(pattern="NEEDLE", cwd=hid, hidden=hidden, no_ignore=ignore) for hidden in (True, False) for ignore in (True, False)), dict(pattern="NEEDLE", cwd=hid),
            dict(mode="files", hidden=True, no_ignore=True, cwd=hid), dict(pattern="Mutex<HashMap<String, X>>", fixed_strings=True, cwd=s.dir),
            dict(pattern="--no-daemon", fixed_strings=True, cwd=s.dir, path="lit.rs"), dict(mode="count", pattern="-flag", cwd=s.dir),
            dict(mode="files", glob="*.rs", max_output_lines=5, cwd=s.path("many")), dict(mode="count", pattern="x", max_output_lines=5, cwd=s.path("many")),
            dict(pattern="x", max_output_lines=5, cwd=s.path("many")), dict(pattern="x", max_output_bytes=60, cwd=s.path("many")), dict(pattern="x", cwd=r"C:\axish-nowhere"),
            dict(pattern=r"fn multi\(\n\s+arg: i32", multiline=True, cwd=s.path("multi")),
            dict(pattern=r"fn multi.*arg \+ 1", multiline=True, multiline_dotall=True, cwd=s.path("multi")),
            dict(pattern=r"fn multi.*arg \+ 1", multiline=True, cwd=s.path("multi")),
            dict(pattern=r"fn multi\(\n\s+arg: i32", multiline=True, offset=1, head_limit=1, cwd=s.path("multi")),
            dict(pattern="x", head_limit=3, cwd=s.path("many")), dict(pattern="x", offset=2, head_limit=3, cwd=s.path("many")),
            dict(pattern="x", offset=12, cwd=s.path("many")), dict(pattern="x", offset=16, cwd=s.path("many")), dict(pattern="x", offset=99, cwd=s.path("many")),
            dict(mode="files", glob="*.rs", offset=2, head_limit=3, cwd=s.path("many")), dict(mode="count", pattern="x", offset=2, head_limit=3, cwd=s.path("many")),
            dict(pattern="x", offset=1, head_limit=10, max_output_lines=3, cwd=s.path("many"))]:
        s.call("search", **arguments)


# config.rs, and the settings part of lib.rs

@case("config", own=True)
def settings_over_mcp_and_cli(s):
    print_200 = "python -c \"for i in range(1, 201): print('line %d' % i)\""
    s.call("get_config")
    s.exec(print_200, label="cut at 180")
    s.call("set_config", key="max_lines", value=250)
    s.exec(print_200, label="not cut at 250")
    s.call("set_config", key="default_shell", value="cmd")
    s.exec("set AX_TEST=42 && echo %AX_TEST%")
    s.exec("echo $((1+1))", shell="auto")
    s.call("set_config", key="default_shell", value="auto")
    for key, value in [("head_lines", "10"), ("tail_lines", "20"), ("max_bytes", "9000"), ("default_timeout_ms", "60000"), ("idle_secs", "900"), ("default_shell", "PWSH"),
                       ("default_shell", "auto"), ("blocked_commands", "danger, danger2"), ("blocked_commands", '["reg","danger"]'), ("allow_mcp_security_edits", "true"),
                       ("env_inherit", "CORE"), ("env_ignore_default_excludes", "false"), ("env_exclude", "*SECRET*, AWS_*,aws_*"), ("env_include_only", '["PATH","RUST_*"]'),
                       ("env_set", "NODE_ENV=test,RUST_LOG=debug"), ("env_set", '{"FOO":"bar","foo":"baz"}'), ("env_set", ""), ("env_exclude", ""), ("env_include_only", ""),
                       ("allowed_directories", ""), ("max_lines", "x"), ("max_lines", "-5"), ("max_lines", "10"), ("max_lines", ""), ("default_shell", "zsh"), ("env_inherit", "some"),
                       ("env_set", "novalue"), ("env_set", '{"":"v"}'), ("env_set", '{"A=B":"v"}'), ("env_set", "[1]"), ("allow_mcp_security_edits", "maybe"), ("nope", "1"),
                       ("blocked_commands", '["a",1]'), ("blocked_commands", "[bad")]:
        s.cli(["config", "set", key, value])
        s.cli(["config", "get", key])
    s.call("set_config", key="blocked_commands", value=["danger"])
    s.exec("danger --now")
    s.exec("danger --now", background=True)
    s.call("get_config")
    s.cli(["config", "get"])
    s.cli(["config", "get", "nope"])
    s.record("config.json", s.normal(open(s.data("config.json"), encoding="utf-8").read()))
    s.cli(["config", "reset"])
    s.cli(["config", "get"])
    s.record("the folder", sorted(name for name in os.listdir(s.data()) if "config" in name))


@case("config", own=True)
def a_file_that_cannot_be_loaded(s):
    path = s.data("config.json")
    for number, body in enumerate(['{"allowed_directories": ["C:\\\\work"],}', "{ not json", '{"max_lines": 0}', '{"max_lines": "9"}', "", "[]", '{"unknown": 1}', '\ufeff{"max_lines": 200}',
                                   '{"max_lines": 200}', '{"default_shell": "zsh"}', '{"head_lines": 500}', '{"env_set": {"a": 1}}']):
        s.write(path, body)
        s.cli(["config", "get", "max_lines"], label=f"get {number}")
        s.cli(["config", "set", "max_bytes", "9999"], label=f"set {number}")
        s.cli(["--no-daemon", "-c", "echo hi"], label=f"local {number}")
        with open(path, encoding="utf-8") as f:
            s.record(f"file {number}", f.read())
    s.write(path, "{ not json")
    s.cli(["daemon", "start"])
    s.cli(["daemon", "status"])
    s.call("get_config")
    s.call("set_config", key="max_lines", value=320)
    s.write(path, '{"allowed_directories": []}')
    s.cli(["config", "set", "max_lines", "320"])
    s.cli(["daemon", "stop"])
    s.cli(["config", "set", "max_lines", "320"])
    s.write(path, "{ broken again")
    s.cli(["config", "reset"])
    s.cli(["config", "set", "max_lines", "330"])
    s.cli(["config", "get"])


@case("config", own=True, env={"AXISH_TIMEOUT_MS": "400", "AXISH_IDLE_SECS": "900"})
def variables_change_the_limits(s):
    s.call("get_config")
    s.exec("sleep 3")
    s.cli(["-c", "sleep 3"])
    s.cli(["--no-daemon", "-c", "sleep 3"])
    s.cli(["-c", "echo ok"], env={"AXISH_TIMEOUT_MS": "0", "AXISH_IDLE_SECS": "x"})
    s.cli(["config", "get", "default_timeout_ms"], env={"AXISH_TIMEOUT_MS": "bad"})


@case("config", own=True, env={"AXISH_IDLE_SECS": "2"})
def the_daemon_ends_when_nobody_calls(s):
    s.cli(["-c", "echo hi"])
    time.sleep(6)  # a question would count as a call
    s.cli(["daemon", "status"])


# The blocked name is not a program: a build with a broken guard finds nothing to run.
BLOCKED = {"blocked_commands": ["danger", "format", "hidden", "sc"]}
DANGER_IN_BASH = [
    "danger", r"C:\Windows\System32\DANGER.EXE delete HKCU\Foo", "echo ok && danger /s /t 0", "echo hi | danger C:", "Get-Process | ForEach-Object { danger stop x }",
    r'& "C:\Windows\System32\danger.exe" /enum', 'cmd /c "danger advfirewall"', 'powershell -Command "danger /f C:\\Windows"', "Start-Process -FilePath danger.exe",
    "echo $(danger query HKLM)", "echo danger", "echo --format=%H", "echo danger x/", "scp-is-not-sc a b", "echo 'danger delete'",
    *(f"{start}\ndanger" for start in ("echo $((1<<2))", "((1<<2))", "printf '<<EOF'", "# <<EOF", '$x = "<<EOF"', "cat <<<EOF", "echo \\<<EOF", "cat <<'EOF'", "cat <<'A' && cat <<'B'\nformat\nA")),
    "cat <<EOF\n$(danger)\nEOF", "cat <<EOF\n'$(danger)'\nEOF", "cat <<EOF\n\\\\$(danger)\nEOF", "cat <<EOF\n`danger /s script.txt`\nEOF",
    "cat <<'A' && cat <<B\nformat\nA\n$(danger)\nB", "cat <<'EOF'\nformat\nEOF\ndanger", "cat <<'EOF'\nformat\nhidden\n$(danger)\n`danger x`\nEOF", 'cat <<"EOF"\n$(danger)\nEOF',
    "cat <<\\EOF\n$(danger)\nEOF", "cat <<-'EOF'\n\tformat\n\thidden\n\tEOF", "cat <<'EOF' # trailing comment\nformat\nEOF", "cat <<'EOF'\r\nformat\r\nEOF\r\n",
    "cat <<'A' && cat <<'B'\nformat\nA\nhidden\nB", "cat <<EOF\nformat\n\\$(danger)\n\\`danger\\`\nEOF",
    r"printf $'a\' ' ; danger # '", "printf $'a\\' <<\"true\" ' # '\ndanger\ntrue", r"printf $'foo\\' ; danger", r"echo $'a\''$(danger)", r"echo $'foo\\'$(danger)",
    r"echo $'a\''`danger`", "echo 'a'$(danger)'b'", "printf $'unterminated ; danger", "printf $'unterminated $(danger)", "printf $'unterminated$(danger)",
    "cmd /c \"echo ' & danger '\"", "echo 'danger'", "echo '$(danger)'", r"printf $'a\' ; danger'", r"printf $'a\'$(danger)'", r"printf $'foo\\' 'danger'",
    "env danger", "nohup danger", "time danger", "xargs danger < NUL", "timeout 5 danger", "if danger; then :; fi", "while danger; do break; done", "! danger", "{ danger; }", "(danger)",
    "X=1 danger", "command danger", "exec danger", "eval danger", "bash -c danger", "bash -c 'echo a; danger'", "sudo danger", "./danger", "danger.cmd", "dan\\ger", "'danger'", '"danger"', "da''nger",
    "echo a;danger", "echo a&danger", "echo a&&danger", "echo a||danger", "echo a|danger", "echo a > f; danger", "find . -exec danger {} ;", "echo a\ndanger", "\tdanger", "# danger", "echo a # ; danger"]
lines("guard", "blocked_names_in_bash", DANGER_IN_BASH, own=True, config=BLOCKED)
calls("guard", "blocked_names_in_cmd_and_powershell", [("exec", {"command": command, "shell": shell}) for shell, commands in [
    ("cmd", ["echo ' & danger '", "echo '&danger'", 'echo "C:\\foo\\" & danger', "echo foo ^^& danger", 'echo ^" & danger', "d^anger", 'echo "danger"', 'echo "a & danger"',
             "echo foo ^& danger", "echo foo ^| danger", "echo 'danger'", "@danger", "call danger", "start danger", "if 1==1 danger", "for %i in (1) do danger", "echo a & (danger)", "cmd /c danger"]),
    ("pwsh", ["Write-Output <<'EOF'\ndanger\nEOF", "& 'danger'", "& { danger }", "Start-Process danger", "'danger'", "$x = 'danger'", "iex danger", "danger.exe", "1..2 | % { danger }", "Write-Output danger",
              "if ($true) { danger }", "# danger", "@'\ndanger\n'@"])] for command in commands], own=True, config=BLOCKED)


# env_policy.rs: only invented names

POLICY_ENV = {"OPENAI_API_KEY": "sk-made-up", "github_token": "ghp-made-up", "Aws_Secret_Access_Key": "aws-made-up", "SAFE_HOST_VAR": "visible", "APP_ENV": "prod", "APP_DEBUG": "1",
              "APP_TOKEN": "made-up", "RUST_LOG": "debug", "FOO": "host-foo", "SHARED": "host"}
SHOW = 'echo "' + "|".join("$" + name for name in [*POLICY_ENV, "BAR", "foo", "STATIC_VAR", "FROM_SET", "shared"]) + '"'


def policy(name, **settings):
    @case("env", own=True, config=settings, env=POLICY_ENV)
    def run(s):
        s.exec(SHOW, env={"foo": "call-foo", "BAR": "baz", "shared": "from_call"})
        s.exec(SHOW)
        s.exec("cmd //c 'echo %SAFE_HOST_VAR% %OPENAI_API_KEY% %STATIC_VAR% %SystemRoot%'")
        s.exec("python -c \"import os; print([os.environ.get(n) for n in 'SAFE_HOST_VAR OPENAI_API_KEY STATIC_VAR RUST_LOG'.split()])\"")
        s.exec("$env:SAFE_HOST_VAR; $env:OPENAI_API_KEY; $env:STATIC_VAR", shell="pwsh")
        s.exec(SHOW, label="job", background=True, wait_ms=5000)
        s.cli(["-c", SHOW])
        s.cli(["--no-daemon", "-c", SHOW])
    run_case = [found for found in __import__("side_by_side").CASES if found.name == "env.run"][-1]
    run_case.name = "env." + name


policy("everything")
policy("without_secrets", env_ignore_default_excludes=False)
policy("core", env_inherit="core", env_include_only=["rust_*"], env_set={"STATIC_VAR": "1"})
policy("nothing_but_the_set", env_inherit="none", env_set={"FROM_SET": "a", "SHARED": "from_set"})
policy("excluded_and_included", env_ignore_default_excludes=False, env_exclude=["app_debug", "f?o"], env_include_only=["APP_*", "SAFE*VAR", "PATH", "SYSTEMROOT", "FOO"])


# axi.rs: cleaning, cutting, logs

CLEAN = {
    "ansi": b"\x1b[32mDownloading 10%\rDownloading 100%\x1b[0m\r\nDone\r\n", "cp1252": b"\x1b[33mConfigura\xe7\xe3o: a\xe7\xe3o & caf\xe9 \x80\x1b[0m\r\n",
    "conpty": b"\x1b[?25l\x1b[2J\x1b[H\x1b]0;C:\\Windows\\System32\\cmd.exe\x07\x1b[32m>>> \x1b[0mprint('hi')\r\nhi\r\n\x1b[?25h>>> ", "empty": b"", "one_lf": b"\n", "no_lf": b"hello\nworld",
    "cr_only": b"\r\r\r", "steps": b"step 1\rstep 2\rstep 3", "hidden_tail": b"visible\r\r\x1b[32m\x1b[0m", "old_new": b"\x1b[31mold\x1b[0m\r\x1b[32mcaf\xe9\x1b[0m\r",
    "ansi_only": b"\x1b[32m\r\x1b[0m", "mixed": b"one\ntwo\r\nthree\nfour", "blank": b"\n\r\n\n", "nul": b"a\0b\n", "bell": b"a\x07b\x08c\n", "osc_link": b"\x1b]8;;http://x\x1b\\link\x1b]8;;\x1b\\\n",
    "half_utf8": b"caf\xc3", "invalid": b"\xff\xfe ok \xf0\x9f\n", "cut_escape": b"abc\x1b[3", "utf8": "título 漢 🚀\n".encode(), "bom": b"\xef\xbb\xbfx\n", "tabs": b"a\tb\n", "ff": b"a\x0cb\x0bc\n",
    "c1": "a\u009b31mb\u0085c\n".encode(), "256": b"\x1b[38;5;196mred\x1b[48;2;1;2;3mx\x1b[m\n"}


@case("output", files={name + ".bin": content for name, content in CLEAN.items()}, rows=True)
def cleaning(s):
    for name in CLEAN:
        s.exec(f"cat {name}.bin")
        s.exec(f"cat {name}.bin", raw=True)
        s.cli(["-c", f"cat {name}.bin"])
        s.cli(["--no-daemon", "-c", f"cat {name}.bin"])


def many_lines():
    large = b""
    for i in range(1, 61):
        if 5 <= i <= 30:
            large += f"\x1b[31merror[E{i:04}]: caf".encode() + b"\xe9 \x80 failed\x1b[0m\r\n"
        elif i == 35:
            large += b"test result: ok. 10 passed; 0 failed\r\n"
        else:
            large += f"progress 10%\rprogress 100% line {i}\r\n".encode()
    crates = "".join({12: "error[E0308]: mismatched types\n", 20: "test result: ok. 3 passed; 0 failed\n", 25: "thread 'main' panicked at src/lib.rs:9\n"}.get(i, f"compiling crate {i}\n")
                     for i in range(1, 41))
    long_line = "HEAD-" + "é" * 600_000 + "-end\n"
    return {"large": large, "large_open": large + b"final-no-newline", "crates": crates, "twenty": "".join(f"line {i}\n" for i in range(1, 21)), "wide": "a" * 80 + "\n" + "b" * 80 + "\n",
            "boundary": "a" * 35 + "€€€\nsecond line\n",
            "long_lines": long_line + "x\n" * 3 + "".join(f"mid {i}\n" for i in range(9)) + "error[E0308]: buried failure in middle\n" + "tail\n" * 4 + "TAIL-" + "z" * 1_048_576 + "\n",
            "errors": "head 1\nhead 2\n" + "".join(f"error: failure {i}\n" for i in range(1, 26)) + "tail 1\ntail 2\n",
            "words": "".join(f"{word} here {i}\n" for i, word in enumerate(["Error:", "ERROR", "error:", "Failed", "FAILED", "failure", "panic", "fatal:", "Fatal", "Traceback", "Exception",
                                                                            "undefined reference", "0 errors", "no error", "warning:", "denied", "assert", "cannot find", "not found", "E0308", "npm ERR!",
                                                                            "✗ test", "FAIL", "segfault", "errors: 0"])) + "z\n" * 30,
            "bytes_and_errors": "a" * 2048 + "\n" + "".join({120: "error[E0599]: no method named `foo` found\n", 240: "fatal: unable to access remote\n"}.get(i, f"normal line {i}\n") for i in range(2, 251)),
            "rows": "".join(f"row-{i:03}\n" for i in range(1, 221))}


def cut(name, **settings):
    """The same outputs with other limits; each run id that comes back opens the same log."""
    @case("output", own=True, config=settings, rows=True)
    def run(s):
        for file, content in many_lines().items():
            s.write(file, content)
            for caller, sent in [("mcp", s.exec(f"cat {file}")), ("cli", s.cli(["-c", f"cat {file}"])), ("local", s.cli(["--no-daemon", "-c", f"cat {file}"]))]:
                found = re.search(r"[0-9a-f]{12,}-[0-9a-f]+-[0-9a-f]+", sent)
                if found and caller != "local":
                    with open(s.data("logs", found[0] + ".log"), encoding="utf-8") as f:
                        s.record(f"log of {file} for {caller}", s.normal(f.read()[:200_000]))
                    s.call("read_log", label=f"read_log {file} {caller}", run_id=found[0], start_line=4, end_line=6)
                    s.cli(["log", found[0], "--lines", "2..5"], label=f"axish log {file} {caller}")
    __import__("side_by_side").CASES[-1].name = "output." + name


cut("cut_by_lines", max_lines=10, head_lines=3, tail_lines=3, max_bytes=4096)
cut("cut_by_bytes", max_lines=300, head_lines=200, tail_lines=100, max_bytes=1024)
cut("cut_without_a_tail", max_lines=4, head_lines=2, tail_lines=0, max_bytes=4096)
cut("cut_to_very_little", max_lines=1, head_lines=1, tail_lines=0, max_bytes=37)
cut("cut_by_the_defaults")


@case("output", files={"rows": "".join(f"\x1b[32mrow-{i:03}\x1b[0m\n" for i in range(1, 401)), "few": "".join(f"small-{i:02}\n" for i in range(1, 31))}, rows=True)
def limits_of_one_call(s):
    for budget in [dict(max_output_lines=n) for n in (1, 2, 3, 10, 90, 250, 360, 400, 401)] + [dict(max_output_bytes=n) for n in (1, 10, 64, 1000, 5000)] + [
            dict(max_output_lines=90, max_output_bytes=4096), dict(max_output_lines=1, max_output_bytes=64)]:
        s.exec("cat rows", **budget)
        s.exec("cat few", **budget)


@case("output", rows=True)
def groups_of_search_results(s):
    for folder, files, matches, text in [("three", 3, 8, "let x_{} = target();"), ("six", 6, 4, "let value_{} = compute_something_long();"), ("many", 175, 1, "hit_{} target"), ("one", 1, 400, "target {}")]:
        for f in range(1, files + 1):
            s.write(f"{folder}/src/mod_{f}.rs", "".join(text.format(line) + "\n" for line in range(1, matches + 1)))
        for budget in ({}, dict(max_output_lines=12), dict(max_output_lines=4), dict(max_output_lines=1), dict(max_output_bytes=200), dict(max_output_bytes=10)):
            for more in (dict(pattern="target|value_"), dict(mode="files"), dict(mode="count", pattern="target|value_"), dict(pattern="target|value_", context=1), dict(pattern="target|value_", files_only=True)):
                s.call("search", label=f"{folder} {budget} {more}", cwd=s.path(folder), **more, **budget)
        s.cli(["-c", "rg -n 'target|value_'"], cwd=s.path(folder), label=f"{folder} cli")
        s.exec("rg -n 'target|value_'", cwd=s.path(folder), label=f"{folder} exec")


@case("output", own=True, files={"rows": "".join(f"row-{i:03}\n" for i in range(1, 401)), "rows2": "".join(f"raw-{i:03}\n" for i in range(1, 401))})
def the_same_output_again(s):
    """The same cut output gives the same run id, and never one whose log is gone."""
    def run_id(**arguments):
        return re.search(r'run_id="([^"]+)"', s.mcp.call("exec", command="cat rows", cwd=s.dir, **arguments)[0])[1]
    first = run_id()
    s.record("the same id", run_id() == first)
    s.record("other limits", run_id(max_output_lines=50) == first)
    s.exec("cat rows2")
    s.record("the same id after another output", run_id() == first)
    os.remove(s.data("logs", first + ".log"))
    second = run_id()
    s.record("after the log is gone", [second == first, os.path.exists(s.data("logs", second + ".log"))])
    s.record("logs", len(os.listdir(s.data("logs"))))


@case("output", own=True)
def the_log_cannot_be_written(s):
    s.write_data("logs", "not a folder")
    s.write("rows", "stdout-line\n" * 5000)
    s.exec("cat rows")
    s.cli(["-c", "cat rows"])
    s.cli(["--no-daemon", "-c", "cat rows"])
    s.exec("cat rows", max_output_lines=2)


@case("output", own=True, tree=False)
def old_and_large_logs_are_removed(s):
    os.makedirs(s.data("logs"))
    now = time.time()
    for number in range(60):
        path = s.data("logs", f"{number:02}.log")
        with open(path, "wb") as f:
            f.truncate(1024 * 1024)
        os.utime(path, (now - 5000 + number, now - 5000 + number))
    for name, age in (("expired", 25 * 3600), ("fresh", 23 * 3600)):
        s.write_data(f"logs/{name}.log", "x")
        os.utime(s.data("logs", name + ".log"), (now - age, now - age))
    s.write_data("logs/other.txt", "x")
    s.exec("seq 1 400")
    wait_until(8, lambda: not os.path.exists(s.data("logs", "05.log")))
    time.sleep(0.3)
    s.record("left", sorted(name for name in os.listdir(s.data("logs")) if len(name) < 13))


# log.rs

LOGS = {
    "run1": "".join("Error: mixed case\n" if i == 5 else f"error: item {i}\n" for i in range(1, 251)), "crlf": "alpha: one\r\nbeta: two\r\ngamma: three", "mix": "first\r\nsecond\n\r\nfourth",
    "early": b"line1\nline2\n\xff\xfe\n", "ten": "".join(f"error-{i}: {'x' * 200}\n" for i in range(1, 11)), "wide": "".join(f"error-{i}: {'x' * 9000}\n" for i in range(1, 11)),
    "sparse": "".join(f'ERR "item" {i}\n' if i % 2 == 0 else f"info {i}\n" for i in range(1, 421)), "clip": "err: " + "z" * 40_000 + "\nerr: second\n", "big": "".join(f"L{i}-{'z' * 262144}€€€\n" for i in range(1, 11)),
    "empty": "", "accent": "é" * 20_000 + "\n" + "é" * 20_000 + "\n", "tricky": 'a"b\\c\td\n' * 210}


@case("log", own=True, rows=True)
def reading_and_filtering(s):
    for name, content in LOGS.items():
        s.write_data(f"logs/{name}.log", content)
    for name in LOGS:
        for start, end in [(None, None), (1, 3), (4, 2), (2, None), (10, 20), (3, 3), (1, 5000)]:
            for pattern, ignore in [(None, False), ("^err", False), ("^err", True), ("NO_SUCH", False), ("three$", False), ('ERR "item"', False), ('"b\\\\c\\t', True)]:
                if pattern and (start, end) not in [(None, None), (2, None), (1, 5000), (1, 3)]:
                    continue
                arguments = {key: value for key, value in dict(run_id=name, start_line=start, end_line=end, pattern=pattern, ignore_case=ignore or None).items() if value is not None}
                s.call("read_log", **arguments)
                if name in ("run1", "crlf", "sparse", "clip", "ten"):
                    lines_flag = [] if start is None else ["--lines", f"{start}..{'' if end is None else end}"]
                    s.cli(["log", name, *lines_flag, *(["--pattern", pattern] if pattern else []), *(["-i"] if ignore else [])])
    for args in (["missing"], ["../bad"], ["../bad", "--pattern", "[unclosed"], ["run1", "--pattern", "[unclosed"], ["missing", "--lines", "5..9", "--pattern", "x"]):
        s.cli(["log", *args])


# stats.rs

@case("stats", own=True)
def counters(s):
    s.write("a.txt", "needle\n")
    s.write_data("stats.json", json.dumps(dict(
        total_calls=5, fast_rg_calls=1, fast_python_calls=1, fast_builtin_calls=1, external_calls=1, fallback_calls=1, truncations=2, bytes_raw_total=500, bytes_emitted_total=300,
        estimated_ms_saved=150, routes={"rg-inproc": 1, "python-warm": 1, "builtin": 1, "git-bash": 1, "fallback": 1})))
    s.cli(["stats"])
    for command in ["echo a", "rg needle", "find .", "danger-unknown", "diskpart /?", "cat a.txt | wc -l", "for i in 1; do sort a.txt; done", "grep needle a.txt", "sed -n 1p a.txt", "hostname > /dev/null",
                    "echo $((1+1))", "\x1b[31mx", "Get-Date > $null", "cd nope", "printf 'a\\r\\nb'", "Get-ChildItem", "Get-Content a.txt",
                    "find . -name '*.txt' | xargs wc -l", "cat a.txt | sort | uniq -c", "cat <<'E'\nx\nE", "fd txt", "ls", "wc a.txt", "timeout 5 echo a", "rg needle | head -1", "echo a > /dev/null",
                    "axish-nothing", "test -f a.txt && echo y", "git --version > /dev/null", "awk '/n/{n++} END{print n}' a.txt", "rg -P needle", "head -c 2 a.txt"]:
        s.exec(command)
        s.cli(["stats"], label=f"stats after {command!r}")
    s.exec("echo %OS%", shell="cmd")
    s.call("search", pattern="needle", cwd=s.dir)
    s.cli(["stats"])
    s.cli(["daemon", "stop"])
    with open(s.data("stats.json"), encoding="utf-8") as f:
        s.record("stats.json", json.load(f))
    s.cli(["stats"])
