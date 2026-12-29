# AGENTS.md — `axish` Repository Guidelines

`axish` is a performance-critical, Windows-native Rust shell and MCP server built for AI coding agents. Every change must preserve low latency, deterministic AXI output, and strict Windows process/pipe safety.

## Workspace Map

- `crates/axish-core` — AXI sanitization, deterministic truncation, spill logs (`%LOCALAPPDATA%\axish\logs`), shell environment policy (`env_policy.rs`), IPC framing, and `stats`.
- `crates/axish-win32` — Win32 Job Objects, Named Pipes, pipe-drain and native ConPTY process runners, shim resolver, and Restart Manager (`RmGetList`).
- `crates/axish-builtins` — In-process `rg` (`ignore`, `grep-searcher`, `grep-regex`), `grep` / `sed -n` / `cut -c` (`text.rs`), in-memory coreutils (`fs.rs`), `find` (`find.rs`), the file list cache of the daemon (`walk_cache.rs`; contents are in `axish-win32/src/file_cache.rs`), the trigram index and remembered results over both (`tree_index.rs`), folder reads on several threads (`folders.rs`), and simple PowerShell translation.
- `crates/axish-pypool` — Warm one-shot Python worker pool (`worker.py` + pool manager).
- `crates/axish-daemon` — Concurrent Named Pipe daemon, `deno_task_shell` evaluator (`shell.rs`: one deadline per command line, cancel flag), Git Bash routing (`gitbash.rs`) and its pool of waiting one-shot bash processes (`bashpool.rs`), the waiting `pwsh` (`pwshpool.rs`), heredocs as pipelines (`heredoc.rs`), and file-backed background jobs with per-job supervisors (`jobs.rs`).
- `crates/axish-cli` — Entrypoint (`-c`, `-Command`, `--mcp`, `job`, `log`, `stats`, `config`, `bench`, `install`, `uninstall`, `daemon`, `shim`). `hook claude` is a retired no-op.

## How a Command Line Is Routed

`eval_posix_command` in `shell.rs` decides once per line, in this order:

1. Blocklist and `allowed_directories` checks.
2. Explicit shell dispatch when per-call `shell` or `config.default_shell` is `bash`, `pwsh`, `powershell`, `cmd` (verbatim `cmd.exe /D /S /C`), or internal `pwsh-auto` (used by non-trivial CLI `-Command` scripts to prefer `pwsh` and fall back to `powershell` via `pwshpool`), failing fast with `[AXI: shell_not_found]` (exit code 127) if the requested binary is absent.
3. In `auto` mode, `fastline.rs` answers lines that need Git Bash (or start with `jq`) when every command is in its read-only tables. It writes nothing, so any doubt declines and the next steps run the whole line.
4. Then Git Bash, when the line parses but `gitbash::needs_bash` finds something that the evaluator runs differently, or when it does not parse and `gitbash::looks_like_powershell` is false.
5. `pwsh`, for PowerShell only.
6. The in-process evaluator. A builtin that declines (`BuiltinOutcome::Fallback`) runs the real tool: from Git Bash for GNU tools, else from PATH.

## Non-Negotiable Invariants

1. **Zero `stdout` pollution in `--mcp` mode**
   - `crates/axish-cli/src/mcp.rs` must emit ONLY valid JSON-RPC frames to `stdout`. Any logs or diagnostics belong on `stderr` or in files.
   - `initialize` and `tools/list` must respond in `<50 ms` without waiting for daemon startup or Python warm-up.
   - `tools/call` must route through the shared `axishd` daemon over Named Pipe rather than spawning private per-session Python pools.
   - Each `tools/call` runs on its own thread. A `notifications/cancelled` request sends `Cancel` to the daemon and gets no response. A `Cancel` that arrives before its `ExecShell` stays armed for 60 s.

2. **Named Pipe concurrency and fast auto-start**
   - The daemon must create and listen on the Named Pipe before background warm-up tasks run.
   - Always pre-create the next pipe instance (`spare_pipe`) before dispatching a connection handler, and never call `DisconnectNamedPipe` before the client finishes draining the response.
   - Client connections must retry `ERROR_PIPE_BUSY` with short backoff and fail fast on `ERROR_FILE_NOT_FOUND` to trigger auto-start.
   - Never run a request twice. The daemon sends `REQUEST_STARTED` right before it executes a request; only a request without that byte (`RpcError::NotStarted`) may be sent again or run in-process. `RpcError::MaybeStarted` is reported to the caller.
   - The pipe name contains the build id, so each build has its own daemon and an upgrade stops none. A daemon exits (`Shutdown` or idle timeout) only when no request is running.

3. **Shim anti-loop protection**
   - Any fallback from an in-process builtin or shim (`rg.exe`, `python.exe`) to a real system binary MUST skip the shim directory and any copy/hardlink of `current_exe()`. Never risk recursive fork loops.

4. **Strict Python worker isolation**
   - Workers are strictly one-shot: one program, then the normal shutdown of the interpreter, so threads finish and `atexit` runs. Never reuse a Python interpreter across invocations.
   - Pool keys must isolate by interpreter, `VIRTUAL_ENV`, `PYTHONPATH` and flags. The interpreter is the one that the command names on its own PATH.
   - A worker writes one byte (`S`) right before the program starts. Only a worker that ended without it may be replaced by a normal `python.exe`: a started program never runs twice.
   - After that byte, stdout, stderr, stdin and the exit code belong to the program. `worker.py` writes nothing else, and a traceback must not show its frames.

