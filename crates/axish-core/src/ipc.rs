use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::io::{self, Read, Write};

pub const BUILD_ID: &str = env!("AXISH_BUILD_ID");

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

fn format_pipe_name(sid_and_il: Option<(&str, u32)>, user: &str) -> String {
    let sanitized_user: String = user
        .chars()
        .map(|c| if c.is_ascii_alphanumeric() { c } else { '_' })
        .collect();
    if let Some((sid, il)) = sid_and_il {
        let sanitized_sid = sanitize_pipe_component(sid);
        format!(r"\\.\pipe\axishd-{sanitized_sid}-il{il:x}-{sanitized_user}")
    } else {
        format!(r"\\.\pipe\axishd-{sanitized_user}")
    }
}

#[cfg(windows)]
fn current_process_sid_and_il() -> Option<(String, u32)> {
    use std::ffi::c_void;
    use std::ptr;
    use windows_sys::Win32::Foundation::{
        CloseHandle, LocalFree, ERROR_INSUFFICIENT_BUFFER, HANDLE,
    };
    use windows_sys::Win32::Security::Authorization::ConvertSidToStringSidW;
    use windows_sys::Win32::Security::{
        GetSidSubAuthority, GetSidSubAuthorityCount, GetTokenInformation, TokenIntegrityLevel,
        TokenUser, PSID, TOKEN_MANDATORY_LABEL, TOKEN_QUERY, TOKEN_USER,
    };
    use windows_sys::Win32::System::Threading::{GetCurrentProcess, OpenProcessToken};

    struct HandleGuard(HANDLE);
    impl Drop for HandleGuard {
        fn drop(&mut self) {
            if !self.0.is_null() {
                unsafe {
                    CloseHandle(self.0);
                }
            }
        }
    }

    struct LocalGuard(*mut c_void);
    impl Drop for LocalGuard {
        fn drop(&mut self) {
            if !self.0.is_null() {
                unsafe {
                    LocalFree(self.0);
                }
            }
        }
    }

    unsafe fn query_token_buf(token: HANDLE, class: i32) -> Option<Vec<u64>> {
        let mut needed: u32 = 0;
        let ok = GetTokenInformation(token, class, ptr::null_mut(), 0, &mut needed);
        if ok != 0 {
            return None;
        }
        let err = io::Error::last_os_error();
        if err.raw_os_error() != Some(ERROR_INSUFFICIENT_BUFFER as i32) || needed == 0 {
            return None;
        }
        let words = (needed as usize).div_ceil(std::mem::size_of::<u64>());
        let mut buf = vec![0u64; words];
        let mut ret_len: u32 = 0;
        let ok = GetTokenInformation(
            token,
            class,
            buf.as_mut_ptr().cast::<c_void>(),
            (words * std::mem::size_of::<u64>()) as u32,
            &mut ret_len,
        );
        if ok == 0 {
            return None;
        }
        Some(buf)
    }

    unsafe fn sid_to_string(sid: PSID) -> Option<String> {
        if sid.is_null() {
            return None;
        }
        let mut raw_ptr: *mut u16 = ptr::null_mut();
        if ConvertSidToStringSidW(sid, &mut raw_ptr) == 0 || raw_ptr.is_null() {
            return None;
        }
        let _guard = LocalGuard(raw_ptr.cast::<c_void>());
        let mut len = 0usize;
        while *raw_ptr.add(len) != 0 {
            len += 1;
        }
        Some(String::from_utf16_lossy(std::slice::from_raw_parts(
            raw_ptr, len,
        )))
    }

    unsafe {
        let mut token: HANDLE = ptr::null_mut();
        if OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &mut token) == 0 || token.is_null() {
            return None;
        }
        let _token_guard = HandleGuard(token);

        let user_buf = query_token_buf(token, TokenUser)?;
        let token_user = &*(user_buf.as_ptr().cast::<TOKEN_USER>());
        let sid_str = sid_to_string(token_user.User.Sid)?;

        let il_buf = query_token_buf(token, TokenIntegrityLevel)?;
        let mandatory_label = &*(il_buf.as_ptr().cast::<TOKEN_MANDATORY_LABEL>());
        let il_sid = mandatory_label.Label.Sid;
        if il_sid.is_null() {
            return None;
        }
        let sub_count = *GetSidSubAuthorityCount(il_sid);
        if sub_count == 0 {
            return None;
        }
        let il_rid = *GetSidSubAuthority(il_sid, u32::from(sub_count - 1));

        Some((sid_str, il_rid))
    }
}

#[cfg(not(windows))]
fn current_process_sid_and_il() -> Option<(String, u32)> {
    None
}

