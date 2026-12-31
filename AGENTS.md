# AGENTS.md — `axish` Repository Guidelines

`axish` is a Windows shell, daemon and MCP server for AI coding agents, written in Blood. Every change must keep latency low, output deterministic, and processes and pipes safe.

## Where the project is

- **1.0 (December 2026) is a rewrite in Blood.** Up to 0.7.0 it was Rust. There is no Rust left here: `git show v0.7.0:crates/...` has the old code, for a question about old behaviour.
- **The behaviour of 0.7.0 is the contract**: tools, arguments, messages, `config.json`, logs, jobs and statistics on disk. A difference is a bug unless it is in this list:
  - it equals Git Bash where 0.7.0 did not: `.*` and `[^a]` in globs, `ls -d */`, `rm \*.txt` (one file, not all), `mv` and `cp` refuse what bash refuses, `{01..03}`, the order of `2>&1`;
  - blocked commands are found behind `env`, `eval`, `xargs`, `sudo`, `call`, `iex`, quotes and redirections;
  - `rg -uu` shows hidden files, as the real one; stdin without input is a terminal for Python, as in a normal start;
  - settings of the agents keep their line ends and layout.
- **Known costs against 0.7.0:** the very same search repeated takes 0.05 ms more, and an idle daemon reserves about 18 MB instead of 13 (0.1 MB in RAM in both).
- **Release:** set the version in `app/package.blood`, `BUILD` in `core/messages.blood`, `VERSION` in `app/cli_help.blood` and both places in `npm/package.json`, merge, then push the tag `vX.Y.Z`. The Release workflow builds, tests, publishes the zip and npm. Nothing is published by hand. Push it as `refs/tags/vX.Y.Z` when a branch has the same name.
- **New versions of Blood arrive on their own.** A job of the owner opens the pull request `versoes-…` with the new compiler and a patch version, merges it when CI is green and pushes the tag. The compiler version is written only in `build.ps1`, with its checksum, and in `package.lock`.

## Map

One package per folder; each file starts with a comment that says what it holds.

- `win/` — Windows. `run.blood`: a process tree in a Job Object with one wait loop for all its pipes (no reader threads), `trees.blood`: the trees of a pipeline in one wait, `spill.blood`: output in memory, then on disk, `file_cache.blood`: contents under oplocks, `watch.blood`: changes of names, `programs.blood`: how a program is found, `pipe.blood`, `locks.blood`, `thread.blood`.
- `core/` — settings and environment policy, `guard.blood` (blocked commands, allowed folders), messages between client and daemon, output (`format*.blood`), logs, statistics.
- `search/` — `rg`, `find`, ignore rules, the kept lists and contents (`caches.blood`). `win/sieve.blood` tells which contents cannot hold a text.
- `tools/` — `grep`, `sed -n`, `cut -c`, coreutils, simple PowerShell.
- `shell/` — parser, routes (`gitbash.blood`), lines without a process (`fastline.blood`), evaluator (`eval*.blood`), heredocs, and the waiting `python`, `bash` and `pwsh` (`pools.blood`, `*_pool.blood`).
- `daemon/` — `server.blood`, `client.blood`, background jobs (`jobs.blood`, `job_*.blood`).
- `app/` — command line, MCP server, installer. `main.blood` is the entry.

## How a command line is routed

`shell.eval` decides once per line, in this order:

1. Blocked commands and `allowed_directories`.
2. The shell that the call or `default_shell` names (`cmd` gets the text verbatim after `/D /S /C`). A missing one is `[AXI: shell_not_found]`.
3. `fastline.blood` answers lines that need Git Bash when every command is in its read-only tables. It writes nothing, so any doubt declines and the next steps run the whole line.
4. Git Bash, when the line parses but `needs_bash` finds something that the evaluator runs differently, or when it does not parse and does not look like PowerShell.
5. `pwsh`, for PowerShell only.
6. The evaluator. A tool that declines (`.None`) runs the real one: from Git Bash for GNU tools, else from PATH.

## Rules that do not bend

1. **`--mcp` writes only JSON-RPC to stdout.** `initialize` and `tools/list` never wait for the daemon. Each `tools/call` has its own thread. `notifications/cancelled` sends `Cancel` and gets no answer.
2. **A request never runs twice.** The daemon sends one byte right before it runs a request. Only a request without that byte (`RpcError.NotStarted`) is sent again or runs in this process; `MaybeStarted` is told to the caller.
3. **The name of the pipe has the build id**, stamped by `build.ps1`, so each build has its own daemon and an upgrade stops none. A new pipe instance exists before a connection is served. A daemon ends only when nothing runs.
4. **No recursion through our own shims.** A fallback to a real program skips the shim folder and every copy or hard link of this executable.
5. **Waiting processes are used once and never change a result.** One serves only a caller with the environment that it started with, waits outside the folders of callers, and gives its whole process to the program. It writes `S` right before the program; only a program without it may start again. A script that could tell the difference starts a process of its own.
6. **Every external program runs in a Job Object** with `KILL_ON_JOB_CLOSE`; both outputs are read while it runs; stdin is NUL unless there is input.
7. **Decline instead of guessing.** Bash text never goes to PowerShell. `grep`, `sed` and `cut` give the bytes of Git for Windows. A wrong result with exit code 0 is the worst failure of this project.
8. **Programs see the environment, PATH and folder of their caller**, never those of the daemon.
9. **A kept file is never older than the disk.** Contents are kept only under a granted read+handle oplock. Lists hold names only and are used after the pending changes are read. The thread that breaks oplocks does nothing that can block.
10. **Idle memory is a requirement.** Contents go after 5 s without a request, waiting processes after 45 s. Nothing that only serves later commands delays an answer.
11. **`axish install` never points an agent at a build folder**, and swaps the executable by rename, with sessions open.
12. **Background jobs outlive the daemon.** Each has a supervisor (`--job-host`) that owns its Job Object. State lives in files; a held `<id>.lock` is the only sign of life. A job's environment is never written to disk.

## Blood here

- The version is pinned in `workspace.blood` and `build.ps1`; each release of the language breaks the last. The guide and the skill are in the folder of the compiler (`share/blood`).
- Nothing has a destructor for Windows: every handle is closed by hand. `win.Running`, `win.Trees`, `Mutex` and `Shared` are linear, and the compiler asks for their end.
- A trap ends the process, and the daemon serves all sessions: numbers of the caller only in `saturating_*`, times read before a lock too; check indexes and slices of text at character bounds, and use `saturating_sub` where a length can be smaller.
- A thread has 8 MiB of stack, of which only the used part takes memory. Recursion over the input still needs a limit.
- `Out.kept()` holds output in memory and moves it to a file when it grows. Never collect output in a `Vec`.

## Verify

```powershell
./build.ps1                                             # builds axish.exe; `blood check --all-errors` while you edit
./build.ps1 -Test                                       # Blood unit tests (native, release)
python -m unittest discover -s test -t .                # end to end
python bench\git_bash_parity.py axish.exe          # after a change to the evaluator, a tool or the routes
python bench\side_by_side.py <released.exe> axish.exe
axish.exe bench
```

- Tests and `side_by_side.py` give each exe its own user and data folder, so they never touch the installed axish.
- Measure before and after a change that is about speed or memory.
- Keep `README.md` and this file current in the same pull request. The npm page uses `README.md`.
- Never commit personal paths, binaries or logs.
