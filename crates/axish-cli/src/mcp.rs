use std::collections::HashMap;
use std::fs::File;
use std::io::{self, BufRead, Write};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Mutex;
use std::thread;

use axish_core::axi::AxiPolicy;
use axish_core::ipc::{pipe_name, CallerInterface, DaemonRequest, DaemonResponse, BUILD_ID};
use axish_daemon::{
    current_cwd_string, current_env_map, send_or_autostart_as, send_rpc_on_conn_as,
    DEFAULT_JOB_WAIT_MS,
};
use axish_win32::pipe::connect_pipe_client;
use serde_json::{json, Value};

/// MCP protocol revisions this server speaks, newest first.
const SUPPORTED_PROTOCOLS: &[&str] = &["2025-06-18", "2025-03-26", "2024-11-05"];
/// Default wait after a background start when `wait_for` is given.
const DEFAULT_READY_WAIT_MS: u64 = 30_000;

const SERVER_INSTRUCTIONS: &str = "axish is a fast Windows shell and file toolset for agents. \
Use `exec` for commands (POSIX-lite or PowerShell), `search` for code search, and the dedicated \
file tools (`read_file`, `write_file`, `edit_file`, `list_directory`) for structured file reading, \
atomic writing, surgical search-and-replace editing, and directory exploration without shell escaping. \
Independent calls run in parallel. Long output is truncated with a run_id: read more with \
`read_log` (line range, or `pattern` to grep the full log) instead of re-running the command. \
For dev servers and watchers use `exec` with background=true (optionally wait_for a ready regex); \
add interactive=true for REPLs, prompts, or shells that read stdin, then use `job` to send input, \
read output, or kill it. Use `get_config` to inspect active limits, safety guardrails, \
PythonPool health, and detected shells, or `set_config` to tune runtime limits without restarting.";

pub fn run_mcp_server() -> io::Result<()> {
    let stdin = io::stdin();
    let client = PipeRpcClient::new(pipe_name(), true);
    run_mcp_loop(stdin.lock(), io::stdout(), &client)
}

/// Daemon client shared by concurrent tool calls: each call borrows an idle pipe connection
/// (or opens one) and returns it afterwards.
pub struct PipeRpcClient {
    pipe: String,
    allow_autostart: bool,
    idle: Mutex<Vec<File>>,
}

impl PipeRpcClient {
    pub fn new(pipe: String, allow_autostart: bool) -> Self {
        Self {
            pipe,
            allow_autostart,
            idle: Mutex::new(Vec::new()),
        }
    }

    pub fn send(&self, req: &DaemonRequest) -> io::Result<DaemonResponse> {
        loop {
            let Some(mut conn) = self.idle.lock().unwrap().pop() else {
                break;
            };
            if let Ok(resp) = send_rpc_on_conn_as(&mut conn, BUILD_ID, CallerInterface::Mcp, req) {
                if resp.route != "version-mismatch" && resp.build_id == BUILD_ID {
                    self.idle.lock().unwrap().push(conn);
                    return Ok(resp);
                }
            }
            // Broken or stale-daemon connection: drop it and try the next one.
        }

        if self.allow_autostart {
            let resp = send_or_autostart_as(CallerInterface::Mcp, req)?;
            if let Ok(conn) = connect_pipe_client(&self.pipe, 200) {
                self.idle.lock().unwrap().push(conn);
            }
            return Ok(resp);
        }

        let mut conn = connect_pipe_client(&self.pipe, 1000)?;
        let resp = send_rpc_on_conn_as(&mut conn, BUILD_ID, CallerInterface::Mcp, req)?;
        self.idle.lock().unwrap().push(conn);
        Ok(resp)
    }
}

/// A `tools/call` still running, keyed by its JSON-RPC id.
struct Inflight {
    request_key: String,
    cancelled: bool,
}

/// Reads JSON-RPC lines and answers them. `tools/call` requests run on their own threads, so
/// parallel calls from the client run in parallel and `notifications/cancelled` can stop one.
/// Returns after stdin closes and every in-flight call has answered.
pub fn run_mcp_loop<R: BufRead, W: Write + Send>(
    reader: R,
    out: W,
    client: &PipeRpcClient,
) -> io::Result<()> {
    let policy = AxiPolicy::default();
    let out = Mutex::new(out);
    let inflight: Mutex<HashMap<String, Inflight>> = Mutex::new(HashMap::new());
    let seq = AtomicU64::new(1);

    thread::scope(|scope| -> io::Result<()> {
        for line in reader.lines() {
            let line = line?;
            let trimmed = line.trim();
            if trimmed.is_empty() {
                continue;
            }

            let msg: Value = match serde_json::from_str(trimmed) {
                Ok(v) => v,
                Err(e) => {
                    write_message(
                        &out,
                        &json!({
                            "jsonrpc": "2.0",
                            "id": Value::Null,
                            "error": { "code": -32700, "message": format!("Parse error: {e}") }
                        }),
                    )?;
                    continue;
                }
            };

            let method = msg.get("method").and_then(Value::as_str).unwrap_or("");
            let params = msg.get("params").cloned().unwrap_or_else(|| json!({}));

            if method == "notifications/cancelled" {
                if let Some(target) = params.get("requestId") {
                    cancel_call(client, &inflight, &target.to_string());
                }
                continue;
            }
            let Some(req_id) = msg.get("id").cloned() else {
                continue;
            };
            if method.starts_with("notifications/") {
                continue;
            }

            if method == "tools/call" {
                let id_key = req_id.to_string();
                let request_key = format!(
                    "mcp-{}-{}",
                    std::process::id(),
                    seq.fetch_add(1, Ordering::Relaxed)
                );
                inflight.lock().unwrap().insert(
                    id_key.clone(),
                    Inflight {
                        request_key: request_key.clone(),
                        cancelled: false,
                    },
                );
                let (out, inflight, policy) = (&out, &inflight, &policy);
                scope.spawn(move || {
                    let name = params.get("name").and_then(Value::as_str).unwrap_or("");
                    let args = params
                        .get("arguments")
                        .cloned()
                        .unwrap_or_else(|| json!({}));
                    let result = dispatch_tool(client, policy, name, &args, &request_key);
                    let cancelled = inflight
                        .lock()
                        .unwrap()
                        .remove(&id_key)
                        .is_some_and(|c| c.cancelled);
                    // A cancelled request gets no response (MCP cancellation rules).
                    if !cancelled {
                        let _ = write_message(
                            out,
                            &json!({ "jsonrpc": "2.0", "id": req_id, "result": result }),
                        );
                    }
                });
                continue;
            }

            let response = match method {
                "initialize" => {
                    let requested = params
                        .get("protocolVersion")
                        .and_then(Value::as_str)
                        .unwrap_or("");
                    let version = SUPPORTED_PROTOCOLS
                        .iter()
                        .find(|v| **v == requested)
                        .unwrap_or(&SUPPORTED_PROTOCOLS[0]);
                    json!({
                        "jsonrpc": "2.0",
                        "id": req_id,
                        "result": {
                            "protocolVersion": version,
                            "capabilities": { "tools": {} },
                            "serverInfo": { "name": "axish", "version": env!("CARGO_PKG_VERSION") },
                            "instructions": SERVER_INSTRUCTIONS
                        }
                    })
                }
                "ping" => json!({ "jsonrpc": "2.0", "id": req_id, "result": {} }),
                "tools/list" => json!({
                    "jsonrpc": "2.0",
                    "id": req_id,
                    "result": { "tools": tool_definitions() }
                }),
                _ => json!({
                    "jsonrpc": "2.0",
                    "id": req_id,
                    "error": { "code": -32601, "message": format!("Method not found: {method}") }
                }),
            };
            write_message(&out, &response)?;
        }
        Ok(())
    })
}