pub fn pipe_name() -> String {
    let user = std::env::var("USERNAME")
        .or_else(|_| std::env::var("USER"))
        .unwrap_or_else(|_| "default".to_string());
    let sid_and_il = current_process_sid_and_il();
    format_pipe_name(
        sid_and_il.as_ref().map(|(sid, il)| (sid.as_str(), *il)),
        &user,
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

/// Frame sent from the daemon to an interactive job supervisor's Named Pipe.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct JobInputFrame {
    #[serde(default)]
    pub data: Vec<u8>,
    #[serde(default)]
    pub eof: bool,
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

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct IpcEnvelope {
    #[serde(default)]
    pub build_id: String,
    #[serde(default)]
    pub caller: CallerInterface,
    pub request: DaemonRequest,
}

fn default_expected_replacements() -> usize {
    1
}

fn default_list_depth() -> usize {
    1
}

fn default_true() -> bool {
    true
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
        /// When true, attach a writable stdin pipe and per-job Named Pipe for `JobInput`.
        #[serde(default)]
        interactive: bool,
    },
    JobOutput {
        id: String,
        #[serde(default)]
        since_line: Option<usize>,
        #[serde(default)]
        tail: Option<usize>,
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
    ReadFile {
        path: String,
        cwd: String,
        #[serde(default)]
        offset: Option<usize>,
        #[serde(default)]
        limit: Option<usize>,
        #[serde(default)]
        head: Option<usize>,
        #[serde(default)]
        tail: Option<usize>,
    },
    WriteFile {
        path: String,
        cwd: String,
        content: String,
        #[serde(default)]
        append: bool,
        #[serde(default)]
        create_dirs: bool,
    },
    EditFile {
        path: String,
        cwd: String,
        old_text: String,
        new_text: String,
        #[serde(default = "default_expected_replacements")]
        expected_replacements: usize,
        #[serde(default)]
        dry_run: bool,
    },
    ListDirectory {
        path: String,
        cwd: String,
        #[serde(default = "default_list_depth")]
        depth: usize,
        #[serde(default = "default_true")]
        respect_gitignore: bool,
        #[serde(default)]
        include_hidden: bool,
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
    fn format_pipe_name_scopes_by_sid_and_integrity_level() {
        let med = format_pipe_name(Some(("S-1-5-21-100-200-300-1001", 0x2000)), "alice");
        let high = format_pipe_name(Some(("S-1-5-21-100-200-300-1001", 0x3000)), "alice");
        let other = format_pipe_name(Some(("S-1-5-21-100-200-300-1002", 0x2000)), "alice");

        assert_eq!(
            med,
            r"\\.\pipe\axishd-S-1-5-21-100-200-300-1001-il2000-alice"
        );
        assert_eq!(
            high,
            r"\\.\pipe\axishd-S-1-5-21-100-200-300-1001-il3000-alice"
        );
        assert_ne!(med, high);
        assert_ne!(med, other);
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
        };
        let mut wire = Vec::new();
        write_frame(&mut wire, &frame).unwrap();
        let decoded_frame: JobInputFrame = read_frame(&mut wire.as_slice()).unwrap();
        assert_eq!(decoded_frame, frame);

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
    fn file_tool_requests_round_trip_and_apply_defaults() {
        let reqs = [
            DaemonRequest::ReadFile {
                path: "src/lib.rs".into(),
                cwd: ".".into(),
                offset: Some(10),
                limit: Some(50),
                head: None,
                tail: None,
            },
            DaemonRequest::WriteFile {
                path: "out/hello.txt".into(),
                cwd: ".".into(),
                content: "hello\n".into(),
                append: true,
                create_dirs: true,
            },
            DaemonRequest::EditFile {
                path: "src/lib.rs".into(),
                cwd: ".".into(),
                old_text: "foo".into(),
                new_text: "bar".into(),
                expected_replacements: 2,
                dry_run: true,
            },
            DaemonRequest::ListDirectory {
                path: ".".into(),
                cwd: ".".into(),
                depth: 3,
                respect_gitignore: false,
                include_hidden: true,
            },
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

        // Verify serde defaults when optional fields are omitted
        let edit_default: DaemonRequest = serde_json::from_str(
            r#"{"kind":"edit_file","path":"a.rs","cwd":".","old_text":"a","new_text":"b"}"#,
        )
        .unwrap();
        match edit_default {
            DaemonRequest::EditFile {
                expected_replacements,
                dry_run,
                ..
            } => {
                assert_eq!(expected_replacements, 1);
                assert!(!dry_run);
            }
            other => panic!("unexpected: {other:?}"),
        }

        let list_default: DaemonRequest =
            serde_json::from_str(r#"{"kind":"list_directory","path":".","cwd":"."}"#).unwrap();
        match list_default {
            DaemonRequest::ListDirectory {
                depth,
                respect_gitignore,
                include_hidden,
                ..
            } => {
                assert_eq!(depth, 1);
                assert!(respect_gitignore);
                assert!(!include_hidden);
            }
            other => panic!("unexpected: {other:?}"),
        }
    }
}
