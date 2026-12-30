"""What the end-to-end tests and bench/side_by_side.py share: sandboxes, processes and an MCP client.

AXISH_EXE       the exe under test (default: ./axish.exe)
AXISH_TEST_DIR  where the scratch folders go (default: .blood/test in the repository)
"""
import contextlib
import ctypes
import itertools
import json
import os
import queue
import re
import shutil
import subprocess
import threading
import time
from ctypes import wintypes

ROOT = os.path.dirname(os.path.dirname(os.path.abspath(__file__)))
AXISH = os.path.abspath(os.environ.get("AXISH_EXE") or "axish.exe")
SCRATCH = os.path.abspath(os.environ.get("AXISH_TEST_DIR") or os.path.join(ROOT, ".blood", "test"))

_kernel = ctypes.WinDLL("kernel32", use_last_error=True)
_kernel.OpenProcess.restype = wintypes.HANDLE
_kernel.OpenProcess.argtypes = [wintypes.DWORD, wintypes.BOOL, wintypes.DWORD]
_kernel.WaitForSingleObject.argtypes = [wintypes.HANDLE, wintypes.DWORD]
_kernel.CloseHandle.argtypes = [wintypes.HANDLE]
_kernel.GetCurrentProcess.restype = wintypes.HANDLE
_kernel.CreateFileW.restype = wintypes.HANDLE
_kernel.CreateFileW.argtypes = [wintypes.LPCWSTR, wintypes.DWORD, wintypes.DWORD, wintypes.LPVOID, wintypes.DWORD,
                                wintypes.DWORD, wintypes.HANDLE]
_kernel.SetPriorityClass.argtypes = [wintypes.HANDLE, wintypes.DWORD]
_kernel.CreateToolhelp32Snapshot.restype = wintypes.HANDLE
# Children inherit it: the machine is in use while the tests run.
_kernel.SetPriorityClass(_kernel.GetCurrentProcess(), 0x4000)  # BELOW_NORMAL_PRIORITY_CLASS
_sequence = itertools.count()


class _JobLimits(ctypes.Structure):  # JOBOBJECT_EXTENDED_LIMIT_INFORMATION
    _fields_ = [("times", ctypes.c_int64 * 2), ("flags", wintypes.DWORD), ("sets", ctypes.c_size_t * 2),
                ("processes", wintypes.DWORD), ("affinity", ctypes.c_size_t), ("classes", wintypes.DWORD * 2),
                ("io", ctypes.c_uint64 * 6), ("memory", ctypes.c_size_t * 4)]


def contain(limit=100):
    """Puts this process and all it starts in a job that ends with it. A build that starts itself without
    end stops at `limit` processes, and an interrupted run leaves no daemon behind."""
    _kernel.CreateJobObjectW.restype = wintypes.HANDLE
    _kernel.SetInformationJobObject.argtypes = [wintypes.HANDLE, ctypes.c_int, wintypes.LPVOID, wintypes.DWORD]
    _kernel.AssignProcessToJobObject.argtypes = [wintypes.HANDLE, wintypes.HANDLE]
    limits = _JobLimits(flags=0x2008, processes=limit)  # KILL_ON_JOB_CLOSE | ACTIVE_PROCESS
    job = _kernel.CreateJobObjectW(None, None)
    if not (job and _kernel.SetInformationJobObject(job, 9, ctypes.byref(limits), ctypes.sizeof(limits))
            and _kernel.AssignProcessToJobObject(job, _kernel.GetCurrentProcess())):
        raise ctypes.WinError(ctypes.get_last_error())
    return job  # never closed: Windows does it when this process ends


_job = contain()

# The variables a program of Windows needs, and nothing personal: a failing test prints outputs.
_BASE = {"ALLUSERSPROFILE", "COMMONPROGRAMFILES", "COMMONPROGRAMFILES(X86)", "COMPUTERNAME", "COMSPEC", "NUMBER_OF_PROCESSORS",
         "OS", "PATH", "PATHEXT", "PROCESSOR_ARCHITECTURE", "PROGRAMDATA", "PROGRAMFILES", "PROGRAMFILES(X86)",
         "PROGRAMW6432", "SYSTEMDRIVE", "SYSTEMROOT", "WINDIR"}


