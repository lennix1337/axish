"""Background jobs, waits, prompts and pseudoconsoles: jobs.rs, prompt.rs, and the job parts of lib.rs."""
import contextlib
import json
import os
import threading
import time

from side_by_side import case
from test.harness import held, wait_until

NOW = int(time.time() * 1000)


def record(ident, status="exited", **more):
    return {"id": ident, "command": "echo test", "cwd": "C:\\", "pid": 1234, "started_ms": NOW - 1000, "status": status,
            **({"exit_code": 0, "ended_ms": NOW} if status == "exited" else {}), **more}


def seed(s, ident, log, status="exited", **more):
    """A job as an axish left it on disk."""
    s.write_data(f"jobs/{ident}.log", log)
    s.write_data(f"jobs/{ident}.json", json.dumps(record(ident, status, **more)))


def running(s, ident, log, **more):
    """A job that looks alive: only a held lock says so."""
    seed(s, ident, log, "running", **more)
    return held(s.data("jobs", ident + ".lock"))


def append(s, ident, *parts):
    """Writes (delay, bytes) to the log from another thread."""
    def write():
        for delay, data in parts:
            time.sleep(delay)
            with open(s.data("jobs", ident + ".log"), "ab") as f:
                f.write(data)
    thread = threading.Thread(target=write)
    thread.start()
    return thread


LOGS = {
    "empty": b"", "single_lf": b"hello\n", "single_crlf": b"hello\r\n", "unterminated": b"hello without newline", "mixed": b"one\ntwo\r\nthree\nfour", "blank": b"\n\r\n\n",
    "cr": b"step 1\rstep 2\rstep 3\nprog 10%\rprog 90%\r\npartial 1\rpartial 2", "bare_cr": b"line1\n\r\r\r", "only_cr": b"\r\r", "ansi": b"\x1b[32mgreen\x1b[0m\n\x1b[31m\n\x1b[1mbold tail\x1b[0m",
    "ansi_tail": b"visible\n\x1b[32m\x1b[0m", "ansi_only": b"\x1b[32m\x1b[0m", "cp1252": b"caf\xe9\r\n\x80100\n\x93quoted\x94", "nul": b"a\0b\nc",
    "filter": "".join("\x1b[31mError: mixed case failure\x1b[0m\n" if i == 10 else f"FAIL item {i}\n" if i % 2 == 0 else f"ok line {i}\n" for i in range(1, 351)).encode(),
    "many": "".join(f"ERROR line {i}\n" for i in range(1, 251)).encode(), "budget": "".join(f"entry-{i:03}: payload-data-0123456789\n" for i in range(1, 251)).encode(),
    "wide": "".join(f"ERR-{i:02} {'a' * 4000}\n" for i in range(1, 31)).encode(), "huge_line": ("BOOM " + "é🚀" * 17_000 + "\n").encode(),
    "mib": (("MATCH " + "x" * 1_048_569 + "\n") * 4).encode(), "long": "".join(f"{'ERROR' if i in (100, 30_000, 60_000) else 'line'}-{i:06}: payload 0123456789\n" for i in range(1, 60_001)).encode()}


