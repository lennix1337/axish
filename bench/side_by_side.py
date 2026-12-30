"""Runs the same cases on two builds of axish and prints where they answer differently.

    python bench/side_by_side.py <old.exe> <new.exe> [group or part of a case name ...]
    python bench/side_by_side.py --list

Each build gets its own user, data, home and temporary folder under AXISH_TEST_DIR (default:
.blood/test), so both have their own daemon and never touch the installed axish. A case runs on both at
the same time, in folders with the same content and names of the same length. Compared: the JSON-RPC
message of each call (text, isError, structuredContent), the exit code, stdout and stderr of each CLI
run, and the files that a case leaves. `Normal` lists all that may differ. Exits with 1 when something
else does.

The cases are in bench/cases_*.py, one group per source file of the behaviour, and in
bench/real_use.txt, which runs in real folders:

    python bench/side_by_side.py <old.exe> <new.exe> real --folder <checkout> [--folder <checkout>]
"""
import argparse
import json
import os
import re
import shutil
import subprocess
import sys
import time
from concurrent.futures import ThreadPoolExecutor

HERE = os.path.dirname(os.path.abspath(__file__))
sys.path[:0] = [os.path.dirname(HERE), HERE]
from test.harness import SCRATCH, Sandbox, remove_tree, text, wait_until  # noqa: E402

CASES = []
ENDED_EARLY = "the case ended early"
PATIENCE = 180  # seconds for one answer: a busy machine is not a difference


class Case:
    def __init__(self, group, name, run, own=False, config=None, env=None, files=None, tree=True, rows=False,
                 unordered=False):
        self.group, self.name, self.run, self.files = group, f"{group}.{name}", run, files or {}
        self.config, self.env, self.tree, self.rows = config, env, tree, rows
        self.unordered = unordered  # the output of a parallel tool: only the set of lines counts
        # A case with its own settings or jobs gets its own daemon.
        self.own = own or config is not None or env is not None


def case(group, **options):
    def add(run):
        CASES.append(Case(group, run.__name__, run, **options))
        return run
    return add


def calls(group, name, tool_calls, files=None, **options):
    """One comparison per MCP call: (tool, arguments)."""
    def run(side):
        for tool, arguments in tool_calls:
            side.call(tool, **arguments)
    CASES.append(Case(group, name, run, files=files, rows=True, **options))


def lines(group, name, commands, files=None, fresh=False, routes=("mcp", "local"), **options):
    """One comparison per command line and route. `fresh`: each starts in a new copy of the files."""
    def run(side):
        for number, command in enumerate(commands):
            for route in routes:
                if fresh and (number or route != routes[0]):
                    side.reset()
                label = f"[{route}] {command if len(command) < 300 else command[:300] + '...'!r}"
                if route == "mcp":
                    side.exec(command, label=label)
                else:
                    flags = ["--no-daemon", "--raw"] if route == "local" else ["--raw"]
                    # A command line of Windows holds 32,767 characters.
                    script = None if len(command) < 30_000 else command.encode("utf-8")
                    side.cli([*flags, "-c", "-" if script else command], label=label, input=script)
                if fresh:
                    side.tree(label + " files")
    CASES.append(Case(group, name, run, files=files, rows=True, **options))


class Normal:
    """Replaces what must differ between two correct builds, and nothing else."""

    def __init__(self, sandbox, exe, version):
        root = sandbox.root
        drive, rest = os.path.splitdrive(root)
        slashes = root.replace("\\", "/")
        forms = [root.replace("\\", "\\\\"), root, slashes, "/" + drive[0].lower() + rest.replace("\\", "/")]
        self.paths = re.compile("|".join(re.escape(form) for form in forms), re.I)
        self.words = [(self.paths, "<ROOT>"), (re.compile(re.escape(sandbox.user)), "<USER>"),
                      (re.compile(re.escape(exe).replace(r"\\", r"(?:\\\\|\\|/)"), re.I), "<EXE>"),
                      (re.compile(r"\b[0-9a-f]{12,}-[0-9a-f]+-[0-9a-f]+\b"), "<RUN>"),
                      (re.compile(r"\b\d+\.\d+\.\d+-\w{6,}\b"), "<BUILD>"),
                      (re.compile(r'(axish |"version": ")' + re.escape(version)), r"\1<VERSION>"),
                      (re.compile(r"· pid \d+"), "· pid <PID>"),
                      (re.compile(r"· \d+\.\ds ·"), "· <TIME>s ·"),
                      # Measured, unlike the limits that a caller gave.
                      (re.compile(r"\b(yielded|timeout) after \d+ms —"), r"\1 after <TIME>ms —")]

    def __call__(self, value):
        if isinstance(value, str):
            for pattern, word in self.words:
                value = pattern.sub(word, value)
            return value
        if isinstance(value, dict):
            return {self(key): self(item) for key, item in value.items()}
        if isinstance(value, (list, tuple)):
            return [self(item) for item in value]
        return value