def base_env():
    """The environment of a program that Windows starts: no Git Bash session, no installed axish."""
    env = {name: value for name, value in os.environ.items() if name.upper() in _BASE}
    for name in env:
        if name.upper() == "PATH":
            env[name] = ";".join(folder for folder in env[name].split(";") if not re.search(
                r"\\usr\\bin|\\mingw64\\|\\axish\\", folder.rstrip("\\") + "\\", re.I))
    return env


def process_alive(pid):
    handle = _kernel.OpenProcess(0x100000, False, pid)  # SYNCHRONIZE
    if not handle:
        return False
    try:
        return _kernel.WaitForSingleObject(handle, 0) != 0
    finally:
        _kernel.CloseHandle(handle)


class _Entry(ctypes.Structure):
    _fields_ = [("size", wintypes.DWORD), ("usage", wintypes.DWORD), ("pid", wintypes.DWORD),
                ("heap", ctypes.c_size_t), ("module", wintypes.DWORD), ("threads", wintypes.DWORD),
                ("parent", wintypes.DWORD), ("priority", wintypes.LONG), ("flags", wintypes.DWORD),
                ("name", ctypes.c_wchar * 260)]


def processes():
    """{pid: (parent pid, exe name)} of the whole machine."""
    snapshot = wintypes.HANDLE(_kernel.CreateToolhelp32Snapshot(2, 0))
    entry, found = _Entry(size=ctypes.sizeof(_Entry)), {}
    more = _kernel.Process32FirstW(snapshot, ctypes.byref(entry))
    while more:
        found[entry.pid] = (entry.parent, entry.name)
        more = _kernel.Process32NextW(snapshot, ctypes.byref(entry))
    _kernel.CloseHandle(snapshot)
    return found


@contextlib.contextmanager
def held(path, share=0, access=0xC0000000):
    """Keeps a file open, by default in the way that lets no other process open it."""
    handle = _kernel.CreateFileW(path, access, share, None, 4, 0, None)  # OPEN_ALWAYS
    if handle in (None, wintypes.HANDLE(-1).value):
        raise ctypes.WinError(ctypes.get_last_error())
    try:
        yield
    finally:
        _kernel.CloseHandle(handle)


def text(data):
    return data.decode("utf-8", "replace")


def wait_until(limit, ready, step=0.05):
    deadline = time.monotonic() + limit
    while time.monotonic() < deadline:
        if ready():
            return True
        time.sleep(step)
    return ready()


def header_pid(reply):
    found = re.search(r"· pid (\d+)", reply)
    assert found, "no pid in: " + reply
    return int(found[1])


def remove_tree(path):
    # The prefix reaches files with names of devices: `> NUL` in bash makes a file. A process that just
    # ended can hold its folder for a moment.
    full = "\\\\?\\" + os.path.abspath(path)
    wait_until(5, lambda: shutil.rmtree(full, ignore_errors=True) or not os.path.exists(full))


class Sandbox:
    """Its own USERNAME gives the exe its own daemon pipe, its own LOCALAPPDATA its own data."""

    def __init__(self, tag, exe=AXISH, env=None, user=None):
        self.exe = exe
        self.user = user or f"axishtest{tag}{os.getpid()}x{next(_sequence)}"
        self.root = os.path.join(SCRATCH, self.user)
        self.data, self.home, self.work, temp = (
            os.path.join(self.root, name) for name in ("data", "home", "work", "temp"))
        for folder in (self.data, self.home, self.work, temp):
            os.makedirs(folder, exist_ok=True)
        self.env = {**base_env(), "USERNAME": self.user, "LOCALAPPDATA": self.data, "USERPROFILE": self.home,
                    "APPDATA": os.path.join(self.home, "AppData", "Roaming"), "TEMP": temp, "TMP": temp,
                    **(env or {})}
        self.env = {name: value for name, value in self.env.items() if value is not None}
        self.exes = [exe]
        self.sessions = []

    def __enter__(self):
        return self

    def __exit__(self, *_):
        for session in self.sessions:
            session.close()
        for exe in self.exes:
            if os.path.exists(exe):
                self.run(["job", "kill", "all"], exe=exe)
                self.run(["daemon", "stop"], exe=exe)
        remove_tree(self.root)

    def popen(self, args, exe=None, env=None, **options):
        options = {"stdin": subprocess.DEVNULL, "stdout": subprocess.PIPE, "stderr": subprocess.PIPE,
                   "cwd": self.work, **options}
        return subprocess.Popen([exe or self.exe, *args], env={**self.env, **(env or {})}, **options)

    def run(self, args, exe=None, env=None, input=None, timeout=60, cwd=None):
        """(exit code, stdout, stderr)"""
        process = self.popen(args, exe, env, cwd=cwd or self.work,
                             stdin=subprocess.DEVNULL if input is None else subprocess.PIPE)
        try:
            out, err = process.communicate(input, timeout)
        except subprocess.TimeoutExpired:
            process.kill()
            process.communicate()
            raise
        return process.returncode, text(out), text(err)

    def mcp(self, exe=None, env=None, cwd=None, args=("--mcp",)):
        session = Mcp(self.popen(args, exe, env, cwd=cwd or self.work, stdin=subprocess.PIPE,
                                 stderr=subprocess.DEVNULL))
        self.sessions.append(session)
        return session

    def config(self, **values):
        path = os.path.join(self.data, "axish", "config.json")
        os.makedirs(os.path.dirname(path), exist_ok=True)
        with open(path, "w", encoding="utf-8") as f:
            json.dump(values, f)

    def files(self):
        for folder, _, names in os.walk(self.data):
            for name in names:
                yield os.path.join(folder, name)


