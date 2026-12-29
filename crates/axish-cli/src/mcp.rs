use std::collections::{BTreeMap, HashMap};
use std::fs::File;
use std::io::{self, BufRead, Write};
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::sync::{mpsc, Mutex, OnceLock};
use std::thread;

use axish_core::axi::{
    AxiPolicy, OutputBudget, MAX_PER_CALL_OUTPUT_BYTES, MAX_PER_CALL_OUTPUT_LINES,
};
use axish_core::config::{ShellKind, VALID_SHELLS};
use axish_core::env_policy::{
    insert_env_case_insensitive, validate_env_var_name, validate_env_var_value,
};
use axish_core::ipc::{
    pipe_name, CallerInterface, DaemonRequest, DaemonResponse, IpcEnvelope, TimeoutPolicy,
    BUILD_ID, MAX_TTY_DIM,
};
use axish_daemon::{
    current_cwd_string, current_env_map, send_envelope, send_or_autostart_as, RpcError,
    DEFAULT_JOB_WAIT_MS,
};
use axish_win32::pipe::connect_pipe_client;
use serde_json::{json, Value};

/// MCP protocol revisions this server speaks, newest first.
const SUPPORTED_PROTOCOLS: &[&str] = &["2025-06-18", "2025-03-26", "2024-11-05"];
/// Default wait after a background start when `wait_for` is given.
const DEFAULT_READY_WAIT_MS: u64 = 30_000;

const SERVER_INSTRUCTIONS: &str = "axish is a fast Windows shell for agents. \
Use `exec` for commands (bash or PowerShell) and `search` for fast ripgrep code search, \
file listing (`mode=\"files\"`), and matching-line counts (`mode=\"count\"`). \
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
    idle: Mutex<Vec<Conn>>,
}

/// A pipe connection and the environment that its daemon side holds.
struct Conn {
    file: File,
    env: BTreeMap<String, String>,
}

impl Conn {
    fn new(file: File) -> Self {
        Self {
            file,
            env: BTreeMap::new(),
        }
    }

    /// Like `send_rpc_on_conn_as`, but an environment that the daemon already has stays here.
    fn send(&mut self, req: &mut DaemonRequest) -> Result<DaemonResponse, RpcError> {
        let mut envelope = IpcEnvelope {
            build_id: BUILD_ID.to_string(),
            caller: CallerInterface::Mcp,
            same_env: false,
            request: std::mem::replace(req, DaemonRequest::Ping),
        };
        if let DaemonRequest::ExecShell { env, .. } = &mut envelope.request {
            envelope.same_env = *env == self.env;
            if envelope.same_env {
                env.clear();
            } else {
                self.env.clone_from(env);
            }
        }
        let resp = send_envelope(&mut self.file, &envelope);
        *req = envelope.request;
        if envelope.same_env {
            if let DaemonRequest::ExecShell { env, .. } = req {
                env.clone_from(&self.env);
            }
        }
        resp
    }
}

impl PipeRpcClient {
    pub fn new(pipe: String, allow_autostart: bool) -> Self {
        Self {
            pipe,
            allow_autostart,
            idle: Mutex::new(Vec::new()),
        }
    }

    pub fn send(&self, mut req: DaemonRequest) -> Result<DaemonResponse, RpcError> {
        loop {
            let Some(mut conn) = self.idle.lock().unwrap().pop() else {
                break;
            };
            match conn.send(&mut req) {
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
            let resp = send_or_autostart_as(CallerInterface::Mcp, &req)?;
            if let Ok(conn) = connect_pipe_client(&self.pipe, 200) {
                self.idle.lock().unwrap().push(Conn::new(conn));
            }
            return Ok(resp);
        }

        let file = connect_pipe_client(&self.pipe, 1000).map_err(RpcError::NotStarted)?;
        let mut conn = Conn::new(file);
        let resp = conn.send(&mut req)?;
        self.idle.lock().unwrap().push(conn);
        Ok(resp)
    }
}

/// A `tools/call` still running, keyed by its JSON-RPC id.
struct Inflight {
    request_key: String,
    cancelled: bool,
}

/// A `tools/call` for a worker thread.
struct ToolCall {
    req_id: Value,
    params: Value,
    id_key: String,
    request_key: String,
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

    let idle = AtomicUsize::new(0);
    let (queue, calls) = mpsc::channel::<ToolCall>();
    let calls = Mutex::new(calls);
    let run = |call: ToolCall| {
        let ToolCall {
            req_id,
            params,
            id_key,
            request_key,
        } = call;
        let name = params.get("name").and_then(Value::as_str).unwrap_or("");
        let args = params
            .get("arguments")
            .cloned()
            .unwrap_or_else(|| json!({}));
        let result = dispatch_tool(client, &policy, name, &args, &request_key);
        let cancelled = inflight
            .lock()
            .unwrap()
            .remove(&id_key)
            .is_some_and(|c| c.cancelled);
        // A cancelled request gets no response (MCP cancellation rules).
        if !cancelled {
            let _ = write_message(
                &out,
                &json!({ "jsonrpc": "2.0", "id": req_id, "result": result }),
            );
        }
    };

