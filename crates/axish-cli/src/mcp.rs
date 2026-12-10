use std::fs::File;
use std::io::{self, BufRead, Write};

use axish_core::axi::{read_log_range, AxiPolicy};
use axish_core::ipc::{pipe_name, DaemonRequest, DaemonResponse, BUILD_ID};
use axish_daemon::{current_cwd_string, current_env_map, send_or_autostart, send_rpc_on_conn};
use axish_win32::pipe::connect_pipe_client;
use serde_json::{json, Value};

pub fn run_mcp_server() -> io::Result<()> {
    let stdin = io::stdin();
    let stdout = io::stdout();
    let mut out = stdout.lock();
    let mut client = PipeRpcClient::new(pipe_name(), true);
    run_mcp_loop(stdin.lock(), &mut out, &mut client)
}

pub struct PipeRpcClient {
    pipe: String,
    allow_autostart: bool,
    conn: Option<File>,
}

impl PipeRpcClient {
    pub fn new(pipe: String, allow_autostart: bool) -> Self {
        Self {
            pipe,
            allow_autostart,
            conn: None,
        }
    }

    pub fn send(&mut self, req: &DaemonRequest) -> io::Result<DaemonResponse> {
        if let Some(ref mut file) = self.conn {
            if let Ok(resp) = send_rpc_on_conn(file, BUILD_ID, req) {
                if resp.route != "version-mismatch" && resp.build_id == BUILD_ID {
                    return Ok(resp);
                }
            }
            self.conn = None;
        }

        if self.allow_autostart {
            let resp = send_or_autostart(req)?;
            if let Ok(file) = connect_pipe_client(&self.pipe, 200) {
                self.conn = Some(file);
            }
            return Ok(resp);
        }

        let mut file = connect_pipe_client(&self.pipe, 1000)?;
        let resp = send_rpc_on_conn(&mut file, BUILD_ID, req)?;
        self.conn = Some(file);
        Ok(resp)
    }
}

pub fn run_mcp_loop<R: BufRead, W: Write>(
    reader: R,
    out: &mut W,
    client: &mut PipeRpcClient,
) -> io::Result<()> {
    let policy = AxiPolicy::default();

    for line in reader.lines() {
        let line = line?;
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }

        let msg: Value = match serde_json::from_str(trimmed) {
            Ok(v) => v,
            Err(e) => {
                let err = json!({
                    "jsonrpc": "2.0",
                    "id": Value::Null,
                    "error": { "code": -32700, "message": format!("Parse error: {e}") }
                });
                writeln!(out, "{err}")?;
                out.flush()?;
                continue;
            }
        };

        let id = msg.get("id").cloned();
        let method = msg.get("method").and_then(Value::as_str).unwrap_or("");
        let params = msg.get("params").cloned().unwrap_or_else(|| json!({}));

        if id.is_none() || method.starts_with("notifications/") {
            continue;
        }
        let req_id = id.unwrap();

        let response = match method {
            "initialize" => json!({
                "jsonrpc": "2.0",
                "id": req_id,
                "result": {
                    "protocolVersion": "2024-11-05",
                    "capabilities": { "tools": {} },
                    "serverInfo": { "name": "axish", "version": env!("CARGO_PKG_VERSION") }
                }
            }),
            "ping" => json!({ "jsonrpc": "2.0", "id": req_id, "result": {} }),
            "tools/list" => json!({
                "jsonrpc": "2.0",
                "id": req_id,
                "result": {
                    "tools": [
                        {
                            "name": "exec",
                            "description": "Fast Windows shell. Accepts POSIX-lite (&&, ||, |, redirects, $VAR) or PowerShell (cmdlets/loops run via real pwsh). In-process rg/coreutils, warm Python pool, Job Object kill-tree. Auto-truncates to axish log.",
                            "inputSchema": {
                                "type": "object",
                                "properties": {
                                    "command": { "type": "string" },
                                    "cwd": { "type": "string" },
                                    "timeout_ms": { "type": "integer" },
                                    "raw": { "type": "boolean" }
                                },
                                "required": ["command"]
                            }
                        },
                        {
                            "name": "search",
                            "description": "Fast in-process Ripgrep search (.gitignore + UTF-8) with AXI truncation to axish log.",
                            "inputSchema": {
                                "type": "object",
                                "properties": {
                                    "pattern": { "type": "string" },
                                    "path": { "type": "string" },
                                    "glob": { "type": "string" },
                                    "type": { "type": "string" },
                                    "ignore_case": { "type": "boolean" },
                                    "context": { "type": "integer" },
                                    "max_count": { "type": "integer" },
                                    "files_only": { "type": "boolean" }
                                },
                                "required": ["pattern"]
                            }
                        },
                        {
                            "name": "read_log",
                            "description": "Read truncated output slice from axish log by run_id.",
                            "inputSchema": {
                                "type": "object",
                                "properties": {
                                    "run_id": { "type": "string" },
                                    "start_line": { "type": "integer" },
                                    "end_line": { "type": "integer" }
                                },
                                "required": ["run_id"]
                            }
                        }
                    ]
                }
            }),
            "tools/call" => {
                let name = params.get("name").and_then(Value::as_str).unwrap_or("");
                let args = params
                    .get("arguments")
                    .cloned()
                    .unwrap_or_else(|| json!({}));
                let result = dispatch_tool(client, &policy, name, &args);
                json!({ "jsonrpc": "2.0", "id": req_id, "result": result })
            }
            _ => json!({
                "jsonrpc": "2.0",
                "id": req_id,
                "error": { "code": -32601, "message": format!("Method not found: {method}") }
            }),
        };

        writeln!(out, "{response}")?;
        out.flush()?;
    }

    Ok(())
}

