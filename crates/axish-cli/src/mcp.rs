use std::collections::{BTreeMap, HashMap};
use std::fs::File;
use std::io::{self, BufRead, Write};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Mutex;
use std::thread;

use axish_core::axi::AxiPolicy;
use axish_core::config::{ConfigSnapshot, RuntimeConfig, ShellKind, VALID_SHELLS};
use axish_core::env_policy::{
    insert_env_case_insensitive, validate_env_var_name, validate_env_var_value,
};
use axish_core::ipc::{
    pipe_name, CallerInterface, DaemonPayload, DaemonRequest, DaemonResponse, JobMetadata,
    TimeoutPolicy, BUILD_ID, MAX_TTY_DIM,
};
use axish_daemon::{
    current_cwd_string, current_env_map, send_or_autostart_as, send_rpc_on_conn_as, RpcError,
    DEFAULT_JOB_WAIT_MS,
};
use axish_win32::pipe::connect_pipe_client;
use serde_json::{json, Value};

/// MCP protocol revisions this server speaks, newest first.
const SUPPORTED_PROTOCOLS: &[&str] = &["2025-06-18", "2025-03-26", "2024-11-05"];
/// Earliest MCP protocol revision supporting tool `outputSchema` and `structuredContent`.
const STRUCTURED_OUTPUT_PROTOCOL: &str = "2025-06-18";

fn supports_structured_outputs(protocol: &str) -> bool {
    protocol >= STRUCTURED_OUTPUT_PROTOCOL
}
/// Default wait after a background start when `wait_for` is given.
const DEFAULT_READY_WAIT_MS: u64 = 30_000;

const SERVER_INSTRUCTIONS: &str = "axish is a fast Windows shell for agents. \
Use `exec` for commands (bash or PowerShell) and `search` for code search. \
Independent calls run in parallel. Long output is truncated with a run_id: read more with \
`read_log` (line range, or `pattern` to grep the full log) instead of re-running the command. \
For dev servers and watchers use `exec` with background=true (optionally wait_for a ready regex); \
add interactive=true for REPLs, prompts, or shells that read stdin, or tty=true (foreground, \
with yield_ms/on_timeout=\"detach\", or with background=true) for a native Windows ConPTY \
pseudoconsole with resize and Ctrl+C support, then use `job` to send input, resize, read output, \
or kill it. Use `get_config` to inspect active limits, safety guardrails, PythonPool health, and \
detected shells, or `set_config` to tune runtime limits without restarting.";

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

    pub fn send(&self, req: &DaemonRequest) -> Result<DaemonResponse, RpcError> {
        loop {
            let Some(mut conn) = self.idle.lock().unwrap().pop() else {
                break;
            };
            match send_rpc_on_conn_as(&mut conn, BUILD_ID, CallerInterface::Mcp, req) {
                Ok(resp) => {
                    self.idle.lock().unwrap().push(conn);
                    return Ok(resp);
                }
                // The daemon behind this connection is gone: drop it and try the next one.
                Err(RpcError::NotStarted(_)) => {}
                Err(e) => return Err(e),
            }
        }

        if self.allow_autostart {
            let resp = send_or_autostart_as(CallerInterface::Mcp, req)?;
            if let Ok(conn) = connect_pipe_client(&self.pipe, 200) {
                self.idle.lock().unwrap().push(conn);
            }
            return Ok(resp);
        }

        let mut conn = connect_pipe_client(&self.pipe, 1000).map_err(RpcError::NotStarted)?;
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
    let mut negotiated_protocol: &str = SUPPORTED_PROTOCOLS[0];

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
                let structured = supports_structured_outputs(negotiated_protocol);
                scope.spawn(move || {
                    let name = params.get("name").and_then(Value::as_str).unwrap_or("");
                    let args = params
                        .get("arguments")
                        .cloned()
                        .unwrap_or_else(|| json!({}));
                    let result =
                        dispatch_tool(client, policy, name, &args, &request_key, structured);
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
                        .copied()
                        .find(|v| *v == requested)
                        .unwrap_or(SUPPORTED_PROTOCOLS[0]);
                    negotiated_protocol = version;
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
                    "result": { "tools": tool_definitions_for(supports_structured_outputs(negotiated_protocol)) }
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

fn job_status_schema() -> Value {
    json!({
        "type": "string",
        "enum": ["starting", "running", "exited", "killed", "failed", "lost"]
    })
}

fn job_entry_schema() -> Value {
    json!({
        "type": "object",
        "properties": {
            "job_id": { "type": "string" },
            "status": job_status_schema(),
            "pid": { "type": "integer", "minimum": 0 },
            "command": { "type": "string" },
            "cwd": { "type": "string" },
            "exit_code": { "type": "integer" },
            "line_count": { "type": "integer", "minimum": 0 },
            "duration_ms": { "type": "integer", "minimum": 0 },
            "interactive": { "type": "boolean" },
            "tty": { "type": "boolean" },
            "cols": { "type": "integer", "minimum": 1 },
            "rows": { "type": "integer", "minimum": 1 },
            "reason": { "type": "string" }
        },
        "required": [
            "job_id",
            "status",
            "pid",
            "command",
            "cwd",
            "line_count",
            "duration_ms",
            "interactive",
            "tty"
        ],
        "additionalProperties": false
    })
}

fn runtime_config_schema() -> Value {
    json!({
        "type": "object",
        "properties": {
            "max_lines": { "type": "integer", "minimum": 1 },
            "head_lines": { "type": "integer", "minimum": 0 },
            "tail_lines": { "type": "integer", "minimum": 0 },
            "max_bytes": { "type": "integer", "minimum": 1 },
            "default_timeout_ms": { "type": "integer", "minimum": 1 },
            "idle_secs": { "type": "integer", "minimum": 1 },
            "default_shell": { "type": "string", "enum": ["auto", "bash", "pwsh", "powershell", "cmd"] },
            "blocked_commands": { "type": "array", "items": { "type": "string" } },
            "allowed_directories": { "type": "array", "items": { "type": "string" } },
            "allow_mcp_security_edits": { "type": "boolean" },
            "env_inherit": { "type": "string", "enum": ["all", "core", "none"] },
            "env_ignore_default_excludes": { "type": "boolean" },
            "env_exclude": { "type": "array", "items": { "type": "string" } },
            "env_include_only": { "type": "array", "items": { "type": "string" } },
            "env_set": { "type": "object", "additionalProperties": { "type": "string" } }
        },
        "required": [
            "max_lines",
            "head_lines",
            "tail_lines",
            "max_bytes",
            "default_timeout_ms",
            "idle_secs",
            "default_shell",
            "blocked_commands",
            "allowed_directories",
            "allow_mcp_security_edits",
            "env_inherit",
            "env_ignore_default_excludes",
            "env_exclude",
            "env_include_only",
            "env_set"
        ],
        "additionalProperties": false
    })
}

fn exec_output_schema() -> Value {
    json!({
        "type": "object",
        "properties": {
            "exit_code": { "type": "integer" },
            "timed_out": { "type": "boolean" },
            "cancelled": { "type": "boolean" },
            "blocked": { "type": "boolean" },
            "route": { "type": "string" },
            "duration_ms": { "type": "integer", "minimum": 0 },
            "bytes_saved": { "type": "integer", "minimum": 0 },
            "truncated": { "type": "boolean" },
            "run_id": { "type": "string" },
            "job_id": { "type": "string" },
            "status": job_status_schema(),
            "pid": { "type": "integer", "minimum": 0 },
            "job_exit_code": { "type": "integer" },
            "command": { "type": "string" },
            "cwd": { "type": "string" },
            "total_lines": { "type": "integer", "minimum": 0 },
            "shown_start_line": { "type": "integer", "minimum": 1 },
            "shown_end_line": { "type": "integer", "minimum": 1 },
            "next_since_line": { "type": "integer", "minimum": 0 },
            "interactive": { "type": "boolean" },
            "tty": { "type": "boolean" },
            "cols": { "type": "integer", "minimum": 1 },
            "rows": { "type": "integer", "minimum": 1 },
            "promoted": { "type": "boolean" },
            "yielded_after_ms": { "type": "integer", "minimum": 0 },
            "timeout_ceiling_ms": { "type": "integer", "minimum": 1 },
            "wait_for_matched": { "type": "boolean" },
            "reason": { "type": "string" }
        },
        "required": [
            "exit_code",
            "timed_out",
            "cancelled",
            "blocked",
            "route",
            "duration_ms",
            "bytes_saved",
            "truncated"
        ],
        "additionalProperties": false
    })
}

fn search_output_schema() -> Value {
    json!({
        "type": "object",
        "properties": {
            "matched": { "type": "boolean" },
            "exit_code": { "type": "integer" },
            "blocked": { "type": "boolean" },
            "route": { "type": "string" },
            "duration_ms": { "type": "integer", "minimum": 0 },
            "bytes_saved": { "type": "integer", "minimum": 0 },
            "truncated": { "type": "boolean" },
            "run_id": { "type": "string" }
        },
        "required": [
            "matched",
            "exit_code",
            "blocked",
            "route",
            "duration_ms",
            "bytes_saved",
            "truncated"
        ],
        "additionalProperties": false
    })
}

fn read_log_output_schema() -> Value {
    json!({
        "type": "object",
        "properties": {
            "run_id": { "type": "string" },
            "start_line": { "type": "integer", "minimum": 1 },
            "end_line": { "type": "integer", "minimum": 1 },
            "truncated": { "type": "boolean" },
            "next_line": { "type": "integer", "minimum": 1 },
            "lines_returned": { "type": "integer", "minimum": 0 },
            "match_count": { "type": "integer", "minimum": 0 },
            "shown_matches": { "type": "integer", "minimum": 0 }
        },
        "required": ["run_id", "start_line", "truncated", "lines_returned"],
        "additionalProperties": false
    })
}

fn job_output_schema() -> Value {
    json!({
        "type": "object",
        "properties": {
            "action": { "type": "string", "enum": ["list", "output", "input", "resize", "kill"] },
            "ok": { "type": "boolean" },
            "job_id": { "type": "string" },
            "status": job_status_schema(),
            "pid": { "type": "integer", "minimum": 0 },
            "exit_code": { "type": "integer" },
            "command": { "type": "string" },
            "cwd": { "type": "string" },
            "duration_ms": { "type": "integer", "minimum": 0 },
            "interactive": { "type": "boolean" },
            "tty": { "type": "boolean" },
            "cols": { "type": "integer", "minimum": 1 },
            "rows": { "type": "integer", "minimum": 1 },
            "reason": { "type": "string" },
            "total_lines": { "type": "integer", "minimum": 0 },
            "shown_start_line": { "type": "integer", "minimum": 1 },
            "shown_end_line": { "type": "integer", "minimum": 1 },
            "truncated": { "type": "boolean" },
            "next_since_line": { "type": "integer", "minimum": 0 },
            "match_count": { "type": "integer", "minimum": 0 },
            "shown_matches": { "type": "integer", "minimum": 0 },
            "cancelled": { "type": "boolean" },
            "wait_for_matched": { "type": "boolean" },
            "bytes_written": { "type": "integer", "minimum": 0 },
            "eof": { "type": "boolean" },
            "jobs": { "type": "array", "items": job_entry_schema() },
            "killed_job_ids": { "type": "array", "items": { "type": "string" } },
            "error": { "type": "string" }
        },
        "required": ["action", "ok"],
        "additionalProperties": false
    })
}

fn get_config_output_schema() -> Value {
    json!({
        "type": "object",
        "properties": {
            "config_path": { "type": "string" },
            "config": runtime_config_schema(),
            "diagnostics": {
                "type": "object",
                "properties": {
                    "build_id": { "type": "string" },
                    "config_path": { "type": "string" },
                    "config_error": { "type": "string" },
                    "pypool": {
                        "type": "object",
                        "properties": {
                            "status": { "type": "string" },
                            "warm_workers": { "type": "integer", "minimum": 0 },
                            "error": { "type": "string" }
                        },
                        "required": ["status", "warm_workers"],
                        "additionalProperties": false
                    },
                    "active_jobs": { "type": "integer", "minimum": 0 },
                    "shells": {
                        "type": "object",
                        "additionalProperties": { "type": ["string", "null"] }
                    }
                },
                "required": ["build_id", "config_path", "pypool", "active_jobs", "shells"],
                "additionalProperties": false
            }
        },
        "required": ["config_path", "config", "diagnostics"],
        "additionalProperties": false
    })
}

fn set_config_output_schema() -> Value {
    json!({
        "type": "object",
        "properties": {
            "ok": { "type": "boolean" },
            "key": { "type": "string" },
            "config": runtime_config_schema(),
            "error": { "type": "string" },
            "permission_denied": { "type": "boolean" }
        },
        "required": ["ok", "key"],
        "additionalProperties": false
    })
}

#[cfg(test)]
fn tool_definitions() -> Value {
    tool_definitions_for(true)
}

fn tool_definitions_for(include_output_schema: bool) -> Value {
    let mut tools = vec![
        json!({
            "name": "exec",
            "title": "Run shell command",
            "description": "Run a command on Windows. Defaults to config.default_shell (\"auto\": bash in-process/Git Bash, PowerShell in pwsh), or pass shell=auto|bash|pwsh|powershell|cmd to target a specific shell directly. In-process rg and coreutils, warm Python pool, whole process tree killed on timeout or cancel. Output is ANSI-stripped and truncated with a run_id for read_log. Non-zero exit codes are reported as [AXI: exit N]. Set background=true for dev servers and watchers (or end the command with &).",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "command": { "type": "string", "description": "Command line to run." },
                    "cwd": { "type": "string", "description": "Working directory. Default: the MCP server's directory." },
                    "env": {
                        "type": "object",
                        "additionalProperties": { "type": "string" },
                        "description": "Optional per-call environment variable overrides (string keys to string values) merged on top of the policy-filtered host environment."
                    },
                    "shell": { "type": "string", "enum": ["auto", "bash", "pwsh", "powershell", "cmd"], "description": "Shell to run the command in. Default: active config.default_shell (\"auto\")." },
                    "timeout_ms": { "type": "integer", "minimum": 1, "description": "Total time budget for the whole command line (or hard runtime ceiling when combined with yield_ms). Default: AXISH_TIMEOUT_MS or 120000." },
                    "yield_ms": { "type": "integer", "minimum": 1, "description": "Initial foreground wait window in ms. If still running at yield_ms, promote to a tracked background job and return partial output with job_id (defaults on_timeout to \"detach\")." },
                    "on_timeout": { "type": "string", "enum": ["kill", "detach"], "description": "Action when the foreground wait window expires: \"kill\" terminates the process tree (default when yield_ms is omitted); \"detach\" promotes the live process tree to a background job (default when yield_ms is provided)." },
                    "raw": { "type": "boolean", "description": "Skip ANSI stripping and truncation." },
                    "background": { "type": "boolean", "description": "Start as a background job and return a job id instead of waiting for exit." },
                    "interactive": { "type": "boolean", "description": "With background, yield_ms, or on_timeout=\"detach\": attach a writable stdin pipe so job(action=\"input\") can send input and EOF. Default: false (stdin is NUL)." },
                    "tty": { "type": "boolean", "description": "Allocate a native Windows ConPTY pseudoconsole instead of anonymous pipes so colorized CLIs, REPLs, prompts, resize, and Ctrl+C (\\u0003) work natively. Works in foreground (including with yield_ms or on_timeout=\"detach\") and with background=true. Default: false." },
                    "cols": { "type": "integer", "minimum": 1, "description": "With tty=true: initial terminal width in columns (1..=32767). Default: 120." },
                    "rows": { "type": "integer", "minimum": 1, "description": "With tty=true: initial terminal height in rows (1..=32767). Default: 30." },
                    "wait_for": { "type": "string", "description": "With background: regex that marks the job as ready (e.g. \"Local:|listening on\"). Returns as soon as a line matches." },
                    "wait_ms": { "type": "integer", "minimum": 0, "description": "With background: how long to wait for wait_for or early exit. Default: 30000 with wait_for, else 2000." },
                    "persist": { "type": "boolean", "description": "With background or detached jobs: keep the job running after this agent session ends. Default: the job stops with the session." }
                },
                "required": ["command"]
            },
            "outputSchema": exec_output_schema()
        }),
        json!({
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
                    "context": { "type": "integer", "minimum": 0, "description": "Lines of context around each match." },
                    "max_count": { "type": "integer", "minimum": 0, "description": "Max matches per file." },
                    "files_only": { "type": "boolean", "description": "Print only matching file paths." }
                },
                "required": ["pattern"]
            },
            "outputSchema": search_output_schema(),
            "annotations": { "readOnlyHint": true, "openWorldHint": false }
        }),
        json!({
            "name": "read_log",
            "title": "Read truncated output",
            "description": "Read the full output of a truncated command by run_id: a line range, or every line matching `pattern` (regex) with its line number.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "run_id": { "type": "string" },
                    "start_line": { "type": "integer", "minimum": 1, "description": "First line (1-based). Default 1." },
                    "end_line": { "type": "integer", "minimum": 1, "description": "Last line. Default start_line + 199." },
                    "pattern": { "type": "string", "description": "Regex: return only matching lines (max 200)." },
                    "ignore_case": { "type": "boolean" }
                },
                "required": ["run_id"]
            },
            "outputSchema": read_log_output_schema(),
            "annotations": { "readOnlyHint": true, "idempotentHint": true, "openWorldHint": false }
        }),
        json!({
            "name": "job",
            "title": "Manage background jobs",
            "description": "Background jobs started by exec background=true. action=list shows all jobs; action=output returns new lines after since_line (or the last `tail` lines), optionally blocking with wait_ms/wait_for or regex-filtering with pattern/ignore_case; action=input writes text or raw control bytes (e.g. \\u0003 for Ctrl+C on tty=true jobs) and optional EOF to an interactive job and returns incremental output; action=resize updates the ConPTY dimensions of a tty=true job; action=kill stops the job and its whole process tree.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "action": { "type": "string", "enum": ["list", "output", "input", "resize", "kill"] },
                    "id": { "type": "string", "description": "Job id, e.g. j1." },
                    "since_line": { "type": "integer", "minimum": 0, "description": "For output: return lines after this line number." },
                    "tail": { "type": "integer", "minimum": 0, "description": "For output: number of last lines. Default 40." },
                    "pattern": { "type": "string", "description": "For output: regex to filter matching lines (max 200, with 1-based line numbers)." },
                    "ignore_case": { "type": "boolean", "description": "For output: match pattern and wait_for case-insensitively." },
                    "input": { "type": "string", "description": "For input: text or control bytes to write to the interactive job's stdin (include \\n for Enter; \\u0003 for Ctrl+C on tty=true jobs)." },
                    "eof": { "type": "boolean", "description": "For input: close the job's stdin pipe (send EOF) after writing any input." },
                    "cols": { "type": "integer", "minimum": 1, "description": "For resize: new terminal width in columns (1..=32767)." },
                    "rows": { "type": "integer", "minimum": 1, "description": "For resize: new terminal height in rows (1..=32767)." },
                    "wait_for": { "type": "string", "description": "For output or input: regex to wait for in new output before returning. For output, only lines that arrive after the call match; pass since_line=0 to also match existing lines." },
                    "wait_ms": { "type": "integer", "minimum": 0, "description": "For output or input: max milliseconds to wait for new output, wait_for, or exit. Default: 0 for output (30000 when wait_for is set), 1000 for input." }
                },
                "required": ["action"]
            },
            "outputSchema": job_output_schema()
        }),
        json!({
            "name": "get_config",
            "title": "Get configuration and diagnostics",
            "description": "Read active axish runtime configuration (truncation limits, timeouts, default_shell, blocked_commands, allowed_directories, env_* environment policy) and live daemon diagnostics (PythonPool health, active background jobs, detected shells).",
            "inputSchema": {
                "type": "object",
                "properties": {},
                "required": []
            },
            "outputSchema": get_config_output_schema(),
            "annotations": { "readOnlyHint": true, "idempotentHint": true, "openWorldHint": false }
        }),
        json!({
            "name": "set_config",
            "title": "Update runtime configuration",
            "description": "Update a runtime configuration key in axishd and persist it to config.json. Changes take effect on the next command without restarting. Security keys (blocked_commands, allowed_directories, allow_mcp_security_edits, env_inherit, env_ignore_default_excludes, env_exclude, env_include_only, env_set) cannot be modified over MCP unless allow_mcp_security_edits is enabled locally.",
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
                            "default_shell",
                            "blocked_commands",
                            "allowed_directories",
                            "allow_mcp_security_edits",
                            "env_inherit",
                            "env_ignore_default_excludes",
                            "env_exclude",
                            "env_include_only",
                            "env_set"
                        ],
                        "description": "Configuration key to update."
                    },
                    "value": {
                        "description": "New value for the key (string, integer, boolean, array of strings, or object of string values depending on key)."
                    }
                },
                "required": ["key", "value"]
            },
            "outputSchema": set_config_output_schema()
        }),
    ];
    if !include_output_schema {
        for tool in &mut tools {
            if let Some(obj) = tool.as_object_mut() {
                obj.remove("outputSchema");
            }
        }
    }
    Value::Array(tools)
}