    thread::scope(|scope| -> io::Result<()> {
        // Dropped when the loop ends, which lets the idle workers return.
        let queue = queue;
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
                let call = ToolCall {
                    req_id,
                    params,
                    id_key,
                    request_key,
                };
                // Starting a thread costs more than a whole small command: reuse an idle one.
                let claimed = idle
                    .try_update(Ordering::SeqCst, Ordering::SeqCst, |n| n.checked_sub(1))
                    .is_ok();
                if claimed {
                    let _ = queue.send(call);
                } else {
                    let (idle, calls, run) = (&idle, &calls, &run);
                    scope.spawn(move || {
                        let mut next = Some(call);
                        while let Some(call) = next {
                            run(call);
                            idle.fetch_add(1, Ordering::SeqCst);
                            next = calls.lock().unwrap().recv().ok();
                        }
                    });
                }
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
    let _ = client.send(DaemonRequest::Cancel { request_key: key });
}

fn tool_definitions() -> Value {
    json!([
        {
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
                    "max_output_lines": { "type": "integer", "minimum": 1, "maximum": MAX_PER_CALL_OUTPUT_LINES, "description": "Optional per-call maximum number of output lines before AXI truncation (1..=10000; keeps ANSI cleaning and spill-log run_id). Cannot be combined with raw=true or background=true." },
                    "max_output_bytes": { "type": "integer", "minimum": 1, "maximum": MAX_PER_CALL_OUTPUT_BYTES, "description": "Optional per-call maximum number of output bytes before AXI truncation (1..=4194304; keeps ANSI cleaning and spill-log run_id). Cannot be combined with raw=true or background=true." },
                    "background": { "type": "boolean", "description": "Start as a background job and return a job id instead of waiting for exit." },
                    "interactive": { "type": "boolean", "description": "With background, yield_ms, or on_timeout=\"detach\": attach a writable stdin pipe so job(action=\"input\") can send input and EOF. Default: false (stdin is NUL)." },
                    "tty": { "type": "boolean", "description": "Allocate a native Windows ConPTY pseudoconsole instead of anonymous pipes so colorized CLIs, REPLs, prompts, resize, and Ctrl+C (\\u0003) work natively. Works in foreground (including with yield_ms or on_timeout=\"detach\") and with background=true. Default: false." },
                    "cols": { "type": "integer", "minimum": 1, "description": "With tty=true: initial terminal width in columns (1..=32767). Default: 120." },
                    "rows": { "type": "integer", "minimum": 1, "description": "With tty=true: initial terminal height in rows (1..=32767). Default: 30." },
                    "wait_for": { "type": "string", "description": "With background: regex that marks the job as ready (e.g. \"Local:|listening on\"). Returns as soon as a line matches." },
                    "wait_ms": { "type": "integer", "minimum": 0, "description": "With background: how long to wait for wait_for, prompt detection, or early exit. Default: 30000 with wait_for, else 2000." },
                    "wait_for_prompt": { "type": "boolean", "description": "With background: return early as soon as a shell or REPL prompt is detected (ignored when wait_for is set). Default: true when interactive=true or tty=true, else false." },
                    "persist": { "type": "boolean", "description": "With background or detached jobs: keep the job running after this agent session ends. Default: the job stops with the session." }
                },
                "required": ["command"]
            }
        },
        {
            "name": "search",
            "title": "Search code (ripgrep)",
            "description": "In-process ripgrep: respects .gitignore. Supports mode=\"content\" (default, prints path:line:text), mode=\"files\" (list files without a pattern), and mode=\"count\" (matching lines per file, not occurrences). Large results are compacted with a run_id for read_log.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "mode": { "type": "string", "enum": ["content", "files", "count"], "description": "Search mode: \"content\" (default, matching lines), \"files\" (list files matching path/glob/type filters without a pattern), or \"count\" (matching lines per file, not occurrences)." },
                    "pattern": { "type": "string", "description": "Regex (or literal text with fixed_strings). Required for mode=\"content\" and mode=\"count\"; disallowed for mode=\"files\"." },
                    "path": { "type": "string", "description": "File or directory to search. Default: cwd." },
                    "cwd": { "type": "string", "description": "Base directory for relative paths. Default: the MCP server's directory." },
                    "glob": {
                        "oneOf": [
                            { "type": "string" },
                            { "type": "array", "items": { "type": "string" }, "minItems": 1 }
                        ],
                        "description": "Include/exclude glob or array of globs, e.g. \"*.rs\" or [\"*.rs\", \"!target/**\"]."
                    },
                    "type": { "type": "string", "description": "ripgrep file type, e.g. rust, ts, py." },
                    "type_not": { "type": "string", "description": "Exclude ripgrep file type, e.g. rust, ts, py (-T)." },
                    "fixed_strings": { "type": "boolean", "description": "Treat pattern as literal text." },
                    "word_regexp": { "type": "boolean", "description": "Match pattern only as whole words (-w)." },
                    "ignore_case": { "type": "boolean" },
                    "context": { "type": "integer", "minimum": 0, "description": "Lines of context around each match." },
                    "context_before": { "type": "integer", "minimum": 0, "description": "Lines of context before each match (-B); overrides context for before-lines." },
                    "context_after": { "type": "integer", "minimum": 0, "description": "Lines of context after each match (-A); overrides context for after-lines." },
                    "max_count": { "type": "integer", "minimum": 0, "description": "Max matches per file." },
                    "files_only": { "type": "boolean", "description": "Print only matching file paths." },
                    "hidden": { "type": "boolean", "description": "Search hidden files and directories." },
                    "no_ignore": { "type": "boolean", "description": "Do not respect .gitignore and .rgignore rules." },
                    "max_output_lines": { "type": "integer", "minimum": 1, "maximum": MAX_PER_CALL_OUTPUT_LINES, "description": "Optional per-call maximum number of output lines before AXI grouping/truncation (1..=10000)." },
                    "max_output_bytes": { "type": "integer", "minimum": 1, "maximum": MAX_PER_CALL_OUTPUT_BYTES, "description": "Optional per-call maximum number of output bytes before AXI grouping/truncation (1..=4194304)." }
                },
                "required": []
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
                    "start_line": { "type": "integer", "minimum": 1, "description": "First line (1-based). Default 1." },
                    "end_line": { "type": "integer", "minimum": 1, "description": "Last line. Default start_line + 199." },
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
                    "wait_ms": { "type": "integer", "minimum": 0, "description": "For output or input: max milliseconds to wait for new output, wait_for, prompt detection, or exit. Default: 0 for output (30000 when wait_for is set), 1000 for input." },
                    "wait_for_prompt": { "type": "boolean", "description": "For output or input: return early as soon as a shell or REPL prompt is detected instead of settling on the 150ms quiet window (ignored when wait_for is set). Default: true for interactive/tty jobs, else false." },
                    "max_output_lines": { "type": "integer", "minimum": 1, "maximum": MAX_PER_CALL_OUTPUT_LINES, "description": "For output or input: optional per-call maximum number of lines returned (1..=10000)." },
                    "max_output_bytes": { "type": "integer", "minimum": 1, "maximum": MAX_PER_CALL_OUTPUT_BYTES, "description": "For output or input: optional per-call maximum number of bytes returned (1..=4194304)." }
                },
                "required": ["action"]
            }
        },
        {
            "name": "get_config",
            "title": "Get configuration and diagnostics",
            "description": "Read active axish runtime configuration (truncation limits, timeouts, default_shell, blocked_commands, blocked_rules, allowed_directories, env_* environment policy) and live daemon diagnostics (PythonPool health, active background jobs, detected shells).",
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
            "description": "Update a runtime configuration key in axishd and persist it to config.json. Changes take effect on the next command without restarting. Security keys (blocked_commands, blocked_rules, allowed_directories, allow_mcp_security_edits, env_inherit, env_ignore_default_excludes, env_exclude, env_include_only, env_set) cannot be modified over MCP unless allow_mcp_security_edits is enabled locally.",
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
                            "blocked_rules",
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
                        "description": "New value for the key (string, integer, boolean, array of strings, array of rule objects for blocked_rules, or object of string values depending on key)."
                    }
                },
                "required": ["key", "value"]
            }
        }
    ])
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

