# AGENTS.md — `axish` Repository Guidelines

`axish` is a performance-critical, Windows-native Rust shell and MCP server built for AI coding agents. Every change must preserve low latency, deterministic AXI output, and strict Windows process/pipe safety.

## Workspace Map

- `crates/axish-core` — AXI sanitization, deterministic truncation, spill logs (`%LOCALAPPDATA%\axish\logs`), IPC framing, and `stats`.
- `crates/axish-win32` — Win32 Job Objects, Named Pipes, pipe-drain process runner, shim resolver, and Restart Manager (`RmGetList`).
- `crates/axish-builtins` — In-process `rg` (`ignore`, `grep-searcher`, `grep-regex`), in-memory coreutils, and simple PowerShell translation.
- `crates/axish-pypool` — Warm one-shot Python worker pool (`worker.py` + pool manager).
- `crates/axish-daemon` — Concurrent Named Pipe daemon and `deno_task_shell` evaluator.
- `crates/axish-cli` — Entrypoint (`-c`, `-Command`, `--mcp`, `log`, `stats`, `bench`, `install`, `daemon stop`, `shim install`).

## Non-Negotiable Invariants

1. **Zero `stdout` pollution in `--mcp` mode**
   - `crates/axish-cli/src/mcp.rs` must emit ONLY valid JSON-RPC frames to `stdout`. Any logs or diagnostics belong on `stderr` or in files.
   - `initialize` and `tools/list` must respond in `<50 ms` without waiting for daemon startup or Python warm-up.
   - `tools/call` must route through the shared `axishd` daemon over Named Pipe rather than spawning private per-session Python pools.

2. **Named Pipe concurrency and fast auto-start**
   - The daemon must create and listen on the Named Pipe before background warm-up tasks run.
   - Always pre-create the next pipe instance (`spare_pipe`) before dispatching a connection handler, and never call `DisconnectNamedPipe` before the client finishes draining the response.
   - Client connections must retry `ERROR_PIPE_BUSY` with short backoff and fail fast on `ERROR_FILE_NOT_FOUND` to trigger auto-start.

3. **Shim anti-loop protection**
   - Any fallback from an in-process builtin or shim (`rg.exe`, `python.exe`) to a real system binary MUST skip the shim directory and any copy/hardlink of `current_exe()`. Never risk recursive fork loops.

4. **Strict Python worker isolation**
   - Workers are strictly one-shot (execute once, terminate via `os._exit`, replenish asynchronously on checkout). Never reuse a Python interpreter across invocations.
   - Pool keys must isolate by `(real_python_exe, VIRTUAL_ENV, PYTHONPATH)`.
   - `worker.py` must write protocol responses to a duplicated dedicated FD (`os.dup`), never relying solely on `sys.stdout = io.StringIO()`, so subprocesses and C extensions cannot corrupt the JSON response.

5. **Guaranteed process-tree cleanup and deadlock-free pipes**
   - External commands must run inside a Win32 Job Object configured with `JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE`.
   - Always drain `stdout` and `stderr` concurrently to avoid 4 KB Windows pipe buffer deadlocks.
   - Non-interactive execution by default (`stdin = NUL` when no pipeline input exists).

6. **Transparent fallback over partial emulation**
   - Builtins (`rg`, coreutils, `pwsh`, `python`) are optimistic fast-paths. Any unsupported flag or edge case must delegate transparently to the real binary rather than failing or silently altering semantics.

7. **Safe Windows binary upgrades**
   - `axish install` targets `%LOCALAPPDATA%\axish\bin\axish.exe` (never point MCP configs at `target\release\axish.exe`). Preserve rename-to-`.old` swap behavior so upgrades work even while MCP servers are active.

## Verification Checklist

Run before finishing any change:

```powershell
cargo test --workspace
cargo build --release
.\target\release\axish.exe bench
```

- Always benchmark `--release` binaries (never `debug`).
- Add regression tests for any bug fix touching Win32 pipes, Job Objects, `RmGetList`, `worker.py` FD isolation, shim fallback, or `rg` output/exit-code parity.
- Never commit personal paths, `.bak` files, or local `logs/` artifacts.