/// Jobs end with this MCP session (this process) unless the caller asks to `persist`.
fn session_owner(persist: bool) -> Option<u32> {
    (!persist).then(std::process::id)
}

fn env_timeout_ms_or_daemon_default() -> u64 {
    std::env::var("AXISH_TIMEOUT_MS")
        .ok()
        .and_then(|s| s.parse().ok())
        .unwrap_or(0)
}

fn has_arg(args: &Value, key: &str) -> bool {
    !matches!(args.get(key), None | Some(Value::Null))
}

fn required_str_arg<'a>(args: &'a Value, key: &str) -> Result<&'a str, String> {
    optional_str_arg(args, key)?.ok_or_else(|| format!("missing required argument: {key}"))
}

fn optional_str_arg<'a>(args: &'a Value, key: &str) -> Result<Option<&'a str>, String> {
    match args.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(v) => v
            .as_str()
            .map(Some)
            .ok_or_else(|| format!("'{key}' must be a string")),
    }
}

fn optional_bool_arg(args: &Value, key: &str) -> Result<Option<bool>, String> {
    match args.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(v) => v
            .as_bool()
            .map(Some)
            .ok_or_else(|| format!("'{key}' must be a boolean")),
    }
}

fn optional_u64_arg(args: &Value, key: &str) -> Result<Option<u64>, String> {
    match args.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(v) => v
            .as_u64()
            .map(Some)
            .ok_or_else(|| format!("'{key}' must be a non-negative integer")),
    }
}

fn optional_positive_u64_arg(args: &Value, key: &str) -> Result<Option<u64>, String> {
    match args.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(v) => match v.as_u64() {
            Some(n) if n >= 1 => Ok(Some(n)),
            _ => Err(format!("'{key}' must be a positive integer")),
        },
    }
}

fn optional_usize_arg(args: &Value, key: &str) -> Result<Option<usize>, String> {
    let Some(n) = optional_u64_arg(args, key)? else {
        return Ok(None);
    };
    usize::try_from(n)
        .map(Some)
        .map_err(|_| format!("'{key}' is out of range"))
}

fn optional_positive_usize_arg(args: &Value, key: &str) -> Result<Option<usize>, String> {
    match args.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(v) => {
            let Some(n) = v.as_u64().filter(|&n| n >= 1) else {
                return Err(format!("'{key}' must be a positive integer (>= 1)"));
            };
            usize::try_from(n)
                .map(Some)
                .map_err(|_| format!("'{key}' is out of range"))
        }
    }
}

fn optional_tty_dim_arg(args: &Value, key: &str) -> Result<Option<u16>, String> {
    match args.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(v) => {
            let Some(n) = v.as_u64() else {
                return Err(format!(
                    "'{key}' must be an integer between 1 and {MAX_TTY_DIM}"
                ));
            };
            if n == 0 || n > MAX_TTY_DIM as u64 {
                return Err(format!(
                    "'{key}' must be between 1 and {MAX_TTY_DIM} (got {n})"
                ));
            }
            Ok(Some(n as u16))
        }
    }
}

fn optional_env_overrides_arg(args: &Value) -> Result<BTreeMap<String, String>, String> {
    match args.get("env") {
        None | Some(Value::Null) => Ok(BTreeMap::new()),
        Some(Value::Object(map)) => {
            let mut out = BTreeMap::new();
            for (k, v) in map {
                let Some(val) = v.as_str() else {
                    return Err(format!(
                        "[AXI: invalid_config] 'env.{k}' expects a string value"
                    ));
                };
                validate_env_var_name(k).map_err(|e| e.format_axi())?;
                validate_env_var_value(k, val).map_err(|e| e.format_axi())?;
                insert_env_case_insensitive(&mut out, k.clone(), val.to_string());
            }
            Ok(out)
        }
        Some(_) => Err(
            "[AXI: invalid_config] 'env' expects an object mapping variable names to string values"
                .to_string(),
        ),
    }
}