class Side:
    """One build. Everything that a case does through it is recorded for the comparison."""

    def __init__(self, letter, exe, version):
        self.letter, self.exe, self.version = letter, exe, version
        self.shared = None
        self.counter = 0

    def sandbox(self, case):
        self.counter += 1
        user = f"axishside{self.letter}{os.getpid():05}x{self.counter:04}"
        sandbox = Sandbox("", self.exe, case.env if case else None, user)
        if case and case.config is not None:
            sandbox.config(**case.config)
        return sandbox

    def close(self):
        if self.shared:
            self.shared.__exit__()

    def run(self, case):
        self.case, self.records = case, []
        own = self.sandbox(case) if case.own else None
        if not own and not self.shared:
            self.shared = self.sandbox(None)
            # A daemon keeps the folder where it was started locked: not the folder of a case.
            self.shared.run(["daemon", "start"])
        self.box = own or self.shared
        self.normal = Normal(self.box, self.exe, self.version)
        self.dir = os.path.join(self.box.work, "case")
        try:
            self.reset()
            case.run(self)
            if case.tree and not case.rows:
                self.tree()
        except Exception as error:  # a build that stops answering is a result to compare, not an abort
            self.records.append((ENDED_EARLY, f"{type(error).__name__}: {self.normal(str(error))}"))
        finally:
            if own:
                own.__exit__()
        return self.records

    # Files.

    def reset(self):
        remove_tree(self.dir)
        os.makedirs(self.dir)
        for number, (name, content) in enumerate(self.case.files.items()):
            self.write(name, content)
            if content is not None:  # the same times on both sides, one second apart
                os.utime(self.path(name), (1_767_225_600 + number,) * 2)

    def path(self, *names):
        return os.path.join(self.dir, *names)

    def write(self, name, content):
        path = self.path(name)
        if content is None:
            os.makedirs(path, exist_ok=True)
            return
        os.makedirs(os.path.dirname(path), exist_ok=True)
        with open(path, "wb") as f:
            f.write(content.encode("utf-8") if isinstance(content, str) else content)

    def tree(self, label="files", root=None):
        root, found = "\\\\?\\" + (root or self.dir), {}
        for folder, folders, names in os.walk(root):
            if "__pycache__" in folders:  # its files hold the time of the source
                folders.remove("__pycache__")
            for name in folders:
                found[os.path.relpath(os.path.join(folder, name), root) + "\\"] = None
            for name in names:
                path = os.path.join(folder, name)
                try:
                    with open(path, "rb") as f:
                        content = f.read()
                except OSError as error:
                    content = str(error).encode()
                shown = text(content)
                found[os.path.relpath(path, root)] = (
                    self.normal(shown) if len(content) < 100_000 else [len(content), hash(content)])
        self.record(label, found)

    def data(self, *names):
        """A path in the data folder of this axish."""
        return os.path.join(self.box.data, "axish", *names)

    def write_data(self, name, content):
        self.write(self.data(name), content)

    # Runs.

    def record(self, label, value):
        if self.case.unordered:
            value = json.loads(json.dumps(value), object_hook=lambda found: {
                key: sorted(item.split("\n")) if isinstance(item, str) else item for key, item in found.items()})
        self.records.append((self.normal(label), value))
        return value

    @property
    def mcp(self):
        return self.box.sessions[-1] if self.box.sessions else self.new_session()

    def new_session(self):
        return self.box.mcp()

    def start(self, tool, **arguments):
        return self.mcp.start(tool, **arguments)

    def answer(self, call, label, timeout=PATIENCE, keep=lambda reply: reply):
        """Records the message that answers `call` and returns its text as it was sent."""
        result = self.mcp.result(call, timeout)
        try:
            sent = result["content"][0]["text"]
        except (KeyError, IndexError, TypeError):
            sent = ""
        self.record(label, self.normal(keep(result)))
        return sent

    def call(self, tool, label=None, **arguments):
        label = label or f"{tool} {json.dumps(self.normal(arguments), ensure_ascii=False)[:300]}"
        return self.answer(self.start(tool, **arguments), label)

    def exec(self, command, label=None, **arguments):
        return self.call("exec", label or f"exec {command[:300]!r} {self.normal(arguments) or ''}", command=command,
                         **{"cwd": self.dir, **arguments})

    def job(self, action, label=None, **arguments):
        return self.call("job", label, action=action, **arguments)

    def quiet_job(self, **arguments):
        """A job call that is not compared."""
        return self.mcp.call("job", **arguments)[0]

    def until(self, job, marker, limit=15):
        """Waits for the job and records its last output only."""
        wait_until(limit, lambda: marker in self.quiet_job(action="output", id=job))
        return self.job("output", id=job, tail=200)

    def cli(self, args, label=None, input=None, env=None, cwd=None, exe=None):
        code, out, err = self.box.run(args, exe=exe, input=input, env=env, cwd=cwd or self.dir, timeout=PATIENCE)
        self.record(label or "axish " + " ".join(map(str, self.normal(args)))[:300],
                    {"code": code, "stdout": self.normal(out), "stderr": self.normal(err)})
        return out

    def protocol(self, data, label, order=False):
        """Everything that a session prints for these bytes, then the end of its stdin."""
        process = self.box.popen(["--mcp"], stdin=subprocess.PIPE, cwd=self.dir)
        out, err = process.communicate(data if isinstance(data, bytes) else data.encode("utf-8"), PATIENCE)
        found = []
        for line in out.split(b"\n"):
            if line:
                try:
                    found.append(json.loads(line))
                except ValueError:
                    found.append("not JSON: " + text(line))
        if not order:  # calls run at the same time
            found.sort(key=lambda message: json.dumps(message, sort_keys=True))
        self.record(label, {"code": process.returncode, "stdout": self.normal(found), "stderr": self.normal(text(err))})

    def timed(self, label, limit, run):
        begin = time.monotonic()
        value = run()
        self.record(label, Took(time.monotonic() - begin, limit))
        return value