fn dispatch_tool(
    client: &mut PipeRpcClient,
    policy: &AxiPolicy,
    name: &str,
    args: &Value,
) -> Value {
    match name {
        "exec" => {
            let Some(command) = args.get("command").and_then(Value::as_str) else {
                return tool_error("missing required argument: command");
            };
            let cwd = args
                .get("cwd")
                .and_then(Value::as_str)
                .map(str::to_string)
                .unwrap_or_else(current_cwd_string);
            let timeout_ms = args
                .get("timeout_ms")
                .and_then(Value::as_u64)
                .unwrap_or(120_000);
            let raw_output = args.get("raw").and_then(Value::as_bool).unwrap_or(false);

            let resp = match client.send(&DaemonRequest::ExecShell {
                command: command.to_string(),
                cwd,
                env: current_env_map(),
                timeout_ms,
                raw_output,
            }) {
                Ok(r) => r,
                Err(e) => return tool_error(&format!("axishd IPC error: {e}")),
            };

            let mut text = String::new();
            if !resp.stdout.is_empty() {
                text.push_str(&resp.stdout);
            }
            if !resp.stderr.is_empty() {
                if !text.is_empty() && !text.ends_with('\n') {
                    text.push('\n');
                }
                text.push_str(&resp.stderr);
            }
            if resp.timed_out {
                text.push_str(&format!("\n[AXI: timeout after {}ms]", resp.duration_ms));
            }
            if text.is_empty() {
                text = format!("exit_code={} route={}", resp.exit_code, resp.route);
            }
            json!({
                "content": [{ "type": "text", "text": text }],
                "isError": resp.exit_code != 0
            })
        }
        "search" => {
            let mut rg_args = vec!["-n".to_string()];
            if args.get("ignore_case").and_then(Value::as_bool) == Some(true) {
                rg_args.push("-i".to_string());
            }
            if args.get("files_only").and_then(Value::as_bool) == Some(true) {
                rg_args.push("-l".to_string());
            }
            if let Some(c) = args.get("context").and_then(Value::as_u64) {
                rg_args.push("-C".to_string());
                rg_args.push(c.to_string());
            }
            if let Some(m) = args.get("max_count").and_then(Value::as_u64) {
                rg_args.push("-m".to_string());
                rg_args.push(m.to_string());
            }
            if let Some(g) = args.get("glob").and_then(Value::as_str) {
                rg_args.push("-g".to_string());
                rg_args.push(g.to_string());
            }
            if let Some(t) = args.get("type").and_then(Value::as_str) {
                rg_args.push("-t".to_string());
                rg_args.push(t.to_string());
            }
            let Some(pattern) = args.get("pattern").and_then(Value::as_str) else {
                return tool_error("missing required argument: pattern");
            };
            rg_args.push(pattern.to_string());
            if let Some(path) = args.get("path").and_then(Value::as_str) {
                rg_args.push(path.to_string());
            }

            let resp = match client.send(&DaemonRequest::ExecRg {
                args: rg_args,
                cwd: current_cwd_string(),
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
        "read_log" => {
            let Some(run_id) = args.get("run_id").and_then(Value::as_str) else {
                return tool_error("missing required argument: run_id");
            };
            let start = args.get("start_line").and_then(Value::as_u64).unwrap_or(1) as usize;
            let end = args
                .get("end_line")
                .and_then(Value::as_u64)
                .unwrap_or((start + 199) as u64) as usize;

            match read_log_range(&policy.log_dir, run_id, start, end) {
                Ok(text) => json!({
                    "content": [{ "type": "text", "text": text }],
                    "isError": false
                }),
                Err(e) => tool_error(&format!("read_log failed: {e}")),
            }
        }
        _ => tool_error(&format!("unknown tool: {name}")),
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
    use std::io::Cursor;
    use std::thread;
    use std::time::{Duration, Instant};

    #[test]
    fn mcp_handshake_and_tools_list_are_fast_and_pure_json() {
        let input = concat!(
            "{\"jsonrpc\":\"2.0\",\"id\":1,\"method\":\"initialize\",\"params\":{}}\n",
            "{\"jsonrpc\":\"2.0\",\"method\":\"notifications/initialized\"}\n",
            "{\"jsonrpc\":\"2.0\",\"id\":2,\"method\":\"tools/list\",\"params\":{}}\n"
        );
        let mut out = Vec::new();
        // Unused pipe name proves initialize and tools/list never touch the Named Pipe
        let mut client = PipeRpcClient::new(r"\\.\pipe\axishd-nonexistent-test".into(), false);
        let t0 = Instant::now();
        run_mcp_loop(Cursor::new(input), &mut out, &mut client).unwrap();
        let elapsed_ms = t0.elapsed().as_millis();
        assert!(elapsed_ms < 50, "handshake took {elapsed_ms}ms");

        let text = String::from_utf8(out).unwrap();
        let lines: Vec<&str> = text.lines().collect();
        assert_eq!(lines.len(), 2);
        let v1: Value = serde_json::from_str(lines[0]).unwrap();
        let v2: Value = serde_json::from_str(lines[1]).unwrap();
        assert_eq!(v1["id"], 1);
        assert_eq!(v2["id"], 2);
        assert_eq!(v2["result"]["tools"].as_array().unwrap().len(), 3);
    }

    #[test]
    fn mcp_tools_call_routes_through_shared_daemon_pipe() {
        let test_pipe = format!(r"\\.\pipe\axishd-mcp-test-{}", std::process::id());
        let (tx, rx) = std::sync::mpsc::channel();
        let srv_pipe = test_pipe.clone();
        let srv = thread::spawn(move || {
            let _ = run_daemon_server_on(&srv_pipe, Duration::from_secs(30), Some(tx));
        });
        rx.recv_timeout(Duration::from_secs(5))
            .expect("daemon ready");

        let input = concat!(
            "{\"jsonrpc\":\"2.0\",\"id\":1,\"method\":\"tools/call\",\"params\":{\"name\":\"exec\",\"arguments\":{\"command\":\"echo shared_pipe_ok\"}}}\n",
            "{\"jsonrpc\":\"2.0\",\"id\":2,\"method\":\"tools/call\",\"params\":{\"name\":\"exec\",\"arguments\":{\"command\":\"echo reuse_pipe_ok\"}}}\n"
        );
        let mut out = Vec::new();
        let mut client = PipeRpcClient::new(test_pipe.clone(), false);
        run_mcp_loop(Cursor::new(input), &mut out, &mut client).unwrap();

        let text = String::from_utf8(out).unwrap();
        let lines: Vec<&str> = text.lines().collect();
        assert_eq!(lines.len(), 2);
        let r1: Value = serde_json::from_str(lines[0]).unwrap();
        let r2: Value = serde_json::from_str(lines[1]).unwrap();
        assert_eq!(r1["result"]["content"][0]["text"], "shared_pipe_ok\n");
        assert_eq!(r2["result"]["content"][0]["text"], "reuse_pipe_ok\n");

        let _ = client.send(&DaemonRequest::Shutdown);
        let _ = srv.join();
    }
}
