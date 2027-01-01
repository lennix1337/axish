<a href="https://github.com/lennix1337/axish/raw/main/film/film.mp4"><img src="https://raw.githubusercontent.com/lennix1337/axish/main/film/loop.webp" alt="axish: every command your agent runs on Windows pays for a shell. A drop of blood falls, and version 1.0 answers in under a millisecond." width="100%"></a>

<sub>Click for the film with sound. It is [a Blood program too](https://github.com/lennix1337/axish/tree/main/film).</sub>

# axish

[![CI](https://github.com/lennix1337/axish/actions/workflows/ci.yml/badge.svg)](https://github.com/lennix1337/axish/actions/workflows/ci.yml)
[![release](https://img.shields.io/github/v/release/lennix1337/axish?color=dc1f3a&labelColor=0a0a0a)](https://github.com/lennix1337/axish/releases/latest)
[![npm](https://img.shields.io/npm/v/%40lennix1337%2Faxish?color=dc1f3a&labelColor=0a0a0a)](https://www.npmjs.com/package/@lennix1337/axish)
[![downloads](https://img.shields.io/npm/dt/%40lennix1337%2Faxish?color=dc1f3a&labelColor=0a0a0a)](https://www.npmjs.com/package/@lennix1337/axish)

**The Windows shell that your coding agent does not have to wait for.**

On Windows, every command of an agent pays for a shell: 200 ms for PowerShell, 30 ms for Git Bash, before the command even starts. `axish` keeps one small daemon awake and answers from inside it. An agent asks through MCP, and `echo`, `cat`, `grep`, `sed -n`, `rg`, `find`, `awk` come back in well under a millisecond or in a few, with the exact output of Git Bash.

One executable of 4 MB, no runtime, written in [Blood](https://github.com/anomalyco/blood).

```powershell
npm install -g @lennix1337/axish
axish install --mcp
```

This registers it with the agents that it finds: Claude Code, Codex, Gemini CLI, Antigravity, Cursor, VS Code, Windsurf, Claude Desktop and OpenCode.

## 1.0: rewritten in Blood

Versions up to 0.7 were Rust. 1.0 is the same program, with the same tools, the same `config.json` and the same answers, written again from the first line. Measured through MCP on a `django/django` checkout (Windows 11, median of warm calls, December 2026):

| | 0.7.0 (Rust) | 1.0 (Blood) |
| :--- | ---: | ---: |
| `rg` with a new regex, 7,000 files | 6.95 ms | **0.71 ms** |
| `rg -i` with a new word | 3.44 ms | **0.70 ms** |
| `rg` with a new word | 0.64 ms | **0.52 ms** |
| `find -name '*.py'` | 0.96 ms | **0.38 ms** |
| `find \| xargs wc -l \| sort \| head` | 4.58 ms | **3.10 ms** |
| `grep -n` in one file | 0.44 ms | **0.23 ms** |
| `echo` | 0.17 ms | **0.10 ms** |
| `python -c`, `git status`, `git log`, Git Bash, `pwsh` | the program itself | the same |
| The very same `rg` again | **0.60 ms** | 0.65 ms |
| Start of a session (`initialize`) | 7.4 ms | **3.9 ms** |
| Memory while it searches | 139 MB | **79 MB** |
| Idle daemon, in RAM / reserved | 0.1 / **13 MB** | 0.1 / 18 MB |
| Size of the program | 5.2 MB | **4.0 MB** |

`python bench/side_by_side.py <old.exe> <new.exe>` runs the same cases on two builds and prints each different answer. What still differs is on purpose, and nearly all of it is an answer that now equals Git Bash or a blocked command that got through before: see the [release notes](https://github.com/lennix1337/axish/releases/tag/v1.0.0).

## What it does

- **It declines instead of guessing.** 501 `grep`, `sed`, `cut` and pipeline cases give the bytes and the exit code of Git Bash, with 0 differences. A form that axish does not know goes to the real tool.
- **It answers with what is on the disk now.** File contents stay in memory only while Windows holds an oplock on each file, which breaks before any change.
- **It kills what it starts.** Each command runs in a Job Object. A timeout or Esc in the agent ends the whole process tree.
- **It runs nothing twice.** The daemon confirms each start. After a lost connection, a `git push` that may have run is reported and not repeated.
- **It saves context.** Colours and progress bars go away. Long output is cut in the middle, the error lines of the middle stay, and the rest waits in a log that `read_log` can search.
- **Dev servers in the background**, with a ready pattern, input, resize and a real Windows pseudoconsole.
- **Each session keeps its own environment**, PATH and folder. An upgrade cuts no running command.

## Install

**npm**, for Windows 10 and 11 on x64:

```powershell
npm install -g @lennix1337/axish
```

**Without npm:** take `axish-x86_64-pc-windows-msvc.zip` from [the latest release](https://github.com/lennix1337/axish/releases/latest), extract it and run `.\axish.exe install --mcp`. `SHA256SUMS.txt` has the checksums, and the zip has a build attestation (`gh attestation verify`).

**From source**, with the Visual C++ Build Tools and Clang 16 or newer. The script downloads the pinned Blood compiler and checks its checksum:

```powershell
git clone https://github.com/lennix1337/axish; cd axish; ./build.ps1; .\axish.exe install --mcp
```

Git for Windows is optional and recommended: it runs the bash syntax and the GNU tools that axish does not run itself. Without it, those lines go to PowerShell.

```powershell
axish install --mcp                    # the agents that are installed
axish install --mcp claude,codex       # only these
axish install --mcp --dry-run          # shows the changes and writes nothing
axish uninstall                        # takes axish out of the agents
axish uninstall --all                  # also stops the daemon and deletes the program
```

The program goes to `%LOCALAPPDATA%\axish\bin\axish.exe`. An upgrade renames the old file, so it works with sessions open: running commands end in the old daemon and new ones go to the new daemon. Settings of the agents keep their comments, order and line ends, and are replaced in one step.

<details>
<summary>Settings by hand, for each agent</summary>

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

</details>

## For the agent

### MCP Tools

| Tool | Purpose |
| :--- | :--- |
| `exec` | Run a command. Defaults to `config.default_shell` (`auto`: bash/PowerShell heuristics), or set `shell` to `auto`, `bash`, `pwsh`, `powershell`, or `cmd` (verbatim `/D /S /C`). Pass an optional `env` object (`{"KEY": "VALUE"}`) to inject per-call variables on top of the policy-filtered host environment. Tune per-call truncation with optional `max_output_lines` (`1..=10000`) and `max_output_bytes` (`1..=4194304`) (keeps ANSI cleaning and spill-log `run_id`; incompatible with `raw=true` or `background=true`). One `timeout_ms` budget covers the whole command line (`a && b && c`). Non-zero exit codes end the output with `[AXI: exit N]`. Set `tty=true` (with optional `cols`/`rows`, default 120×30) to allocate a native Windows ConPTY pseudoconsole in either foreground or background mode. Set `yield_ms` or `on_timeout="detach"` (optionally with `tty=true`, `interactive=true`, `persist=true`, and `timeout_ms` as a hard ceiling) to promote a long-running foreground command into a tracked background job instead of killing it when the wait window expires. `background=true` starts a job immediately; `interactive=true` attaches a writable stdin pipe; `wait_for` (regex), `wait_for_prompt` (defaults to `true` for `interactive`/`tty` jobs when `wait_for` is omitted), and `wait_ms` control how long the call waits for readiness. |
| `search` | The `rg` engine with `mode` (`content`, `files`, `count`; `count` gives matching lines per file, not occurrences), `cwd`, `path`, `glob` (string or array), `type`, `type_not`, `fixed_strings`, `word_regexp`, `ignore_case`, `context`, `context_before`, `context_after`, `max_count`, `files_only`, `hidden`, `no_ignore`, `multiline`, `multiline_dotall`, `offset`, `head_limit`, and optional per-call `max_output_lines` / `max_output_bytes`. |
| `read_log` | Read a truncated output by `run_id`: a line range (`start_line`/`end_line`), the last `tail` lines with total line count, or every line that matches `pattern` with optional `context`, `context_before`, and `context_after`. |
| `job` | `list`, `output` (`since_line` for new lines or `tail`, optional blocking wait with `wait_ms`/`wait_for`/`wait_for_prompt`, regex filtering with `pattern`/`ignore_case`, and optional per-call `max_output_lines` / `max_output_bytes`), `input` (text, control bytes such as `\u0003` for Ctrl+C on `tty=true` jobs, and `eof` for `interactive=true` jobs, with `wait_for`/`wait_for_prompt`/`wait_ms` and optional per-call `max_output_lines` / `max_output_bytes`), `resize` (`cols` and `rows` for `tty=true` ConPTY jobs), `kill` (whole process tree). Live interactive jobs parked at a recognized shell/REPL prompt report `waiting_for_input` with the detected prompt in `[AXI: job ...]` headers. |
| `get_config` | Active limits, timeouts and guardrails, plus daemon diagnostics (Python pool, jobs, shells). Resolves effective layered project config, active source files, and trust state for `cwd` (default: MCP server's directory), or pass `scope="global"` for global-only config. |
| `set_config` | Change a runtime limit without a restart. Supports optional `scope` (`global`, `project`, `local`), `cwd`, and `here` (target `cwd` directly instead of repository root) for trusted project layers. Security keys are locked by default. |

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
axish log <run_id> --tail 40
axish log <run_id> --pattern "error|panic" -i -C 3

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

## Which shell runs a command

axish reads each command line and picks the fastest engine that gives the same result as Git Bash:

| Command line | Engine |
| :--- | :--- |
| Read-only lines of `echo`, `test`, `[`, `basename`, `dirname`, `find`, `sort -rn`, `uniq -c`, `head`, `wc -l`, `xargs wc -l`, `rg … \| sort`, `for x in a b`, `$((1+2))`, `awk '/text/{n++} END{print n}' file` and `jq -r .a.b file` | In the daemon, with the exact output of Git Bash; any other form, error or message takes the route below |
| Lists, pipelines, redirects, `cd`, `export`, `$VAR`, `$?`, globs, `$(..)` in quotes | In the daemon |
| `rg`, `cat`, `head`, `tail`, `ls`, `wc`, `fd`, `mkdir`, `rm`, `cp`, `mv` and other coreutils | In the daemon |
| `grep` (`-n -i -v -c -l -o -w -r -E -F -A -B -C -m --include --exclude-dir` ...), `sed -n '10,20p'`, `cut -c1-120` | In the daemon, with the exact output of Git for Windows |
| `python script.py`, `python -c "..."`, `python - <<'E'`, also with `-I`, `-B`, `-u`, `-E`, `-s`, `-S` | Warm Python worker |
| Heredocs without expansion (`cat > f <<'E'`), `sleep 5`, `timeout 30 command` | In the daemon |
| `./script.sh`, `./node_modules/.bin/tool`, files with a `#!` line | The `.exe` or `.cmd` when there is one, else Git Bash |
| Loops, `if`, functions, heredocs with `$x` in the text, `[[ ]]`, `$((..))`, `${..}`, `a & b`, unquoted `$(..)` | Git Bash |
| `awk`, `find`, `sort`, `xargs`, `date`, other `sed` and `grep` forms, and the rest of the GNU tools | Git Bash |
| Cmdlets, `$x = ...`, script blocks, `[Type]::Member` | PowerShell (`pwsh`), waiting from the command before when possible |
| Everything else (`git`, `node`, `cargo`, ...) | The program, started directly |

- **A waiting `pwsh`.** Nothing starts before the first PowerShell line. After a line ends, one `pwsh` starts for the next one with the same program and environment, waits at most 45 seconds and runs one script (about 30 MB private, 90 MB working set). A script that could see the difference (`$MyInvocation`, the call stack, variables or modules lists, the command line, the location history, `return`/`break`/`continue`), one that does not parse, a terminal or interactive call and Windows PowerShell start a new process. `Get-PSCallStack` inside a script file that the line runs shows one more frame.
- **Git Bash is optional.** Without Git for Windows, lines that need it go to PowerShell, as in older versions.
- **Drive paths** work in both forms (`/c/Users` and `C:/Users`), and `/dev/null` is the null device.
- **Restricted folders:** when `allowed_directories` is set, axish evaluates every line that it can parse in-process, because external shells do not check that list. It checks the folder that a command runs in and not each path of its arguments: it is a guard against accidents, not a sandbox. Explicit shell selection (including non-trivial CLI `-Command` scripts, which route through `axishd` using PowerShell auto-selection) is blocked in this mode.
- `ls` and `wc` use a compact layout: `ls` marks folders with `/` when its output goes to the agent and not to another command, and `ls -la` shows type, size, date and name.
- **Each command has the environment, the PATH and the folder of its caller.** An optional environment policy (below) can filter it, for subprocesses, background jobs and warm Python workers. The daemon serves many sessions, and nothing of one session reaches another.
- **Switches of Windows tools** work in both forms: `taskkill /F` and `taskkill //F`.
- `/tmp` is the temporary folder of the user, and `rm` refuses a drive root, an empty name, `.` and `..`.

## A command never runs twice

The daemon sends a "started" signal right before it runs a command. If the connection breaks before that signal, axish safely tries again. If it breaks after, axish reports an error that says the command may have run, and does not repeat it.

`axish daemon stop` lets running commands finish and refuses to exit while promoted foreground jobs are still supervised by `axishd` (pass `--force` to terminate promoted jobs cleanly with reason `daemon stopped` and stop the daemon). If commands need more than 2 s, it says so and exits with code 1, and the daemon stops after the last one. An MCP session that was open during an upgrade works while its old daemon is alive (`AXISH_IDLE_SECS`, 30 minutes without use by default); after that, its tools ask you to restart the session.

## How it works

```text
 agent ── MCP over stdio ──┐
 terminal ── axish -c ─────┤ named pipe, one per build
                           ▼
                        axishd
   lists, pipelines, variables, heredocs ........ evaluated in the daemon
   rg  grep  sed -n  cut  find  cat  ls  wc ..... inside the daemon
   loops, $((..)), awk, jq, sort in common forms  inside the daemon
   python ....................................... a waiting process, used once
   other bash and GNU tools ..................... Git Bash, a waiting process, used once
   PowerShell ................................... pwsh, a waiting process, used once
   git, node, cargo and the rest ................ started directly
                           ▼
   colours out, long output cut, whole log on disk
```

| Folder | What is in it |
| :--- | :--- |
| `win/` | Windows: processes and their trees, pipes, pseudoconsoles, oplocks, file changes |
| `core/` | Settings, guards, messages, output, logs, statistics |
| `search/` | `rg`, `find`, ignore rules, file lists and contents |
| `tools/` | `grep`, `sed`, `cut`, coreutils, simple PowerShell |
| `shell/` | Parser, routes, evaluator, heredocs, waiting processes |
| `daemon/` | The server, its client and background jobs |
| `app/` | Command line, MCP server, installer |

### File lists and contents

The daemon watches a repository only while it is searched: after 60 idle seconds it closes the watch. While a watch is open, Windows refuses to rename the folders **above** the repository; the repository itself and everything inside it can be renamed and deleted. Folders outside a Git repository, network and removable drives, and paths that go through a junction or symbolic link are never cached. `find` runs in-process with start folders, `-name`, `-iname`, `-type f|d`, `-maxdepth`, `-mindepth`, `!` and `-o`, and goes to GNU find for anything else.

After a recursive `rg` or `grep -r`, the daemon reads the searched files in the background and keeps them (up to 128 MB, 32 MB per file). Each entry holds a read and handle oplock: the kernel breaks it before a write, a truncation, a writable mapping, a rename or a delete, and the entry is dropped. A rename with POSIX semantics over a file (`mv` of Git Bash) does not always break it, so the name of the held file is compared after every change of names. A file with a writable mapping is never kept. Renaming or deleting waits for the daemon to close its handle; after 8 such breaks in 200 ms it closes all of them at once. Renaming a folder of 3,700 kept files takes about 40 ms. After 5 seconds without a request the daemon drops them and returns the memory to Windows; warm Python and Git Bash workers end after 45 seconds. Only local NTFS and ReFS drives are cached.

With each content the daemon keeps a small sieve: one bit set of its runs of 3 and 4 letters. A search opens only the files that can hold the text of the pattern.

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

# Configure subprocess environment policy locally (MCP edits are blocked by default)
axish config set env_inherit core             # all | core | none
axish config set env_include_only "RUST_*,CARGO_*"
axish config set env_exclude "*PASSWORD*"
axish config set env_set "NODE_ENV=test,RUST_LOG=debug"

# Reset config.json back to defaults (or remove a --project / --local overlay)
axish config reset
axish config reset --local

# Layered project config (.axish/config.json committed, .axish/config.local.json untracked)
axish config trust                                 # trust the current repository root
axish config trust --allow-security-keys           # also allow SECURITY_KEYS in this repo's config
axish config trust list                            # list trusted repository roots
axish config untrust                               # revoke trust for the current repository root
axish config set --project default_shell bash      # write .axish/config.json in repo root
axish config set --project --here max_lines 300    # write .axish/config.json in current subdirectory
axish config set --local max_lines 400             # write .axish/config.local.json (keep untracked)
axish config get --project                         # inspect repo overlay (even before trusting)
axish config get                                   # effective merged config + active source layers

# Inspect daemon health, config path, PythonPool status, active jobs, and detected shells
axish daemon status

# Run read-only diagnostics across binary, daemon, config, shells, MCP clients, hooks, and shims
axish doctor
axish doctor --json
```

- **Layered project config & trust gate**: `axishd` resolves configuration per request working directory by merging global `%LOCALAPPDATA%\axish\config.json`, committed `.axish/config.json` files walked from the repository root (`.git`) to `cwd`, untracked `.axish/config.local.json` files walked from root to `cwd`, and per-call request flags. Project files are ignored until the repository root is explicitly trusted locally via `axish config trust` (stored in `%LOCALAPPDATA%\axish\trusted_projects.json`; MCP clients can never edit trust). Daemon-wide keys (`idle_secs`, `allow_mcp_security_edits`) are always rejected in project files, and `SECURITY_KEYS` are blocked unless `--allow-security-keys` is enabled locally for that repository. Parsed overlay files are cached by canonical path and modification timestamp.

- **Default Windows blocklist**: `diskpart`, `format`, `bcdedit`, `reg`, `netsh`, `sc`, `shutdown`, `takeown`, `cipher` (advisory safety guardrail against accidental destructive commands across the in-process evaluator, Git Bash, PowerShell, and background jobs).
- **Broken `config.json`**: a file that cannot be parsed or validated is ignored and the defaults apply. When only a value is wrong, its `blocked_commands` and `allowed_directories` stay in force; when it is not JSON, they cannot be read. `axish daemon status` and `axish config get` report it, and `config set` refuses to overwrite it. A running daemon does not read the file again, so fix the file and run `axish daemon stop` (the next command starts a new daemon), or discard its settings with `axish config reset`.
- **Environment policy**: `env_inherit` (`all` by default, `core` for essential Windows variables plus `env_include_only`, or `none`), `env_ignore_default_excludes` (`true` by default; set `false` to strip `*KEY*`, `*SECRET*`, and `*TOKEN*` case-insensitively), `env_exclude`, `env_include_only`, and `env_set`. Updating any `env_*` key takes effect on the next command and recycles idle warm Python workers.
- **MCP security guardrails**: `set_config` over MCP cannot modify `blocked_commands`, `allowed_directories`, `allow_mcp_security_edits`, `env_inherit`, `env_ignore_default_excludes`, `env_exclude`, `env_include_only`, or `env_set` unless `allow_mcp_security_edits` is explicitly enabled locally.
- **Startup environment overrides**:

| Variable | Default | Description |
| :--- | :--- | :--- |
| `AXISH_PYPOOL_SIZE` | `5` | Most warm Python workers per interpreter. One is ready by default, and more only while calls overlap |
| `AXISH_PYPOOL_PREWARM` | `0` | Set to `1` to pre-warm 1 Python worker at daemon startup instead of lazy start |
| `AXISH_PYPOOL_IDLE_SECS` | `300` | Seconds of Python inactivity before elastic pool scales back down to 0 workers |
| `AXISH_IDLE_SECS` | `1800` | Startup override for resident daemon inactivity timeout (`idle_secs`) in seconds |
| `AXISH_TIMEOUT_MS` | `120000` | Startup override for default command line timeout (`default_timeout_ms`) in milliseconds |

## Tests

```powershell
./build.ps1                                                  # builds axish.exe
python -m unittest discover -s test -t .                     # end to end
python bench/git_bash_parity.py axish.exe               # against Git Bash
python bench/side_by_side.py <old.exe> axish.exe        # against another build
python bench/fastsh_compare.py axish.exe <fastsh.exe> <django checkout>
```

## License

MIT. The licences of what it is built with are in [THIRD-PARTY.md](THIRD-PARTY.md). axish is an independent project and is not affiliated with the makers of Blood.