fn write_message<W: Write>(out: &Mutex<W>, msg: &Value) -> io::Result<()> {
    let mut w = out.lock().unwrap();
    writeln!(w, "{msg}")?;
    w.flush()
}

fn cancel_call(client: &PipeRpcClient, inflight: &Mutex<HashMap<String, Inflight>>, id: &str) {
    let key = {
        let mut map = inflight.lock().unwrap();
        let Some(call) = map.get_mut(id) else {
            return;
        };
        call.cancelled = true;
        call.request_key.clone()
    };
    let _ = client.send(&DaemonRequest::Cancel { request_key: key });
}

fn tool_definitions() -> Value {
    json!([
        {
            "name": "exec",
            "title": "Run shell command",
            "description": "Run a command on Windows. Accepts POSIX-lite (&&, ||, |, redirects, $VAR, cd, export) or PowerShell (cmdlets, loops run via real pwsh). In-process rg and coreutils, warm Python pool, whole process tree killed on timeout or cancel. Output is ANSI-stripped and truncated with a run_id for read_log. Non-zero exit codes are reported as [AXI: exit N]. Set background=true for dev servers and watchers (or end the command with &).",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "command": { "type": "string", "description": "Command line to run." },
                    "cwd": { "type": "string", "description": "Working directory. Default: the MCP server's directory." },
                    "timeout_ms": { "type": "integer", "description": "Total time budget for the whole command line. Default: AXISH_TIMEOUT_MS or 120000." },
                    "raw": { "type": "boolean", "description": "Skip ANSI stripping and truncation." },
                    "background": { "type": "boolean", "description": "Start as a background job and return a job id instead of waiting for exit." },
                    "interactive": { "type": "boolean", "description": "With background: attach a writable stdin pipe so job(action=\"input\") can send input and EOF. Default: false (stdin is NUL)." },
                    "wait_for": { "type": "string", "description": "With background: regex that marks the job as ready (e.g. \"Local:|listening on\"). Returns as soon as a line matches." },
                    "wait_ms": { "type": "integer", "description": "With background: how long to wait for wait_for or early exit. Default: 30000 with wait_for, else 2000." },
                    "persist": { "type": "boolean", "description": "With background: keep the job running after this agent session ends. Default: the job stops with the session." }
                },
                "required": ["command"]
            }
        },
        {
            "name": "search",
            "title": "Search code (ripgrep)",
            "description": "In-process ripgrep: respects .gitignore, prints path:line:text. Large results are grouped by file with a run_id for read_log.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "pattern": { "type": "string", "description": "Regex (or literal text with fixed_strings)." },
                    "path": { "type": "string", "description": "File or directory to search. Default: cwd." },
                    "cwd": { "type": "string", "description": "Base directory for relative paths. Default: the MCP server's directory." },
                    "glob": { "type": "string", "description": "Include glob, e.g. \"*.rs\" or \"!target/**\"." },
                    "type": { "type": "string", "description": "ripgrep file type, e.g. rust, ts, py." },
                    "fixed_strings": { "type": "boolean", "description": "Treat pattern as literal text." },
                    "ignore_case": { "type": "boolean" },
                    "context": { "type": "integer", "description": "Lines of context around each match." },
                    "max_count": { "type": "integer", "description": "Max matches per file." },
                    "files_only": { "type": "boolean", "description": "Print only matching file paths." }
                },
                "required": ["pattern"]
            },
            "annotations": { "readOnlyHint": true, "openWorldHint": false }
        },
        {
            "name": "read_log",
            "title": "Read truncated output",
            "description": "Read the full output of a truncated command by run_id: a line range, or every line matching `pattern` (regex) with its line number.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "run_id": { "type": "string" },
                    "start_line": { "type": "integer", "description": "First line (1-based). Default 1." },
                    "end_line": { "type": "integer", "description": "Last line. Default start_line + 199." },
                    "pattern": { "type": "string", "description": "Regex: return only matching lines (max 200)." },
                    "ignore_case": { "type": "boolean" }
                },
                "required": ["run_id"]
            },
            "annotations": { "readOnlyHint": true, "idempotentHint": true, "openWorldHint": false }
        },
        {
            "name": "job",
            "title": "Manage background jobs",
            "description": "Background jobs started by exec background=true. action=list shows all jobs; action=output returns new lines after since_line (or the last `tail` lines); action=input writes text (and optional EOF) to an interactive job's stdin and returns incremental output; action=kill stops the job and its whole process tree.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "action": { "type": "string", "enum": ["list", "output", "input", "kill"] },
                    "id": { "type": "string", "description": "Job id, e.g. j1." },
                    "since_line": { "type": "integer", "description": "For output: return lines after this line number." },
                    "tail": { "type": "integer", "description": "For output: number of last lines. Default 40." },
                    "input": { "type": "string", "description": "For input: text to write to the interactive job's stdin (include \\n for Enter)." },
                    "eof": { "type": "boolean", "description": "For input: close the job's stdin pipe (send EOF) after writing any input." },
                    "wait_for": { "type": "string", "description": "For input: regex to wait for in new output before returning." },
                    "wait_ms": { "type": "integer", "description": "For input: max milliseconds to wait for output, wait_for, or exit. Default 1000." }
                },
                "required": ["action"]
            }
        },
        {
            "name": "get_config",
            "title": "Get configuration and diagnostics",
            "description": "Read active axish runtime configuration (truncation limits, timeouts, blocked_commands, allowed_directories) and live daemon diagnostics (PythonPool health, active background jobs, detected fallback shells).",
            "inputSchema": {
                "type": "object",
                "properties": {},
                "required": []
            },
            "annotations": { "readOnlyHint": true, "idempotentHint": true, "openWorldHint": false }
        },
        {
            "name": "set_config",
            "title": "Update runtime configuration",
            "description": "Update a runtime configuration key in axishd and persist it to config.json. Changes take effect on the next command without restarting. Security keys (blocked_commands, allowed_directories, allow_mcp_security_edits) cannot be modified over MCP unless allow_mcp_security_edits is enabled locally.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "key": {
                        "type": "string",
                        "enum": [
                            "max_lines",
                            "head_lines",
                            "tail_lines",
                            "max_bytes",
                            "default_timeout_ms",
                            "idle_secs",
                            "blocked_commands",
                            "allowed_directories",
                            "allow_mcp_security_edits"
                        ],
                        "description": "Configuration key to update."
                    },
                    "value": {
                        "description": "New value for the key (integer, boolean, or array of strings depending on key)."
                    }
                },
                "required": ["key", "value"]
            }
        },
        {
            "name": "read_file",
            "title": "Read file with line pagination",
            "description": "Read a text file with 1-based line numbers without spawning a shell. Supports offset/limit, head, or tail slicing, detects binary files, enforces live allowed_directories, and spills oversized output to read_log.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "path": { "type": "string", "description": "File path to read (absolute or relative to cwd)." },
                    "cwd": { "type": "string", "description": "Base directory for relative paths. Default: the MCP server's directory." },
                    "offset": { "type": "integer", "minimum": 1, "description": "1-based starting line number (default: 1)." },
                    "limit": { "type": "integer", "minimum": 0, "description": "Maximum number of lines to return starting from offset." },
                    "head": { "type": "integer", "minimum": 0, "description": "Return only the first N lines (cannot be combined with tail, offset, or limit)." },
                    "tail": { "type": "integer", "minimum": 0, "description": "Return only the last N lines (cannot be combined with head, offset, or limit)." }
                },
                "required": ["path"]
            },
            "annotations": { "readOnlyHint": true, "openWorldHint": false }
        },
        {
            "name": "write_file",
            "title": "Write file atomically",
            "description": "Create, overwrite, or append to a file atomically via temp-file-and-rename. Optionally creates missing parent directories, enforces live allowed_directories, and reports Win32 locking processes on sharing violations.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "path": { "type": "string", "description": "Target file path (absolute or relative to cwd)." },
                    "content": { "type": "string", "description": "Text content to write." },
                    "cwd": { "type": "string", "description": "Base directory for relative paths. Default: the MCP server's directory." },
                    "mode": { "type": "string", "enum": ["overwrite", "append"], "description": "Write mode: overwrite (default) or append." },
                    "create_dirs": { "type": "boolean", "description": "Create missing parent directories before writing. Default: false." }
                },
                "required": ["path", "content"]
            },
            "annotations": { "readOnlyHint": false, "openWorldHint": false }
        },
        {
            "name": "edit_file",
            "title": "Apply surgical text edit",
            "description": "Apply an exact search-and-replace edit to a text file atomically. Preserves original CRLF or LF line endings, validates expected_replacements, supports dry_run unified diff previews, and returns fuzzy mismatch hints on failure.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "path": { "type": "string", "description": "Target file path (absolute or relative to cwd)." },
                    "old_text": { "type": "string", "description": "Exact text block to find and replace." },
                    "new_text": { "type": "string", "description": "Replacement text block." },
                    "cwd": { "type": "string", "description": "Base directory for relative paths. Default: the MCP server's directory." },
                    "expected_replacements": { "type": "integer", "minimum": 1, "description": "Exact number of occurrences expected to match. Default: 1." },
                    "dry_run": { "type": "boolean", "description": "Preview the unified diff without modifying the file. Default: false." }
                },
                "required": ["path", "old_text", "new_text"]
            },
            "annotations": { "readOnlyHint": false, "openWorldHint": false }
        },
        {
            "name": "list_directory",
            "title": "List directory entries",
            "description": "List sorted directory entries with file type and byte size. Supports optional recursion depth, .gitignore filtering, and hidden file inclusion, enforces live allowed_directories, and spills oversized listings to read_log.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "path": { "type": "string", "description": "Directory path to list (absolute or relative to cwd). Default: \".\"." },
                    "cwd": { "type": "string", "description": "Base directory for relative paths. Default: the MCP server's directory." },
                    "depth": { "type": "integer", "minimum": 1, "description": "Maximum recursion depth (1 = immediate children only). Default: 1." },
                    "respect_gitignore": { "type": "boolean", "description": "Honor .gitignore and .ignore rules. Default: true." },
                    "include_hidden": { "type": "boolean", "description": "Include hidden dotfiles and directories. Default: false." }
                },
                "required": []
            },
            "annotations": { "readOnlyHint": true, "openWorldHint": false }
        }
    ])
}