fn dispatch_tool(
    client: &PipeRpcClient,
    policy: &AxiPolicy,
    name: &str,
    args: &Value,
    request_key: &str,
    structured: bool,
) -> Value {
    let mut result = match name {
        "exec" => exec_tool(client, args, request_key),
        "search" => search_tool(client, args),
        "read_log" => read_log_tool(policy, args),
        "job" => job_tool_with_key(client, args, Some(request_key)),
        "get_config" => get_config_tool(client),
        "set_config" => set_config_tool(client, args),
        _ => tool_error(&format!("unknown tool: {name}")),
    };
    if !structured {
        if let Some(obj) = result.as_object_mut() {
            obj.remove("structuredContent");
        }
    }
    result
}

fn exec_tool(client: &PipeRpcClient, args: &Value, request_key: &str) -> Value {
    let command = match required_str_arg(args, "command") {
        Ok(v) => v,
        Err(msg) => return tool_error(&msg),
    };
    let cwd = match optional_str_arg(args, "cwd") {
        Ok(Some(v)) => v.to_string(),
        Ok(None) => current_cwd_string(),
        Err(msg) => return tool_error(&msg),
    };
    let env_overrides = match optional_env_overrides_arg(args) {
        Ok(map) => map,
        Err(msg) => return tool_error(&msg),
    };
    let shell = match args.get("shell") {
        None | Some(Value::Null) => None,
        Some(Value::String(raw)) => match ShellKind::parse(raw) {
            Ok(kind) => Some(kind.as_str().to_string()),
            Err(err) => return tool_error(&err.format_axi()),
        },
        Some(_) => {
            return tool_error(&format!(
                "[AXI: invalid_config] 'shell' expects a string value ({})",
                VALID_SHELLS.join(", ")
            ));
        }
    };

    let background = match optional_bool_arg(args, "background") {
        Ok(v) => v.unwrap_or(false),
        Err(msg) => return tool_error(&msg),
    };
    let tty = match optional_bool_arg(args, "tty") {
        Ok(v) => v.unwrap_or(false),
        Err(msg) => return tool_error(&msg),
    };
    let raw_output = match optional_bool_arg(args, "raw") {
        Ok(v) => v.unwrap_or(false),
        Err(msg) => return tool_error(&msg),
    };
    let persist = match optional_bool_arg(args, "persist") {
        Ok(v) => v.unwrap_or(false),
        Err(msg) => return tool_error(&msg),
    };
    let interactive = match optional_bool_arg(args, "interactive") {
        Ok(v) => v.unwrap_or(false),
        Err(msg) => return tool_error(&msg),
    };

    if !tty {
        let mut tty_conflicts = Vec::new();
        if has_arg(args, "cols") {
            tty_conflicts.push("cols");
        }
        if has_arg(args, "rows") {
            tty_conflicts.push("rows");
        }
        if !tty_conflicts.is_empty() {
            return tool_error(&format!(
                "[AXI: invalid_config] {} require tty=true",
                tty_conflicts.join(", ")
            ));
        }
    }
    let cols = match optional_tty_dim_arg(args, "cols") {
        Ok(v) => v,
        Err(msg) => return tool_error(&msg),
    };
    let rows = match optional_tty_dim_arg(args, "rows") {
        Ok(v) => v,
        Err(msg) => return tool_error(&msg),
    };

    if background {
        let mut conflicts = Vec::new();
        if has_arg(args, "yield_ms") {
            conflicts.push("yield_ms");
        }
        if has_arg(args, "on_timeout") {
            conflicts.push("on_timeout");
        }
        if raw_output {
            conflicts.push("raw");
        }
        if has_arg(args, "timeout_ms") {
            conflicts.push("timeout_ms");
        }
        if !conflicts.is_empty() {
            return tool_error(&format!(
                "[AXI: invalid_config] {} cannot be used with background=true",
                conflicts.join(", ")
            ));
        }

        let wait_for = match optional_str_arg(args, "wait_for") {
            Ok(v) => v.map(str::to_string),
            Err(msg) => return tool_error(&msg),
        };
        let default_wait = if wait_for.is_some() {
            DEFAULT_READY_WAIT_MS
        } else {
            DEFAULT_JOB_WAIT_MS
        };
        let wait_ms = match optional_u64_arg(args, "wait_ms") {
            Ok(v) => v.unwrap_or(default_wait),
            Err(msg) => return tool_error(&msg),
        };
        let req = DaemonRequest::JobStart {
            command: command.to_string(),
            cwd,
            env: current_env_map(),
            env_overrides,
            wait_for,
            wait_ms,
            owner_pid: session_owner(persist),
            interactive,
            tty,
            cols,
            rows,
            shell,
        };
        let resp = match client.send(&req) {
            Ok(r) => r,
            Err(e) => return tool_error(&format!("axishd IPC error: {e}")),
        };
        let text = if resp.exit_code == 0 {
            resp.stdout.clone()
        } else {
            resp.stderr.clone()
        };
        let structured = build_exec_structured(&resp);
        return tool_result(text, resp.exit_code != 0, Some(structured));
    }

    let mut fg_conflicts = Vec::new();
    if has_arg(args, "wait_for") {
        fg_conflicts.push("wait_for");
    }
    if has_arg(args, "wait_ms") {
        fg_conflicts.push("wait_ms");
    }
    if !fg_conflicts.is_empty() {
        return tool_error(&format!(
            "[AXI: invalid_config] {} require background=true",
            fg_conflicts.join(", ")
        ));
    }

    let yield_ms = match args.get("yield_ms") {
        None | Some(Value::Null) => None,
        Some(v) => match v.as_u64() {
            Some(n) if n >= 1 => Some(n),
            _ => {
                return tool_error(
                    "[AXI: invalid_config] 'yield_ms' expects a positive integer (milliseconds)",
                );
            }
        },
    };
    let on_timeout = match args.get("on_timeout") {
        None | Some(Value::Null) => None,
        Some(Value::String(raw)) => match TimeoutPolicy::parse(raw) {
            Ok(policy) => Some(policy),
            Err(err) => return tool_error(&err),
        },
        Some(_) => {
            return tool_error(
                "[AXI: invalid_config] 'on_timeout' expects a string value (\"kill\" or \"detach\")",
            );
        }
    };

    if axish_daemon::shell::strip_single_async(command).is_some()
        && (yield_ms.is_some() || on_timeout.is_some())
    {
        let mut conflicts = Vec::new();
        if yield_ms.is_some() {
            conflicts.push("yield_ms");
        }
        if on_timeout.is_some() {
            conflicts.push("on_timeout");
        }
        return tool_error(&format!(
            "[AXI: invalid_config] {} cannot be used with a trailing '&' background command",
            conflicts.join(", ")
        ));
    }

    let parsed_timeout_ms = match optional_positive_u64_arg(args, "timeout_ms") {
        Ok(v) => v,
        Err(msg) => return tool_error(&msg),
    };
    let timeout_ms = if yield_ms.is_some() {
        parsed_timeout_ms.unwrap_or(0)
    } else {
        parsed_timeout_ms.unwrap_or_else(env_timeout_ms_or_daemon_default)
    };
    let effective_policy = on_timeout.unwrap_or(if yield_ms.is_some() {
        TimeoutPolicy::Detach
    } else {
        TimeoutPolicy::Kill
    });
    if let (TimeoutPolicy::Detach, Some(y)) = (effective_policy, yield_ms) {
        if timeout_ms > 0 && y >= timeout_ms {
            return tool_error(&format!(
                "[AXI: invalid_config] 'yield_ms' ({y}) must be less than 'timeout_ms' ({timeout_ms}) when on_timeout=\"detach\""
            ));
        }
    }

    let resp = match client.send(&DaemonRequest::ExecShell {
        command: command.to_string(),
        cwd,
        env: current_env_map(),
        env_overrides,
        timeout_ms,
        raw_output,
        request_key: Some(request_key.to_string()),
        owner_pid: session_owner(persist),
        shell,
        yield_ms,
        on_timeout,
        interactive,
        tty,
        cols,
        rows,
    }) {
        Ok(r) => r,
        Err(e) => return tool_error(&format!("axishd IPC error: {e}")),
    };

    let text = render_exec_text(&resp);
    let structured = build_exec_structured(&resp);
    tool_result(text, resp.exit_code != 0, Some(structured))
}

fn insert_opt<T: Into<Value>>(map: &mut serde_json::Map<String, Value>, key: &str, val: Option<T>) {
    if let Some(v) = val {
        map.insert(key.to_string(), v.into());
    }
}

fn build_exec_structured(resp: &DaemonResponse) -> Value {
    let mut map = serde_json::Map::new();
    map.insert("exit_code".into(), json!(resp.exit_code));
    map.insert("timed_out".into(), json!(resp.timed_out));
    map.insert("cancelled".into(), json!(resp.cancelled));
    map.insert("blocked".into(), json!(resp.route == "blocked"));
    map.insert("route".into(), json!(resp.route));
    map.insert("duration_ms".into(), json!(resp.duration_ms));
    map.insert("bytes_saved".into(), json!(resp.bytes_saved));
    map.insert("truncated".into(), json!(resp.truncated.unwrap_or(false)));
    insert_opt(&mut map, "run_id", resp.run_id.as_deref());
    if let Some(DaemonPayload::Job(meta)) = &resp.payload {
        insert_opt(&mut map, "job_id", meta.job_id.as_deref());
        insert_opt(&mut map, "status", meta.status.as_deref());
        insert_opt(&mut map, "pid", meta.pid);
        insert_opt(&mut map, "job_exit_code", meta.exit_code);
        insert_opt(&mut map, "command", meta.command.as_deref());
        insert_opt(&mut map, "cwd", meta.cwd.as_deref());
        insert_opt(&mut map, "total_lines", meta.total_lines);
        insert_opt(&mut map, "shown_start_line", meta.shown_start_line);
        insert_opt(&mut map, "shown_end_line", meta.shown_end_line);
        insert_opt(&mut map, "next_since_line", meta.next_since_line);
        insert_opt(&mut map, "interactive", meta.interactive);
        insert_opt(&mut map, "tty", meta.tty);
        insert_opt(&mut map, "cols", meta.cols);
        insert_opt(&mut map, "rows", meta.rows);
        insert_opt(&mut map, "promoted", meta.promoted);
        insert_opt(&mut map, "yielded_after_ms", meta.yielded_after_ms);
        insert_opt(&mut map, "timeout_ceiling_ms", meta.timeout_ceiling_ms);
        insert_opt(&mut map, "wait_for_matched", meta.wait_for_matched);
        insert_opt(&mut map, "reason", meta.reason.as_deref());
    }
    Value::Object(map)
}

fn build_search_structured(resp: &DaemonResponse) -> Value {
    let mut map = serde_json::Map::new();
    map.insert("matched".into(), json!(resp.exit_code == 0));
    map.insert("exit_code".into(), json!(resp.exit_code));
    map.insert("blocked".into(), json!(resp.route == "blocked"));
    map.insert("route".into(), json!(resp.route));
    map.insert("duration_ms".into(), json!(resp.duration_ms));
    map.insert("bytes_saved".into(), json!(resp.bytes_saved));
    map.insert("truncated".into(), json!(resp.truncated.unwrap_or(false)));
    insert_opt(&mut map, "run_id", resp.run_id.as_deref());
    Value::Object(map)
}

fn build_read_log_structured(res: &crate::log::ReadLogResult) -> Value {
    let mut map = serde_json::Map::new();
    map.insert("run_id".into(), json!(res.run_id));
    map.insert("start_line".into(), json!(res.start_line));
    insert_opt(&mut map, "end_line", res.end_line);
    map.insert("truncated".into(), json!(res.truncated));
    insert_opt(&mut map, "next_line", res.next_line);
    map.insert("lines_returned".into(), json!(res.lines_returned));
    insert_opt(&mut map, "match_count", res.match_count);
    insert_opt(&mut map, "shown_matches", res.shown_matches);
    Value::Object(map)
}

fn build_job_structured(action: &str, requested_id: Option<&str>, resp: &DaemonResponse) -> Value {
    let ok = resp.exit_code == 0;
    let mut map = serde_json::Map::new();
    map.insert("action".into(), json!(action));
    map.insert("ok".into(), json!(ok));
    if let Some(DaemonPayload::Job(meta)) = &resp.payload {
        insert_job_meta_fields(&mut map, meta);
    } else if !ok {
        insert_opt(&mut map, "job_id", requested_id);
        let err_msg = resp.stderr.trim();
        if !err_msg.is_empty() {
            map.insert("error".into(), json!(err_msg));
        }
    }
    Value::Object(map)
}

