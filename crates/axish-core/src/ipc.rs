use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::io::{self, Read, Write};

pub const BUILD_ID: &str = env!("AXISH_BUILD_ID");

pub fn pipe_name() -> String {
    let user = std::env::var("USERNAME")
        .or_else(|_| std::env::var("USER"))
        .unwrap_or_else(|_| "default".to_string());
    let sanitized: String = user
        .chars()
        .map(|c| if c.is_ascii_alphanumeric() { c } else { '_' })
        .collect();
    format!(r"\\.\pipe\axishd-{sanitized}")
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CallerInterface {
    #[default]
    Cli,
    Mcp,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct IpcEnvelope {
    #[serde(default)]
    pub build_id: String,
    #[serde(default)]
    pub caller: CallerInterface,
    pub request: DaemonRequest,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum DaemonRequest {
    Ping,
    Shutdown,
    Stats,
    GetConfig,
    SetConfig {
        key: String,
        value: serde_json::Value,
    },
    ResetConfig,
    Diagnostics,
    ExecShell {
        command: String,
        cwd: String,
        env: BTreeMap<String, String>,
        timeout_ms: u64,
        raw_output: bool,
        /// Client-chosen key that a later `Cancel` uses to stop this command.
        #[serde(default)]
        request_key: Option<String>,
        /// Owner of a job started by a trailing `&` (see `JobStart::owner_pid`).
        #[serde(default)]
        owner_pid: Option<u32>,
    },
    /// Stops the in-flight `ExecShell` registered under `request_key` and kills its process trees.
    Cancel {
        request_key: String,
    },
    /// Starts a background job and waits up to `wait_ms` for `wait_for` (regex) or job exit.
    JobStart {
        command: String,
        cwd: String,
        env: BTreeMap<String, String>,
        #[serde(default)]
        wait_for: Option<String>,
        wait_ms: u64,
        /// The job ends when this process exits (an `axish --mcp` session); `None` keeps it.
        #[serde(default)]
        owner_pid: Option<u32>,
    },
    JobOutput {
        id: String,
        #[serde(default)]
        since_line: Option<usize>,
        #[serde(default)]
        tail: Option<usize>,
    },
    JobKill {
        id: String,
    },
    JobList,
    ExecRg {
        args: Vec<String>,
        cwd: String,
        raw_output: bool,
    },
    ExecPython {
        args: Vec<String>,
        cwd: String,
        env: BTreeMap<String, String>,
        stdin_data: Option<Vec<u8>>,
        timeout_ms: u64,
        raw_output: bool,
    },
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DaemonResponse {
    pub exit_code: i32,
    pub stdout: String,
    pub stderr: String,
    pub timed_out: bool,
    #[serde(default)]
    pub cancelled: bool,
    pub route: String,
    pub duration_ms: u64,
    pub bytes_saved: u64,
    #[serde(default)]
    pub build_id: String,
}

impl DaemonResponse {
    pub fn error_msg(route: &str, stderr: String) -> Self {
        Self {
            exit_code: 1,
            stderr,
            ..Self::ok_msg(route, String::new())
        }
    }

    pub fn ok_msg(route: &str, stdout: String) -> Self {
        Self {
            exit_code: 0,
            stdout,
            stderr: String::new(),
            timed_out: false,
            cancelled: false,
            route: route.to_string(),
            duration_ms: 0,
            bytes_saved: 0,
            build_id: BUILD_ID.to_string(),
        }
    }

    pub fn version_mismatch(server_build_id: &str) -> Self {
        Self {
            exit_code: 0,
            stdout: String::new(),
            stderr: String::new(),
            timed_out: false,
            cancelled: false,
            route: "version-mismatch".to_string(),
            duration_ms: 0,
            bytes_saved: 0,
            build_id: server_build_id.to_string(),
        }
    }
}

pub fn write_frame<W: Write, T: Serialize>(writer: &mut W, msg: &T) -> io::Result<()> {
    let payload =
        serde_json::to_vec(msg).map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))?;
    let len = u32::try_from(payload.len())
        .map_err(|_| io::Error::new(io::ErrorKind::InvalidData, "frame too large"))?;
    writer.write_all(&len.to_le_bytes())?;
    writer.write_all(&payload)?;
    writer.flush()
}

pub fn read_frame<R: Read, T: for<'de> Deserialize<'de>>(reader: &mut R) -> io::Result<T> {
    let mut len_buf = [0u8; 4];
    reader.read_exact(&mut len_buf)?;
    let len = u32::from_le_bytes(len_buf) as usize;
    if len > 64 * 1024 * 1024 {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!("frame length {len} exceeds 64 MiB limit"),
        ));
    }
    let mut buf = vec![0u8; len];
    reader.read_exact(&mut buf)?;
    serde_json::from_slice(&buf).map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pipe_name_isolates_current_user() {
        let p = pipe_name();
        assert!(p.starts_with(r"\\.\pipe\axishd-"));
        assert!(p.len() > r"\\.\pipe\axishd-".len());
    }

    #[test]
    fn envelope_defaults_caller_to_cli_when_omitted() {
        let legacy_json = r#"{"build_id":"test-build","request":{"kind":"ping"}}"#;
        let env: IpcEnvelope = serde_json::from_str(legacy_json).unwrap();
        assert_eq!(env.build_id, "test-build");
        assert_eq!(env.caller, CallerInterface::Cli);
    }

    #[test]
    fn envelope_round_trips_caller_interface() {
        for caller in [CallerInterface::Cli, CallerInterface::Mcp] {
            let env = IpcEnvelope {
                build_id: "b1".to_string(),
                caller,
                request: DaemonRequest::Ping,
            };
            let json = serde_json::to_string(&env).unwrap();
            let decoded: IpcEnvelope = serde_json::from_str(&json).unwrap();
            assert_eq!(decoded.caller, caller);
        }
    }

    #[test]
    fn config_and_diagnostics_requests_round_trip() {
        let reqs = [
            DaemonRequest::GetConfig,
            DaemonRequest::SetConfig {
                key: "max_lines".to_string(),
                value: serde_json::json!(250),
            },
            DaemonRequest::ResetConfig,
            DaemonRequest::Diagnostics,
        ];
        for req in reqs {
            let env = IpcEnvelope {
                build_id: "b1".to_string(),
                caller: CallerInterface::Mcp,
                request: req,
            };
            let json = serde_json::to_string(&env).unwrap();
            let decoded: IpcEnvelope = serde_json::from_str(&json).unwrap();
            assert_eq!(decoded.caller, CallerInterface::Mcp);
        }
    }
}