**Waiting bash processes are one-shot and never change a result** (`bashpool.rs`)
- A worker starts with exactly the environment of one caller and serves only the same one. It waits in the folder of `bash.exe`, never in a caller's folder, which it would keep locked.
- Its main thread is suspended while it waits, so that Cygwin does not poll the pipe for up to 16 ms. Never suspend the whole process: `ps` of another bash then waits about 1 s for each worker.
- It writes `S` right before the script. Only a script without it may start again in a new bash.
- A new environment variable that changes how bash starts goes in `needs_own_start`.

   - The waiting `pwsh` (`pwshpool.rs`) follows the same rules: at most one, nothing before the first PowerShell line, one script, stdin NUL, idle in the root of the system drive, `S` right before the script. It dot-sources the script, so a script that can see that goes in `can_tell`. Compare it with a normal start in `a_waiting_pwsh_answers_like_one_that_starts`. Node has no waiting process: a warm `node -e` prints other stack frames and another `typeof module`.

5. **Guaranteed process-tree cleanup and deadlock-free pipes**
   - External commands must run inside a Win32 Job Object configured with `JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE`.
   - Always drain `stdout` and `stderr` concurrently to avoid 4 KB Windows pipe buffer deadlocks.
   - Non-interactive execution by default (`stdin = NUL` when no pipeline input exists).

6. **Transparent fallback over partial emulation**
   - Never send bash text to PowerShell: it can answer with wrong output and exit code 0. `gitbash.rs` decides; a new construct or tool that the evaluator gets wrong goes in its tables with a case in `bash_syntax_and_gnu_tools_give_the_same_result_as_git_bash`.
   - `text.rs` must print byte for byte what GNU grep 3.0, sed 4.9 and cut 8.32 of Git for Windows print. When a flag, a regex construct or a file has other rules, decline instead of guessing. Record new expected values from the real tool.
   - Check changes to the evaluator against Git Bash with `bench/git_bash_parity.py`, which also takes a file with real read-only commands: a wrong result with exit code 0 is the worst failure of this project.
   - `exit`, `&&`, `||`, subshells, word splitting and unexported variables follow bash. `cd x || exit 1; rm -rf y` depends on it. Cases go in `control_flow_and_variables_work_like_bash`.
   - Programs start with exactly the environment of the caller, and `resolve_program` finds them with the caller's PATH and folder. Never read PATH or the current folder of the daemon for a command.
   - Builtins (`rg`, coreutils, `pwsh`, `python`) are optimistic fast-paths. Any unsupported flag or edge case must delegate transparently to the real binary rather than failing or silently altering semantics.

   - `walk_cache.rs` keeps names only: NTFS does not report a write through an open handle, so directory notifications and file times must never guard contents. A list is used only after the pending changes are read, and a folder is watched at the root of its Git repository, so that folders inside it can still be renamed.
   - `tree_index.rs` answers from memory only for the very same kept list and, for results that read contents, while `FileCache::version` counts no removed content and every file of the list was kept. An ignore file in the folder is proven by the oplock of its content, not by the watch.
   - Nothing that only serves later commands delays a reply: file lists are kept by jobs that `run_deferred` starts after the daemon answered, and the content loader waits while a command is answered.
   - Idle memory is a requirement: after `CACHES_IDLE` the daemon keeps no file contents (ignore files excepted), index or result, and after `WORKERS_IDLE` no warm worker.
   - `file_cache.rs` keeps contents only under a granted read+handle oplock, and compares the name of the held file after a change of names (a POSIX rename over it breaks no oplock). Its guardian thread must never do I/O that can block: renames and deletes of other processes wait for it.

7. **Safe Windows binary upgrades**
   - `axish install` targets `%LOCALAPPDATA%\axish\bin\axish.exe` (never point MCP configs at `target\release\axish.exe`). Preserve rename-to-`.old` swap behavior so upgrades work even while MCP servers are active.

8. **Background jobs survive the daemon and never leak processes**
   - Each `background=true` job runs under a detached supervisor (`axish --job-host <dir> <id>`) that owns the job's Job Object; foreground `exec` calls promoted via `yield_ms` or `on_timeout="detach"` are supervised by an in-daemon thread that keeps the daemon alive until the job ends and enforces `owner_pid`, `job kill`, and optional `timeout_ms` ceilings. `job kill`, main-process exit, owner-session exit (MCP jobs without `persist`), and supervisor death terminate the whole tree.
   - Never write a job's environment to disk. Pass it through the supervisor's environment block (`spawn_detached_with_env`).
   - Job state lives in files (`<id>.json`, `.log`, `.lock`, `.kill`), never only in daemon memory. A held `<id>.lock` is the only liveness signal.
   - Job tests run the real binary (`crates/axish-cli/tests/jobs_e2e.rs`) with isolated `USERNAME` and `LOCALAPPDATA`.

## Verification Checklist

`rustup` automatically activates the Rust toolchain version pinned in `rust-toolchain.toml`. Run before finishing any change:

```powershell
rustup show active-toolchain
cargo fmt --all -- --check
cargo clippy --workspace --all-targets --locked -- -D warnings
cargo test --workspace --locked
cargo audit --file Cargo.lock
cargo build --release --locked
.\target\release\axish.exe bench
python bench\git_bash_parity.py target\release\axish.exe   # after a change to the evaluator, a builtin or gitbash.rs (also run in CI on every PR)
```

- Always benchmark `--release` binaries (never `debug`).
- Add regression tests for any bug fix touching Win32 pipes, Job Objects, `RmGetList`, `worker.py` FD isolation, shim fallback, or `rg` output/exit-code parity.
- Keep `README.md` and this file current in the same pull request that changes behavior. The npm page uses `README.md`, copied at release time.
- Never commit personal paths, `.bak` files, or local `logs/` artifacts.