class Took(tuple):
    """A duration and its limit. Late is only a build that needs far more than the other one: the
    machine can be busy, and then both are slow."""

    def __new__(cls, *values):
        return super().__new__(cls, values)

    def __eq__(self, new):
        return isinstance(new, Took) and (new[0] <= new[1] or new[0] < 2 * self[0])

    def __ne__(self, new):
        return not self == new

    def __repr__(self):
        return f"{self[0]:.1f} s of {self[1]} s"


def difference(old, new, where=""):
    """The first place where two recorded values differ, as three short lines, or None."""
    if old == new:
        return None
    if isinstance(old, dict) and isinstance(new, dict):
        for key in [*old, *(key for key in new if key not in old)]:
            if key not in old or key not in new:
                return where + f".{key}", repr(old.get(key, "(absent)"))[:300], repr(new.get(key, "(absent)"))[:300]
            found = difference(old[key], new[key], f"{where}.{key}")
            if found:
                return found
    if isinstance(old, list) and isinstance(new, list):
        for number, (a, b) in enumerate(zip(old, new)):
            found = difference(a, b, f"{where}[{number}]")
            if found:
                return found
        return where, f"{len(old)} items", f"{len(new)} items: {(old + new)[min(len(old), len(new))]!r}"[:400]
    if isinstance(old, str) and isinstance(new, str):
        at = next((i for i, (a, b) in enumerate(zip(old, new)) if a != b), min(len(old), len(new)))
        line = old.count("\n", 0, at) + 1
        start = max(0, at - 40)
        return f"{where} line {line}", repr(old[start:at + 160]), repr(new[start:at + 160])
    return where, repr(old)[:300], repr(new)[:300]