fn insert_job_meta_fields(map: &mut serde_json::Map<String, Value>, meta: &JobMetadata) {
    insert_opt(map, "job_id", meta.job_id.as_deref());
    insert_opt(map, "status", meta.status.as_deref());
    insert_opt(map, "pid", meta.pid);
    insert_opt(map, "exit_code", meta.exit_code);
    insert_opt(map, "command", meta.command.as_deref());
    insert_opt(map, "cwd", meta.cwd.as_deref());
    insert_opt(map, "duration_ms", meta.duration_ms);
    insert_opt(map, "interactive", meta.interactive);
    insert_opt(map, "tty", meta.tty);
    insert_opt(map, "cols", meta.cols);
    insert_opt(map, "rows", meta.rows);
    insert_opt(map, "reason", meta.reason.as_deref());
    insert_opt(map, "total_lines", meta.total_lines);
    insert_opt(map, "shown_start_line", meta.shown_start_line);
    insert_opt(map, "shown_end_line", meta.shown_end_line);
    insert_opt(map, "truncated", meta.truncated);
    insert_opt(map, "next_since_line", meta.next_since_line);
    insert_opt(map, "match_count", meta.match_count);
    insert_opt(map, "shown_matches", meta.shown_matches);
    insert_opt(map, "cancelled", meta.cancelled);
    insert_opt(map, "wait_for_matched", meta.wait_for_matched);
    insert_opt(map, "bytes_written", meta.bytes_written);
    insert_opt(map, "eof", meta.eof);
    if let Some(jobs) = &meta.jobs {
        if let Ok(jv) = serde_json::to_value(jobs) {
            map.insert("jobs".into(), jv);
        }
    }
    insert_opt(map, "killed_job_ids", meta.killed_job_ids.as_deref());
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
            "[AXI: timeout after {}ms — process tree killed. For servers/watchers use background=true, or set yield_ms / on_timeout=\"detach\" to promote on timeout]",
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
    let pattern = match required_str_arg(args, "pattern") {
        Ok(v) => v,
        Err(msg) => return tool_error(&msg),
    };
    let mut rg_args = vec!["-n".to_string()];
    for (key, flag) in [
        ("ignore_case", "-i"),
        ("files_only", "-l"),
        ("fixed_strings", "-F"),
    ] {
        match optional_bool_arg(args, key) {
            Ok(Some(true)) => rg_args.push(flag.to_string()),
            Ok(Some(false) | None) => {}
            Err(msg) => return tool_error(&msg),
        }
    }
    for (key, flag) in [("context", "-C"), ("max_count", "-m")] {
        match optional_u64_arg(args, key) {
            Ok(Some(n)) => {
                rg_args.push(flag.to_string());
                rg_args.push(n.to_string());
            }
            Ok(None) => {}
            Err(msg) => return tool_error(&msg),
        }
    }
    for (key, flag) in [("glob", "-g"), ("type", "-t")] {
        match optional_str_arg(args, key) {
            Ok(Some(v)) => {
                rg_args.push(flag.to_string());
                rg_args.push(v.to_string());
            }
            Ok(None) => {}
            Err(msg) => return tool_error(&msg),
        }
    }
    // `-e` keeps patterns that start with '-' from being read as flags.
    rg_args.push("-e".to_string());
    rg_args.push(pattern.to_string());
    match optional_str_arg(args, "path") {
        Ok(Some(path)) => {
            rg_args.push("--".to_string());
            rg_args.push(path.to_string());
        }
        Ok(None) => {}
        Err(msg) => return tool_error(&msg),
    }
    let cwd = match optional_str_arg(args, "cwd") {
        Ok(Some(v)) => v.to_string(),
        Ok(None) => current_cwd_string(),
        Err(msg) => return tool_error(&msg),
    };

    let resp = match client.send(&DaemonRequest::ExecRg {
        args: rg_args,
        cwd,
        raw_output: false,
    }) {
        Ok(r) => r,
        Err(e) => return tool_error(&format!("axishd IPC error: {e}")),
    };
    let text = if resp.stdout.is_empty() && resp.exit_code == 1 {
        "(no matches)".to_string()
    } else if resp.stderr.is_empty() {
        resp.stdout.clone()
    } else {
        format!("{}{}", resp.stdout, resp.stderr)
    };
    let structured = build_search_structured(&resp);
    tool_result(text, resp.exit_code > 1, Some(structured))
}

fn read_log_tool(policy: &AxiPolicy, args: &Value) -> Value {
    let run_id = match required_str_arg(args, "run_id") {
        Ok(v) => v,
        Err(msg) => return tool_error(&msg),
    };
    let start = match optional_positive_usize_arg(args, "start_line") {
        Ok(v) => v.unwrap_or(1),
        Err(msg) => return tool_error(&msg),
    };
    let end = match optional_positive_usize_arg(args, "end_line") {
        Ok(v) => v,
        Err(msg) => return tool_error(&msg),
    };
    if let Some(end_line) = end {
        if end_line < start {
            return tool_error(&format!(
                "invalid line range: 'end_line' ({end_line}) must be >= 'start_line' ({start}) (expected 1 <= start_line <= end_line)"
            ));
        }
    }
    let pattern = match optional_str_arg(args, "pattern") {
        Ok(v) => v,
        Err(msg) => return tool_error(&msg),
    };
    let ignore_case = match optional_bool_arg(args, "ignore_case") {
        Ok(v) => v.unwrap_or(false),
        Err(msg) => return tool_error(&msg),
    };

    match crate::log::read_log_filtered(
        &policy.log_dir,
        run_id,
        start,
        end,
        pattern,
        ignore_case,
        CallerInterface::Mcp,
    ) {
        Ok(res) => {
            let structured = build_read_log_structured(&res);
            tool_result(res.text, false, Some(structured))
        }
        Err(crate::log::ReadLogError::InvalidPattern(e)) => {
            tool_error(&format!("invalid pattern: {e}"))
        }
        Err(crate::log::ReadLogError::Io(e)) => tool_error(&format!("read_log failed: {e}")),
    }
}

#[cfg(test)]
fn job_tool(client: &PipeRpcClient, args: &Value) -> Value {
    job_tool_with_key(client, args, None)
}

fn job_tool_with_key(client: &PipeRpcClient, args: &Value, request_key: Option<&str>) -> Value {
    let action = match required_str_arg(args, "action") {
        Ok(v) => v,
        Err(msg) => return tool_error(&msg),
    };
    let require_id = |action_name: &str| -> Result<String, String> {
        optional_str_arg(args, "id")?
            .map(str::to_string)
            .ok_or_else(|| format!("job {action_name} needs an id"))
    };
    let req = match action {
        "list" => DaemonRequest::JobList,
        "output" => {
            let id = match require_id("output") {
                Ok(v) => v,
                Err(msg) => return tool_error(&msg),
            };
            let since_line = match optional_usize_arg(args, "since_line") {
                Ok(v) => v,
                Err(msg) => return tool_error(&msg),
            };
            let tail = match optional_usize_arg(args, "tail") {
                Ok(v) => v,
                Err(msg) => return tool_error(&msg),
            };
            if since_line.is_some() && tail.is_some() {
                return tool_error("cannot combine 'since_line' and 'tail'; pass only one");
            }
            let wait_for = match optional_str_arg(args, "wait_for") {
                Ok(v) => v.map(str::to_string),
                Err(msg) => return tool_error(&msg),
            };
            let wait_ms = match optional_u64_arg(args, "wait_ms") {
                Ok(v) => v,
                Err(msg) => return tool_error(&msg),
            };
            let pattern = match optional_str_arg(args, "pattern") {
                Ok(v) => v.map(str::to_string),
                Err(msg) => return tool_error(&msg),
            };
            let ignore_case = match optional_bool_arg(args, "ignore_case") {
                Ok(v) => v.unwrap_or(false),
                Err(msg) => return tool_error(&msg),
            };
            DaemonRequest::JobOutput {
                id,
                since_line,
                tail,
                wait_for,
                wait_ms,
                pattern,
                ignore_case,
                request_key: request_key.map(str::to_string),
            }
        }
        "input" => {
            let id = match require_id("input") {
                Ok(v) => v,
                Err(msg) => return tool_error(&msg),
            };
            let input = match optional_str_arg(args, "input") {
                Ok(v) => v.map(str::to_string),
                Err(msg) => return tool_error(&msg),
            };
            let eof = match optional_bool_arg(args, "eof") {
                Ok(v) => v.unwrap_or(false),
                Err(msg) => return tool_error(&msg),
            };
            let wait_for = match optional_str_arg(args, "wait_for") {
                Ok(v) => v.map(str::to_string),
                Err(msg) => return tool_error(&msg),
            };
            let wait_ms = match optional_u64_arg(args, "wait_ms") {
                Ok(v) => v,
                Err(msg) => return tool_error(&msg),
            };
            if input.as_deref().unwrap_or("").is_empty() && !eof {
                return tool_error("job input needs `input` text or `eof=true`");
            }
            DaemonRequest::JobInput {
                id,
                input,
                eof,
                wait_for,
                wait_ms,
            }
        }
        "resize" => {
            let id = match require_id("resize") {
                Ok(v) => v,
                Err(msg) => return tool_error(&msg),
            };
            let cols = match optional_tty_dim_arg(args, "cols") {
                Ok(Some(v)) => v,
                Ok(None) => return tool_error("job resize needs `cols` and `rows`"),
                Err(msg) => return tool_error(&msg),
            };
            let rows = match optional_tty_dim_arg(args, "rows") {
                Ok(Some(v)) => v,
                Ok(None) => return tool_error("job resize needs `cols` and `rows`"),
                Err(msg) => return tool_error(&msg),
            };
            DaemonRequest::JobResize { id, cols, rows }
        }
        "kill" => {
            let id = match require_id("kill") {
                Ok(v) => v,
                Err(msg) => return tool_error(&msg),
            };
            DaemonRequest::JobKill { id }
        }
        _ => return tool_error("action must be one of: list, output, input, resize, kill"),
    };
    let requested_id = match &req {
        DaemonRequest::JobOutput { id, .. }
        | DaemonRequest::JobInput { id, .. }
        | DaemonRequest::JobResize { id, .. }
        | DaemonRequest::JobKill { id } => Some(id.as_str()),
        _ => None,
    };
    match client.send(&req) {
        Ok(resp) => {
            let text = if resp.exit_code == 0 {
                resp.stdout.clone()
            } else {
                resp.stderr.clone()
            };
            let structured = build_job_structured(action, requested_id, &resp);
            tool_result(text, resp.exit_code != 0, Some(structured))
        }
        Err(e) => tool_error(&format!("axishd IPC error: {e}")),
    }
}

fn get_config_tool(client: &PipeRpcClient) -> Value {
    match client.send(&DaemonRequest::GetConfig) {
        Ok(resp) => {
            let text = if resp.exit_code == 0 {
                resp.stdout.clone()
            } else {
                resp.stderr.clone()
            };
            let structured = if resp.exit_code == 0 {
                match &resp.payload {
                    Some(DaemonPayload::ConfigSnapshot(snap)) => serde_json::to_value(snap).ok(),
                    _ => serde_json::from_str::<ConfigSnapshot>(&resp.stdout)
                        .ok()
                        .and_then(|snap| serde_json::to_value(snap).ok()),
                }
            } else {
                None
            };
            tool_result(text, resp.exit_code != 0, structured)
        }
        Err(e) => tool_error(&format!("axishd IPC error: {e}")),
    }
}

fn set_config_tool(client: &PipeRpcClient, args: &Value) -> Value {
    let key = match required_str_arg(args, "key") {
        Ok(v) => v,
        Err(msg) => return tool_error(&msg),
    };
    let Some(value) = args.get("value") else {
        return tool_error("missing required argument: value");
    };
    match client.send(&DaemonRequest::SetConfig {
        key: key.to_string(),
        value: value.clone(),
    }) {
        Ok(resp) => {
            let ok = resp.exit_code == 0;
            let text = if ok {
                resp.stdout.clone()
            } else {
                resp.stderr.clone()
            };
            let mut map = serde_json::Map::new();
            map.insert("ok".into(), json!(ok));
            map.insert("key".into(), json!(key));
            if ok {
                let cfg_val = match &resp.payload {
                    Some(DaemonPayload::ConfigUpdated { config, .. }) => {
                        serde_json::to_value(config).ok()
                    }
                    _ => serde_json::from_str::<RuntimeConfig>(&resp.stdout)
                        .ok()
                        .and_then(|cfg| serde_json::to_value(cfg).ok()),
                };
                if let Some(cfg) = cfg_val {
                    map.insert("config".into(), cfg);
                }
            } else {
                let err_msg = resp.stderr.trim();
                if !err_msg.is_empty() {
                    map.insert("error".into(), json!(err_msg));
                }
                if resp.stderr.contains("[AXI: permission_denied]") {
                    map.insert("permission_denied".into(), json!(true));
                }
            }
            tool_result(text, !ok, Some(Value::Object(map)))
        }
        Err(e) => tool_error(&format!("axishd IPC error: {e}")),
    }
}