@case("jobs", own=True, rows=True)
def output_of_finished_jobs(s):
    names = {f"j{number}": name for number, name in enumerate(LOGS, 1)}
    for ident, name in names.items():
        seed(s, ident, LOGS[name])
    s.job("list")
    s.cli(["job", "list"])
    for ident, name in names.items():
        for more in ({}, dict(since_line=0), dict(tail=2), dict(since_line=1), dict(since_line=8), dict(since_line=12_345), dict(tail=500), dict(pattern="^(ERR|FAIL|BOOM|MATCH)"), dict(pattern="error|fail", ignore_case=True),
                     dict(pattern="NO_SUCH"), dict(pattern="(bad"), dict(since_line=3, pattern="e"), dict(tail=5, pattern="e"), dict(wait_for="[bad", wait_ms=50), dict(wait_for="line", wait_ms=50),
                     dict(wait_ms=10), dict(since_line=0, max_output_lines=5), dict(since_line=0, max_output_lines=250), dict(since_line=0, max_output_bytes=100), dict(max_output_bytes=100), dict(max_output_bytes=25),
                     dict(pattern="entry-", max_output_lines=3), dict(pattern="entry-", max_output_bytes=90), dict(max_output_lines=3), dict(pattern="E", since_line=0, max_output_bytes=70)):
            s.job("output", label=f"{name} {more}", id=ident, **more)
        for args in ([], ["--since-line", "0"], ["3"], ["--tail=1"], ["--pattern", "e", "-i"], ["--pattern", "ERR"], ["--wait-for=x", "--wait-ms", "20"]):
            s.cli(["job", "output", ident, *args], label=f"{name} cli {args}")
    s.job("input", id="j1", input="y\n")
    s.job("kill", id="j1")
    s.job("resize", id="j1", cols=80, rows=24)
    s.job("output", id="j99")


@case("jobs", own=True)
def records_of_every_kind(s):
    seed(s, "j1", "a\nb\nc\n", line_count=3, log_bytes=6)
    seed(s, "j2", "only one\n", line_count=3, log_bytes=60)
    seed(s, "j3", "x\n", exit_code=7)
    seed(s, "j4", "x\n", "killed", ended_ms=NOW, reason="session ended")
    seed(s, "j5", "x\n", "killed", ended_ms=NOW)
    seed(s, "j6", "x\n", "failed", ended_ms=NOW, reason="no such program")
    seed(s, "j7", "x\n", "lost", ended_ms=NOW)
    seed(s, "j8", "x\n", "running")
    seed(s, "j9", "x\n", "starting", started_ms=NOW - 60_000)
    seed(s, "j10", "x\n", interactive=True)
    seed(s, "j11", "x\n", command="a very long command " * 20)
    seed(s, "j12", "x\n", command="two\nlines")
    seed(s, "j13", "x\n", exit_code=-1073741510)
    seed(s, "j14", "x\n", interactive=True, tty=True, cols=100, rows=30)
    s.write_data("jobs/j15.json", "{ broken")
    s.write_data("jobs/j16.log", "a log alone\n")
    for name in ("old", "minimal"):
        s.write_data(f"jobs/{'j17' if name == 'old' else 'j18'}.json", json.dumps({"id": "j17" if name == "old" else "j18", "command": "c", "cwd": "C:\\", "started_ms": NOW, "status": "exited"}))
    s.job("list")
    s.cli(["job"])
    for number in range(1, 20):
        s.job("output", id=f"j{number}")
        s.job("input", id=f"j{number}", input="y\n", wait_ms=50)
    s.exec("echo next", background=True, wait_ms=5000)
    s.write_data("jobs/j1.log", "now short\n")
    s.job("list")


PROMPTS = [
    ">>> ", ">>>", "... ", "...", "In [1]: ", "> ", ">", "PS C:\\Users\\dev> ", "PS /home/user> ", "PS>", "[DBG]: PS C:\\work>> ", "C:\\Users\\dev>", "D:\\work\\project> ", "C:\\>", "$ ", "# ", "% ",
    "user@host:~/project$ ", "user@host:~/project$", "root@host:/var/log# ", "bash-5.2$ ", "(venv) user@host:~/app$ ", "MINGW64 ~/work (main) $ ", "~/project % ", "macbook% ", "mysql> ",
    "MariaDB [(none)]> ", "    -> ", "postgres=# ", "postgres-# ", "mydb=> ", "127.0.0.1:6379> ", "localhost:6379> ", "127.0.0.1:6379[2]> ", "Do you want to continue? [Y/n] ", "Overwrite file? [y/N]",
    "Proceed? (y/n) ", "Continue? (yes/no): ", "Are you sure?", "Password: ", "[sudo] password for alice: ", "Enter passphrase: ", "Press any key to continue...", "Press Enter to continue",
    "\x1b[32m>>> \x1b[0m", "\x1b[?25l\rPS C:\\Users\\dev> \x1b[?25h", "", "   ", "Server listening on http://localhost:3000", "Downloading 50%", "Progress: 100%", "###", "$$", "Total: 100$",
    "const add = (a, b) =>", '<div class="app">', "echo $PATH", "compiling crate axish-daemon v0.5.0", "C:\\foo\\bar | more >", "x" * 16_384, "x" * 16_384 + "\rPS C:\\work> ", "PS C:\\work> \r\x1b[32m\x1b[0m\r",
    "café> ", "Enter name: ", "sqlite> ", "irb(main):001:0> ", "node> ", "ftp> ", "(gdb) ", "(Pdb) ", "scala> ", "Username:", "login: ", "OK?", "Select [1-3]: ", ">>> print(1)\n", "\x1b[32m\x1b[0m" * 800 + ">>> "]