def compare(case, old, new):
    """The differences of a case: all of a table, or the first of a sequence of steps."""
    found = []
    for number in range(max(len(old), len(new))):
        a = old[number] if number < len(old) else ("(nothing)", None)
        b = new[number] if number < len(new) else ("(nothing)", None)
        if a != b or a[0] == ENDED_EARLY:  # on both sides: the case itself is wrong
            label = a[0] if a[0] == b[0] else f"{a[0]} / {b[0]}"
            found.append((label, *(difference(a[1], b[1]) or ("", f"{a[0]}: {a[1]}"[:600], f"{b[0]}: {b[1]}"[:600]))))
            if not case.rows:
                break
    return found


def real_use(folders):
    """The lines of real_use.txt; `⏎` is a new line inside a command."""
    with open(os.path.join(HERE, "real_use.txt"), encoding="utf-8") as f:
        commands = [line.rstrip("\n").replace("⏎", "\n") for line in f if line.strip() and not line.startswith("##")]

    def add(folder, part, commands):
        def run(side):
            for command in commands:
                side.exec(command, label=f"{command!r}", cwd=folder)
        CASES.append(Case("real", f"{os.path.basename(folder)}_{part}", run, rows=True))

    for folder in map(os.path.abspath, folders):
        for part in range(0, len(commands), 50):
            add(folder, f"{part + 1:03}", commands[part:part + 50])


def main():
    import cases_cli, cases_jobs, cases_mcp, cases_shell  # noqa: E401, F401
    parser = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    parser.add_argument("exes", nargs="*", metavar="old.exe new.exe [cases]")
    parser.add_argument("--list", action="store_true", help="print the names of the cases")
    parser.add_argument("--folder", action="append", default=[], help="a checkout for the group `real`")
    parser.add_argument("--show", action="store_true", help="print what the old build answers")
    parser.add_argument("--max", type=int, default=0, help="print at most this number of differences")
    options = parser.parse_args()
    if options.folder:
        real_use(options.folder)
    if options.list:
        print("\n".join(case.name for case in CASES))
        return 0
    if len(options.exes) < 2:
        parser.error("two exes are needed")
    wanted = options.exes[2:]
    chosen = [case for case in CASES if not wanted or any(word == case.group or word in case.name for word in wanted)]
    if not chosen:
        parser.error("no such case; see --list")

    # Under the same name in folders of the same length: the name of the exe chooses what it does.
    base = os.path.join(SCRATCH, f"sides{os.getpid():05}")
    sides = []
    for letter, exe in zip("ab", options.exes[:2]):
        copy = os.path.join(base, letter, "axish.exe")
        os.makedirs(os.path.dirname(copy))
        shutil.copyfile(exe, copy)
        version = text(subprocess.run([copy, "--version"], capture_output=True).stdout).split()[-1]
        sides.append(Side(letter, copy, version))

    compared = different = 0
    begin = time.monotonic()
    try:
        with ThreadPoolExecutor(2) as pool:
            for case in chosen:
                old, new = pool.map(lambda side: side.run(case), sides)
                compared += max(len(old), len(new))
                if options.show:
                    print(f"## {case.name}")
                    for label, value in old:
                        shown = repr(value) if isinstance(value, (str, Took)) else json.dumps(value, ensure_ascii=False)
                        print(f"{label}\n    {shown[:600]}")
                for label, where, a, b in compare(case, old, new):
                    different += 1
                    if not options.max or different <= options.max:
                        print(f"{case.name}: {label}\n    at  {where or '(whole)'}\n    old {a}\n    new {b}", flush=True)
    finally:
        for side in sides:
            side.close()
        remove_tree(base)
    print(f"{len(chosen)} cases, {compared} comparisons, {different} different, {time.monotonic() - begin:.0f} s")
    return 1 if different else 0


if __name__ == "__main__":
    # The case files import this module by name.
    sys.modules["side_by_side"] = sys.modules["__main__"]
    sys.exit(main())
