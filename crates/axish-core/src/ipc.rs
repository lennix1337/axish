use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::io::{self, Read, Write};

use crate::config::{ConfigSnapshot, RuntimeConfig};

pub const BUILD_ID: &str = env!("AXISH_BUILD_ID");

/// Byte the daemon sends right before it executes a request. A client that never received it knows
/// that the request did not run, so only then may it send the request again.
pub const REQUEST_STARTED: u8 = 1;

fn sanitized_user() -> String {
    let user = std::env::var("USERNAME")
        .or_else(|_| std::env::var("USER"))
        .unwrap_or_else(|_| "default".to_string());
    user.chars()
        .map(|c| if c.is_ascii_alphanumeric() { c } else { '_' })
        .collect()
}

fn sanitize_pipe_component(s: &str) -> String {
    s.chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '-' {
                c
            } else {
                '_'
            }
        })
        .collect()
}

fn format_pipe_name(sid_and_il: Option<(&str, u32)>, user: &str, build_id: &str) -> String {
    let sanitized_user: String = user
        .chars()
        .map(|c| if c.is_ascii_alphanumeric() { c } else { '_' })
        .collect();
    let build = sanitize_pipe_component(build_id);
    if let Some((sid, il)) = sid_and_il {
        let sanitized_sid = sanitize_pipe_component(sid);
        format!(r"\\.\pipe\axishd-{sanitized_sid}-il{il:x}-{sanitized_user}-{build}")
    } else {
        format!(r"\\.\pipe\axishd-{sanitized_user}-{build}")
    }
}

#[cfg(windows)]
fn current_process_sid_and_il() -> Option<(String, u32)> {
    axish_win32::pipe::ProcessIdentity::current()
        .ok()
        .map(|identity| (identity.user_sid, identity.integrity_level))
}

#[cfg(not(windows))]
fn current_process_sid_and_il() -> Option<(String, u32)> {
    None
}

/// Pipe of the daemon for this user, integrity level and build. Each build has its own daemon, so an
/// upgrade never stops a daemon that still runs commands for the previous build.
pub fn pipe_name() -> String {
    let user = std::env::var("USERNAME")
        .or_else(|_| std::env::var("USER"))
        .unwrap_or_else(|_| "default".to_string());
    let sid_and_il = current_process_sid_and_il();
    format_pipe_name(
        sid_and_il.as_ref().map(|(sid, il)| (sid.as_str(), *il)),
        &user,
        BUILD_ID,
    )
}

/// User-scoped Named Pipe path hosted by a detached interactive job supervisor.
pub fn job_input_pipe_name(job_id: &str, started_ms: u64) -> String {
    let sanitized_id: String = job_id
        .chars()
        .map(|c| if c.is_ascii_alphanumeric() { c } else { '_' })
        .collect();
    format!(
        r"\\.\pipe\axish-job-{}-{sanitized_id}-{started_ms}",
        sanitized_user()
    )
}

/// Default ConPTY terminal dimensions when `tty=true` and `cols`/`rows` are omitted.
pub const DEFAULT_TTY_COLS: u16 = 120;
pub const DEFAULT_TTY_ROWS: u16 = 30;
/// Maximum Win32 `COORD` dimension (`i16::MAX`).
pub const MAX_TTY_DIM: u16 = i16::MAX as u16;

/// Frame sent from the daemon to an interactive job supervisor's Named Pipe.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct JobInputFrame {
    #[serde(default)]
    pub data: Vec<u8>,
    #[serde(default)]
    pub eof: bool,
    /// Optional ConPTY resize request `(cols, rows)`.
    #[serde(default)]
    pub resize: Option<(u16, u16)>,
}