/// Jobs end with this MCP session (this process) unless the caller asks to `persist`.
fn session_owner(args: &Value) -> Option<u32> {
    (!bool_arg(args, "persist")).then(std::process::id)
}

fn env_timeout_ms_or_daemon_default() -> u64 {
    std::env::var("AXISH_TIMEOUT_MS")
        .ok()
        .and_then(|s| s.parse().ok())
        .unwrap_or(0)
}

fn str_arg<'a>(args: &'a Value, key: &str) -> Option<&'a str> {
    args.get(key).and_then(Value::as_str)
}

fn bool_arg(args: &Value, key: &str) -> bool {
    args.get(key).and_then(Value::as_bool).unwrap_or(false)
}

fn u64_arg(args: &Value, key: &str) -> Option<u64> {
    args.get(key).and_then(Value::as_u64)
}

fn dispatch_tool(
    client: &PipeRpcClient,
    policy: &AxiPolicy,
    name: &str,
    args: &Value,
    request_key: &str,
) -> Value {
    match name {
        "exec" => exec_tool(client, args, request_key),
        "search" => search_tool(client, args),
        "read_log" => read_log_tool(policy, args),
        "job" => job_tool(client, args),
        "get_config" => get_config_tool(client),
        "set_config" => set_config_tool(client, args),
        "read_file" => read_file_tool(client, args),
        "write_file" => write_file_tool(client, args),
        "edit_file" => edit_file_tool(client, args),
        "list_directory" => list_directory_tool(client, args),
        _ => tool_error(&format!("unknown tool: {name}")),
    }
}

fn exec_tool(client: &PipeRpcClient, args: &Value, request_key: &str) -> Value {
    let Some(command) = str_arg(args, "command") else {
        return tool_error("missing required argument: command");
    };
    let cwd = str_arg(args, "cwd")
        .map(str::to_string)
        .unwrap_or_else(current_cwd_string);

    if bool_arg(args, "background") {
        let wait_for = str_arg(args, "wait_for").map(str::to_string);
        let default_wait = if wait_for.is_some() {
            DEFAULT_READY_WAIT_MS
        } else {
            DEFAULT_JOB_WAIT_MS
        };
        let req = DaemonRequest::JobStart {
            command: command.to_string(),
            cwd,
            env: current_env_map(),
            wait_for,
            wait_ms: u64_arg(args, "wait_ms").unwrap_or(default_wait),
            owner_pid: session_owner(args),
            interactive: bool_arg(args, "interactive"),
        };
        return daemon_text_result(client.send(&req));
    }

    let resp = match client.send(&DaemonRequest::ExecShell {
        command: command.to_string(),
        cwd,
        env: current_env_map(),
        timeout_ms: u64_arg(args, "timeout_ms")
            .map(|n| n.max(1))
            .unwrap_or_else(env_timeout_ms_or_daemon_default),
        raw_output: bool_arg(args, "raw"),
        request_key: Some(request_key.to_string()),
        owner_pid: session_owner(args),
    }) {
        Ok(r) => r,
        Err(e) => return tool_error(&format!("axishd IPC error: {e}")),
    };

    let text = render_exec_text(&resp);
    json!({
        "content": [{ "type": "text", "text": text }],
        "isError": resp.exit_code != 0
    })
}