@case("jobs", own=True)
def prompts(s):
    with contextlib.ExitStack() as stack:
        for number, prompt in enumerate(PROMPTS, 1):
            stack.enter_context(running(s, f"j{number}", b"boot\n" + prompt.encode(), interactive=True, tty=number % 5 == 0))
        stack.enter_context(running(s, "j200", "boot\n>>> "))  # not interactive: never waits for input
        s.job("list")
        for number in (1, 45, 46, 60, 61, 62):
            s.job("output", id=f"j{number}")
        s.job("output", id="j200")


@case("jobs", own=True)
def waits_for_new_output(s):
    with running(s, "j1", "line 1\nold READY v1\n"):
        def wait(name, *parts, limit=3, **arguments):
            thread = append(s, "j1", *parts)
            s.timed(f"time: {name}", limit, lambda: s.job("output", label=name, id="j1", **arguments))
            thread.join()
        wait("a line that comes", (.1, b"server listening on 127.0.0.1:8080\n"), since_line=2, wait_for="listening on", wait_ms=5000)
        wait("nothing comes", since_line=3, wait_for="NEVER", wait_ms=80)
        wait("old lines do not count", wait_for="ready", ignore_case=True, wait_ms=60)
        wait("unless asked", since_line=0, wait_for="ready", ignore_case=True, wait_ms=1000)
        wait("new, other case", (.1, b"Server READY v2\n"), wait_for="ready v2", ignore_case=True, wait_ms=5000)
        wait("wrong case", (.05, b"Server READY v3\n"), wait_for="ready v3", wait_ms=200)
        wait("in two halves", (.1, b"\x1b[32msplit list"), (.2, b"ening on :1\x1b[0m\n"), wait_for="listening on :1", wait_ms=5000)
        wait("any output", (.1, b"something\n"), wait_ms=3000)
        wait("no output", wait_ms=300)
        wait("without a new line", (.1, b"open end"), wait_for="open end", wait_ms=700)
        wait("a pattern and a wait", (.1, b"\nx1\nx2\n"), wait_for="x2", wait_ms=4000, pattern="x")
        s.record("not killed", os.path.exists(s.data("jobs", "j1.kill")))
    s.job("list")
    with running(s, "j2", b"Python 3.13\n>>> ", interactive=True):
        thread = append(s, "j2", (.05, b"working...\n"), (.4, b"42\n>>> "))
        s.timed("time: prompt", 2.8, lambda: s.job("output", id="j2", wait_ms=3000))
        thread.join()
        thread = append(s, "j2", (.05, b"custom-cli-ready\n"))
        s.timed("time: quiet", 2.8, lambda: s.job("output", id="j2", wait_ms=3000, wait_for_prompt=False))
        thread.join()


