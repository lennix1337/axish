# axish

[![CI](https://github.com/lennix1337/axish/actions/workflows/ci.yml/badge.svg)](https://github.com/lennix1337/axish/actions/workflows/ci.yml)
[![GitHub Release](https://img.shields.io/github/v/release/lennix1337/axish)](https://github.com/lennix1337/axish/releases/latest)
[![npm version](https://img.shields.io/npm/v/%40lennix1337%2Faxish)](https://www.npmjs.com/package/@lennix1337/axish)
[![npm downloads](https://img.shields.io/npm/dt/%40lennix1337%2Faxish)](https://www.npmjs.com/package/@lennix1337/axish)

A native, agent-oriented Windows shell and MCP server written in Rust, built around **AXI (Agent eXperience Interface)** principles.

`axish` eliminates the main bottlenecks of running AI coding agents (Claude Code, Codex CLI, Antigravity, Gemini CLI, OpenCode) on Windows: PowerShell `.NET` cold starts, MSYS2/Git Bash `fork()` overhead, repeated CPython startup latency, orphaned child processes on timeout, and noisy ANSI output that wastes context tokens.

---

## axish or fastsh?

Both are resident Windows shells for agents. Measured through MCP on a `django/django` checkout, warm median of 50 runs, against fastsh 2.0.3 (Windows 11, 16 threads, December 2026):

| Command | axish | fastsh |
| :--- | ---: | ---: |
| `python -c` / Python heredoc | **7 ms** | 23–33 ms |
| `where git` (a `cmd` tool) | **0.3 ms** | 53 ms |
| `grep -n` in one file | **0.5 ms** | 6.3 ms |
| `find . -name '*.py'` | **1.1 ms** | 9.2 ms |
| `find \| xargs wc -l \| sort \| head` | **3.6 ms** | 12 ms |
| `awk`, `jq`, `test`/`basename`/`dirname` | **0.3–0.4 ms** | 0.6–1.2 ms |
| `sed -n`, `head`, `wc` | **0.3 ms** | 0.6–1.0 ms |
| `git`, `node`, `cargo` | 24–40 ms | 24–41 ms |
| `pwsh` cmdlets, calls 1.5 s apart (first call, or right after another: about 250 ms) | 85–90 ms | 245–270 ms |
| `echo`, `pwd`, `ls`, `$((..))`, short loops | **0.2–0.3 ms** | 0.3–0.5 ms |
| `fd` | **0.7 ms** | 2.0 ms |
| `cat` of a large file | **0.8 ms** | 1.8 ms |
| repeated `rg` / `grep -r` / `rg --files` over 7,000 files | **0.5–1.4 ms** | 0.6–2.7 ms |
| `rg` / `grep -r` with a pattern not searched before | 0.5–0.8 ms | 0.6–0.7 ms |

**Pick axish when the answer has to match Git Bash.** Of the 501 `grep`, `sed`, `cut` and pipeline cases in our own parity suite, axish differs from Git Bash in **0** and fastsh in **59** (not counting line-ending differences). For example, `grep -n 'end$ ^top' a.txt` finds nothing in fastsh, with exit code 1, and `grep '\d' a.txt` returns another line. An agent cannot tell that such a result is wrong.

axish also answers with what is on disk now. It keeps file contents only while it holds a Windows oplock on each file, which the kernel breaks before any change. A search issued right after a write sees it, also while the writer keeps the file open. The first search of a tree takes about 25 ms against 100 ms. A search uses more memory in axish until 5 seconds of idle (about 200 MB on this repository). fastsh has built-in web fetch and a dashboard.

Reproduce: `python bench/fastsh_compare.py <axish.exe> <fastsh.exe> <django checkout>` and `python bench/git_bash_parity.py <axish.exe or fastsh.exe>`.

---

## Why `axish`

| Problem on Windows | How `axish` solves it |
| :--- | :--- |
| Slow shell cold starts (`pwsh` ~300 ms) | Single static ~3 MB Rust binary + resident daemon (`axishd`) over Win32 Named Pipes |
| Repeated `CreateProcess` for `rg`, `grep`, `sed` & coreutils | In-process Ripgrep engine, `grep`, `sed -n` line ranges, `cut -c` and coreutils (`cat`, `head`, `tail`, `ls`, `fd`, `wc`, etc.) |
| Each search walks the whole tree again | Inside a Git repository the daemon keeps the file lists of `rg`, `fd`, `grep -r` and `find` until a name or an ignore rule changes (`ReadDirectoryChangesW`, read right before each use). The contents that recursive `rg` and `grep -r` read are kept under oplocks, so a kept file is never older than the disk |
| Agents write bash, and PowerShell answers with an error or a wrong result | Lists, pipelines, variables and heredocs run in-process with the rules of bash. Simple loops, `$((..))` and common `awk`, `jq`, `find` and `sort` forms also run without a process; the rest runs in Git Bash (kept warm), chosen per command line. PowerShell runs only PowerShell, in one waiting `pwsh` when the script cannot tell the difference |
| Slow `python -c`, scripts and heredocs | One warm Python process (~10 MB) waits for the next call, for 45 seconds. It runs one program and exits like `python.exe`, with the same output, traceback and exit code |
| A broken connection or an upgrade repeats a `git push` or a deploy | A command that may have started is never run twice: the daemon confirms each start, and the caller gets an error instead of a second run |
| Upgrades cut running commands | Each build has its own daemon. The old one finishes its commands, and new commands go to the new one |
| Zombie dev servers after timeouts | Native Win32 Job Objects (`JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE`) terminate entire process trees |
| Context blowups from huge logs | AXI output layer strips ANSI/progress bars, truncates deterministically, and spills full logs to disk |
| Cryptic file lock errors | Win32 Restart Manager (`RmGetList`) identifies the exact PID/process holding an exclusive lock |
| Parallel tool calls run one after another | MCP server dispatches each `tools/call` on its own thread; independent calls run in parallel |
| Esc in the agent leaves the command running | `notifications/cancelled` kills the whole process tree within ~20 ms |
| Dev servers block the shell until timeout | Background jobs: `exec` with `background=true` (or `cmd &`), `wait_for` a ready regex, then `job output` / `job kill` |
| Failure buried in a truncated build log | Truncation lifts error-like lines (`error`, `panic`, `Traceback`, ...) from the omitted middle; `read_log` greps the full log with `pattern` |

---

## Benchmarks

Measured via `axish bench` (Windows 11, `--release` build with `lto = "fat"`, 20 iterations per case after 1 warm-up):

| Case | Runs | P50 (ms) | P95 (ms) | Route |
| :--- | ---: | ---: | ---: | :--- |
| `axish -c echo` (cold daemon auto-start) | 1 | 19.77 | 19.77 | auto-start |
| `pwsh -NoProfile -Command echo` | 20 | 181.72 | 211.65 | external |
| `axish -c echo` (warm) | 20 | 6.77 | 7.50 | daemon IPC |
| `axishd` IPC `echo` (MCP-like) | 20 | **0.08** | **0.72** | `builtin` |
| `pwsh -NoProfile -Command "rg -n ..."` | 20 | 162.87 | 206.72 | external |
| `axish -c "rg -n ..."` (warm) | 20 | 12.46 | 18.15 | daemon IPC |
| `axishd` IPC `rg` (MCP-like) | 20 | **6.00** | **8.11** | `rg-inproc` |
| `pwsh -NoProfile -Command "python -c ..."` | 20 | 195.28 | 228.12 | external |
| `axish -c "python -c ..."` (warm) | 20 | 13.63 | 19.03 | daemon IPC |
| `axishd` IPC `python -c` (MCP-like) | 20 | **5.34** | 42.28* | `python-warm` |

*\*Under zero-delay burst stress (~5 ms between calls), some calls find no ready worker and run in a normal `python.exe`. Each miss lets the pool keep one more worker, up to `AXISH_PYPOOL_SIZE`.*

### Against Git Bash

368 real read-only command lines from agent sessions (`grep`, `sed -n`, `cat`, `head`, `ls`, `rg` and pipelines of them), each run in axish and in Git Bash on a busy PC:

| | `axish -c` | Git Bash |
| :--- | ---: | ---: |
| P50 | **42 ms** | 327 ms |
| P90 | **154 ms** | 786 ms |

`python bench/git_bash_parity.py <axish.exe>` compares the output of 488 command lines with Git Bash and lists every difference.

---

## Architecture

```text
[ Agent: Claude Code / Codex / Antigravity / OpenCode ]
            │
            ├── MCP stdio (axish --mcp, <1 ms handshake, zero spawn per call)
            └── CLI / -c / -Command / optional shims
            ▼
    ┌──────────────────────────────────────────────────────────────┐
    │                     axishd (Shared Daemon)                   │
    │  1. Router, per command line:                                │
    │     ├─ simple lists and pipelines -> in-process evaluator    │
    │     ├─ other bash syntax, GNU tools -> Git Bash              │
    │     └─ PowerShell -> real pwsh                               │
    │  2. In-process evaluator (deno_task_shell), per command:     │
    │     ├─ rg             -> Ripgrep crates                      │
    │     ├─ grep, sed, cut -> Exact subset, else the real tool    │
    │     ├─ coreutils      -> In-memory fs/text builtins          │
    │     ├─ python         -> Warm one-shot worker pool           │
    │     └─ external bins  -> CreateProcess + Win32 Job Object    │
    │  3. AXI Output Layer (ANSI strip, \r collapse, spill logs)   │
    └──────────────────────────────────────────────────────────────┘
```

### Workspace Layout

- `crates/axish-core` — AXI formatting, ANSI/carriage-return sanitization, deterministic truncation, spill log reader, IPC framing, and telemetry (`stats`).
- `crates/axish-win32` — Win32 Job Objects, Named Pipe client/server with `ERROR_PIPE_BUSY` retry, non-blocking pipe drain runner, shim anti-loop resolver, and `RmGetList` lock diagnostics.
- `crates/axish-builtins` — In-process `rg` (`ignore`, `grep-searcher`, `grep-regex`), in-memory coreutils (`cat`, `head`, `tail`, `wc`, `ls`, `fd`, `pwd`, `which`, `stat`, `mkdir`, `rm`, `cp`, `mv`, `touch`, `echo`, `true`, `false`, `env`), `grep` / `sed -n` / `cut -c` with the exact output of Git for Windows (`text.rs`), and simple PowerShell cmdlet translation.
- `crates/axish-pypool` — Warm one-shot Python worker pool. `worker.py` waits with the interpreter started and the common modules loaded, then gives its whole process to the program.
- `crates/axish-daemon` — Concurrent Named Pipe server (one pipe per build), `deno_task_shell` command evaluator (`shell.rs`), Git Bash routing (`gitbash.rs`) with waiting one-shot bash processes (`bashpool.rs`) and one waiting `pwsh` (`pwshpool.rs`), and background jobs (`jobs.rs`).
- `crates/axish-cli` — Single-binary entrypoint (`-c`, `-Command`, `--mcp`, `job`, `log`, `stats`, `config`, `bench`, `install`, `uninstall`, `daemon`, `shim`, `hook uninstall`).

---

### File list cache

The daemon watches a repository only while it is searched: after 60 idle seconds it closes the watch. While a watch is open, Windows refuses to rename the folders **above** the repository; the repository itself and everything inside it can be renamed and deleted. Folders outside a Git repository, network and removable drives, and paths that go through a junction or symbolic link are never cached. `find` runs in-process with start folders, `-name`, `-iname`, `-type f|d`, `-maxdepth`, `-mindepth`, `!` and `-o`, and goes to GNU find for anything else.

### File content cache

After a recursive `rg` or `grep -r`, the daemon reads the searched files in the background and keeps them (up to 128 MB, 32 MB per file). Each entry holds a read and handle oplock: the kernel breaks it before a write, a truncation, a writable mapping, a rename or a delete, and the entry is dropped. A rename with POSIX semantics over a file (`mv` of Git Bash) does not always break it, so the name of the held file is compared after every change of names. A file with a writable mapping is never kept. Renaming or deleting waits for the daemon to close its handle; after 8 such breaks in 200 ms it closes all of them at once. Renaming a folder of 3,700 kept files takes about 40 ms. After 5 seconds without a request the daemon drops them, the indexes and the remembered results, and returns the memory to Windows; warm Python and Git Bash workers end after 45 seconds. Only local NTFS and ReFS drives are cached.

Over the kept contents the daemon builds a trigram index, so a search reads only the files that can hold the literals of the pattern. It answers a search or a listing again without reading anything while the file list is the same and no content was dropped.

---

## Installation

### Install via npm (Windows x64)

```powershell
npm install -g @lennix1337/axish
axish --version
```

Or run directly without installing:

```powershell
npx @lennix1337/axish --version
```

### Download Prebuilt Release

Download `axish-x86_64-pc-windows-msvc.zip` and `SHA256SUMS.txt` from [GitHub Releases](https://github.com/lennix1337/axish/releases/latest):

```powershell
Invoke-WebRequest -Uri "https://github.com/lennix1337/axish/releases/latest/download/axish-x86_64-pc-windows-msvc.zip" -OutFile axish.zip
Expand-Archive axish.zip -DestinationPath .\axish-dist -Force
.\axish-dist\axish.exe install
```

### Build from Source

- Windows 10/11 (x64)
- Git for Windows (optional, recommended): runs the bash syntax and GNU tools that axish does not run itself
- Rust toolchain (MSVC; pinned in `rust-toolchain.toml`, activated automatically by `rustup`)

```powershell
git clone https://github.com/lennix1337/axish.git
cd axish
cargo build --release
.\target\release\axish.exe install          # binary only
.\target\release\axish.exe install --mcp    # binary + auto-detected MCP clients
.\target\release\axish.exe install --shims  # + rg.exe / python.exe PATH shims
.\target\release\axish.exe install --all    # binary + MCP + shims
```

`axish install` copies the release binary to `%LOCALAPPDATA%\axish\bin\axish.exe` using a Windows-safe rename-on-lock swap (`.old`) so you can upgrade even while MCP clients are running, without locking `target\release\axish.exe`. Each build has its own daemon: commands that are running during an upgrade finish in the old one, which exits after its idle timeout, and new commands go to the new one. A session that was open during the upgrade keeps working: if its daemon stops, it starts another from its own renamed binary, which the next install removes once nothing uses it. This needs a session started by a build that already does it: after upgrading from an older version, restart the sessions that are open.

---

## Agent Integration (Recommended: MCP Mode)

Using MCP mode avoids modifying your global `PATH` and eliminates per-call process spawn overhead.

### Automatic Setup & Removal (Recommended)

Run one command to install `axish.exe` to `%LOCALAPPDATA%\axish\bin\axish.exe` and register it with your installed MCP clients (Claude Code, Codex CLI, Gemini CLI, Antigravity CLI, Cursor, VS Code, Windsurf, Claude Desktop, OpenCode):

```powershell
# Auto-detect installed clients and register axish MCP server
axish install --mcp

# Or via npx without a global install
npx @lennix1337/axish install --mcp

# Preview planned config changes without writing to disk
axish install --mcp --dry-run

# Target specific clients (claude, codex, gemini, antigravity, cursor, vscode, windsurf, claude-desktop, opencode, or all)
axish install --mcp claude,codex
axish install --mcp=cursor,vscode,windsurf,claude-desktop,opencode
axish install --mcp=all

# Install into a custom directory with auto-detected MCP clients
axish install --dir C:\tools\axish --mcp

# Remove axish MCP entries and Claude Code hooks (keeps all other servers, hooks, and comments)
axish uninstall
axish uninstall --mcp cursor,claude-desktop

# Full removal: stop axishd and remove MCP entries, hooks, shims, and installed binary
axish uninstall --all
axish uninstall --all --dry-run
```

Config updates resolve both `%USERPROFILE%` and `%APPDATA%` on Windows (cleaning both Devin Desktop and legacy Windsurf config paths on uninstall), preserve JSON/JSONC comments, trailing commas, key order, TOML comments, and sibling MCP servers, and write atomically via temp-file-and-rename.

### Manual Configuration (Fallback Reference)

#### Claude Code (`~/.claude.json`)

```json
{
  "mcpServers": {
    "axish": {
      "type": "stdio",
      "command": "C:\\Users\\<USER>\\AppData\\Local\\axish\\bin\\axish.exe",
      "args": ["--mcp"]
    }
  }
}
```

#### Codex CLI (`~/.codex/config.toml`)

```toml
[mcp_servers.axish]
command = "C:\\Users\\<USER>\\AppData\\Local\\axish\\bin\\axish.exe"
args = ["--mcp"]
```

#### Gemini CLI (`~/.gemini/settings.json`) / Antigravity CLI (`~/.gemini/config/mcp_config.json`) / Windsurf (`%APPDATA%\devin\mcp_config.json`, or `~/.codeium/windsurf/mcp_config.json` on older builds) / Claude Desktop (`%APPDATA%\Claude\claude_desktop_config.json`)

```json
{
  "mcpServers": {
    "axish": {
      "command": "C:\\Users\\<USER>\\AppData\\Local\\axish\\bin\\axish.exe",
      "args": ["--mcp"]
    }
  }
}
```

#### VS Code (`%APPDATA%\Code\User\mcp.json`)

```json
{
  "servers": {
    "axish": {
      "type": "stdio",
      "command": "C:\\Users\\<USER>\\AppData\\Local\\axish\\bin\\axish.exe",
      "args": ["--mcp"]
    }
  }
}
```

Cursor (`~/.cursor/mcp.json`) takes the same entry under `mcpServers`.

#### OpenCode (`~/.config/opencode/opencode.json`)

```json
{
  "mcp": {
    "axish": {
      "type": "local",
      "command": ["C:\\Users\\<USER>\\AppData\\Local\\axish\\bin\\axish.exe", "--mcp"],
      "enabled": true
    }
  }
}
```

### MCP Tools

| Tool | Purpose |
| :--- | :--- |
| `exec` | Run a command. Defaults to `config.default_shell` (`auto`: bash/PowerShell heuristics), or set `shell` to `auto`, `bash`, `pwsh`, `powershell`, or `cmd` (verbatim `/D /S /C`). Pass an optional `env` object (`{"KEY": "VALUE"}`) to inject per-call variables on top of the policy-filtered host environment. Tune per-call truncation with optional `max_output_lines` (`1..=10000`) and `max_output_bytes` (`1..=4194304`) (keeps ANSI cleaning and spill-log `run_id`; incompatible with `raw=true` or `background=true`). One `timeout_ms` budget covers the whole command line (`a && b && c`). Non-zero exit codes end the output with `[AXI: exit N]`. Set `tty=true` (with optional `cols`/`rows`, default 120×30) to allocate a native Windows ConPTY pseudoconsole in either foreground or background mode. Set `yield_ms` or `on_timeout="detach"` (optionally with `tty=true`, `interactive=true`, `persist=true`, and `timeout_ms` as a hard ceiling) to promote a long-running foreground command into a tracked background job instead of killing it when the wait window expires. `background=true` starts a job immediately; `interactive=true` attaches a writable stdin pipe; `wait_for` (regex), `wait_for_prompt` (defaults to `true` for `interactive`/`tty` jobs when `wait_for` is omitted), and `wait_ms` control how long the call waits for readiness. |
| `search` | In-process ripgrep with `mode` (`content`, `files`, `count`; `count` gives matching lines per file, not occurrences), `cwd`, `path`, `glob` (string or array), `type`, `type_not`, `fixed_strings`, `word_regexp`, `ignore_case`, `context`, `context_before`, `context_after`, `max_count`, `files_only`, `hidden`, `no_ignore`, and optional per-call `max_output_lines` / `max_output_bytes`. |
| `read_log` | Read a truncated output by `run_id`: a line range, or every line that matches `pattern`. |
| `job` | `list`, `output` (`since_line` for new lines or `tail`, optional blocking wait with `wait_ms`/`wait_for`/`wait_for_prompt`, regex filtering with `pattern`/`ignore_case`, and optional per-call `max_output_lines` / `max_output_bytes`), `input` (text, control bytes such as `\u0003` for Ctrl+C on `tty=true` jobs, and `eof` for `interactive=true` jobs, with `wait_for`/`wait_for_prompt`/`wait_ms` and optional per-call `max_output_lines` / `max_output_bytes`), `resize` (`cols` and `rows` for `tty=true` ConPTY jobs), `kill` (whole process tree). Live interactive jobs parked at a recognized shell/REPL prompt report `waiting_for_input` with the detected prompt in `[AXI: job ...]` headers. |
| `get_config` | Active limits, timeouts and guardrails, plus daemon diagnostics (Python pool, jobs, shells). |
| `set_config` | Change a runtime limit without a restart. Security keys are locked by default. |

The server negotiates MCP protocol `2025-06-18`, `2025-03-26` or `2024-11-05`, and sends usage `instructions` in `initialize`, so agents learn about `read_log` and background jobs without extra prompt text.

Each background job runs under its own detached supervisor (`axish --job-host`), so a daemon restart or an `axish` upgrade does not stop it. The supervisor owns the job's Job Object: the whole process tree stops when:

- the agent session that started it ends (the `axish --mcp` process exits), unless `persist=true`;
- you call `job kill`;
- the main process exits;
- the supervisor dies (the job then shows as `lost`).

Job state and logs go to `%LOCALAPPDATA%\axish\jobs` (max 64 MiB of log per job; finished jobs are removed after 24 h or beyond the newest 32). The job's environment travels only in the supervisor's process environment block; it is never written to disk. Jobs started from the CLI (`axish -c "cmd &"`) have no owning session and run until killed, like `nohup`. `axish daemon stop` reports jobs that are still running.

From a terminal: `axish job list`, `axish job output <id> [tail] [--since-line <n>] [--wait-for <regex>] [--wait-ms <ms>] [--pattern <regex>] [-i|--ignore-case]`, `axish job kill <id|all>`.

### Prompt Snippet for Global `AGENTS.md` / `CLAUDE.md` / `GEMINI.md`

```markdown
## Shell & Search (`axish` MCP)
- Prefer the `axish` MCP tools (`search` for `rg` searches, `exec` for shell/Python commands) over the default shell.
- Long outputs are truncated automatically with a `run_id`; use `read_log` (`run_id`, `start_line`, `end_line`, or `pattern`) instead of re-running commands.
- For dev servers and watchers, use `exec` with `background=true` and `wait_for`; then use `job` to read output or kill the job.
```

---

## CLI Usage

```powershell
# Run a bash or PowerShell command through the resident daemon
axish -c "rg -n 'pattern' src && python -c 'print(1 + 1)'"

# Read the script from stdin: no quoting, also from another machine. In a Linux shell:
#   ssh pc axish -c - <<'EOF'
#   cd C:/projects/app && for f in *.log; do tail -n 5 "$f"; done
#   EOF
Get-Content script.sh -Raw | axish -c -

# Inspect truncated spill logs
axish log <run_id> --lines 61..180

# View execution routes and token/byte savings
axish stats

# Run built-in latency benchmark
axish bench

# List, read, or stop background jobs (they survive daemon restarts)
axish job list
axish job kill all

# Stop resident daemon cleanly (pass --force to terminate active promoted jobs)
axish daemon stop
axish daemon stop --force

# Register MCP server for detected clients (or --mcp=claude,codex / --dry-run)
axish install --mcp

# Remove MCP entries and hooks (or --all to also remove shims and binary)
axish uninstall
axish uninstall --all

# Optional: install rg.exe / python.exe shims into %LOCALAPPDATA%\axish\shims
# (Use only inside isolated agent environments; avoid prepending to global Windows PATH)
axish install --shims   # or: axish shim install

# Remove the retired Claude Code hook ('axish install' also does it)
axish hook uninstall
```

### Claude Code hook (retired)

Versions up to 0.3 could install a `PreToolUse` hook that rewrote simple `Bash` calls to `axish -c`. Claude Code 2.1.333 and later runs read-only commands inside its own process on Windows, so the hook made them slower. `axish install` removes it and keeps every other setting.

### Which shell runs a command

axish reads each command line and picks the fastest engine that gives the same result as Git Bash:

| Command line | Engine |
| :--- | :--- |
| Read-only lines of `echo`, `test`, `[`, `basename`, `dirname`, `find`, `sort -rn`, `uniq -c`, `head`, `wc -l`, `xargs wc -l`, `rg … \| sort`, `for x in a b`, `$((1+2))`, `awk '/text/{n++} END{print n}' file` and `jq -r .a.b file` | In-process, with the exact output of Git Bash; any other form, error or message takes the route below |
| Lists, pipelines, redirects, `cd`, `export`, `$VAR`, `$?`, globs, `$(..)` in quotes | In-process |
| `rg`, `cat`, `head`, `tail`, `ls`, `wc`, `fd`, `mkdir`, `rm`, `cp`, `mv` and other coreutils | In-process |
| `grep` (`-n -i -v -c -l -o -w -r -E -F -A -B -C -m --include --exclude-dir` ...), `sed -n '10,20p'`, `cut -c1-120` | In-process, with the exact output of Git for Windows |
| `python script.py`, `python -c "..."`, `python - <<'E'`, also with `-I`, `-B`, `-u`, `-E`, `-s`, `-S` | Warm Python worker |
| Heredocs without expansion (`cat > f <<'E'`), `sleep 5`, `timeout 30 command` | In-process |
| `./script.sh`, `./node_modules/.bin/tool`, files with a `#!` line | The `.exe` or `.cmd` when there is one, else Git Bash |
| Loops, `if`, functions, heredocs with `$x` in the text, `[[ ]]`, `$((..))`, `${..}`, `a & b`, unquoted `$(..)` | Git Bash |
| `awk`, `find`, `sort`, `xargs`, `date`, other `sed` and `grep` forms, and the rest of the GNU tools | Git Bash |
| Cmdlets, `$x = ...`, script blocks, `[Type]::Member` | PowerShell (`pwsh`), waiting from the command before when possible |
| Everything else (`git`, `node`, `cargo`, ...) | The program, started directly |

- **A waiting `pwsh`.** Nothing starts before the first PowerShell line. After a line ends, one `pwsh` starts for the next one with the same program and environment, waits at most 45 seconds and runs one script (about 30 MB private, 90 MB working set). A script that could see the difference (`$MyInvocation`, the call stack, variables or modules lists, the command line, the location history, `return`/`break`/`continue`), one that does not parse, a terminal or interactive call and Windows PowerShell start a new process. `Get-PSCallStack` inside a script file that the line runs shows one more frame.
- **Git Bash is optional.** Without Git for Windows, lines that need it go to PowerShell, as in older versions.
- **Drive paths** work in both forms (`/c/Users` and `C:/Users`), and `/dev/null` is the null device.
- **Restricted folders:** when `allowed_directories` is set, axish evaluates every line that it can parse in-process, because external shells do not check that list. Explicit shell selection (including non-trivial CLI `-Command` scripts, which route through `axishd` using PowerShell auto-selection) is blocked in this mode.
- `ls` and `wc` use a compact layout: `ls` marks folders with `/` when its output goes to the agent and not to another command, and `ls -la` shows type, size, date and name.
- **Each command has the environment, the PATH and the folder of its caller.** An optional environment policy (below) can filter it, for subprocesses, background jobs and warm Python workers. The daemon serves many sessions, and nothing of one session reaches another.
- **Switches of Windows tools** work in both forms: `taskkill /F` and `taskkill //F`.
- `/tmp` is the temporary folder of the user, and `rm` refuses a drive root, an empty name, `.` and `..`.

### A command never runs twice

The daemon sends a "started" signal right before it runs a command. If the connection breaks before that signal, axish safely tries again. If it breaks after, axish reports an error that says the command may have run, and does not repeat it.

`axish daemon stop` lets running commands finish and refuses to exit while promoted foreground jobs are still supervised by `axishd` (pass `--force` to terminate promoted jobs cleanly with reason `daemon stopped` and stop the daemon). If commands need more than 2 s, it says so and exits with code 1, and the daemon stops after the last one. An MCP session that was open during an upgrade works while its old daemon is alive (`AXISH_IDLE_SECS`, 30 minutes without use by default); after that, its tools ask you to restart the session.

---

## Configuration (`config.json` & Environment Overrides)

`axishd` manages a persistent JSON config at `%LOCALAPPDATA%\axish\config.json` (written atomically via temp-file rename). Non-security runtime limits can be updated live via `axish config set` or the MCP `set_config` tool and take effect on the next command without restarting `axishd`.

```powershell
# Inspect active config or a single key
axish config get
axish config get max_lines

# Tune truncation limits, timeouts, or default shell live
axish config set max_lines 300
axish config set max_bytes 32768
axish config set default_shell pwsh   # auto | bash | pwsh | powershell | cmd

# Edit the advisory Windows command blocklist locally (MCP edits are blocked by default)
axish config set blocked_commands "diskpart,format,bcdedit,reg,netsh,sc,shutdown,takeown,cipher"

# Customize subcommand/flag blocklist rules locally (MCP edits are blocked by default; pass "[]" to clear)
axish config set blocked_rules '[{"pattern":["git","push",["--force","-f"]],"justification":"Use --force-with-lease instead"}]'

# Dry-run a command against blocked_commands and blocked_rules without spawning a process
axish config check-command "git push origin main --force"
axish config check-command --shell cmd "npm publish"

# Configure subprocess environment policy locally (MCP edits are blocked by default)
axish config set env_inherit core             # all | core | none
axish config set env_include_only "RUST_*,CARGO_*"
axish config set env_exclude "*PASSWORD*"
axish config set env_set "NODE_ENV=test,RUST_LOG=debug"

# Reset config.json back to defaults
axish config reset

# Inspect daemon health, config path, PythonPool status, active jobs, and detected shells
axish daemon status
```

- **Default Windows blocklist & subcommand rules**: `blocked_commands` defaults to `diskpart`, `format`, `bcdedit`, `reg`, `netsh`, `sc`, `shutdown`, `takeown`, `cipher`. `blocked_rules` defaults to `git push [--force|-f]`, `git reset --hard`, and `git clean [--force|-f]` with built-in rationales (pass `axish config set blocked_rules '[]'` to clear). Rules anchor the subcommand after any leading global flags (e.g. `git -C repo push ...`) and match flag tokens (`-...`) in any order, including bundled short flags (so `git push origin main --force`, `git reset HEAD~1 --hard`, and `git clean -fdx` are all caught while `git push origin main --force-with-lease` and `git clean -n` pass). Rules are enforced across Bash, PowerShell, Cmd, `fastline`, PowerShell fallback, and background jobs, and can be tested locally with `axish config check-command`.
- **Broken `config.json`**: a file that cannot be parsed or validated is ignored (defaults apply, including an empty `allowed_directories`). `axish daemon status` and `axish config get` report it, and `config set` refuses to overwrite it. A running daemon does not read the file again, so fix the file and run `axish daemon stop` (the next command starts a new daemon), or discard its settings with `axish config reset`.
- **Environment policy**: `env_inherit` (`all` by default, `core` for essential Windows variables plus `env_include_only`, or `none`), `env_ignore_default_excludes` (`true` by default; set `false` to strip `*KEY*`, `*SECRET*`, and `*TOKEN*` case-insensitively), `env_exclude`, `env_include_only`, and `env_set`. Updating any `env_*` key takes effect on the next command and recycles idle warm Python workers.
- **MCP security guardrails**: `set_config` over MCP cannot modify `blocked_commands`, `blocked_rules`, `allowed_directories`, `allow_mcp_security_edits`, `env_inherit`, `env_ignore_default_excludes`, `env_exclude`, `env_include_only`, or `env_set` unless `allow_mcp_security_edits` is explicitly enabled locally.
- **Startup environment overrides**:

| Variable | Default | Description |
| :--- | :--- | :--- |
| `AXISH_PYPOOL_SIZE` | `5` | Most warm Python workers per interpreter. One is ready by default, and more only while calls overlap |
| `AXISH_PYPOOL_PREWARM` | `0` | Set to `1` to pre-warm 1 Python worker at daemon startup instead of lazy start |
| `AXISH_PYPOOL_IDLE_SECS` | `300` | Seconds of Python inactivity before elastic pool scales back down to 0 workers |
| `AXISH_IDLE_SECS` | `1800` | Startup override for resident daemon inactivity timeout (`idle_secs`) in seconds |
| `AXISH_TIMEOUT_MS` | `120000` | Startup override for default command line timeout (`default_timeout_ms`) in milliseconds |

---

## Optional Windows Tip

Windows Defender real-time scanning frequently intercepts newly written temporary `.py` scripts during `CreateProcess`. Adding folder exclusions for your workspace directory and `%LOCALAPPDATA%\axish\logs` further reduces execution jitter during heavy agent sessions.

---

## License

MIT