/// Joins stdout and stderr and appends the status an agent needs: exit code, timeout, cancel.
fn render_exec_text(resp: &DaemonResponse) -> String {
    let mut text = resp.stdout.clone();
    if !resp.stderr.is_empty() {
        if !text.is_empty() && !text.ends_with('\n') {
            text.push('\n');
        }
        text.push_str(&resp.stderr);
    }
    let mut note = |s: String| {
        if !text.is_empty() && !text.ends_with('\n') {
            text.push('\n');
        }
        text.push_str(&s);
    };
    if resp.timed_out {
        note(format!(
            "[AXI: timeout after {}ms — process tree killed. For servers/watchers use background=true]",
            resp.duration_ms
        ));
    } else if resp.cancelled {
        note("[AXI: cancelled — process tree killed]".to_string());
    } else if resp.exit_code != 0 && resp.route != "job" {
        note(format!("[AXI: exit {}]", resp.exit_code));
    }
    if text.is_empty() {
        text = "[AXI: no output]".to_string();
    }
    text
}

fn search_tool(client: &PipeRpcClient, args: &Value) -> Value {
    let Some(pattern) = str_arg(args, "pattern") else {
        return tool_error("missing required argument: pattern");
    };
    let mut rg_args = vec!["-n".to_string()];
    for (key, flag) in [
        ("ignore_case", "-i"),
        ("files_only", "-l"),
        ("fixed_strings", "-F"),
    ] {
        if bool_arg(args, key) {
            rg_args.push(flag.to_string());
        }
    }
    for (key, flag) in [("context", "-C"), ("max_count", "-m")] {
        if let Some(n) = u64_arg(args, key) {
            rg_args.push(flag.to_string());
            rg_args.push(n.to_string());
        }
    }
    for (key, flag) in [("glob", "-g"), ("type", "-t")] {
        if let Some(v) = str_arg(args, key) {
            rg_args.push(flag.to_string());
            rg_args.push(v.to_string());
        }
    }
    // `-e` keeps patterns that start with '-' from being read as flags.
    rg_args.push("-e".to_string());
    rg_args.push(pattern.to_string());
    if let Some(path) = str_arg(args, "path") {
        rg_args.push("--".to_string());
        rg_args.push(path.to_string());
    }

    let resp = match client.send(&DaemonRequest::ExecRg {
        args: rg_args,
        cwd: str_arg(args, "cwd")
            .map(str::to_string)
            .unwrap_or_else(current_cwd_string),
        raw_output: false,
    }) {
        Ok(r) => r,
        Err(e) => return tool_error(&format!("axishd IPC error: {e}")),
    };
    let text = if resp.stdout.is_empty() && resp.exit_code == 1 {
        "(no matches)".to_string()
    } else if resp.stderr.is_empty() {
        resp.stdout
    } else {
        format!("{}{}", resp.stdout, resp.stderr)
    };
    json!({
        "content": [{ "type": "text", "text": text }],
        "isError": resp.exit_code > 1
    })
}

fn read_log_tool(policy: &AxiPolicy, args: &Value) -> Value {
    let Some(run_id) = str_arg(args, "run_id") else {
        return tool_error("missing required argument: run_id");
    };
    let start = u64_arg(args, "start_line").unwrap_or(1) as usize;
    let end = u64_arg(args, "end_line").map(|e| e as usize);
    let pattern = str_arg(args, "pattern");
    let ignore_case = bool_arg(args, "ignore_case");

    match crate::log::read_log_filtered(
        &policy.log_dir,
        run_id,
        start,
        end,
        pattern,
        ignore_case,
        CallerInterface::Mcp,
    ) {
        Ok(text) => json!({
            "content": [{ "type": "text", "text": text }],
            "isError": false
        }),
        Err(crate::log::ReadLogError::InvalidPattern(e)) => {
            tool_error(&format!("invalid pattern: {e}"))
        }
        Err(crate::log::ReadLogError::Io(e)) => tool_error(&format!("read_log failed: {e}")),
    }
}

fn job_tool(client: &PipeRpcClient, args: &Value) -> Value {
    let id = || str_arg(args, "id").map(str::to_string);
    let req = match str_arg(args, "action") {
        Some("list") => DaemonRequest::JobList,
        Some("output") => {
            let Some(id) = id() else {
                return tool_error("job output needs an id");
            };
            DaemonRequest::JobOutput {
                id,
                since_line: u64_arg(args, "since_line").map(|n| n as usize),
                tail: u64_arg(args, "tail").map(|n| n as usize),
            }
        }
        Some("input") => {
            let Some(id) = id() else {
                return tool_error("job input needs an id");
            };
            let input = str_arg(args, "input").map(str::to_string);
            let eof = bool_arg(args, "eof");
            if input.as_deref().unwrap_or("").is_empty() && !eof {
                return tool_error("job input needs `input` text or `eof=true`");
            }
            DaemonRequest::JobInput {
                id,
                input,
                eof,
                wait_for: str_arg(args, "wait_for").map(str::to_string),
                wait_ms: u64_arg(args, "wait_ms"),
            }
        }
        Some("kill") => {
            let Some(id) = id() else {
                return tool_error("job kill needs an id");
            };
            DaemonRequest::JobKill { id }
        }
        _ => return tool_error("action must be one of: list, output, input, kill"),
    };
    daemon_text_result(client.send(&req))
}

fn get_config_tool(client: &PipeRpcClient) -> Value {
    daemon_text_result(client.send(&DaemonRequest::GetConfig))
}

fn set_config_tool(client: &PipeRpcClient, args: &Value) -> Value {
    let Some(key) = str_arg(args, "key") else {
        return tool_error("missing required argument: key");
    };
    let Some(value) = args.get("value") else {
        return tool_error("missing required argument: value");
    };
    daemon_text_result(client.send(&DaemonRequest::SetConfig {
        key: key.to_string(),
        value: value.clone(),
    }))
}