fn tool_result(text: String, is_error: bool, structured: Option<Value>) -> Value {
    let mut map = serde_json::Map::new();
    map.insert("content".into(), json!([{ "type": "text", "text": text }]));
    if let Some(sc) = structured {
        map.insert("structuredContent".into(), sc);
    }
    map.insert("isError".into(), json!(is_error));
    Value::Object(map)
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
        let _ = client.send(&DaemonRequest::Shutdown { force: false });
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
                "set_config"
            ]
        );
        let tools = v2["result"]["tools"].as_array().unwrap();
        let exec_props = &tools[0]["inputSchema"]["properties"];
        assert_eq!(exec_props["interactive"]["type"], "boolean");
        assert_eq!(exec_props["tty"]["type"], "boolean");
        assert_eq!(exec_props["cols"]["type"], "integer");
        assert_eq!(exec_props["rows"]["type"], "integer");
        assert_eq!(exec_props["yield_ms"]["type"], "integer");
        assert_eq!(exec_props["yield_ms"]["minimum"], 1);
        assert_eq!(exec_props["on_timeout"]["enum"], json!(["kill", "detach"]));
        assert_eq!(
            exec_props["shell"]["enum"],
            json!(["auto", "bash", "pwsh", "powershell", "cmd"])
        );
        let set_cfg_keys = tools[5]["inputSchema"]["properties"]["key"]["enum"]
            .as_array()
            .unwrap();
        assert!(set_cfg_keys.contains(&json!("default_shell")));
        let job_props = &tools[3]["inputSchema"]["properties"];
        assert_eq!(
            job_props["action"]["enum"],
            json!(["list", "output", "input", "resize", "kill"])
        );
        assert_eq!(job_props["input"]["type"], "string");
        assert_eq!(job_props["eof"]["type"], "boolean");
        assert_eq!(job_props["cols"]["type"], "integer");
        assert_eq!(job_props["rows"]["type"], "integer");
        assert_eq!(job_props["wait_for"]["type"], "string");
        assert_eq!(job_props["wait_ms"]["type"], "integer");
        assert!(v1["result"]["instructions"]
            .as_str()
            .unwrap()
            .contains("interactive=true"));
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

        let resize_missing_id = job_tool(
            &client,
            &json!({"action": "resize", "cols": 100, "rows": 40}),
        );
        assert_eq!(resize_missing_id["isError"], true);
        assert!(resize_missing_id["content"][0]["text"]
            .as_str()
            .unwrap()
            .contains("needs an id"));

        let resize_missing_dims = job_tool(&client, &json!({"action": "resize", "id": "j1"}));
        assert_eq!(resize_missing_dims["isError"], true);
        assert!(resize_missing_dims["content"][0]["text"]
            .as_str()
            .unwrap()
            .contains("cols"));

        let resize_zero = job_tool(
            &client,
            &json!({"action": "resize", "id": "j1", "cols": 0, "rows": 40}),
        );
        assert_eq!(resize_zero["isError"], true);
        assert!(resize_zero["content"][0]["text"]
            .as_str()
            .unwrap()
            .contains("between 1 and"));

        let cols_without_tty = exec_tool(
            &client,
            &json!({"command": "python", "cols": 100}),
            "req-cols-no-tty",
        );
        assert_eq!(cols_without_tty["isError"], true);
        let cols_err = cols_without_tty["content"][0]["text"].as_str().unwrap();
        assert!(
            cols_err.contains("[AXI: invalid_config]") && cols_err.contains("tty=true"),
            "{cols_err}"
        );

        let rows_without_tty = exec_tool(
            &client,
            &json!({"command": "python", "background": true, "rows": 40}),
            "req-rows-no-tty",
        );
        assert_eq!(rows_without_tty["isError"], true);
        let rows_err = rows_without_tty["content"][0]["text"].as_str().unwrap();
        assert!(
            rows_err.contains("[AXI: invalid_config]") && rows_err.contains("tty=true"),
            "{rows_err}"
        );

        let fg_bad_cols = exec_tool(
            &client,
            &json!({"command": "python", "tty": true, "cols": 0}),
            "req-fg-cols",
        );
        assert_eq!(fg_bad_cols["isError"], true);
        assert!(fg_bad_cols["content"][0]["text"]
            .as_str()
            .unwrap()
            .contains("between 1 and"));

        let fg_wait_for = exec_tool(
            &client,
            &json!({"command": "python", "tty": true, "wait_for": "ready"}),
            "req-fg-wait",
        );
        assert_eq!(fg_wait_for["isError"], true);
        assert!(fg_wait_for["content"][0]["text"]
            .as_str()
            .unwrap()
            .contains("background=true"));

        let bad_cols = exec_tool(
            &client,
            &json!({"command": "python", "background": true, "tty": true, "cols": 0}),
            "req-cols",
        );
        assert_eq!(bad_cols["isError"], true);
        assert!(bad_cols["content"][0]["text"]
            .as_str()
            .unwrap()
            .contains("between 1 and"));
    }

    #[test]
    fn exec_tool_rejects_invalid_shell_before_ipc() {
        let client = PipeRpcClient::new(r"\\.\pipe\axishd-nonexistent-test".into(), false);
        for bad in [
            json!({"command": "echo hi", "shell": "zsh"}),
            json!({"command": "echo hi", "shell": r"C:\Windows\System32\cmd.exe"}),
            json!({"command": "echo hi", "shell": 42}),
        ] {
            let res = exec_tool(&client, &bad, "req-bad-shell");
            assert_eq!(res["isError"], true, "{bad:?}");
            assert!(
                res["content"][0]["text"]
                    .as_str()
                    .unwrap()
                    .contains("[AXI: invalid_config]"),
                "{bad:?}: {res}"
            );
        }
    }

    #[test]
    fn exec_tool_rejects_invalid_yield_ms_and_on_timeout_before_ipc() {
        let client = PipeRpcClient::new(r"\\.\pipe\axishd-nonexistent-test".into(), false);
        for bad in [
            json!({"command": "echo hi", "yield_ms": 0}),
            json!({"command": "echo hi", "yield_ms": -5}),
            json!({"command": "echo hi", "yield_ms": "500"}),
            json!({"command": "echo hi", "on_timeout": "ignore"}),
            json!({"command": "echo hi", "on_timeout": 123}),
        ] {
            let res = exec_tool(&client, &bad, "req-bad-yield");
            assert_eq!(res["isError"], true, "{bad:?}");
            assert!(
                res["content"][0]["text"]
                    .as_str()
                    .unwrap()
                    .contains("[AXI: invalid_config]"),
                "{bad:?}: {res}"
            );
        }
    }

    #[test]
    fn exec_tool_rejects_conflicting_flag_combinations_before_ipc() {
        let client = PipeRpcClient::new(r"\\.\pipe\axishd-nonexistent-test".into(), false);
        let cases = [
            (
                json!({"command": "echo hi", "background": true, "yield_ms": 500}),
                "yield_ms",
            ),
            (
                json!({"command": "echo hi", "background": true, "on_timeout": "detach"}),
                "on_timeout",
            ),
            (
                json!({"command": "echo hi", "background": true, "raw": true}),
                "raw",
            ),
            (
                json!({"command": "echo hi", "background": true, "timeout_ms": 5000}),
                "timeout_ms",
            ),
            (
                json!({"command": "echo hi", "background": false, "wait_for": "ready"}),
                "wait_for",
            ),
            (json!({"command": "echo hi", "wait_ms": 1000}), "wait_ms"),
            (json!({"command": "echo hi", "cols": 100}), "cols"),
            (json!({"command": "echo hi", "rows": 40}), "rows"),
            (json!({"command": "sleep 5 &", "yield_ms": 500}), "yield_ms"),
            (
                json!({"command": "sleep 5 &", "on_timeout": "detach"}),
                "on_timeout",
            ),
            (
                json!({"command": "sleep 5", "yield_ms": 1000, "timeout_ms": 1000}),
                "yield_ms",
            ),
            (
                json!({"command": "sleep 5", "yield_ms": 2000, "timeout_ms": 1000, "on_timeout": "detach"}),
                "timeout_ms",
            ),
        ];
        for (args, expected_field) in cases {
            let res = exec_tool(&client, &args, "req-conflict");
            assert_eq!(res["isError"], true, "{args:?}");
            let msg = res["content"][0]["text"].as_str().unwrap();
            assert!(
                msg.contains("[AXI: invalid_config]") && msg.contains(expected_field),
                "{args:?} -> {msg}"
            );
        }
    }

    #[test]
    fn render_exec_text_mentions_background_yield_and_detach_on_timeout() {
        let mut resp = DaemonResponse::ok_msg("external", "partial\n".to_string());
        resp.timed_out = true;
        resp.duration_ms = 2500;
        let rendered = render_exec_text(&resp);
        assert!(rendered.contains("background=true"), "{rendered}");
        assert!(rendered.contains("yield_ms"), "{rendered}");
        assert!(rendered.contains("on_timeout=\"detach\""), "{rendered}");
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
        assert_eq!(snap["config"]["default_shell"], "auto");
        assert!(snap["diagnostics"]["pypool"]["status"].is_string());
        assert!(snap["diagnostics"]["shells"].is_object());
        for s in ["pwsh", "powershell", "cmd", "bash"] {
            assert!(
                snap["diagnostics"]["shells"].get(s).is_some(),
                "missing shell key {s} in diagnostics.shells"
            );
        }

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

    #[test]
    fn job_tool_schema_exposes_output_wait_and_filter_options() {
        let defs = tool_definitions();
        let job = defs
            .as_array()
            .unwrap()
            .iter()
            .find(|t| t["name"] == "job")
            .expect("job tool present");
        let props = &job["inputSchema"]["properties"];
        for key in ["wait_for", "wait_ms", "pattern", "ignore_case"] {
            assert!(
                props.get(key).is_some(),
                "missing '{key}' in job tool inputSchema"
            );
        }
        assert_eq!(props["pattern"]["type"], "string");
        assert_eq!(props["ignore_case"]["type"], "boolean");
        let ignore_case_desc = props["ignore_case"]["description"].as_str().unwrap_or("");
        assert!(
            ignore_case_desc.contains("pattern") && ignore_case_desc.contains("wait_for"),
            "ignore_case description must cover both pattern and wait_for: {ignore_case_desc}"
        );
        assert!(props["wait_for"]["description"]
            .as_str()
            .unwrap_or("")
            .contains("output"));
        assert!(props["wait_ms"]["description"]
            .as_str()
            .unwrap_or("")
            .contains("output"));
    }

    #[test]
    fn job_tool_rejects_conflicting_and_wrong_type_arguments_before_ipc() {
        let client = PipeRpcClient::new(r"\\.\pipe\axishd-nonexistent-test".into(), false);

        // Combining since_line and tail is rejected before IPC.
        let conflict = job_tool(
            &client,
            &json!({"action": "output", "id": "j1", "since_line": 5, "tail": 10}),
        );
        assert_eq!(conflict["isError"], true);
        let conflict_msg = conflict["content"][0]["text"].as_str().unwrap();
        assert!(
            conflict_msg.contains("since_line") && conflict_msg.contains("tail"),
            "{conflict_msg}"
        );

        // Wrong-type and negative values on job output return isError=true naming the field.
        let bad_output_cases = [
            (
                json!({"action": "output", "id": "j1", "since_line": -1}),
                "since_line",
            ),
            (
                json!({"action": "output", "id": "j1", "since_line": "5"}),
                "since_line",
            ),
            (json!({"action": "output", "id": "j1", "tail": -3}), "tail"),
            (
                json!({"action": "output", "id": "j1", "tail": "10"}),
                "tail",
            ),
            (
                json!({"action": "output", "id": "j1", "wait_ms": -100}),
                "wait_ms",
            ),
            (
                json!({"action": "output", "id": "j1", "wait_ms": "1000"}),
                "wait_ms",
            ),
            (
                json!({"action": "output", "id": "j1", "wait_for": 123}),
                "wait_for",
            ),
            (
                json!({"action": "output", "id": "j1", "pattern": true}),
                "pattern",
            ),
            (
                json!({"action": "output", "id": "j1", "ignore_case": "yes"}),
                "ignore_case",
            ),
        ];
        for (args, field) in bad_output_cases {
            let res = job_tool(&client, &args);
            assert_eq!(res["isError"], true, "{args:?}");
            let msg = res["content"][0]["text"].as_str().unwrap();
            assert!(msg.contains(field), "{args:?}: {msg}");
        }

        // Wrong-type and negative values on job input return isError=true naming the field.
        let bad_input_cases = [
            (json!({"action": "input", "id": "j1", "input": 42}), "input"),
            (
                json!({"action": "input", "id": "j1", "input": "hi\n", "eof": "true"}),
                "eof",
            ),
            (
                json!({"action": "input", "id": "j1", "input": "hi\n", "wait_for": false}),
                "wait_for",
            ),
            (
                json!({"action": "input", "id": "j1", "input": "hi\n", "wait_ms": -5}),
                "wait_ms",
            ),
            (
                json!({"action": "input", "id": "j1", "input": "hi\n", "wait_ms": "500"}),
                "wait_ms",
            ),
        ];
        for (args, field) in bad_input_cases {
            let res = job_tool(&client, &args);
            assert_eq!(res["isError"], true, "{args:?}");
            let msg = res["content"][0]["text"].as_str().unwrap();
            assert!(msg.contains(field), "{args:?}: {msg}");
        }
    }

    #[test]
    fn cancelled_notification_unblocks_job_output_wait_without_killing_job() {
        let (pipe, srv) = start_test_daemon("jobwaitcancel");
        let client = PipeRpcClient::new(pipe, false);

        // Start a long-running job. It must be a promoted one: a `background=true` job needs
        // `axish --job-host`, which the test binary is not, so it never leaves `starting`.
        let started = run_lines(
            &call(
                1,
                "exec",
                json!({
                    "command": "ping -n 30 127.0.0.1",
                    "yield_ms": 200
                }),
            ),
            &client,
        );
        let body = text(&started[&1]);
        let job_id = body
            .split("[AXI: job ")
            .nth(1)
            .and_then(|s| s.split_whitespace().next())
            .expect("job id in start output")
            .to_string();

        // Issue a blocking job output wait, then cancel it via notifications/cancelled.
        let wait_call = call(
            2,
            "job",
            json!({
                "action": "output",
                "id": job_id,
                "wait_for": "NEVER_MATCHES",
                "wait_ms": 30_000
            }),
        );
        let cancel = json!({
            "jsonrpc": "2.0",
            "method": "notifications/cancelled",
            "params": { "requestId": 2, "reason": "user stopped turn" }
        })
        .to_string()
            + "\n";
        let list_call = call(3, "job", json!({"action": "list"}));
        let reader = io::BufReader::new(GatedReader {
            parts: vec![
                (wait_call.into_bytes(), None),
                (cancel.into_bytes(), Some(Duration::from_millis(300))),
                (list_call.into_bytes(), None),
            ],
            cur: Cursor::new(Vec::new()),
        });
        let mut out = Vec::new();
        let t0 = Instant::now();
        run_mcp_loop(reader, &mut out, &client).unwrap();
        assert!(
            t0.elapsed() < Duration::from_secs(5),
            "job output wait cancel took too long: {:?}",
            t0.elapsed()
        );
        let out_str = String::from_utf8(out).unwrap();
        let responses: HashMap<u64, Value> = out_str
            .lines()
            .map(|l| {
                let v: Value = serde_json::from_str(l).unwrap();
                (v["id"].as_u64().unwrap(), v)
            })
            .collect();
        assert!(
            !responses.contains_key(&2),
            "cancelled job output wait must not answer: {out_str}"
        );
        let list_text = text(&responses[&3]);
        assert!(
            list_text.contains(&format!("[AXI: job {job_id} · running")),
            "job must still be running after output wait cancel: {list_text}"
        );

        // Clean up the background job.
        let _ = run_lines(
            &call(4, "job", json!({"action": "kill", "id": job_id})),
            &client,
        );
        stop_test_daemon(&client, srv);
    }

    #[test]
    fn mcp_exec_and_set_config_schemas_expose_env_policy_and_overrides() {
        let defs = tool_definitions();
        let tools = defs.as_array().unwrap();

        let exec = tools
            .iter()
            .find(|t| t["name"] == "exec")
            .expect("exec tool present");
        let env_prop = &exec["inputSchema"]["properties"]["env"];
        assert_eq!(env_prop["type"], "object");
        assert_eq!(env_prop["additionalProperties"]["type"], "string");

        let set_cfg = tools
            .iter()
            .find(|t| t["name"] == "set_config")
            .expect("set_config tool present");
        let keys: Vec<&str> = set_cfg["inputSchema"]["properties"]["key"]["enum"]
            .as_array()
            .unwrap()
            .iter()
            .filter_map(Value::as_str)
            .collect();
        for expected in [
            "env_inherit",
            "env_ignore_default_excludes",
            "env_exclude",
            "env_include_only",
            "env_set",
        ] {
            assert!(
                keys.contains(&expected),
                "missing '{expected}' in set_config schema enum"
            );
        }

        // Validate optional_env_overrides_arg rejects bad keys/values with [AXI: invalid_config]
        assert!(optional_env_overrides_arg(&json!({})).unwrap().is_empty());
        let ok = optional_env_overrides_arg(&json!({"env": {"FOO": "bar"}})).unwrap();
        assert_eq!(ok.get("FOO").map(String::as_str), Some("bar"));

        for bad in [
            json!({"env": "not-an-object"}),
            json!({"env": {"": "val"}}),
            json!({"env": {"A=B": "val"}}),
            json!({"env": {"A\0B": "val"}}),
            json!({"env": {"A": "v\0al"}}),
            json!({"env": {"A": 123}}),
        ] {
            let err = optional_env_overrides_arg(&bad).unwrap_err();
            assert!(
                err.contains("[AXI: invalid_config]"),
                "expected [AXI: invalid_config] for {bad:?}, got {err}"
            );
        }
    }

    #[test]
    fn tool_definitions_include_minimum_constraints_for_integer_fields() {
        let defs = tool_definitions();
        let tools = defs.as_array().unwrap();
        let prop = |tool_name: &str, field: &str| -> &Value {
            let tool = tools
                .iter()
                .find(|t| t["name"] == tool_name)
                .unwrap_or_else(|| panic!("missing tool {tool_name}"));
            &tool["inputSchema"]["properties"][field]
        };

        assert_eq!(prop("exec", "timeout_ms")["minimum"], 1);
        assert_eq!(prop("exec", "yield_ms")["minimum"], 1);
        assert_eq!(prop("exec", "cols")["minimum"], 1);
        assert_eq!(prop("exec", "rows")["minimum"], 1);
        assert_eq!(prop("exec", "wait_ms")["minimum"], 0);

        assert_eq!(prop("search", "context")["minimum"], 0);
        assert_eq!(prop("search", "max_count")["minimum"], 0);

        assert_eq!(prop("read_log", "start_line")["minimum"], 1);
        assert_eq!(prop("read_log", "end_line")["minimum"], 1);

        assert_eq!(prop("job", "since_line")["minimum"], 0);
        assert_eq!(prop("job", "tail")["minimum"], 0);
        assert_eq!(prop("job", "cols")["minimum"], 1);
        assert_eq!(prop("job", "rows")["minimum"], 1);
        assert_eq!(prop("job", "wait_ms")["minimum"], 0);
    }

    #[test]
    fn exec_tool_rejects_mistyped_arguments_and_zero_timeout_before_ipc() {
        let client = PipeRpcClient::new(r"\\.\pipe\axishd-nonexistent-test".into(), false);

        // Missing vs wrong-type required `command`.
        let missing = exec_tool(&client, &json!({}), "req-missing-cmd");
        assert_eq!(missing["isError"], true);
        let missing_msg = missing["content"][0]["text"].as_str().unwrap();
        assert!(
            missing_msg.contains("missing required argument") && missing_msg.contains("command"),
            "{missing_msg}"
        );

        let bad_cmd = exec_tool(&client, &json!({"command": ["echo", "hi"]}), "req-bad-cmd");
        assert_eq!(bad_cmd["isError"], true);
        let bad_cmd_msg = bad_cmd["content"][0]["text"].as_str().unwrap();
        assert!(
            bad_cmd_msg.contains("command") && bad_cmd_msg.contains("string"),
            "{bad_cmd_msg}"
        );

        // Mistyped optional arguments.
        let cases = [
            (json!({"command": "echo hi", "cwd": 123}), "cwd"),
            (
                json!({"command": "echo hi", "background": "true"}),
                "background",
            ),
            (json!({"command": "echo hi", "tty": "true"}), "tty"),
            (json!({"command": "echo hi", "raw": 1}), "raw"),
            (json!({"command": "echo hi", "persist": "yes"}), "persist"),
            (
                json!({"command": "echo hi", "interactive": "false"}),
                "interactive",
            ),
            (
                json!({"command": "echo hi", "background": true, "wait_for": 123}),
                "wait_for",
            ),
            (
                json!({"command": "echo hi", "background": true, "wait_ms": "1000"}),
                "wait_ms",
            ),
            (
                json!({"command": "echo hi", "background": true, "wait_ms": -1}),
                "wait_ms",
            ),
            (
                json!({"command": "echo hi", "timeout_ms": "5000"}),
                "timeout_ms",
            ),
            (
                json!({"command": "echo hi", "timeout_ms": -5}),
                "timeout_ms",
            ),
            (
                json!({"command": "echo hi", "timeout_ms": 1.5}),
                "timeout_ms",
            ),
        ];
        for (args, field) in cases {
            let res = exec_tool(&client, &args, "req-mistyped");
            assert_eq!(res["isError"], true, "{args:?}");
            let msg = res["content"][0]["text"].as_str().unwrap();
            assert!(msg.contains(field), "{args:?}: {msg}");
        }

        // timeout_ms: 0 must be rejected as requiring a positive integer.
        let zero_timeout = exec_tool(
            &client,
            &json!({"command": "echo hi", "timeout_ms": 0}),
            "req-zero",
        );
        assert_eq!(zero_timeout["isError"], true);
        let zero_msg = zero_timeout["content"][0]["text"].as_str().unwrap();
        assert!(
            zero_msg.contains("timeout_ms") && zero_msg.contains("positive integer"),
            "{zero_msg}"
        );

        // session_owner respects validated persist bool.
        assert_eq!(session_owner(false), Some(std::process::id()));
        assert_eq!(session_owner(true), None);
    }

    #[test]
    fn search_tool_rejects_missing_and_mistyped_arguments_before_ipc() {
        let client = PipeRpcClient::new(r"\\.\pipe\axishd-nonexistent-test".into(), false);

        let missing = search_tool(&client, &json!({}));
        assert_eq!(missing["isError"], true);
        let missing_msg = missing["content"][0]["text"].as_str().unwrap();
        assert!(
            missing_msg.contains("missing required argument") && missing_msg.contains("pattern"),
            "{missing_msg}"
        );

        let bad_pattern = search_tool(&client, &json!({"pattern": 42}));
        assert_eq!(bad_pattern["isError"], true);
        let bad_pattern_msg = bad_pattern["content"][0]["text"].as_str().unwrap();
        assert!(
            bad_pattern_msg.contains("pattern") && bad_pattern_msg.contains("string"),
            "{bad_pattern_msg}"
        );

        let cases = [
            (json!({"pattern": "fn", "path": ["src"]}), "path"),
            (json!({"pattern": "fn", "cwd": 123}), "cwd"),
            (json!({"pattern": "fn", "glob": ["*.rs"]}), "glob"),
            (json!({"pattern": "fn", "type": 1}), "type"),
            (
                json!({"pattern": "fn", "fixed_strings": "true"}),
                "fixed_strings",
            ),
            (
                json!({"pattern": "fn", "ignore_case": "yes"}),
                "ignore_case",
            ),
            (json!({"pattern": "fn", "context": "2"}), "context"),
            (json!({"pattern": "fn", "context": -1}), "context"),
            (json!({"pattern": "fn", "max_count": "10"}), "max_count"),
            (json!({"pattern": "fn", "max_count": -5}), "max_count"),
            (json!({"pattern": "fn", "files_only": 1}), "files_only"),
        ];
        for (args, field) in cases {
            let res = search_tool(&client, &args);
            assert_eq!(res["isError"], true, "{args:?}");
            let msg = res["content"][0]["text"].as_str().unwrap();
            assert!(msg.contains(field), "{args:?}: {msg}");
        }
    }

    #[test]
    fn read_log_tool_rejects_mistyped_zero_and_inverted_line_ranges() {
        let policy = AxiPolicy::default();

        // Missing vs wrong-type required `run_id`.
        let missing = read_log_tool(&policy, &json!({}));
        assert_eq!(missing["isError"], true);
        let missing_msg = missing["content"][0]["text"].as_str().unwrap();
        assert!(
            missing_msg.contains("missing required argument") && missing_msg.contains("run_id"),
            "{missing_msg}"
        );

        let bad_run_id = read_log_tool(&policy, &json!({"run_id": 123}));
        assert_eq!(bad_run_id["isError"], true);
        let bad_run_id_msg = bad_run_id["content"][0]["text"].as_str().unwrap();
        assert!(
            bad_run_id_msg.contains("run_id") && bad_run_id_msg.contains("string"),
            "{bad_run_id_msg}"
        );

        let cases = [
            (json!({"run_id": "abc", "start_line": "1"}), "start_line"),
            (json!({"run_id": "abc", "start_line": -1}), "start_line"),
            (json!({"run_id": "abc", "start_line": 0}), "start_line"),
            (json!({"run_id": "abc", "end_line": "10"}), "end_line"),
            (json!({"run_id": "abc", "end_line": -5}), "end_line"),
            (json!({"run_id": "abc", "end_line": 0}), "end_line"),
            (json!({"run_id": "abc", "pattern": 123}), "pattern"),
            (
                json!({"run_id": "abc", "ignore_case": "true"}),
                "ignore_case",
            ),
        ];
        for (args, field) in cases {
            let res = read_log_tool(&policy, &args);
            assert_eq!(res["isError"], true, "{args:?}");
            let msg = res["content"][0]["text"].as_str().unwrap();
            assert!(msg.contains(field), "{args:?}: {msg}");
        }

        // Inverted range returns isError: true and explains valid range.
        let inverted = read_log_tool(
            &policy,
            &json!({"run_id": "abc", "start_line": 200, "end_line": 100}),
        );
        assert_eq!(inverted["isError"], true);
        let inv_msg = inverted["content"][0]["text"].as_str().unwrap();
        assert!(
            inv_msg.contains("start_line") && inv_msg.contains("end_line"),
            "{inv_msg}"
        );
    }

    #[test]
    fn job_and_set_config_distinguish_missing_from_mistyped_required_args() {
        let client = PipeRpcClient::new(r"\\.\pipe\axishd-nonexistent-test".into(), false);

        // job: missing action vs wrong-type action vs unknown action.
        let missing_action = job_tool(&client, &json!({}));
        assert_eq!(missing_action["isError"], true);
        let missing_action_msg = missing_action["content"][0]["text"].as_str().unwrap();
        assert!(
            missing_action_msg.contains("missing required argument")
                && missing_action_msg.contains("action"),
            "{missing_action_msg}"
        );

        let bad_action = job_tool(&client, &json!({"action": 123}));
        assert_eq!(bad_action["isError"], true);
        let bad_action_msg = bad_action["content"][0]["text"].as_str().unwrap();
        assert!(
            bad_action_msg.contains("action") && bad_action_msg.contains("string"),
            "{bad_action_msg}"
        );

        let unknown_action = job_tool(&client, &json!({"action": "pause"}));
        assert_eq!(unknown_action["isError"], true);
        assert!(unknown_action["content"][0]["text"]
            .as_str()
            .unwrap()
            .contains("must be one of"));

        // job: wrong-type id is distinguished from missing id across actions.
        for action in ["output", "input", "resize", "kill"] {
            let bad_id = job_tool(&client, &json!({"action": action, "id": 99}));
            assert_eq!(bad_id["isError"], true, "action={action}");
            let msg = bad_id["content"][0]["text"].as_str().unwrap();
            assert!(
                msg.contains("id") && msg.contains("string"),
                "action={action}: {msg}"
            );
        }

        // set_config: missing key vs wrong-type key vs missing value.
        let missing_key = set_config_tool(&client, &json!({"value": 100}));
        assert_eq!(missing_key["isError"], true);
        let missing_key_msg = missing_key["content"][0]["text"].as_str().unwrap();
        assert!(
            missing_key_msg.contains("missing required argument")
                && missing_key_msg.contains("key"),
            "{missing_key_msg}"
        );

        let bad_key = set_config_tool(&client, &json!({"key": 123, "value": 100}));
        assert_eq!(bad_key["isError"], true);
        let bad_key_msg = bad_key["content"][0]["text"].as_str().unwrap();
        assert!(
            bad_key_msg.contains("key") && bad_key_msg.contains("string"),
            "{bad_key_msg}"
        );

        let missing_val = set_config_tool(&client, &json!({"key": "max_lines"}));
        assert_eq!(missing_val["isError"], true);
        let missing_val_msg = missing_val["content"][0]["text"].as_str().unwrap();
        assert!(
            missing_val_msg.contains("missing required argument")
                && missing_val_msg.contains("value"),
            "{missing_val_msg}"
        );
    }

    #[test]
    fn null_optional_arguments_are_treated_as_omitted() {
        let args = json!({
            "str_field": null,
            "bool_field": null,
            "u64_field": null,
            "pos_u64_field": null,
            "usize_field": null,
            "pos_usize_field": null
        });
        assert_eq!(optional_str_arg(&args, "str_field").unwrap(), None);
        assert_eq!(optional_bool_arg(&args, "bool_field").unwrap(), None);
        assert_eq!(optional_u64_arg(&args, "u64_field").unwrap(), None);
        assert_eq!(
            optional_positive_u64_arg(&args, "pos_u64_field").unwrap(),
            None
        );
        assert_eq!(optional_usize_arg(&args, "usize_field").unwrap(), None);
        assert_eq!(
            optional_positive_usize_arg(&args, "pos_usize_field").unwrap(),
            None
        );
    }

    /// Strict JSON Schema validator covering the subset used by `outputSchema` across all tools.
    fn validate_against_schema(value: &Value, schema: &Value, path: &str) -> Result<(), String> {
        if let Some(expected_type) = schema.get("type") {
            let matches_type = |t: &str| match t {
                "object" => value.is_object(),
                "array" => value.is_array(),
                "string" => value.is_string(),
                "boolean" => value.is_boolean(),
                "integer" => value.is_i64() || value.is_u64(),
                "number" => value.is_number(),
                "null" => value.is_null(),
                other => panic!("unsupported schema type {other} at {path}"),
            };
            let ok = match expected_type {
                Value::String(t) => matches_type(t),
                Value::Array(types) => types.iter().filter_map(Value::as_str).any(matches_type),
                _ => false,
            };
            if !ok {
                return Err(format!(
                    "{path}: expected type {expected_type}, got {value}"
                ));
            }
        }

        if let Some(Value::Array(allowed)) = schema.get("enum") {
            if !allowed.contains(value) {
                return Err(format!("{path}: value {value} not in enum {allowed:?}"));
            }
        }

        if let Some(min) = schema.get("minimum").and_then(Value::as_i64) {
            if let Some(n) = value.as_i64() {
                if n < min {
                    return Err(format!("{path}: {n} < minimum {min}"));
                }
            } else if let Some(n) = value.as_u64() {
                if min > 0 && n < min as u64 {
                    return Err(format!("{path}: {n} < minimum {min}"));
                }
            }
        }

        if let Some(obj) = value.as_object() {
            if let Some(Value::Array(required)) = schema.get("required") {
                for req in required {
                    let key = req.as_str().unwrap();
                    if !obj.contains_key(key) {
                        return Err(format!("{path}: missing required key '{key}' in {value}"));
                    }
                }
            }
            let props = schema.get("properties").and_then(Value::as_object);
            let addl = schema.get("additionalProperties");
            for (k, v) in obj {
                let child_path = format!("{path}.{k}");
                if let Some(prop_schema) = props.and_then(|p| p.get(k)) {
                    validate_against_schema(v, prop_schema, &child_path)?;
                } else if let Some(addl_schema) = addl {
                    if addl_schema == &Value::Bool(false) {
                        return Err(format!(
                            "{child_path}: unexpected property (additionalProperties=false)"
                        ));
                    } else if addl_schema.is_object() {
                        validate_against_schema(v, addl_schema, &child_path)?;
                    }
                }
            }
        }

        if let Some(arr) = value.as_array() {
            if let Some(item_schema) = schema.get("items") {
                for (i, item) in arr.iter().enumerate() {
                    validate_against_schema(item, item_schema, &format!("{path}[{i}]"))?;
                }
            }
        }

        Ok(())
    }

    fn schema_for_tool(name: &str) -> Value {
        tool_definitions()
            .as_array()
            .unwrap()
            .iter()
            .find(|t| t["name"] == name)
            .and_then(|t| t.get("outputSchema"))
            .cloned()
            .unwrap_or_else(|| panic!("missing outputSchema for tool {name}"))
    }

    fn assert_matches_tool_schema(tool_name: &str, structured: &Value) {
        let schema = schema_for_tool(tool_name);
        if let Err(err) = validate_against_schema(structured, &schema, tool_name) {
            panic!("schema mismatch for {tool_name}: {err}\nstructuredContent: {structured}");
        }
    }

    #[test]
    fn tools_list_declares_output_schema_for_2025_06_18_and_omits_for_legacy_protocols() {
        let client = PipeRpcClient::new(r"\\.\pipe\axishd-nonexistent-test".into(), false);

        // 2025-06-18 includes outputSchema on all 6 tools.
        let modern_in = concat!(
            "{\"jsonrpc\":\"2.0\",\"id\":1,\"method\":\"initialize\",\"params\":{\"protocolVersion\":\"2025-06-18\"}}\n",
            "{\"jsonrpc\":\"2.0\",\"id\":2,\"method\":\"tools/list\",\"params\":{}}\n"
        );
        let modern = run_lines(modern_in, &client);
        assert_eq!(modern[&1]["result"]["protocolVersion"], "2025-06-18");
        let modern_tools = modern[&2]["result"]["tools"].as_array().unwrap();
        assert_eq!(modern_tools.len(), 6);
        for tool in modern_tools {
            let schema = tool
                .get("outputSchema")
                .unwrap_or_else(|| panic!("missing outputSchema on {}", tool["name"]));
            assert_eq!(schema["type"], "object", "{}", tool["name"]);
            assert!(schema["properties"].is_object(), "{}", tool["name"]);
            assert!(schema["required"].is_array(), "{}", tool["name"]);
        }

        // Legacy 2025-03-26 and 2024-11-05 omit outputSchema.
        for legacy_ver in ["2025-03-26", "2024-11-05"] {
            let legacy_in = format!(
                "{{\"jsonrpc\":\"2.0\",\"id\":1,\"method\":\"initialize\",\"params\":{{\"protocolVersion\":\"{legacy_ver}\"}}}}\n\
                 {{\"jsonrpc\":\"2.0\",\"id\":2,\"method\":\"tools/list\",\"params\":{{}}}}\n"
            );
            let res = run_lines(&legacy_in, &client);
            assert_eq!(res[&1]["result"]["protocolVersion"], legacy_ver);
            for tool in res[&2]["result"]["tools"].as_array().unwrap() {
                assert!(
                    tool.get("outputSchema").is_none(),
                    "legacy protocol {legacy_ver} should omit outputSchema on {}",
                    tool["name"]
                );
            }
        }
    }

    #[test]
    fn tool_errors_omit_structured_content() {
        let client = PipeRpcClient::new(r"\\.\pipe\axishd-nonexistent-test".into(), false);
        // Validation error
        let bad_exec = exec_tool(&client, &json!({}), "req-missing-cmd");
        assert_eq!(bad_exec["isError"], true);
        assert!(bad_exec.get("structuredContent").is_none());

        // IPC error (nonexistent pipe)
        let ipc_err = exec_tool(&client, &json!({"command": "echo hi"}), "req-ipc-err");
        assert_eq!(ipc_err["isError"], true);
        assert!(ipc_err.get("structuredContent").is_none());

        // Unknown tool
        let unknown = dispatch_tool(
            &client,
            &AxiPolicy::default(),
            "no_such_tool",
            &json!({}),
            "req-unknown",
            true,
        );
        assert_eq!(unknown["isError"], true);
        assert!(unknown.get("structuredContent").is_none());
    }

    #[test]
    fn structured_builders_match_output_schemas_for_all_six_tools() {
        use axish_core::config::{DaemonDiagnostics, PyPoolDiagnostics};
        use axish_core::ipc::JobEntry;

        // 1. exec: normal, timeout, cancelled, blocked, truncated, promoted job
        let mut resp = DaemonResponse::ok_msg("builtin", "hello\n".into());
        resp.duration_ms = 12;
        resp.truncated = Some(false);
        assert_matches_tool_schema("exec", &build_exec_structured(&resp));

        let mut timeout_resp = DaemonResponse::error_msg("external", String::new());
        timeout_resp.exit_code = 124;
        timeout_resp.timed_out = true;
        timeout_resp.duration_ms = 2500;
        timeout_resp.truncated = Some(true);
        timeout_resp.run_id = Some("run-timeout-1".into());
        let sc = build_exec_structured(&timeout_resp);
        assert_eq!(sc["timed_out"], true);
        assert_eq!(sc["run_id"], "run-timeout-1");
        assert_matches_tool_schema("exec", &sc);

        let mut cancelled_resp = DaemonResponse::error_msg("external", String::new());
        cancelled_resp.cancelled = true;
        assert_matches_tool_schema("exec", &build_exec_structured(&cancelled_resp));

        let mut blocked_resp =
            DaemonResponse::error_msg("blocked", "[AXI: blocked_command]".into());
        blocked_resp.exit_code = 126;
        let sc = build_exec_structured(&blocked_resp);
        assert_eq!(sc["blocked"], true);
        assert_matches_tool_schema("exec", &sc);

        let mut promoted_resp = DaemonResponse::ok_msg("job", "[AXI: job j1]\n".into());
        promoted_resp.truncated = Some(false);
        promoted_resp.payload = Some(DaemonPayload::Job(Box::new(JobMetadata {
            action: "promote".into(),
            job_id: Some("j1".into()),
            status: Some("running".into()),
            pid: Some(4242),
            command: Some("sleep 30".into()),
            cwd: Some(r"C:\work".into()),
            total_lines: Some(3),
            shown_start_line: Some(1),
            shown_end_line: Some(3),
            truncated: Some(false),
            interactive: Some(true),
            tty: Some(true),
            cols: Some(120),
            rows: Some(30),
            promoted: Some(true),
            yielded_after_ms: Some(1000),
            timeout_ceiling_ms: Some(10000),
            ..JobMetadata::default()
        })));
        let sc = build_exec_structured(&promoted_resp);
        assert_eq!(sc["job_id"], "j1");
        assert_eq!(sc["promoted"], true);
        assert_matches_tool_schema("exec", &sc);

        // 2. search: match, no-match, blocked
        let mut search_ok = DaemonResponse::ok_msg("rg-inproc", "a.rs:1:foo\n".into());
        search_ok.truncated = Some(true);
        search_ok.run_id = Some("rg-run-1".into());
        let sc = build_search_structured(&search_ok);
        assert_eq!(sc["matched"], true);
        assert_matches_tool_schema("search", &sc);

        let mut search_none = DaemonResponse::ok_msg("rg-inproc", String::new());
        search_none.exit_code = 1;
        let sc = build_search_structured(&search_none);
        assert_eq!(sc["matched"], false);
        assert_matches_tool_schema("search", &sc);

        // 3. read_log: range and pattern
        let rl_range = crate::log::ReadLogResult {
            text: "1: hello\n".into(),
            run_id: "run-1".into(),
            start_line: 1,
            end_line: Some(200),
            truncated: false,
            next_line: None,
            lines_returned: 1,
            match_count: None,
            shown_matches: None,
        };
        assert_matches_tool_schema("read_log", &build_read_log_structured(&rl_range));

        let rl_pat = crate::log::ReadLogResult {
            text: "10: err\n".into(),
            run_id: "run-1".into(),
            start_line: 1,
            end_line: None,
            truncated: true,
            next_line: Some(201),
            lines_returned: 200,
            match_count: Some(250),
            shown_matches: Some(200),
        };
        assert_matches_tool_schema("read_log", &build_read_log_structured(&rl_pat));

        // 4. job: list, output, input, resize, kill, error
        let entry = JobEntry {
            job_id: "j1".into(),
            status: "running".into(),
            pid: 999,
            command: "python -i".into(),
            cwd: r"C:\work".into(),
            exit_code: None,
            line_count: 4,
            duration_ms: 500,
            interactive: true,
            tty: true,
            cols: Some(120),
            rows: Some(30),
            reason: None,
        };
        for (action, meta) in [
            (
                "list",
                JobMetadata {
                    action: "list".into(),
                    jobs: Some(vec![entry.clone()]),
                    ..JobMetadata::default()
                },
            ),
            (
                "output",
                JobMetadata {
                    action: "output".into(),
                    job_id: Some("j1".into()),
                    status: Some("running".into()),
                    pid: Some(999),
                    total_lines: Some(10),
                    shown_start_line: Some(1),
                    shown_end_line: Some(10),
                    truncated: Some(false),
                    cancelled: Some(false),
                    wait_for_matched: Some(true),
                    ..JobMetadata::default()
                },
            ),
            (
                "input",
                JobMetadata {
                    action: "input".into(),
                    job_id: Some("j1".into()),
                    status: Some("running".into()),
                    pid: Some(999),
                    bytes_written: Some(6),
                    eof: Some(false),
                    total_lines: Some(12),
                    truncated: Some(false),
                    ..JobMetadata::default()
                },
            ),
            (
                "resize",
                JobMetadata {
                    action: "resize".into(),
                    job_id: Some("j1".into()),
                    status: Some("running".into()),
                    pid: Some(999),
                    tty: Some(true),
                    cols: Some(100),
                    rows: Some(40),
                    ..JobMetadata::default()
                },
            ),
            (
                "kill",
                JobMetadata {
                    action: "kill".into(),
                    job_id: Some("j1".into()),
                    status: Some("killed".into()),
                    pid: Some(999),
                    killed_job_ids: Some(vec!["j1".into()]),
                    ..JobMetadata::default()
                },
            ),
        ] {
            let mut r = DaemonResponse::ok_msg("job", "ok\n".into());
            r.payload = Some(DaemonPayload::Job(Box::new(meta)));
            assert_matches_tool_schema("job", &build_job_structured(action, Some("j1"), &r));
        }
        let job_err =
            DaemonResponse::error_msg("job", "[AXI: job_error] job j99 not found\n".into());
        let sc = build_job_structured("output", Some("j99"), &job_err);
        assert_eq!(sc["ok"], false);
        assert_matches_tool_schema("job", &sc);

        // 5. get_config
        let mut shells = BTreeMap::new();
        shells.insert(
            "bash".into(),
            Some(r"C:\Program Files\Git\bin\bash.exe".into()),
        );
        shells.insert("pwsh".into(), None);
        let snap = ConfigSnapshot {
            config_path: r"C:\Users\dev\AppData\Local\axish\config.json".into(),
            config: RuntimeConfig::default(),
            diagnostics: DaemonDiagnostics {
                build_id: "test".into(),
                config_path: r"C:\Users\dev\AppData\Local\axish\config.json".into(),
                config_error: None,
                pypool: PyPoolDiagnostics {
                    status: "ready".into(),
                    warm_workers: 2,
                    error: None,
                },
                active_jobs: 0,
                shells,
            },
        };
        assert_matches_tool_schema("get_config", &serde_json::to_value(&snap).unwrap());

        // 6. set_config: ok and permission_denied
        assert_matches_tool_schema(
            "set_config",
            &json!({
                "ok": true,
                "key": "max_lines",
                "config": RuntimeConfig::default()
            }),
        );
        assert_matches_tool_schema(
            "set_config",
            &json!({
                "ok": false,
                "key": "blocked_commands",
                "error": "[AXI: permission_denied] MCP cannot edit blocked_commands",
                "permission_denied": true
            }),
        );
    }

    #[test]
    fn end_to_end_structured_content_validates_across_all_tools_and_protocol_versions() {
        let (pipe, srv) = start_test_daemon("structured-e2e");
        let client = PipeRpcClient::new(pipe, false);
        let crate_dir = env!("CARGO_MANIFEST_DIR");

        // 1. Negotiate 2025-06-18 and exercise exec (ok, non-zero, blocked, truncated),
        //    search (match, no-match), read_log, job (list, nonexistent error), get_config, set_config.
        let init_2025 = "{\"jsonrpc\":\"2.0\",\"id\":1,\"method\":\"initialize\",\"params\":{\"protocolVersion\":\"2025-06-18\"}}\n";
        let py_big = "for i in range(1, 251): print('row %d' % i)";
        let input = init_2025.to_string()
            + &call(2, "exec", json!({"command": "echo structured_ok"}))
            + &call(
                3,
                "exec",
                json!({"command": "python -c \"import sys; sys.exit(7)\""}),
            )
            + &call(4, "exec", json!({"command": "diskpart /s script.txt"}))
            + &call(
                5,
                "exec",
                json!({"command": format!("python -c \"{py_big}\"")}),
            )
            + &call(
                6,
                "search",
                json!({"pattern": "STRUCTURED_OUTPUT_PROTOCOL", "fixed_strings": true, "cwd": crate_dir, "path": "src/mcp.rs"}),
            )
            + &call(
                7,
                "search",
                json!({"pattern": "NO_SUCH_TOKEN_XYZ_999", "fixed_strings": true, "cwd": crate_dir, "path": "src/mcp.rs"}),
            )
            + &call(8, "job", json!({"action": "list"}))
            + &call(9, "job", json!({"action": "output", "id": "j99999"}))
            + &call(10, "get_config", json!({}))
            + &call(
                11,
                "set_config",
                json!({"key": "blocked_commands", "value": []}),
            );

        let res = run_lines(&input, &client);

        // exec ok
        let sc2 = &res[&2]["result"]["structuredContent"];
        assert_eq!(res[&2]["result"]["isError"], false);
        assert_eq!(sc2["exit_code"], 0);
        assert_eq!(sc2["timed_out"], false);
        assert_eq!(sc2["cancelled"], false);
        assert_eq!(sc2["blocked"], false);
        assert_eq!(sc2["truncated"], false);
        assert_matches_tool_schema("exec", sc2);

        // exec non-zero (isError=true still carries structuredContent)
        let sc3 = &res[&3]["result"]["structuredContent"];
        assert_eq!(res[&3]["result"]["isError"], true);
        assert_eq!(sc3["exit_code"], 7);
        assert_matches_tool_schema("exec", sc3);

        // exec blocked
        let sc4 = &res[&4]["result"]["structuredContent"];
        assert_eq!(res[&4]["result"]["isError"], true);
        assert_eq!(sc4["blocked"], true);
        assert_matches_tool_schema("exec", sc4);

        // exec truncated -> read_log using structured run_id without parsing text
        let sc5 = &res[&5]["result"]["structuredContent"];
        assert_eq!(sc5["truncated"], true);
        let run_id = sc5["run_id"]
            .as_str()
            .expect("truncated exec must return run_id in structuredContent")
            .to_string();
        assert_matches_tool_schema("exec", sc5);

        let rl_res = run_lines(
            &(init_2025.to_string()
                + &call(
                    20,
                    "read_log",
                    json!({"run_id": run_id, "start_line": 1, "end_line": 5}),
                )
                + &call(
                    21,
                    "read_log",
                    json!({"run_id": run_id, "pattern": "^row 200$"}),
                )),
            &client,
        );
        let sc20 = &rl_res[&20]["result"]["structuredContent"];
        assert_eq!(sc20["start_line"], 1);
        assert_eq!(sc20["end_line"], 5);
        assert_eq!(sc20["lines_returned"], 5);
        assert_eq!(sc20["truncated"], false);
        assert_matches_tool_schema("read_log", sc20);

        let sc21 = &rl_res[&21]["result"]["structuredContent"];
        assert_eq!(sc21["match_count"], 1);
        assert_eq!(sc21["shown_matches"], 1);
        assert_matches_tool_schema("read_log", sc21);

        // search match & no-match
        let sc6 = &res[&6]["result"]["structuredContent"];
        assert_eq!(sc6["matched"], true);
        assert_matches_tool_schema("search", sc6);
        let sc7 = &res[&7]["result"]["structuredContent"];
        assert_eq!(sc7["matched"], false);
        assert_matches_tool_schema("search", sc7);

        // job list & job error
        let sc8 = &res[&8]["result"]["structuredContent"];
        assert_eq!(sc8["action"], "list");
        assert_eq!(sc8["ok"], true);
        assert!(sc8["jobs"].is_array());
        assert_matches_tool_schema("job", sc8);

        let sc9 = &res[&9]["result"]["structuredContent"];
        assert_eq!(res[&9]["result"]["isError"], true);
        assert_eq!(sc9["action"], "output");
        assert_eq!(sc9["ok"], false);
        assert_eq!(sc9["job_id"], "j99999");
        assert_matches_tool_schema("job", sc9);

        // get_config & set_config permission_denied
        assert_matches_tool_schema("get_config", &res[&10]["result"]["structuredContent"]);
        let sc11 = &res[&11]["result"]["structuredContent"];
        assert_eq!(res[&11]["result"]["isError"], true);
        assert_eq!(sc11["ok"], false);
        assert_eq!(sc11["permission_denied"], true);
        assert_matches_tool_schema("set_config", sc11);

        // 2. Legacy 2025-03-26 omits structuredContent while keeping text intact.
        let legacy_in = "{\"jsonrpc\":\"2.0\",\"id\":1,\"method\":\"initialize\",\"params\":{\"protocolVersion\":\"2025-03-26\"}}\n"
            .to_string()
            + &call(2, "exec", json!({"command": "echo legacy_ok"}))
            + &call(3, "get_config", json!({}));
        let legacy = run_lines(&legacy_in, &client);
        assert_eq!(text(&legacy[&2]), "legacy_ok\n");
        assert!(legacy[&2]["result"].get("structuredContent").is_none());
        assert!(legacy[&3]["result"].get("structuredContent").is_none());

        stop_test_daemon(&client, srv);
    }
}