/// Acknowledgement returned by the interactive job supervisor after handling a `JobInputFrame`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct JobInputAck {
    pub ok: bool,
    #[serde(default)]
    pub error: Option<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CallerInterface {
    #[default]
    Cli,
    Mcp,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TimeoutPolicy {
    #[default]
    Kill,
    Detach,
}

impl TimeoutPolicy {
    pub fn parse(raw: &str) -> Result<Self, String> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "kill" => Ok(Self::Kill),
            "detach" => Ok(Self::Detach),
            other => Err(format!(
                "[AXI: invalid_config] invalid on_timeout {other:?} (expected \"kill\" or \"detach\")"
            )),
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Kill => "kill",
            Self::Detach => "detach",
        }
    }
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
    Shutdown {
        #[serde(default)]
        force: bool,
    },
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
        /// Explicit per-call environment variable overrides (e.g. MCP `exec` `env`), merged after
        /// daemon environment policy filtering.
        #[serde(default)]
        env_overrides: BTreeMap<String, String>,
        timeout_ms: u64,
        raw_output: bool,
        /// Client-chosen key that a later `Cancel` uses to stop this command.
        #[serde(default)]
        request_key: Option<String>,
        /// Owner of a job started by a trailing `&` (see `JobStart::owner_pid`).
        #[serde(default)]
        owner_pid: Option<u32>,
        /// Optional per-call shell override (`auto`, `bash`, `pwsh`, `powershell`, `cmd`).
        #[serde(default)]
        shell: Option<String>,
        /// Optional initial foreground wait window in ms before handing off to a background job.
        #[serde(default)]
        yield_ms: Option<u64>,
        /// Timeout policy: `"kill"` (default when `yield_ms` is omitted) or `"detach"` (default when `yield_ms` is provided).
        #[serde(default)]
        on_timeout: Option<TimeoutPolicy>,
        /// When true and detach/yield handoff is active, attach a writable stdin pipe for `JobInput`.
        #[serde(default)]
        interactive: bool,
        /// When true, allocate a native Windows ConPTY pseudoconsole for the foreground command.
        #[serde(default)]
        tty: bool,
        /// Initial ConPTY width in columns (default 120 when `tty` is true).
        #[serde(default)]
        cols: Option<u16>,
        /// Initial ConPTY height in rows (default 30 when `tty` is true).
        #[serde(default)]
        rows: Option<u16>,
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
        /// Explicit per-call environment variable overrides (e.g. MCP `exec` `env`), merged after
        /// daemon environment policy filtering.
        #[serde(default)]
        env_overrides: BTreeMap<String, String>,
        #[serde(default)]
        wait_for: Option<String>,
        wait_ms: u64,
        /// The job ends when this process exits (an `axish --mcp` session); `None` keeps it.
        #[serde(default)]
        owner_pid: Option<u32>,
        /// When true, attach a writable stdin pipe and per-job Named Pipe for `JobInput`.
        #[serde(default)]
        interactive: bool,
        /// When true, allocate a native Windows ConPTY pseudoconsole for the background job.
        #[serde(default)]
        tty: bool,
        /// Initial ConPTY width in columns (default 120 when `tty` is true).
        #[serde(default)]
        cols: Option<u16>,
        /// Initial ConPTY height in rows (default 30 when `tty` is true).
        #[serde(default)]
        rows: Option<u16>,
        /// Optional per-call shell override (`auto`, `bash`, `pwsh`, `powershell`, `cmd`).
        #[serde(default)]
        shell: Option<String>,
    },
    JobOutput {
        id: String,
        #[serde(default)]
        since_line: Option<usize>,
        #[serde(default)]
        tail: Option<usize>,
        #[serde(default)]
        wait_for: Option<String>,
        #[serde(default)]
        wait_ms: Option<u64>,
        #[serde(default)]
        pattern: Option<String>,
        #[serde(default)]
        ignore_case: bool,
        #[serde(default)]
        request_key: Option<String>,
    },
    /// Writes input bytes (and optionally EOF) to an interactive job and waits for new output.
    JobInput {
        id: String,
        #[serde(default)]
        input: Option<String>,
        #[serde(default)]
        eof: bool,
        #[serde(default)]
        wait_for: Option<String>,
        #[serde(default)]
        wait_ms: Option<u64>,
    },
    /// Resizes the ConPTY pseudoconsole of a running `tty=true` background job.
    JobResize {
        id: String,
        cols: u16,
        rows: u16,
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

/// Summary metadata for a single background job entry (used in `list` and `kill all`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct JobEntry {
    pub job_id: String,
    pub status: String,
    pub pid: u32,
    pub command: String,
    pub cwd: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub exit_code: Option<i32>,
    pub line_count: usize,
    pub duration_ms: u64,
    pub interactive: bool,
    pub tty: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cols: Option<u16>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub rows: Option<u16>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
}