@case("jobs", own=True)
def old_jobs_are_removed(s):
    for number in range(1, 6):
        seed(s, f"j{number}", "expired\n", started_ms=NOW - 90_000_000, ended_ms=NOW - 25 * 3_600_000 + number)
    for number in range(6, 44):
        seed(s, f"j{number}", "recent\n", ended_ms=NOW - 10_000 + number)
    s.exec("echo fast", background=True, wait_ms=5000)
    wait_until(8, lambda: not os.path.exists(s.data("jobs", "j11.json")))
    time.sleep(0.5)
    s.record("left", sorted(name for name in os.listdir(s.data("jobs")) if name.endswith((".json", ".log")) and "spec" not in name))


PY = 'python -u -c "{}"'
SERVER = PY.format("import time; print('booting'); time.sleep(0.3); print('READY on 4000'); time.sleep(120)")


@case("jobs", own=True)
def starting_waiting_and_killing(s):
    s.exec(SERVER, background=True, wait_for=r"READY on \d+")
    s.exec(SERVER, background=True, wait_for="never", wait_ms=900)
    s.exec(SERVER, background=True, wait_for="ready", wait_ms=900)
    s.exec(PY.format("import sys; print('bye'); sys.exit(7)"), background=True, wait_ms=10_000)
    s.exec("echo a; sleep 0.3; echo b >&2; exit 5", background=True, wait_ms=10_000)
    s.exec("sleep 60 &")
    s.exec("echo x &")
    s.exec("no-such-program-axish", background=True, wait_ms=5000)
    s.exec("no-such-program-axish &")
    s.exec("cat << EOF\nx\nEOF", background=True, wait_ms=5000)
    s.exec("echo $X_VAR", background=True, wait_ms=5000, env={"X_VAR": "from call"})
    s.exec("echo gone", background=True, cwd=r"C:\axish-nowhere")
    s.cli(["-c", "sleep 60 &"])
    s.cli(["--no-daemon", "-c", "echo local &"])
    s.job("output", id="j1", since_line=1)
    s.job("list")
    s.job("kill", id="j1")
    s.job("kill", id="j1")
    s.cli(["job", "kill", "j2"])
    s.job("kill", id="all")
    s.job("kill", id="all")
    s.cli(["job", "kill", "all"])
    s.job("list")
    s.record("files", sorted({name.split(".", 1)[1] for name in os.listdir(s.data("jobs"))}))


@case("jobs", own=True)
def promotion_of_foreground_commands(s):
    s.exec(PY.format("import sys, time; print('part1'); time.sleep(1.5); print('part2'); sys.exit(4)"), yield_ms=700)
    s.until("j1", "exited")
    s.exec('python -c "import time; time.sleep(1.2)" && echo after-handoff', yield_ms=400)
    s.until("j2", "exited")
    s.exec("sleep 30", yield_ms=300, timeout_ms=1200)
    s.until("j3", "killed")
    s.exec("sleep 30", yield_ms=300, on_timeout="kill")
    s.exec("echo quick", yield_ms=5000)
    s.exec("exit 3", yield_ms=5000)
    s.exec("sleep 1.5; echo late", timeout_ms=500, on_timeout="detach")
    s.until("j4", "exited")
    s.exec(PY.format("for i in range(20): print(f'promoted-line-{i}-0123456789')\nimport time; time.sleep(30)"), yield_ms=1200, max_output_lines=3)
    s.exec(PY.format("for i in range(20): print(f'promoted-line-{i}-0123456789')\nimport time; time.sleep(30)"), yield_ms=1200, max_output_bytes=80)
    s.exec("(for /L %i in (1,1,20) do @echo promoted-%i) & ping -n 30 127.0.0.1 >NUL", shell="cmd", yield_ms=1000, max_output_lines=3)
    s.exec("cat | wc -c", yield_ms=2000)
    s.exec("cd sub; sleep 1.3; pwd", yield_ms=300)
    s.exec("1..3 | % { $_; Start-Sleep -Milliseconds 700 }", shell="pwsh", yield_ms=1000)
    s.until("j9", "exited")
    s.job("list")
    s.cli(["daemon", "stop"])
    s.cli(["daemon", "stop", "--force"])
    s.job("list")