fn read_file_tool(client: &PipeRpcClient, args: &Value) -> Value {
    let Some(path) = str_arg(args, "path") else {
        return tool_error("missing required argument: path");
    };
    let cwd = str_arg(args, "cwd")
        .map(str::to_string)
        .unwrap_or_else(current_cwd_string);
    let req = DaemonRequest::ReadFile {
        path: path.to_string(),
        cwd,
        offset: u64_arg(args, "offset").map(|n| n as usize),
        limit: u64_arg(args, "limit").map(|n| n as usize),
        head: u64_arg(args, "head").map(|n| n as usize),
        tail: u64_arg(args, "tail").map(|n| n as usize),
    };
    daemon_text_result(client.send(&req))
}

fn write_file_tool(client: &PipeRpcClient, args: &Value) -> Value {
    let Some(path) = str_arg(args, "path") else {
        return tool_error("missing required argument: path");
    };
    let Some(content) = str_arg(args, "content") else {
        return tool_error("missing required argument: content");
    };
    let append = match str_arg(args, "mode").unwrap_or("overwrite") {
        "overwrite" => false,
        "append" => true,
        other => {
            return tool_error(&format!(
                "write_file: invalid mode '{other}'; expected 'overwrite' or 'append'"
            ));
        }
    };
    let cwd = str_arg(args, "cwd")
        .map(str::to_string)
        .unwrap_or_else(current_cwd_string);
    let req = DaemonRequest::WriteFile {
        path: path.to_string(),
        cwd,
        content: content.to_string(),
        append,
        create_dirs: bool_arg(args, "create_dirs"),
    };
    daemon_text_result(client.send(&req))
}

fn edit_file_tool(client: &PipeRpcClient, args: &Value) -> Value {
    let Some(path) = str_arg(args, "path") else {
        return tool_error("missing required argument: path");
    };
    let Some(old_text) = str_arg(args, "old_text") else {
        return tool_error("missing required argument: old_text");
    };
    let Some(new_text) = str_arg(args, "new_text") else {
        return tool_error("missing required argument: new_text");
    };
    let cwd = str_arg(args, "cwd")
        .map(str::to_string)
        .unwrap_or_else(current_cwd_string);
    let req = DaemonRequest::EditFile {
        path: path.to_string(),
        cwd,
        old_text: old_text.to_string(),
        new_text: new_text.to_string(),
        expected_replacements: u64_arg(args, "expected_replacements").unwrap_or(1) as usize,
        dry_run: bool_arg(args, "dry_run"),
    };
    daemon_text_result(client.send(&req))
}

fn list_directory_tool(client: &PipeRpcClient, args: &Value) -> Value {
    let path = str_arg(args, "path").unwrap_or(".").to_string();
    let cwd = str_arg(args, "cwd")
        .map(str::to_string)
        .unwrap_or_else(current_cwd_string);
    let respect_gitignore = args
        .get("respect_gitignore")
        .and_then(Value::as_bool)
        .unwrap_or(true);
    let req = DaemonRequest::ListDirectory {
        path,
        cwd,
        depth: u64_arg(args, "depth").unwrap_or(1) as usize,
        respect_gitignore,
        include_hidden: bool_arg(args, "include_hidden"),
    };
    daemon_text_result(client.send(&req))
}

fn daemon_text_result(resp: io::Result<DaemonResponse>) -> Value {
    match resp {
        Ok(r) => {
            let text = if r.exit_code == 0 { r.stdout } else { r.stderr };
            json!({
                "content": [{ "type": "text", "text": text }],
                "isError": r.exit_code != 0
            })
        }
        Err(e) => tool_error(&format!("axishd IPC error: {e}")),
    }
}

