import base64
import io
import json
import os
import runpy
import sys
import tempfile

# Pre-import stdlib modules commonly used by agent scripts
import collections, csv, glob, hashlib, itertools, pathlib, re, shutil, struct, subprocess  # noqa: E401,F401


def main() -> None:
    # Duplicate FD 1 onto a private protocol descriptor before redirecting FD 1/2
    proto_fd = os.dup(1)
    proto_out = os.fdopen(proto_fd, "w", encoding="utf-8", closefd=True)

    # Signal readiness after stdlib pre-imports complete
    proto_out.write('{"ready":true}\n')
    proto_out.flush()

    raw_job = sys.stdin.readline()
    if not raw_job:
        os._exit(0)

    job = json.loads(raw_job)
    cwd = job.get("cwd")
    if cwd:
        os.chdir(cwd)

    # Apply incremental env delta against worker's baseline environment
    for key in job.get("env_unset") or ():
        os.environ.pop(key, None)
    env_set = job.get("env_set")
    if env_set:
        os.environ.update(env_set)
    # Fallback compatibility if full env was ever provided
    full_env = job.get("env")
    if full_env:
        os.environ.clear()
        os.environ.update(full_env)

    # Ensure AXI UTF-8 defaults
    os.environ.setdefault("PYTHONUTF8", "1")
    os.environ.setdefault("PYTHONIOENCODING", "utf-8")

    sys.argv = job["argv"]

    # Isolate OS FD 0, 1, 2 so child subprocesses and C extensions cannot corrupt proto_out
    in_tmp = None
    stdin_b64 = job.get("stdin_b64")
    if stdin_b64 is not None:
        in_tmp = tempfile.TemporaryFile()
        in_tmp.write(base64.b64decode(stdin_b64))
        in_tmp.flush()
        in_tmp.seek(0)
        os.dup2(in_tmp.fileno(), 0)
    else:
        devnull_fd = os.open(os.devnull, os.O_RDONLY)
        os.dup2(devnull_fd, 0)
        os.close(devnull_fd)
    sys.stdin = io.TextIOWrapper(os.fdopen(0, "rb", closefd=False), encoding="utf-8", errors="replace")

    out_tmp = tempfile.TemporaryFile()
    err_tmp = tempfile.TemporaryFile()
    try:
        sys.stdout.flush()
    except Exception:
        pass
    try:
        sys.stderr.flush()
    except Exception:
        pass
    os.dup2(out_tmp.fileno(), 1)
    os.dup2(err_tmp.fileno(), 2)
    sys.stdout = io.TextIOWrapper(os.fdopen(1, "wb", closefd=False), encoding="utf-8", errors="replace", write_through=True)
    sys.stderr = io.TextIOWrapper(os.fdopen(2, "wb", closefd=False), encoding="utf-8", errors="replace", write_through=True)

    exit_code = 0
    try:
        if job["mode"] == "file":
            target = job["target"]
            script_dir = os.path.dirname(os.path.abspath(target))
            if script_dir not in sys.path:
                sys.path.insert(0, script_dir)
            runpy.run_path(target, run_name="__main__")
        elif job["mode"] == "code":
            code_obj = compile(job["target"], "<string>", "exec")
            exec(code_obj, {"__name__": "__main__", "__builtins__": __builtins__})
    except SystemExit as exc:
        if isinstance(exc.code, int):
            exit_code = exc.code
        elif exc.code is None:
            exit_code = 0
        else:
            sys.stderr.write(str(exc.code) + "\n")
            exit_code = 1
    except Exception:
        import traceback
        traceback.print_exc(file=sys.stderr)
        exit_code = 1

    try:
        sys.stdout.flush()
    except Exception:
        pass
    try:
        sys.stderr.flush()
    except Exception:
        pass

    out_tmp.seek(0)
    err_tmp.seek(0)
    stdout_bytes = out_tmp.read()
    stderr_bytes = err_tmp.read()

    response = {
        "exit_code": exit_code,
        "stdout": stdout_bytes.decode("utf-8", errors="replace"),
        "stderr": stderr_bytes.decode("utf-8", errors="replace"),
    }
    proto_out.write(json.dumps(response) + "\n")
    proto_out.flush()
    os._exit(0)


if __name__ == "__main__":
    main()