/// Typed metadata attached to daemon responses for background job operations (`list`, `start`,
/// `promote`, `output`, `input`, `resize`, `kill`).
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct JobMetadata {
    pub action: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub job_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub status: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pid: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub exit_code: Option<i32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub command: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cwd: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub duration_ms: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub interactive: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tty: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cols: Option<u16>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub rows: Option<u16>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub total_lines: Option<usize>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub shown_start_line: Option<usize>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub shown_end_line: Option<usize>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub truncated: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub next_since_line: Option<usize>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub match_count: Option<usize>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub shown_matches: Option<usize>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cancelled: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub wait_for_matched: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub promoted: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub yielded_after_ms: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub timeout_ceiling_ms: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub bytes_written: Option<usize>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub eof: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub jobs: Option<Vec<JobEntry>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub killed_job_ids: Option<Vec<String>>,
}

/// Optional tool-specific typed payload carried on `DaemonResponse`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum DaemonPayload {
    Job(Box<JobMetadata>),
    ConfigSnapshot(Box<ConfigSnapshot>),
    ConfigUpdated {
        key: String,
        config: Box<RuntimeConfig>,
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
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub truncated: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub run_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub payload: Option<DaemonPayload>,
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
            truncated: None,
            run_id: None,
            payload: None,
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
            truncated: None,
            run_id: None,
            payload: None,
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
        #[cfg(windows)]
        {
            assert!(
                p.contains("S-1-"),
                "expected Windows pipe name to include user SID, got {p}"
            );
            assert!(
                p.contains("-il"),
                "expected Windows pipe name to include integrity level, got {p}"
            );
        }
    }

    #[test]
    fn format_pipe_name_scopes_by_sid_integrity_level_and_build() {
        let name = |sid, il, build| format_pipe_name(Some((sid, il)), "alice", build);
        let med = name("S-1-5-21-100-200-300-1001", 0x2000, "0.3.0-6a");
        let high = name("S-1-5-21-100-200-300-1001", 0x3000, "0.3.0-6a");
        let other = name("S-1-5-21-100-200-300-1002", 0x2000, "0.3.0-6a");
        let upgraded = name("S-1-5-21-100-200-300-1001", 0x2000, "0.3.1-6b");

        assert_eq!(
            med,
            r"\\.\pipe\axishd-S-1-5-21-100-200-300-1001-il2000-alice-0_3_0-6a"
        );
        assert_eq!(
            high,
            r"\\.\pipe\axishd-S-1-5-21-100-200-300-1001-il3000-alice-0_3_0-6a"
        );
        assert_ne!(med, high);
        assert_ne!(med, other);
        assert_ne!(med, upgraded);
    }

    #[test]
    fn envelope_defaults_caller_to_cli_when_omitted() {
        let legacy_json = r#"{"build_id":"test-build","request":{"kind":"ping"}}"#;
        let env: IpcEnvelope = serde_json::from_str(legacy_json).unwrap();
        assert_eq!(env.build_id, "test-build");
        assert_eq!(env.caller, CallerInterface::Cli);
    }

    #[test]
    fn job_input_pipe_name_isolates_current_user_and_sanitizes_id() {
        let p = job_input_pipe_name("j1", 12345);
        assert!(p.starts_with(r"\\.\pipe\axish-job-"));
        assert!(p.ends_with("-j1-12345"), "{p}");
        assert!(p.contains(&sanitized_user()), "{p}");

        let weird = job_input_pipe_name("j1/../../x", 99);
        assert!(!weird.contains(".."), "{weird}");
        assert!(weird.ends_with("-j1_______x-99"), "{weird}");
    }

    #[test]
    fn job_start_defaults_interactive_to_false_and_job_input_round_trips() {
        let legacy =
            r#"{"kind":"job_start","command":"echo hi","cwd":".","env":{},"wait_ms":1000}"#;
        let req: DaemonRequest = serde_json::from_str(legacy).unwrap();
        match req {
            DaemonRequest::JobStart { interactive, .. } => assert!(!interactive),
            other => panic!("unexpected: {other:?}"),
        }

        let input_req = DaemonRequest::JobInput {
            id: "j1".into(),
            input: Some("1 + 1\n".into()),
            eof: true,
            wait_for: Some("2".into()),
            wait_ms: Some(1500),
        };
        let json = serde_json::to_string(&input_req).unwrap();
        let decoded: DaemonRequest = serde_json::from_str(&json).unwrap();
        match decoded {
            DaemonRequest::JobInput {
                id,
                input,
                eof,
                wait_for,
                wait_ms,
            } => {
                assert_eq!(id, "j1");
                assert_eq!(input.as_deref(), Some("1 + 1\n"));
                assert!(eof);
                assert_eq!(wait_for.as_deref(), Some("2"));
                assert_eq!(wait_ms, Some(1500));
            }
            other => panic!("unexpected: {other:?}"),
        }

        let frame = JobInputFrame {
            data: b"hello\n".to_vec(),
            eof: false,
            resize: None,
        };
        let mut wire = Vec::new();
        write_frame(&mut wire, &frame).unwrap();
        let decoded_frame: JobInputFrame = read_frame(&mut wire.as_slice()).unwrap();
        assert_eq!(decoded_frame, frame);

        let resize_frame = JobInputFrame {
            data: Vec::new(),
            eof: false,
            resize: Some((120, 40)),
        };
        let mut resize_wire = Vec::new();
        write_frame(&mut resize_wire, &resize_frame).unwrap();
        let decoded_resize: JobInputFrame = read_frame(&mut resize_wire.as_slice()).unwrap();
        assert_eq!(decoded_resize, resize_frame);

        let legacy_frame: JobInputFrame =
            serde_json::from_str(r#"{"data":[3],"eof":false}"#).unwrap();
        assert_eq!(legacy_frame.data, vec![0x03]);
        assert!(!legacy_frame.eof);
        assert_eq!(legacy_frame.resize, None);

        let ack = JobInputAck {
            ok: false,
            error: Some("stdin closed".into()),
        };
        let mut ack_wire = Vec::new();
        write_frame(&mut ack_wire, &ack).unwrap();
        let decoded_ack: JobInputAck = read_frame(&mut ack_wire.as_slice()).unwrap();
        assert_eq!(decoded_ack, ack);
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

    #[test]
    fn exec_shell_and_job_start_default_shell_to_none_and_round_trip() {
        let legacy_exec = r#"{"kind":"exec_shell","command":"echo hi","cwd":".","env":{},"timeout_ms":1000,"raw_output":false}"#;
        let req: DaemonRequest = serde_json::from_str(legacy_exec).unwrap();
        match req {
            DaemonRequest::ExecShell {
                env_overrides,
                shell,
                yield_ms,
                on_timeout,
                interactive,
                tty,
                cols,
                rows,
                ..
            } => {
                assert!(env_overrides.is_empty());
                assert_eq!(shell, None);
                assert_eq!(yield_ms, None);
                assert_eq!(on_timeout, None);
                assert!(!interactive);
                assert!(!tty);
                assert_eq!(cols, None);
                assert_eq!(rows, None);
            }
            other => panic!("unexpected: {other:?}"),
        }

        let legacy_job =
            r#"{"kind":"job_start","command":"echo hi","cwd":".","env":{},"wait_ms":1000}"#;
        let req: DaemonRequest = serde_json::from_str(legacy_job).unwrap();
        match req {
            DaemonRequest::JobStart {
                env_overrides,
                shell,
                tty,
                cols,
                rows,
                ..
            } => {
                assert!(env_overrides.is_empty());
                assert_eq!(shell, None);
                assert!(!tty);
                assert_eq!(cols, None);
                assert_eq!(rows, None);
            }
            other => panic!("unexpected: {other:?}"),
        }

        let tty_job = DaemonRequest::JobStart {
            command: "python".into(),
            cwd: ".".into(),
            env: BTreeMap::new(),
            env_overrides: BTreeMap::from([("FOO".to_string(), "bar".to_string())]),
            wait_for: None,
            wait_ms: 1000,
            owner_pid: None,
            interactive: true,
            tty: true,
            cols: Some(100),
            rows: Some(40),
            shell: None,
        };
        let decoded_tty: DaemonRequest =
            serde_json::from_str(&serde_json::to_string(&tty_job).unwrap()).unwrap();
        match decoded_tty {
            DaemonRequest::JobStart {
                env_overrides,
                interactive,
                tty,
                cols,
                rows,
                ..
            } => {
                assert_eq!(env_overrides.get("FOO").map(String::as_str), Some("bar"));
                assert!(interactive);
                assert!(tty);
                assert_eq!(cols, Some(100));
                assert_eq!(rows, Some(40));
            }
            other => panic!("unexpected: {other:?}"),
        }

        let resize_req = DaemonRequest::JobResize {
            id: "j1".into(),
            cols: 132,
            rows: 45,
        };
        let decoded_resize: DaemonRequest =
            serde_json::from_str(&serde_json::to_string(&resize_req).unwrap()).unwrap();
        match decoded_resize {
            DaemonRequest::JobResize { id, cols, rows } => {
                assert_eq!(id, "j1");
                assert_eq!(cols, 132);
                assert_eq!(rows, 45);
            }
            other => panic!("unexpected: {other:?}"),
        }

        let explicit = DaemonRequest::ExecShell {
            command: "set X=1 && echo %X%".into(),
            cwd: ".".into(),
            env: BTreeMap::new(),
            env_overrides: BTreeMap::from([("NODE_ENV".to_string(), "test".to_string())]),
            timeout_ms: 5000,
            raw_output: false,
            request_key: None,
            owner_pid: None,
            shell: Some("cmd".into()),
            yield_ms: Some(500),
            on_timeout: Some(TimeoutPolicy::Detach),
            interactive: true,
            tty: true,
            cols: Some(100),
            rows: Some(32),
        };
        let encoded = serde_json::to_string(&explicit).unwrap();
        let decoded: DaemonRequest = serde_json::from_str(&encoded).unwrap();
        match decoded {
            DaemonRequest::ExecShell {
                env_overrides,
                shell,
                yield_ms,
                on_timeout,
                interactive,
                tty,
                cols,
                rows,
                ..
            } => {
                assert_eq!(
                    env_overrides.get("NODE_ENV").map(String::as_str),
                    Some("test")
                );
                assert_eq!(shell.as_deref(), Some("cmd"));
                assert_eq!(yield_ms, Some(500));
                assert_eq!(on_timeout, Some(TimeoutPolicy::Detach));
                assert!(interactive);
                assert!(tty);
                assert_eq!(cols, Some(100));
                assert_eq!(rows, Some(32));
            }
            other => panic!("unexpected: {other:?}"),
        }

        assert_eq!(TimeoutPolicy::parse("kill"), Ok(TimeoutPolicy::Kill));
        assert_eq!(TimeoutPolicy::parse("DETACH"), Ok(TimeoutPolicy::Detach));
        assert!(TimeoutPolicy::parse("ignore").is_err());
    }

    #[test]
    fn job_output_defaults_new_fields_and_round_trips() {
        let legacy = r#"{"kind":"job_output","id":"j1","since_line":5}"#;
        let req: DaemonRequest = serde_json::from_str(legacy).unwrap();
        match req {
            DaemonRequest::JobOutput {
                id,
                since_line,
                tail,
                wait_for,
                wait_ms,
                pattern,
                ignore_case,
                request_key,
            } => {
                assert_eq!(id, "j1");
                assert_eq!(since_line, Some(5));
                assert_eq!(tail, None);
                assert_eq!(wait_for, None);
                assert_eq!(wait_ms, None);
                assert_eq!(pattern, None);
                assert!(!ignore_case);
                assert_eq!(request_key, None);
            }
            other => panic!("unexpected: {other:?}"),
        }

        let full = DaemonRequest::JobOutput {
            id: "j2".into(),
            since_line: Some(10),
            tail: None,
            wait_for: Some("listening on".into()),
            wait_ms: Some(5000),
            pattern: Some("ERROR|FAIL".into()),
            ignore_case: true,
            request_key: Some("mcp-1-2".into()),
        };
        let encoded = serde_json::to_string(&full).unwrap();
        let decoded: DaemonRequest = serde_json::from_str(&encoded).unwrap();
        match decoded {
            DaemonRequest::JobOutput {
                id,
                since_line,
                tail,
                wait_for,
                wait_ms,
                pattern,
                ignore_case,
                request_key,
            } => {
                assert_eq!(id, "j2");
                assert_eq!(since_line, Some(10));
                assert_eq!(tail, None);
                assert_eq!(wait_for.as_deref(), Some("listening on"));
                assert_eq!(wait_ms, Some(5000));
                assert_eq!(pattern.as_deref(), Some("ERROR|FAIL"));
                assert!(ignore_case);
                assert_eq!(request_key.as_deref(), Some("mcp-1-2"));
            }
            other => panic!("unexpected: {other:?}"),
        }
    }

    #[test]
    fn shutdown_request_defaults_force_to_false_and_round_trips() {
        let legacy = r#"{"kind":"shutdown"}"#;
        let req: DaemonRequest = serde_json::from_str(legacy).unwrap();
        assert!(matches!(req, DaemonRequest::Shutdown { force: false }));

        for force in [false, true] {
            let encoded = serde_json::to_string(&DaemonRequest::Shutdown { force }).unwrap();
            let decoded: DaemonRequest = serde_json::from_str(&encoded).unwrap();
            assert!(matches!(decoded, DaemonRequest::Shutdown { force: f } if f == force));
        }
    }

    #[test]
    fn daemon_response_defaults_optional_metadata_and_round_trips_payload() {
        let legacy = r#"{"exit_code":0,"stdout":"ok\n","stderr":"","timed_out":false,"route":"builtin","duration_ms":4,"bytes_saved":0}"#;
        let decoded: DaemonResponse = serde_json::from_str(legacy).unwrap();
        assert_eq!(decoded.exit_code, 0);
        assert_eq!(decoded.truncated, None);
        assert_eq!(decoded.run_id, None);
        assert_eq!(decoded.payload, None);

        let plain = DaemonResponse::ok_msg("ping", "pong".into());
        let plain_json = serde_json::to_string(&plain).unwrap();
        assert!(!plain_json.contains("\"truncated\""), "{plain_json}");
        assert!(!plain_json.contains("\"run_id\""), "{plain_json}");
        assert!(!plain_json.contains("\"payload\""), "{plain_json}");

        let mut rich = DaemonResponse::ok_msg("job", "[AXI: job j1]\n".into());
        rich.truncated = Some(true);
        rich.run_id = Some("run-42".into());
        rich.payload = Some(DaemonPayload::Job(Box::new(JobMetadata {
            action: "start".into(),
            job_id: Some("j1".into()),
            status: Some("running".into()),
            pid: Some(1234),
            total_lines: Some(5),
            truncated: Some(false),
            ..JobMetadata::default()
        })));
        let encoded = serde_json::to_string(&rich).unwrap();
        let round: DaemonResponse = serde_json::from_str(&encoded).unwrap();
        assert_eq!(round.truncated, Some(true));
        assert_eq!(round.run_id.as_deref(), Some("run-42"));
        assert_eq!(round.payload, rich.payload);
    }
}