fn tool_error(msg: &str) -> Value {
    json!({
        "content": [{ "type": "text", "text": msg }],
        "isError": true
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use axish_daemon::run_daemon_server_on;
    use std::io::{Cursor, Read};
    use std::sync::mpsc;
    use std::thread::JoinHandle;
    use std::time::{Duration, Instant};

    fn start_test_daemon(tag: &str) -> (String, JoinHandle<()>) {
        let pipe = format!(r"\\.\pipe\axishd-mcp-{tag}-{}", std::process::id());
        let (tx, rx) = mpsc::channel();
        let srv_pipe = pipe.clone();
        let srv = thread::spawn(move || {
            let _ = run_daemon_server_on(&srv_pipe, Duration::from_secs(30), Some(tx));
        });
        rx.recv_timeout(Duration::from_secs(5))
            .expect("daemon ready");
        (pipe, srv)
    }

    fn stop_test_daemon(client: &PipeRpcClient, srv: JoinHandle<()>) {
        let _ = client.send(&DaemonRequest::Shutdown);
        let _ = srv.join();
    }

    fn call(id: u64, tool: &str, args: Value) -> String {
        json!({
            "jsonrpc": "2.0", "id": id, "method": "tools/call",
            "params": { "name": tool, "arguments": args }
        })
        .to_string()
            + "\n"
    }

    /// Runs the MCP loop over `input` and returns responses keyed by id.
    fn run_lines(input: &str, client: &PipeRpcClient) -> HashMap<u64, Value> {
        let mut out = Vec::new();
        run_mcp_loop(Cursor::new(input.to_string()), &mut out, client).unwrap();
        String::from_utf8(out)
            .unwrap()
            .lines()
            .map(|l| {
                let v: Value = serde_json::from_str(l).expect("stdout carries only JSON-RPC");
                (v["id"].as_u64().unwrap(), v)
            })
            .collect()
    }

    fn text(v: &Value) -> String {
        v["result"]["content"][0]["text"]
            .as_str()
            .unwrap_or_default()
            .to_string()
    }

    #[test]
    fn mcp_handshake_and_tools_list_are_fast_and_pure_json() {
        let input = concat!(
            "{\"jsonrpc\":\"2.0\",\"id\":1,\"method\":\"initialize\",\"params\":{\"protocolVersion\":\"2025-03-26\"}}\n",
            "{\"jsonrpc\":\"2.0\",\"method\":\"notifications/initialized\"}\n",
            "{\"jsonrpc\":\"2.0\",\"id\":2,\"method\":\"tools/list\",\"params\":{}}\n"
        );
        let mut out = Vec::new();
        // Unused pipe name proves initialize and tools/list never touch the Named Pipe
        let client = PipeRpcClient::new(r"\\.\pipe\axishd-nonexistent-test".into(), false);
        let t0 = Instant::now();
        run_mcp_loop(Cursor::new(input), &mut out, &client).unwrap();
        let elapsed_ms = t0.elapsed().as_millis();
        assert!(elapsed_ms < 50, "handshake took {elapsed_ms}ms");

        let text = String::from_utf8(out).unwrap();
        let lines: Vec<&str> = text.lines().collect();
        assert_eq!(lines.len(), 2);
        let v1: Value = serde_json::from_str(lines[0]).unwrap();
        let v2: Value = serde_json::from_str(lines[1]).unwrap();
        assert_eq!(v1["id"], 1);
        assert_eq!(v1["result"]["protocolVersion"], "2025-03-26");
        assert!(v1["result"]["instructions"].is_string());
        assert_eq!(v2["id"], 2);
        let names: Vec<&str> = v2["result"]["tools"]
            .as_array()
            .unwrap()
            .iter()
            .map(|t| t["name"].as_str().unwrap())
            .collect();
        assert_eq!(
            names,
            [
                "exec",
                "search",
                "read_log",
                "job",
                "get_config",
                "set_config",
                "read_file",
                "write_file",
                "edit_file",
                "list_directory"
            ]
        );
        let tools = v2["result"]["tools"].as_array().unwrap();
        let exec_props = &tools[0]["inputSchema"]["properties"];
        assert_eq!(exec_props["interactive"]["type"], "boolean");
        let job_props = &tools[3]["inputSchema"]["properties"];
        assert_eq!(
            job_props["action"]["enum"],
            json!(["list", "output", "input", "kill"])
        );
        assert_eq!(job_props["input"]["type"], "string");
        assert_eq!(job_props["eof"]["type"], "boolean");
        assert_eq!(job_props["wait_for"]["type"], "string");
        assert_eq!(job_props["wait_ms"]["type"], "integer");
        assert_eq!(tools[6]["annotations"]["readOnlyHint"], true);
        assert_eq!(tools[7]["annotations"]["readOnlyHint"], false);
        assert_eq!(tools[8]["annotations"]["readOnlyHint"], false);
        assert_eq!(tools[9]["annotations"]["readOnlyHint"], true);
        let instructions = v1["result"]["instructions"].as_str().unwrap();
        assert!(instructions.contains("interactive=true"));
        assert!(instructions.contains("read_file"));
        assert!(instructions.contains("write_file"));
        assert!(instructions.contains("edit_file"));
        assert!(instructions.contains("list_directory"));
    }

    #[test]
    fn job_tool_validates_input_arguments_before_ipc() {
        let client = PipeRpcClient::new(r"\\.\pipe\axishd-nonexistent-test".into(), false);
        let missing_id = job_tool(&client, &json!({"action": "input", "input": "hi\n"}));
        assert_eq!(missing_id["isError"], true);
        assert!(missing_id["content"][0]["text"]
            .as_str()
            .unwrap()
            .contains("needs an id"));

        let empty_input = job_tool(&client, &json!({"action": "input", "id": "j1"}));
        assert_eq!(empty_input["isError"], true);
        assert!(empty_input["content"][0]["text"]
            .as_str()
            .unwrap()
            .contains("eof=true"));
    }

    #[test]
    fn initialize_falls_back_to_newest_protocol_for_unknown_version() {
        let input = "{\"jsonrpc\":\"2.0\",\"id\":1,\"method\":\"initialize\",\"params\":{\"protocolVersion\":\"1999-01-01\"}}\n";
        let client = PipeRpcClient::new(r"\\.\pipe\axishd-nonexistent-test".into(), false);
        let res = run_lines(input, &client);
        assert_eq!(res[&1]["result"]["protocolVersion"], SUPPORTED_PROTOCOLS[0]);
    }

    #[test]
    fn mcp_tools_call_routes_through_shared_daemon_pipe() {
        let (pipe, srv) = start_test_daemon("route");
        let client = PipeRpcClient::new(pipe, false);
        let input = call(1, "exec", json!({"command": "echo shared_pipe_ok"}))
            + &call(2, "exec", json!({"command": "echo reuse_pipe_ok"}));
        let res = run_lines(&input, &client);
        assert_eq!(text(&res[&1]), "shared_pipe_ok\n");
        assert_eq!(text(&res[&2]), "reuse_pipe_ok\n");
        stop_test_daemon(&client, srv);
    }

    #[test]
    fn parallel_tool_calls_run_concurrently_and_fast_calls_do_not_wait() {
        let (pipe, srv) = start_test_daemon("parallel");
        let client = PipeRpcClient::new(pipe, false);
        // Two 2-second commands plus a fast echo: serial dispatch would take >= 4s.
        let slow = json!({"command": "ping -n 3 127.0.0.1"});
        let input = call(1, "exec", slow.clone())
            + &call(2, "exec", slow)
            + &call(3, "exec", json!({"command": "echo fast"}));
        let t0 = Instant::now();
        let res = run_lines(&input, &client);
        let elapsed = t0.elapsed();
        assert_eq!(res.len(), 3);
        assert_eq!(text(&res[&3]), "fast\n");
        assert!(
            elapsed < Duration::from_millis(3500),
            "calls were serialized: {elapsed:?}"
        );
        stop_test_daemon(&client, srv);
    }

    #[test]
    fn exec_reports_exit_code_and_whole_line_timeout() {
        let (pipe, srv) = start_test_daemon("exit");
        let client = PipeRpcClient::new(pipe, false);
        let input = call(
            1,
            "exec",
            json!({"command": "python -c \"import sys; print('boom'); sys.exit(3)\""}),
        ) + &call(
            2,
            "exec",
            json!({
                "command": "ping -n 3 127.0.0.1 && ping -n 3 127.0.0.1 && ping -n 3 127.0.0.1",
                "timeout_ms": 2500
            }),
        );
        let t0 = Instant::now();
        let res = run_lines(&input, &client);
        assert!(text(&res[&1]).contains("boom"));
        assert!(
            text(&res[&1]).ends_with("[AXI: exit 3]"),
            "{}",
            text(&res[&1])
        );
        assert_eq!(res[&1]["result"]["isError"], true);
        assert!(
            text(&res[&2]).contains("[AXI: timeout"),
            "{}",
            text(&res[&2])
        );
        assert!(
            t0.elapsed() < Duration::from_secs(5),
            "timeout applied per command instead of per line: {:?}",
            t0.elapsed()
        );
        stop_test_daemon(&client, srv);
    }

    /// Reader that yields `head`, then blocks until `release` fires before yielding `tail`, so a
    /// cancel notification arrives while the call is running.
    struct GatedReader {
        parts: Vec<(Vec<u8>, Option<Duration>)>,
        cur: Cursor<Vec<u8>>,
    }

    impl Read for GatedReader {
        fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
            loop {
                let n = self.cur.read(buf)?;
                if n > 0 {
                    return Ok(n);
                }
                if self.parts.is_empty() {
                    return Ok(0);
                }
                let (bytes, delay) = self.parts.remove(0);
                if let Some(d) = delay {
                    thread::sleep(d);
                }
                self.cur = Cursor::new(bytes);
            }
        }
    }

    #[test]
    fn cancelled_notification_kills_running_command_and_suppresses_response() {
        let (pipe, srv) = start_test_daemon("cancel");
        let client = PipeRpcClient::new(pipe, false);
        let start = call(1, "exec", json!({"command": "ping -n 30 127.0.0.1"}));
        let cancel = json!({
            "jsonrpc": "2.0", "method": "notifications/cancelled",
            "params": { "requestId": 1, "reason": "user pressed Esc" }
        })
        .to_string()
            + "\n";
        let reader = io::BufReader::new(GatedReader {
            parts: vec![
                (start.into_bytes(), None),
                (cancel.into_bytes(), Some(Duration::from_millis(500))),
                (
                    call(2, "exec", json!({"command": "echo after"})).into_bytes(),
                    None,
                ),
            ],
            cur: Cursor::new(Vec::new()),
        });
        let mut out = Vec::new();
        let t0 = Instant::now();
        run_mcp_loop(reader, &mut out, &client).unwrap();
        assert!(
            t0.elapsed() < Duration::from_secs(5),
            "cancel did not stop the command: {:?}",
            t0.elapsed()
        );
        let out = String::from_utf8(out).unwrap();
        let ids: Vec<u64> = out
            .lines()
            .map(|l| {
                serde_json::from_str::<Value>(l).unwrap()["id"]
                    .as_u64()
                    .unwrap()
            })
            .collect();
        assert_eq!(ids, [2], "cancelled call must not answer: {out}");
        stop_test_daemon(&client, srv);
    }

    #[test]
    fn search_supports_cwd_path_literal_and_dash_patterns() {
        let (pipe, srv) = start_test_daemon("search");
        let client = PipeRpcClient::new(pipe, false);
        let crate_dir = env!("CARGO_MANIFEST_DIR");
        let input = call(
            1,
            "search",
            json!({"pattern": "Mutex<HashMap<String, Inflight>>", "fixed_strings": true,
                   "cwd": crate_dir, "path": "src"}),
        ) + &call(
            2,
            "search",
            json!({"pattern": "--no-daemon", "fixed_strings": true, "cwd": crate_dir,
                   "path": "src/cli.rs"}),
        );
        let res = run_lines(&input, &client);
        assert!(text(&res[&1]).contains("mcp.rs:"), "{}", text(&res[&1]));
        assert!(
            text(&res[&2]).contains("\"--no-daemon\""),
            "{}",
            text(&res[&2])
        );
        assert_eq!(res[&2]["result"]["isError"], false);
        stop_test_daemon(&client, srv);
    }

    #[test]
    fn read_log_pattern_greps_full_spill_log() {
        let (pipe, srv) = start_test_daemon("grep");
        let client = PipeRpcClient::new(pipe, false);
        let py =
            "for i in range(1, 501): print('FAILED case %d' % i if i in (7, 250) else 'ok %d' % i)";
        let res = run_lines(
            &call(1, "exec", json!({"command": format!("python -c \"{py}\"")})),
            &client,
        );
        let body = text(&res[&1]);
        assert!(
            !body.contains("axish log"),
            "MCP output leaked CLI hint: {body}"
        );
        let run_id = body
            .split("read_log(run_id=\"")
            .nth(1)
            .and_then(|s| s.split('"').next())
            .expect("truncated output carries a run_id in read_log hint")
            .to_string();
        let res = run_lines(
            &call(
                2,
                "read_log",
                json!({"run_id": run_id, "pattern": "^FAILED"}),
            ),
            &client,
        );
        assert_eq!(text(&res[&2]), "7: FAILED case 7\n250: FAILED case 250\n");
        stop_test_daemon(&client, srv);
    }

    #[test]
    fn get_config_set_config_and_blocklist_work_live_over_mcp() {
        let (pipe, srv) = start_test_daemon("config");
        let client = PipeRpcClient::new(pipe, false);

        // 1. get_config returns active config and live diagnostics
        let res = run_lines(&call(1, "get_config", json!({})), &client);
        assert_eq!(res[&1]["result"]["isError"], false);
        let snap: Value = serde_json::from_str(&text(&res[&1])).expect("valid config JSON");
        assert!(snap["config"]["max_lines"].is_u64());
        assert!(snap["diagnostics"]["pypool"]["status"].is_string());
        assert!(snap["diagnostics"]["shells"].is_object());

        // 2. set_config rejects security keys over MCP by default
        let res = run_lines(
            &call(
                2,
                "set_config",
                json!({"key": "blocked_commands", "value": []}),
            ),
            &client,
        );
        assert_eq!(res[&2]["result"]["isError"], true);
        assert!(
            text(&res[&2]).contains("[AXI: permission_denied]"),
            "{}",
            text(&res[&2])
        );

        // 3. blocked command fails before spawn over MCP exec
        let res = run_lines(
            &call(3, "exec", json!({"command": "diskpart /s script.txt"})),
            &client,
        );
        assert_eq!(res[&3]["result"]["isError"], true);
        assert!(
            text(&res[&3]).contains("[AXI: blocked_command]"),
            "{}",
            text(&res[&3])
        );

        // 4. set_config for max_lines takes effect on the very next exec without restarting axishd
        let orig_max_lines = snap["config"]["max_lines"].as_u64().unwrap_or(180);
        let py_200 = "for i in range(1, 201): print('line %d' % i)";
        let res = run_lines(
            &call(
                4,
                "exec",
                json!({"command": format!("python -c \"{py_200}\"")}),
            ),
            &client,
        );
        assert!(
            text(&res[&4]).contains("[AXI: truncated"),
            "expected truncation at default max_lines=180: {}",
            text(&res[&4])
        );

        let res = run_lines(
            &call(5, "set_config", json!({"key": "max_lines", "value": 250})),
            &client,
        );
        assert_eq!(res[&5]["result"]["isError"], false, "{}", text(&res[&5]));

        let res = run_lines(
            &call(
                6,
                "exec",
                json!({"command": format!("python -c \"{py_200}\"")}),
            ),
            &client,
        );
        assert!(
            !text(&res[&6]).contains("[AXI: truncated"),
            "expected no truncation after live max_lines=250: {}",
            text(&res[&6])
        );

        // Restore original max_lines so other tests see clean defaults
        let _ = run_lines(
            &call(
                7,
                "set_config",
                json!({"key": "max_lines", "value": orig_max_lines}),
            ),
            &client,
        );

        stop_test_daemon(&client, srv);
    }

    fn start_isolated_test_daemon(
        tag: &str,
        config_path: std::path::PathBuf,
    ) -> (String, JoinHandle<()>) {
        let pipe = format!(r"\\.\pipe\axishd-mcp-{tag}-{}", std::process::id());
        let (tx, rx) = mpsc::channel();
        let srv_pipe = pipe.clone();
        let log_dir = AxiPolicy::default().log_dir;
        let srv = thread::spawn(move || {
            let _ = axish_daemon::run_daemon_server_with_config(
                &srv_pipe,
                Duration::from_secs(30),
                config_path,
                log_dir,
                Some(tx),
            );
        });
        rx.recv_timeout(Duration::from_secs(5))
            .expect("daemon ready");
        (pipe, srv)
    }

    #[test]
    fn mcp_file_and_edit_tools_work_end_to_end_and_enforce_live_allowed_directories() {
        let base = std::env::temp_dir().join(format!("axish-mcp-fileops-{}", std::process::id()));
        let allowed = base.join("workspace");
        let outside = base.join("outside");
        let _ = std::fs::remove_dir_all(&base);
        std::fs::create_dir_all(&allowed).unwrap();
        std::fs::create_dir_all(&outside).unwrap();
        std::fs::write(outside.join("secret.txt"), "top secret\n").unwrap();

        let (pipe, srv) = start_isolated_test_daemon("fileops", base.join("config.json"));
        let client = PipeRpcClient::new(pipe.clone(), false);
        let cwd = allowed.to_string_lossy().into_owned();

        // 1. write_file creates parent dirs and writes CRLF file atomically
        let res = run_lines(
            &call(
                1,
                "write_file",
                json!({
                    "path": "sub/demo.txt",
                    "cwd": cwd,
                    "content": "one\r\ntwo\r\nthree\r\nfour\r\n",
                    "create_dirs": true
                }),
            ),
            &client,
        );
        assert_eq!(res[&1]["result"]["isError"], false, "{}", text(&res[&1]));
        assert!(text(&res[&1]).contains("mode: overwrite"));

        // 2. write_file append mode
        let res = run_lines(
            &call(
                2,
                "write_file",
                json!({
                    "path": "sub/demo.txt",
                    "cwd": cwd,
                    "content": "five\r\n",
                    "mode": "append"
                }),
            ),
            &client,
        );
        assert_eq!(res[&2]["result"]["isError"], false, "{}", text(&res[&2]));

        // 3. read_file with offset/limit, head, and tail
        let input = call(
            3,
            "read_file",
            json!({"path": "sub/demo.txt", "cwd": cwd, "offset": 2, "limit": 2}),
        ) + &call(
            4,
            "read_file",
            json!({"path": "sub/demo.txt", "cwd": cwd, "head": 2}),
        ) + &call(
            5,
            "read_file",
            json!({"path": "sub/demo.txt", "cwd": cwd, "tail": 2}),
        );
        let res = run_lines(&input, &client);
        assert_eq!(
            text(&res[&3]),
            "2: two\n3: three\n[showing lines 2-3 of 5]\n"
        );
        assert_eq!(text(&res[&4]), "1: one\n2: two\n[showing lines 1-2 of 5]\n");
        assert_eq!(
            text(&res[&5]),
            "4: four\n5: five\n[showing lines 4-5 of 5]\n"
        );

        // 4. edit_file dry_run preview, CRLF preservation, and fuzzy mismatch hint
        let res = run_lines(
            &call(
                6,
                "edit_file",
                json!({
                    "path": "sub/demo.txt",
                    "cwd": cwd,
                    "old_text": "two\nthree",
                    "new_text": "TWO\nTHREE",
                    "dry_run": true
                }),
            ),
            &client,
        );
        assert_eq!(res[&6]["result"]["isError"], false);
        assert!(text(&res[&6]).contains("[dry_run]"), "{}", text(&res[&6]));
        assert!(text(&res[&6]).contains("+TWO"), "{}", text(&res[&6]));
        // File was not modified by dry_run
        assert_eq!(
            std::fs::read(allowed.join("sub").join("demo.txt")).unwrap(),
            b"one\r\ntwo\r\nthree\r\nfour\r\nfive\r\n"
        );

        let res = run_lines(
            &call(
                7,
                "edit_file",
                json!({
                    "path": "sub/demo.txt",
                    "cwd": cwd,
                    "old_text": "two\nthree",
                    "new_text": "TWO\nTHREE",
                    "expected_replacements": 1
                }),
            ),
            &client,
        );
        assert_eq!(res[&7]["result"]["isError"], false, "{}", text(&res[&7]));
        // Original CRLF line endings are preserved
        assert_eq!(
            std::fs::read(allowed.join("sub").join("demo.txt")).unwrap(),
            b"one\r\nTWO\r\nTHREE\r\nfour\r\nfive\r\n"
        );

        let res = run_lines(
            &call(
                8,
                "edit_file",
                json!({
                    "path": "sub/demo.txt",
                    "cwd": cwd,
                    "old_text": "one\nTWO_typo\nTHREE",
                    "new_text": "x"
                }),
            ),
            &client,
        );
        assert_eq!(res[&8]["result"]["isError"], true);
        assert!(
            text(&res[&8]).contains("Closest match"),
            "{}",
            text(&res[&8])
        );

        // 5. list_directory honors depth and .gitignore
        std::fs::write(allowed.join(".gitignore"), "ignored.tmp\n").unwrap();
        std::fs::write(allowed.join("ignored.tmp"), "skip").unwrap();
        std::fs::write(allowed.join("alpha.txt"), "abc").unwrap();
        let res = run_lines(
            &call(
                9,
                "list_directory",
                json!({"path": ".", "cwd": cwd, "depth": 2, "respect_gitignore": true}),
            ),
            &client,
        );
        assert_eq!(res[&9]["result"]["isError"], false, "{}", text(&res[&9]));
        let listing = text(&res[&9]);
        assert!(listing.contains("alpha.txt"), "{listing}");
        assert!(listing.contains("sub/demo.txt"), "{listing}");
        assert!(!listing.contains("ignored.tmp"), "{listing}");

        // 6. Update allowed_directories live on axishd (as CLI) and verify all 4 tools immediately reject outside paths
        {
            let mut cli_conn = connect_pipe_client(&pipe, 1000).unwrap();
            let resp = send_rpc_on_conn_as(
                &mut cli_conn,
                BUILD_ID,
                CallerInterface::Cli,
                &DaemonRequest::SetConfig {
                    key: "allowed_directories".into(),
                    value: json!([allowed.to_string_lossy()]),
                },
            )
            .unwrap();
            assert_eq!(resp.exit_code, 0, "{}", resp.stderr);
        }

        let blocked_calls = call(
            10,
            "read_file",
            json!({"path": "../outside/secret.txt", "cwd": cwd}),
        ) + &call(
            11,
            "write_file",
            json!({"path": "../outside/escape.txt", "cwd": cwd, "content": "bad"}),
        ) + &call(
            12,
            "edit_file",
            json!({"path": "../outside/secret.txt", "cwd": cwd, "old_text": "top", "new_text": "no"}),
        ) + &call(
            13,
            "list_directory",
            json!({"path": "../outside", "cwd": cwd}),
        );
        let res = run_lines(&blocked_calls, &client);
        for id in 10..=13 {
            assert_eq!(
                res[&id]["result"]["isError"],
                true,
                "expected id {id} to be blocked: {}",
                text(&res[&id])
            );
            assert!(
                text(&res[&id]).contains("[AXI: blocked_directory]"),
                "id {id}: {}",
                text(&res[&id])
            );
        }

        stop_test_daemon(&client, srv);
        let _ = std::fs::remove_dir_all(&base);
    }
}