fn optional_str_or_str_array_arg<'a>(args: &'a Value, key: &str) -> Result<Vec<&'a str>, String> {
    match args.get(key) {
        None | Some(Value::Null) => Ok(Vec::new()),
        Some(Value::String(s)) => Ok(vec![s.as_str()]),
        Some(Value::Array(items)) => {
            if items.is_empty() {
                return Err(format!("'{key}' array must not be empty"));
            }
            let mut out = Vec::with_capacity(items.len());
            for item in items {
                let s = item
                    .as_str()
                    .ok_or_else(|| format!("'{key}' must be a string or an array of strings"))?;
                out.push(s);
            }
            Ok(out)
        }
        Some(_) => Err(format!("'{key}' must be a string or an array of strings")),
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

fn optional_bounded_budget_arg(
    args: &Value,
    key: &str,
    max: usize,
) -> Result<Option<usize>, String> {
    match args.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(v) => {
            let Some(n) = v.as_u64() else {
                return Err(format!(
                    "[AXI: invalid_config] '{key}' must be an integer between 1 and {max}"
                ));
            };
            if n == 0 || n > max as u64 {
                return Err(format!(
                    "[AXI: invalid_config] '{key}' must be between 1 and {max} (got {n})"
                ));
            }
            Ok(Some(n as usize))
        }
    }
}