class Mcp:
    """An `axish --mcp` session. Every line of its stdout must be one JSON-RPC message."""

    def __init__(self, process):
        self.process = process
        self.next_id = 1
        self.lines = queue.Queue()
        self.kept = {}
        threading.Thread(target=self._read, daemon=True).start()

    def _read(self):
        with self.process.stdout as stdout:
            for line in stdout:
                self.lines.put(line)
        self.lines.put(None)

    def send_raw(self, line):
        self.process.stdin.write(line if isinstance(line, bytes) else line.encode("utf-8"))
        self.process.stdin.flush()

    def send(self, message):
        self.send_raw(json.dumps(message, ensure_ascii=False) + "\n")

    def receive(self, timeout=60):
        """The next message as sent, or None at the end of the stream."""
        line = self.lines.get(timeout=timeout)
        return None if line is None else json.loads(line)

    def start(self, tool, **arguments):
        """Sends a call and returns its id, for calls that run at the same time."""
        call, self.next_id = self.next_id, self.next_id + 1
        self.send({"jsonrpc": "2.0", "id": call, "method": "tools/call",
                   "params": {"name": tool, "arguments": arguments}})
        return call

    def result(self, call, timeout=60):
        while call not in self.kept:
            reply = self.receive(timeout)
            assert reply is not None, "the MCP server closed its output"
            self.kept[reply.get("id")] = reply
        reply = self.kept.pop(call)
        return reply.get("result", reply)

    def call(self, tool, **arguments):
        """(text, isError)"""
        result = self.result(self.start(tool, **arguments))
        return result["content"][0]["text"], result.get("isError", False)

    def close(self):
        self.process.kill()
        self.process.wait()
        self.process.stdin.close()


def build_id(sandbox, exe=None):
    code, out, err = sandbox.run(["daemon", "start"], exe=exe)
    assert code == 0, out + err
    out = sandbox.run(["daemon", "status"], exe=exe)[1]
    sandbox.run(["daemon", "stop"], exe=exe)
    return re.search(r"build ([^\s)]+)", out)[1]


def copy_with_build_id(identity, tag, target, exe=AXISH):
    """Copies the exe as another build, which is what an older release looks like, and returns its id."""
    with open(exe, "rb") as f:
        data = f.read()
    blank = re.search(rb"(\d+\.\d+\.\d+-)(@+)", data)
    if blank:  # a build without a stamp: its id comes from the time of the file
        stamp = blank[1] + (tag.encode() * len(blank[2]))[:len(blank[2])]
        old, new, other = blank[0], stamp, stamp.decode()
    else:
        # An optimizing compiler loads the id as two overlapping numbers of eight bytes, so only the
        # first eight are certain to be together.
        old, new, other = identity[:8].encode(), (tag + identity[3:8]).encode(), tag + identity[3:]
    assert old in data, f"build id {identity} not found in {exe}"
    with open(target, "wb") as f:
        f.write(data.replace(old, new))
    return other
