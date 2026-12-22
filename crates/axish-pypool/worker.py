"""Warm Python process that runs one program and exits, exactly as `python` would.

It starts with the interpreter flags of the request, imports common modules, writes `R` to stdout
and waits. The daemon then sends a length, a JSON job and the stdin of the program. The worker
writes `S` right before the program starts: without that byte the daemon knows that it did not run.

From there the process belongs to the program: its stdout, stderr, stdin and exit code are the real
ones, and the interpreter shuts down normally, so threads finish and `atexit` handlers run.
"""

import json
import os
import sys

# Modules that most agent scripts import. Loading them is most of the start-up time.
import collections, csv, glob, hashlib, itertools, pathlib, re, shutil, struct, subprocess, tempfile  # noqa: E401,F401


def _read(size):
    data = b""
    while len(data) < size:
        chunk = os.read(0, size - len(data))
        if not chunk:
            os._exit(0)  # The daemon dropped this worker.
        data += chunk
    return data


def _prepare(job):
    """Applies the job to the process. Returns the source, its file name and its namespace."""
    import types

    os.chdir(job["cwd"])
    for key in job["env_unset"]:
        os.environ.pop(key, None)
    os.environ.update(job["env_set"])

    main = types.ModuleType("__main__")
    main.__builtins__ = __builtins__
    mode, target = job["mode"], job["target"]
    folder = ""
    if mode == "file":
        name = os.path.abspath(target)
        folder = os.path.dirname(name)
        main.__file__ = name
        with open(name, "rb") as script:
            source = script.read()
    elif mode == "stdin":
        name, source = "<stdin>", sys.stdin.buffer.read()
        if job["argv"][0] == "-":
            folder = os.getcwd()
    else:
        name, source = "<string>", target
        if sys.version_info >= (3, 14):
            import textwrap

            source = textwrap.dedent(source)

    sys.argv = job["argv"]
    # Python puts the folder of the program first, unless `-I` or `-P` forbids it.
    if not (sys.flags.isolated or getattr(sys.flags, "safe_path", False)):
        sys.path[0] = folder
    sys.modules["__main__"] = main
    return source, name, main.__dict__


def _run():
    os.write(1, b"R")
    job = json.loads(_read(int.from_bytes(_read(4), "little")))
    os.write(1, b"S")
    source, name, namespace = _prepare(job)
    try:
        code = compile(source, name, "exec", dont_inherit=True)
        if job["mode"] == "code" and sys.version_info >= (3, 13):
            import linecache

            linecache._register_code(code, source, name)  # Tracebacks show the lines of `-c`.
        exec(code, namespace)
    except SystemExit:
        raise
    except BaseException as error:
        # Show the traceback of the program, without the frames of this file.
        trace = error.__traceback__
        while trace is not None and trace.tb_frame.f_globals is globals():
            trace = trace.tb_next
        sys.excepthook(type(error), error.with_traceback(trace), trace)
        status = 130 if isinstance(error, KeyboardInterrupt) else 1
        del error, trace
        sys.exit(status)


_run()