fn optional_output_budget_arg(args: &Value) -> Result<Option<OutputBudget>, String> {
    let max_lines =
        optional_bounded_budget_arg(args, "max_output_lines", MAX_PER_CALL_OUTPUT_LINES)?;
    let max_bytes =
        optional_bounded_budget_arg(args, "max_output_bytes", MAX_PER_CALL_OUTPUT_BYTES)?;
    let budget = OutputBudget {
        max_lines,
        max_bytes,
    };
    if budget.is_empty() {
        Ok(None)
    } else {
        Ok(Some(budget))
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
) -> Value {
    match name {
        "exec" => exec_tool(client, args, request_key),
        "search" => search_tool(client, args),
        "read_log" => read_log_tool(policy, args),
        "job" => job_tool_with_key(client, args, Some(request_key)),
        "get_config" => get_config_tool(client),
        "set_config" => set_config_tool(client, args),
        _ => tool_error(&format!("unknown tool: {name}")),
    }
}

/// The environment of this server, read once: nothing here changes it.
fn process_env() -> BTreeMap<String, String> {
    static ENV: OnceLock<BTreeMap<String, String>> = OnceLock::new();
    ENV.get_or_init(current_env_map).clone()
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
        if has_arg(args, "max_output_lines") {
            conflicts.push("max_output_lines");
        }
        if has_arg(args, "max_output_bytes") {
            conflicts.push("max_output_bytes");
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
        let wait_for_prompt = match optional_bool_arg(args, "wait_for_prompt") {
            Ok(v) => v,
            Err(msg) => return tool_error(&msg),
        };
        let req = DaemonRequest::JobStart {
            command: command.to_string(),
            cwd,
            env: current_env_map(),
            env_overrides,
            wait_for,
            wait_ms,
            wait_for_prompt,
            owner_pid: session_owner(persist),
            interactive,
            tty,
            cols,
            rows,
            shell,
        };
        return daemon_text_result(client.send(req));
    }

    let mut fg_conflicts = Vec::new();
    if has_arg(args, "wait_for") {
        fg_conflicts.push("wait_for");
    }
    if has_arg(args, "wait_ms") {
        fg_conflicts.push("wait_ms");
    }
    if has_arg(args, "wait_for_prompt") {
        fg_conflicts.push("wait_for_prompt");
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

    if raw_output {
        let mut raw_conflicts = Vec::new();
        if has_arg(args, "max_output_lines") {
            raw_conflicts.push("max_output_lines");
        }
        if has_arg(args, "max_output_bytes") {
            raw_conflicts.push("max_output_bytes");
        }
        if !raw_conflicts.is_empty() {
            return tool_error(&format!(
                "[AXI: invalid_config] {} cannot be used with raw=true",
                raw_conflicts.join(", ")
            ));
        }
    }
    let output_budget = match optional_output_budget_arg(args) {
        Ok(v) => v,
        Err(msg) => return tool_error(&msg),
    };

    if axish_daemon::shell::strip_single_async(command).is_some()
        && (yield_ms.is_some() || on_timeout.is_some() || output_budget.is_some())
    {
        let mut conflicts = Vec::new();
        if yield_ms.is_some() {
            conflicts.push("yield_ms");
        }
        if on_timeout.is_some() {
            conflicts.push("on_timeout");
        }
        if let Some(budget) = output_budget {
            if budget.max_lines.is_some() {
                conflicts.push("max_output_lines");
            }
            if budget.max_bytes.is_some() {
                conflicts.push("max_output_bytes");
            }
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

    let resp = match client.send(DaemonRequest::ExecShell {
        command: command.to_string(),
        cwd,
        env: process_env(),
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
        output_budget,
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

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum SearchMode {
    Content,
    Files,
    Count,
}

fn build_search_rg_args(args: &Value) -> Result<Vec<String>, String> {
    let mode = match optional_str_arg(args, "mode")? {
        None | Some("content") => SearchMode::Content,
        Some("files") => SearchMode::Files,
        Some("count") => SearchMode::Count,
        Some(other) => {
            return Err(format!(
                "invalid 'mode': {other:?} (expected \"content\", \"files\", or \"count\")"
            ));
        }
    };

    let pattern = optional_str_arg(args, "pattern")?;
    let ignore_case = optional_bool_arg(args, "ignore_case")?;
    let files_only = optional_bool_arg(args, "files_only")?;
    let fixed_strings = optional_bool_arg(args, "fixed_strings")?;
    let word_regexp = optional_bool_arg(args, "word_regexp")?;
    let hidden = optional_bool_arg(args, "hidden")?;
    let no_ignore = optional_bool_arg(args, "no_ignore")?;
    let context = optional_u64_arg(args, "context")?;
    let context_before = optional_u64_arg(args, "context_before")?;
    let context_after = optional_u64_arg(args, "context_after")?;
    let max_count = optional_u64_arg(args, "max_count")?;
    let globs = optional_str_or_str_array_arg(args, "glob")?;
    let file_type = optional_str_arg(args, "type")?;
    let type_not = optional_str_arg(args, "type_not")?;
    let path = optional_str_arg(args, "path")?;

    match mode {
        SearchMode::Content => {
            if pattern.is_none() {
                return Err("missing required argument: pattern".to_string());
            }
        }
        SearchMode::Files => {
            if pattern.is_some() {
                return Err("'pattern' cannot be used with mode \"files\"".to_string());
            }
            for (name, active) in [
                ("ignore_case", ignore_case == Some(true)),
                ("files_only", files_only == Some(true)),
                ("fixed_strings", fixed_strings == Some(true)),
                ("word_regexp", word_regexp == Some(true)),
                ("context", context.is_some()),
                ("context_before", context_before.is_some()),
                ("context_after", context_after.is_some()),
                ("max_count", max_count.is_some()),
            ] {
                if active {
                    return Err(format!("'{name}' cannot be used with mode \"files\""));
                }
            }
        }
        SearchMode::Count => {
            if pattern.is_none() {
                return Err(
                    "missing required argument: pattern (required for mode \"count\")".to_string(),
                );
            }
            for (name, active) in [
                ("files_only", files_only == Some(true)),
                ("context", context.is_some()),
                ("context_before", context_before.is_some()),
                ("context_after", context_after.is_some()),
            ] {
                if active {
                    return Err(format!("'{name}' cannot be used with mode \"count\""));
                }
            }
        }
    }

    let mut rg_args = Vec::new();
    match mode {
        SearchMode::Content => rg_args.push("-n".to_string()),
        SearchMode::Files => rg_args.push("--files".to_string()),
        SearchMode::Count => rg_args.push("-c".to_string()),
    }

    if mode != SearchMode::Files {
        if ignore_case == Some(true) {
            rg_args.push("-i".to_string());
        }
        if mode == SearchMode::Content && files_only == Some(true) {
            rg_args.push("-l".to_string());
        }
        if fixed_strings == Some(true) {
            rg_args.push("-F".to_string());
        }
        if word_regexp == Some(true) {
            rg_args.push("-w".to_string());
        }
    }
    if hidden == Some(true) {
        rg_args.push("--hidden".to_string());
    }
    if no_ignore == Some(true) {
        rg_args.push("--no-ignore".to_string());
    }

    if mode == SearchMode::Content {
        // Emit -B and -A after -C so asymmetric context overrides symmetric `context`.
        for (flag, val) in [
            ("-C", context),
            ("-B", context_before),
            ("-A", context_after),
        ] {
            if let Some(n) = val {
                rg_args.push(flag.to_string());
                rg_args.push(n.to_string());
            }
        }
    }
    if mode != SearchMode::Files {
        if let Some(n) = max_count {
            rg_args.push("-m".to_string());
            rg_args.push(n.to_string());
        }
    }

    for g in globs {
        rg_args.push("-g".to_string());
        rg_args.push(g.to_string());
    }
    if let Some(t) = file_type {
        rg_args.push("-t".to_string());
        rg_args.push(t.to_string());
    }
    if let Some(tn) = type_not {
        rg_args.push("-T".to_string());
        rg_args.push(tn.to_string());
    }

    if let Some(pat) = pattern {
        // `-e` keeps patterns that start with '-' from being read as flags.
        rg_args.push("-e".to_string());
        rg_args.push(pat.to_string());
    }
    if let Some(p) = path {
        rg_args.push("--".to_string());
        rg_args.push(p.to_string());
    }

    Ok(rg_args)
}

fn search_tool(client: &PipeRpcClient, args: &Value) -> Value {
    let rg_args = match build_search_rg_args(args) {
        Ok(v) => v,
        Err(msg) => return tool_error(&msg),
    };
    let cwd = match optional_str_arg(args, "cwd") {
        Ok(Some(v)) => v.to_string(),
        Ok(None) => current_cwd_string(),
        Err(msg) => return tool_error(&msg),
    };
    let output_budget = match optional_output_budget_arg(args) {
        Ok(v) => v,
        Err(msg) => return tool_error(&msg),
    };

    let resp = match client.send(DaemonRequest::ExecRg {
        args: rg_args,
        cwd,
        raw_output: false,
        output_budget,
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
    if !matches!(action, "output" | "input") {
        let mut budget_conflicts = Vec::new();
        if has_arg(args, "max_output_lines") {
            budget_conflicts.push("max_output_lines");
        }
        if has_arg(args, "max_output_bytes") {
            budget_conflicts.push("max_output_bytes");
        }
        if !budget_conflicts.is_empty() {
            return tool_error(&format!(
                "[AXI: invalid_config] {} are only supported for job actions \"output\" and \"input\"",
                budget_conflicts.join(", ")
            ));
        }
    }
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
            let wait_for_prompt = match optional_bool_arg(args, "wait_for_prompt") {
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
            let output_budget = match optional_output_budget_arg(args) {
                Ok(v) => v,
                Err(msg) => return tool_error(&msg),
            };
            DaemonRequest::JobOutput {
                id,
                since_line,
                tail,
                wait_for,
                wait_ms,
                wait_for_prompt,
                pattern,
                ignore_case,
                request_key: request_key.map(str::to_string),
                output_budget,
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
            let wait_for_prompt = match optional_bool_arg(args, "wait_for_prompt") {
                Ok(v) => v,
                Err(msg) => return tool_error(&msg),
            };
            let output_budget = match optional_output_budget_arg(args) {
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
                wait_for_prompt,
                output_budget,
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
    daemon_text_result(client.send(req))
}

fn get_config_tool(client: &PipeRpcClient) -> Value {
    daemon_text_result(client.send(DaemonRequest::GetConfig))
}

fn set_config_tool(client: &PipeRpcClient, args: &Value) -> Value {
    let key = match required_str_arg(args, "key") {
        Ok(v) => v,
        Err(msg) => return tool_error(&msg),
    };
    let Some(value) = args.get("value") else {
        return tool_error("missing required argument: value");
    };
    daemon_text_result(client.send(DaemonRequest::SetConfig {
        key: key.to_string(),
        value: value.clone(),
    }))
}

fn daemon_text_result(resp: Result<DaemonResponse, RpcError>) -> Value {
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
        let _ = client.send(DaemonRequest::Shutdown { force: false });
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
    fn search_supports_hidden_and_no_ignore_flags() {
        let dir =
            std::env::temp_dir().join(format!("axish-mcp-search-hidden-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join(".git")).unwrap();
        std::fs::write(dir.join(".gitignore"), "ignored.txt\n.hidden_ignored.txt\n").unwrap();
        std::fs::write(dir.join("visible.txt"), "NEEDLE visible\n").unwrap();
        std::fs::write(dir.join(".hidden.txt"), "NEEDLE hidden\n").unwrap();
        std::fs::write(dir.join("ignored.txt"), "NEEDLE ignored\n").unwrap();
        std::fs::write(dir.join(".hidden_ignored.txt"), "NEEDLE both\n").unwrap();

        let (pipe, srv) = start_test_daemon("search-hidden");
        let client = PipeRpcClient::new(pipe, false);
        let cwd = dir.to_string_lossy().to_string();
        let input = call(1, "search", json!({"pattern": "NEEDLE", "cwd": cwd}))
            + &call(
                2,
                "search",
                json!({"pattern": "NEEDLE", "cwd": cwd, "hidden": true}),
            )
            + &call(
                3,
                "search",
                json!({"pattern": "NEEDLE", "cwd": cwd, "no_ignore": true}),
            )
            + &call(
                4,
                "search",
                json!({"pattern": "NEEDLE", "cwd": cwd, "hidden": true, "no_ignore": true}),
            )
            + &call(
                5,
                "search",
                json!({"pattern": "NEEDLE", "cwd": cwd, "hidden": false, "no_ignore": false}),
            );
        let res = run_lines(&input, &client);
        stop_test_daemon(&client, srv);
        let _ = std::fs::remove_dir_all(&dir);

        for id in 1..=5 {
            assert_eq!(res[&id]["result"]["isError"], false, "call {id} errored");
        }

        let default_out = text(&res[&1]);
        assert!(default_out.contains("visible.txt:"), "{default_out}");
        assert!(!default_out.contains(".hidden.txt:"), "{default_out}");
        assert!(!default_out.contains("ignored.txt:"), "{default_out}");
        assert!(
            !default_out.contains(".hidden_ignored.txt:"),
            "{default_out}"
        );

        let hidden_out = text(&res[&2]);
        assert!(hidden_out.contains("visible.txt:"), "{hidden_out}");
        assert!(hidden_out.contains(".hidden.txt:"), "{hidden_out}");
        assert!(!hidden_out.contains("ignored.txt:"), "{hidden_out}");
        assert!(!hidden_out.contains(".hidden_ignored.txt:"), "{hidden_out}");

        let no_ignore_out = text(&res[&3]);
        assert!(no_ignore_out.contains("visible.txt:"), "{no_ignore_out}");
        assert!(!no_ignore_out.contains(".hidden.txt:"), "{no_ignore_out}");
        assert!(no_ignore_out.contains("ignored.txt:"), "{no_ignore_out}");
        assert!(
            !no_ignore_out.contains(".hidden_ignored.txt:"),
            "{no_ignore_out}"
        );

        let both_out = text(&res[&4]);
        assert!(both_out.contains("visible.txt:"), "{both_out}");
        assert!(both_out.contains(".hidden.txt:"), "{both_out}");
        assert!(both_out.contains("ignored.txt:"), "{both_out}");
        assert!(both_out.contains(".hidden_ignored.txt:"), "{both_out}");

        let explicit_false_out = text(&res[&5]);
        assert!(
            explicit_false_out.contains("visible.txt:"),
            "{explicit_false_out}"
        );
        assert!(
            !explicit_false_out.contains(".hidden.txt:"),
            "{explicit_false_out}"
        );
        assert!(
            !explicit_false_out.contains("ignored.txt:"),
            "{explicit_false_out}"
        );
        assert!(
            !explicit_false_out.contains(".hidden_ignored.txt:"),
            "{explicit_false_out}"
        );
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

        let res_rules = run_lines(
            &call(
                20,
                "set_config",
                json!({"key": "blocked_rules", "value": [{"pattern": ["git", "push", "--force"]}]}),
            ),
            &client,
        );
        assert_eq!(res_rules[&20]["result"]["isError"], true);
        assert!(
            text(&res_rules[&20]).contains("[AXI: permission_denied]"),
            "{}",
            text(&res_rules[&20])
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
        let defs = tool_definitions();
        let search_tool_def = defs
            .as_array()
            .unwrap()
            .iter()
            .find(|t| t["name"] == "search")
            .unwrap();
        assert_eq!(search_tool_def["annotations"]["readOnlyHint"], true);
        assert_eq!(search_tool_def["inputSchema"]["required"], json!([]));
        let search_props = &search_tool_def["inputSchema"]["properties"];
        assert_eq!(
            search_props["mode"]["enum"],
            json!(["content", "files", "count"])
        );
        assert_eq!(search_props["word_regexp"]["type"], "boolean");
        assert_eq!(search_props["context_before"]["type"], "integer");
        assert_eq!(search_props["context_after"]["type"], "integer");
        assert_eq!(search_props["type_not"]["type"], "string");
        assert!(search_props["glob"]["oneOf"].is_array());
        assert_eq!(search_props["hidden"]["type"], "boolean");
        assert_eq!(search_props["no_ignore"]["type"], "boolean");

        let client = PipeRpcClient::new(r"\\.\pipe\axishd-nonexistent-test".into(), false);

        let missing = search_tool(&client, &json!({}));
        assert_eq!(missing["isError"], true);
        let missing_msg = missing["content"][0]["text"].as_str().unwrap();
        assert!(
            missing_msg.contains("missing required argument") && missing_msg.contains("pattern"),
            "{missing_msg}"
        );

        let missing_count = search_tool(&client, &json!({"mode": "count"}));
        assert_eq!(missing_count["isError"], true);
        let missing_count_msg = missing_count["content"][0]["text"].as_str().unwrap();
        assert!(
            missing_count_msg.contains("missing required argument")
                && missing_count_msg.contains("pattern"),
            "{missing_count_msg}"
        );

        let bad_pattern = search_tool(&client, &json!({"pattern": 42}));
        assert_eq!(bad_pattern["isError"], true);
        let bad_pattern_msg = bad_pattern["content"][0]["text"].as_str().unwrap();
        assert!(
            bad_pattern_msg.contains("pattern") && bad_pattern_msg.contains("string"),
            "{bad_pattern_msg}"
        );

        let cases = [
            (json!({"pattern": "fn", "mode": "bogus"}), "mode"),
            (json!({"pattern": "fn", "mode": 123}), "mode"),
            (json!({"pattern": "fn", "path": ["src"]}), "path"),
            (json!({"pattern": "fn", "cwd": 123}), "cwd"),
            (json!({"pattern": "fn", "glob": []}), "glob"),
            (json!({"pattern": "fn", "glob": ["*.rs", 1]}), "glob"),
            (json!({"pattern": "fn", "glob": 42}), "glob"),
            (json!({"pattern": "fn", "type": 1}), "type"),
            (json!({"pattern": "fn", "type_not": 1}), "type_not"),
            (
                json!({"pattern": "fn", "fixed_strings": "true"}),
                "fixed_strings",
            ),
            (
                json!({"pattern": "fn", "word_regexp": "true"}),
                "word_regexp",
            ),
            (
                json!({"pattern": "fn", "ignore_case": "yes"}),
                "ignore_case",
            ),
            (json!({"pattern": "fn", "context": "2"}), "context"),
            (json!({"pattern": "fn", "context": -1}), "context"),
            (
                json!({"pattern": "fn", "context_before": "2"}),
                "context_before",
            ),
            (
                json!({"pattern": "fn", "context_before": -1}),
                "context_before",
            ),
            (
                json!({"pattern": "fn", "context_after": "2"}),
                "context_after",
            ),
            (
                json!({"pattern": "fn", "context_after": -1}),
                "context_after",
            ),
            (json!({"pattern": "fn", "max_count": "10"}), "max_count"),
            (json!({"pattern": "fn", "max_count": -5}), "max_count"),
            (json!({"pattern": "fn", "files_only": 1}), "files_only"),
            (json!({"pattern": "fn", "hidden": "true"}), "hidden"),
            (json!({"pattern": "fn", "hidden": 1}), "hidden"),
            (json!({"pattern": "fn", "no_ignore": "true"}), "no_ignore"),
            (json!({"pattern": "fn", "no_ignore": 1}), "no_ignore"),
            // Incompatible flag combinations for mode="files".
            (json!({"mode": "files", "pattern": "fn"}), "pattern"),
            (json!({"mode": "files", "ignore_case": true}), "ignore_case"),
            (
                json!({"mode": "files", "fixed_strings": true}),
                "fixed_strings",
            ),
            (json!({"mode": "files", "word_regexp": true}), "word_regexp"),
            (json!({"mode": "files", "files_only": true}), "files_only"),
            (json!({"mode": "files", "context": 2}), "context"),
            (
                json!({"mode": "files", "context_before": 1}),
                "context_before",
            ),
            (
                json!({"mode": "files", "context_after": 1}),
                "context_after",
            ),
            (json!({"mode": "files", "max_count": 5}), "max_count"),
            // Incompatible flag combinations for mode="count".
            (
                json!({"mode": "count", "pattern": "fn", "files_only": true}),
                "files_only",
            ),
            (
                json!({"mode": "count", "pattern": "fn", "context": 2}),
                "context",
            ),
            (
                json!({"mode": "count", "pattern": "fn", "context_before": 1}),
                "context_before",
            ),
            (
                json!({"mode": "count", "pattern": "fn", "context_after": 1}),
                "context_after",
            ),
        ];
        for (args, field) in cases {
            let res = search_tool(&client, &args);
            assert_eq!(res["isError"], true, "{args:?}");
            let msg = res["content"][0]["text"].as_str().unwrap();
            assert!(msg.contains(field), "{args:?}: {msg}");
        }
    }

    #[test]
    fn build_search_rg_args_supports_modes_filters_and_context_precedence() {
        // Content mode (default): -n, -w, -C before -B/-A, repeated -g, -T, -e.
        let content_args = build_search_rg_args(&json!({
            "pattern": "foo",
            "word_regexp": true,
            "context": 2,
            "context_before": 0,
            "context_after": 4,
            "glob": ["*.rs", "!target/**"],
            "type_not": "md",
            "path": "src"
        }))
        .unwrap();
        assert_eq!(
            content_args,
            vec![
                "-n",
                "-w",
                "-C",
                "2",
                "-B",
                "0",
                "-A",
                "4",
                "-g",
                "*.rs",
                "-g",
                "!target/**",
                "-T",
                "md",
                "-e",
                "foo",
                "--",
                "src"
            ]
        );

        // Files mode: --files without -n or -e, supports string or array glob, type, type_not, hidden, no_ignore.
        let files_args = build_search_rg_args(&json!({
            "mode": "files",
            "glob": ["*.rs", "!target/**"],
            "type": "rust",
            "type_not": "txt",
            "hidden": true,
            "no_ignore": true,
            "path": "crates"
        }))
        .unwrap();
        assert_eq!(
            files_args,
            vec![
                "--files",
                "--hidden",
                "--no-ignore",
                "-g",
                "*.rs",
                "-g",
                "!target/**",
                "-t",
                "rust",
                "-T",
                "txt",
                "--",
                "crates"
            ]
        );

        // Count mode: -c and -e without -n, supports single-string glob and word_regexp.
        let count_args = build_search_rg_args(&json!({
            "mode": "count",
            "pattern": "-flag",
            "word_regexp": true,
            "ignore_case": true,
            "glob": "*.rs",
            "max_count": 10
        }))
        .unwrap();
        assert_eq!(
            count_args,
            vec!["-c", "-i", "-w", "-m", "10", "-g", "*.rs", "-e", "-flag"]
        );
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

    #[test]
    fn tool_definitions_expose_wait_for_prompt_and_exec_rejects_foreground_usage() {
        let defs = tool_definitions();
        let tools = defs.as_array().unwrap();
        let exec_def = tools.iter().find(|t| t["name"] == "exec").unwrap();
        assert_eq!(
            exec_def["inputSchema"]["properties"]["wait_for_prompt"]["type"],
            "boolean"
        );
        let job_def = tools.iter().find(|t| t["name"] == "job").unwrap();
        assert_eq!(
            job_def["inputSchema"]["properties"]["wait_for_prompt"]["type"],
            "boolean"
        );

        let client = PipeRpcClient::new(r"\\.\pipe\axish-nonexistent-wfp-test".to_string(), false);
        let fg_err = exec_tool(
            &client,
            &json!({"command": "echo hi", "wait_for_prompt": true}),
            "req-wfp-fg",
        );
        assert_eq!(fg_err["isError"], true);
        let msg = fg_err["content"][0]["text"].as_str().unwrap();
        assert!(
            msg.contains("wait_for_prompt") && msg.contains("background=true"),
            "{msg}"
        );

        let bad_type = job_tool(
            &client,
            &json!({"action": "output", "id": "j1", "wait_for_prompt": "yes"}),
        );
        assert_eq!(bad_type["isError"], true);
        let bad_msg = bad_type["content"][0]["text"].as_str().unwrap();
        assert!(
            bad_msg.contains("wait_for_prompt") && bad_msg.contains("boolean"),
            "{bad_msg}"
        );
    }

    #[test]
    fn tool_definitions_expose_output_budget_and_reject_invalid_or_conflicting_args() {
        let defs = tool_definitions();
        let tools = defs.as_array().unwrap();
        for tool_name in ["exec", "search", "job"] {
            let def = tools.iter().find(|t| t["name"] == tool_name).unwrap();
            let props = &def["inputSchema"]["properties"];
            assert_eq!(props["max_output_lines"]["type"], "integer", "{tool_name}");
            assert_eq!(props["max_output_lines"]["minimum"], 1, "{tool_name}");
            assert_eq!(
                props["max_output_lines"]["maximum"], MAX_PER_CALL_OUTPUT_LINES,
                "{tool_name}"
            );
            assert_eq!(props["max_output_bytes"]["type"], "integer", "{tool_name}");
            assert_eq!(props["max_output_bytes"]["minimum"], 1, "{tool_name}");
            assert_eq!(
                props["max_output_bytes"]["maximum"], MAX_PER_CALL_OUTPUT_BYTES,
                "{tool_name}"
            );
        }

        // Exact ceiling values are accepted.
        assert_eq!(
            optional_output_budget_arg(&json!({
                "max_output_lines": MAX_PER_CALL_OUTPUT_LINES,
                "max_output_bytes": MAX_PER_CALL_OUTPUT_BYTES,
            }))
            .unwrap(),
            Some(OutputBudget {
                max_lines: Some(MAX_PER_CALL_OUTPUT_LINES),
                max_bytes: Some(MAX_PER_CALL_OUTPUT_BYTES),
            })
        );

        let client =
            PipeRpcClient::new(r"\\.\pipe\axish-nonexistent-budget-test".to_string(), false);

        // Zero, negative, mistyped, and over-ceiling values return [AXI: invalid_config] on exec, search, and job.
        for bad_lines in [
            json!(0),
            json!(-5),
            json!("10"),
            json!(MAX_PER_CALL_OUTPUT_LINES + 1),
            json!(u64::MAX),
        ] {
            let exec_err = exec_tool(
                &client,
                &json!({"command": "echo hi", "max_output_lines": bad_lines}),
                "req-budget-1",
            );
            assert_eq!(exec_err["isError"], true);
            let msg = exec_err["content"][0]["text"].as_str().unwrap();
            assert!(msg.contains("[AXI: invalid_config]"), "{msg}");

            let job_err = job_tool(
                &client,
                &json!({"action": "output", "id": "j1", "max_output_lines": bad_lines}),
            );
            assert_eq!(job_err["isError"], true);
            let msg = job_err["content"][0]["text"].as_str().unwrap();
            assert!(msg.contains("[AXI: invalid_config]"), "{msg}");
        }

        for bad_bytes in [
            json!(0),
            json!(-5),
            json!("10"),
            json!(MAX_PER_CALL_OUTPUT_BYTES + 1),
            json!(u64::MAX),
        ] {
            let search_err = search_tool(
                &client,
                &json!({"pattern": "foo", "max_output_bytes": bad_bytes}),
            );
            assert_eq!(search_err["isError"], true);
            let msg = search_err["content"][0]["text"].as_str().unwrap();
            assert!(msg.contains("[AXI: invalid_config]"), "{msg}");

            let exec_err = exec_tool(
                &client,
                &json!({"command": "echo hi", "max_output_bytes": bad_bytes}),
                "req-budget-2",
            );
            assert_eq!(exec_err["isError"], true);
            let msg = exec_err["content"][0]["text"].as_str().unwrap();
            assert!(msg.contains("[AXI: invalid_config]"), "{msg}");
        }

        // exec rejects output budget with raw=true, background=true, and trailing '&'.
        for (args, expected) in [
            (
                json!({"command": "echo hi", "raw": true, "max_output_lines": 50}),
                "raw=true",
            ),
            (
                json!({"command": "echo hi", "raw": true, "max_output_bytes": 1024}),
                "raw=true",
            ),
            (
                json!({"command": "echo hi", "background": true, "max_output_lines": 50}),
                "background=true",
            ),
            (
                json!({"command": "echo hi", "background": true, "max_output_bytes": 1024}),
                "background=true",
            ),
            (
                json!({"command": "echo hi &", "max_output_lines": 50}),
                "trailing '&'",
            ),
        ] {
            let err = exec_tool(&client, &args, "req-budget-conflict");
            assert_eq!(err["isError"], true, "{args}");
            let msg = err["content"][0]["text"].as_str().unwrap();
            assert!(
                msg.contains("[AXI: invalid_config]") && msg.contains(expected),
                "{msg}"
            );
        }

        // job rejects output budget on actions other than output and input.
        for action in ["list", "resize", "kill"] {
            let err = job_tool(
                &client,
                &json!({"action": action, "id": "j1", "cols": 80, "rows": 24, "max_output_lines": 20}),
            );
            assert_eq!(err["isError"], true, "{action}");
            let msg = err["content"][0]["text"].as_str().unwrap();
            assert!(
                msg.contains("[AXI: invalid_config]") && msg.contains("max_output_lines"),
                "{msg}"
            );
        }
    }
}