@case("jobs", own=True)
def input_and_its_end(s):
    s.exec("python -u -i", background=True, interactive=True, wait_ms=6000)
    s.job("input", id="j1", input="print(f'ans {6 * 7}')\n", wait_for="ans 42", wait_ms=5000)
    s.quiet_job(action="output", id="j1", wait_ms=300)
    s.job("input", id="j1", input="s = input()\n", wait_ms=500)
    s.quiet_job(action="input", id="j1", input="typed\n", wait_ms=500)
    s.quiet_job(action="input", id="j1", eof=True, wait_ms=5000)
    s.until("j1", "exited")
    s.job("input", id="j1", input="1\n")
    s.exec(PY.format("import sys; sys.stdout.write('Confirm [y/n]: '); print('ANSWERED:' + sys.stdin.readline().strip())"), timeout_ms=900, on_timeout="detach", interactive=True)
    s.quiet_job(action="input", id="j2", input="yes\n", wait_ms=3000)
    s.until("j2", "exited")
    s.exec(PY.format("import sys\nfor l in sys.stdin: print('got', repr(l))"), background=True, interactive=True, wait_ms=800)
    s.cli(["job", "input", "j3", "one\n", "--wait-for", "got.*one", "--wait-ms", "5000"])
    s.cli(["job", "input", "j3", "--wait-for", "got.*three", "--wait-ms", "5000"], input=b"two\r\nthree\n")
    s.job("input", id="j3", input="é ü 漢\n", wait_for="漢", wait_ms=5000)
    s.job("input", id="j3", input="last", eof=True, wait_for="last", wait_ms=5000)
    s.until("j3", "exited")
    s.exec("sleep 60", background=True, wait_ms=300)
    s.job("input", id="j4", input="y\n")
    s.job("resize", id="j4", cols=100, rows=40)
    s.job("kill", id="j4")


@case("jobs", own=True)
def pseudoconsoles(s):
    size = "python -c \"import os, sys; z = os.get_terminal_size(); print(f'TTY={sys.stdout.isatty()} {sys.stdin.isatty()} SZ={z.columns}x{z.lines}')\""
    s.exec(size, tty=True, cols=100, rows=32)
    s.exec(size, tty=True)
    s.exec(size, tty=True, yield_ms=10_000)
    s.exec("echo plain && exit 4", tty=True)
    s.exec("echo é ü 漢", tty=True)
    s.exec("no-such-program-axish", tty=True)
    s.exec("Write-Host colour -ForegroundColor Red; exit 6", tty=True, shell="pwsh")
    s.exec("echo cmd& exit 2", tty=True, shell="cmd")
    s.timed("time", 5, lambda: s.exec("ping -n 30 127.0.0.1 >/dev/null", tty=True, timeout_ms=600))
    s.job("list")
    s.quiet_job(action="list")
    s.mcp.call("exec", command="python", tty=True, background=True, wait_for=">>>", wait_ms=10_000, cols=100, rows=32, cwd=s.dir)
    s.record("typed", "TTY 100" in s.mcp.call("job", action="input", id="j1", input="import os; print('TTY', os.get_terminal_size().columns)\n", wait_for="TTY 100", wait_ms=5000)[0].split("not matched")[0])
    s.job("resize", id="j1", cols=110, rows=42)
    s.job("resize", id="j1", cols=0, rows=42)
    s.record("resized", "TTY 110" in s.mcp.call("job", action="input", id="j1", input="print('TTY', os.get_terminal_size().columns)\r\n", wait_for="TTY 110", wait_ms=5000)[0].split("not matched")[0])
    s.mcp.call("job", action="input", id="j1", input="import time; print('SLE' + 'EPS'); time.sleep(60)\n", wait_for="SLEEPS", wait_ms=5000)
    s.record("ctrl+c", "not matched" not in s.mcp.call("job", action="input", id="j1", input="\x03", wait_for="KeyboardInterrupt", wait_ms=5000)[0])
    s.record("killed", "· killed ·" in s.quiet_job(action="kill", id="j1"))
