use std::collections::{HashMap, HashSet};
use std::ffi::{c_void, OsStr};
use std::fs::File;
use std::io;
use std::os::windows::ffi::OsStrExt;
use std::os::windows::io::{AsRawHandle, FromRawHandle};
use std::ptr;

use windows_sys::Win32::Foundation::{
    CloseHandle, LocalFree, ERROR_FILE_NOT_FOUND, ERROR_INSUFFICIENT_BUFFER, ERROR_PIPE_BUSY,
    ERROR_PIPE_CONNECTED, GENERIC_READ, GENERIC_WRITE, HANDLE, INVALID_HANDLE_VALUE,
};
use windows_sys::Win32::Security::Authorization::{
    ConvertSidToStringSidW, ConvertStringSecurityDescriptorToSecurityDescriptorW, SDDL_REVISION_1,
};
use windows_sys::Win32::Security::{
    EqualSid, GetLengthSid, GetSidSubAuthority, GetSidSubAuthorityCount, GetTokenInformation,
    TokenIntegrityLevel, TokenUser, PSECURITY_DESCRIPTOR, PSID, SECURITY_ATTRIBUTES,
    TOKEN_MANDATORY_LABEL, TOKEN_QUERY, TOKEN_USER,
};
use windows_sys::Win32::Storage::FileSystem::{
    CreateFileW, FILE_FLAG_FIRST_PIPE_INSTANCE, OPEN_EXISTING, PIPE_ACCESS_DUPLEX,
    SECURITY_ANONYMOUS, SECURITY_SQOS_PRESENT,
};
use windows_sys::Win32::System::Diagnostics::ToolHelp::{
    CreateToolhelp32Snapshot, Process32FirstW, Process32NextW, PROCESSENTRY32W, TH32CS_SNAPPROCESS,
};
use windows_sys::Win32::System::Pipes::{
    ConnectNamedPipe, CreateNamedPipeW, GetNamedPipeClientProcessId, GetNamedPipeServerProcessId,
    WaitNamedPipeW, PIPE_READMODE_BYTE, PIPE_REJECT_REMOTE_CLIENTS, PIPE_TYPE_BYTE,
    PIPE_UNLIMITED_INSTANCES, PIPE_WAIT,
};
use windows_sys::Win32::System::Threading::{
    GetCurrentProcess, OpenProcess, OpenProcessToken, PROCESS_QUERY_LIMITED_INFORMATION,
};

/// Client-side `CreateFileW` flags preventing the named pipe server from impersonating the client.
const CLIENT_PIPE_OPEN_FLAGS: u32 = SECURITY_SQOS_PRESENT | SECURITY_ANONYMOUS;

fn to_wide_null(s: &str) -> Vec<u16> {
    OsStr::new(s)
        .encode_wide()
        .chain(std::iter::once(0))
        .collect()
}

struct OwnedHandle(HANDLE);

impl Drop for OwnedHandle {
    fn drop(&mut self) {
        if !self.0.is_null() && self.0 != INVALID_HANDLE_VALUE {
            unsafe {
                CloseHandle(self.0);
            }
        }
    }
}

struct LocalAllocGuard(*mut c_void);

impl Drop for LocalAllocGuard {
    fn drop(&mut self) {
        if !self.0.is_null() {
            unsafe {
                LocalFree(self.0);
            }
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProcessIdentity {
    pub user_sid: String,
    user_sid_words: Vec<u32>,
    pub integrity_level: u32,
    pub integrity_sid: String,
}

impl ProcessIdentity {
    pub fn current() -> io::Result<Self> {
        unsafe { Self::from_process_handle(GetCurrentProcess()) }
    }

    pub fn for_pid(pid: u32) -> io::Result<Self> {
        unsafe {
            let proc_handle = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid);
            if proc_handle.is_null() {
                return Err(io::Error::last_os_error());
            }
            let _guard = OwnedHandle(proc_handle);
            Self::from_process_handle(proc_handle)
        }
    }

    unsafe fn from_process_handle(process: HANDLE) -> io::Result<Self> {
        let mut token: HANDLE = ptr::null_mut();
        if OpenProcessToken(process, TOKEN_QUERY, &mut token) == 0 || token.is_null() {
            return Err(io::Error::last_os_error());
        }
        let _token_guard = OwnedHandle(token);

        let user_buf = query_token_info(token, TokenUser)?;
        let token_user = &*(user_buf.as_ptr().cast::<TOKEN_USER>());
        let raw_user_sid = token_user.User.Sid;
        if raw_user_sid.is_null() {
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                "process token returned null user SID",
            ));
        }
        let user_sid = sid_to_string(raw_user_sid)?;
        let sid_len = GetLengthSid(raw_user_sid) as usize;
        let word_len = sid_len.div_ceil(std::mem::size_of::<u32>());
        let mut user_sid_words = vec![0u32; word_len];
        ptr::copy_nonoverlapping(
            raw_user_sid.cast::<u8>(),
            user_sid_words.as_mut_ptr().cast::<u8>(),
            sid_len,
        );

        let il_buf = query_token_info(token, TokenIntegrityLevel)?;
        let mandatory_label = &*(il_buf.as_ptr().cast::<TOKEN_MANDATORY_LABEL>());
        let raw_il_sid = mandatory_label.Label.Sid;
        if raw_il_sid.is_null() {
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                "process token returned null integrity level SID",
            ));
        }
        let sub_count = *GetSidSubAuthorityCount(raw_il_sid);
        if sub_count == 0 {
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                "process token integrity SID has no sub-authorities",
            ));
        }
        let integrity_level = *GetSidSubAuthority(raw_il_sid, u32::from(sub_count - 1));
        let integrity_sid = sid_to_string(raw_il_sid)?;

        Ok(Self {
            user_sid,
            user_sid_words,
            integrity_level,
            integrity_sid,
        })
    }

    fn same_user(&self, other: &Self) -> bool {
        if !self.user_sid_words.is_empty() && !other.user_sid_words.is_empty() {
            unsafe {
                EqualSid(
                    self.user_sid_words.as_ptr() as PSID,
                    other.user_sid_words.as_ptr() as PSID,
                ) != 0
            }
        } else {
            self.user_sid.eq_ignore_ascii_case(&other.user_sid)
        }
    }
}

unsafe fn query_token_info(token: HANDLE, class: i32) -> io::Result<Vec<u64>> {
    let mut needed: u32 = 0;
    let ok = GetTokenInformation(token, class, ptr::null_mut(), 0, &mut needed);
    if ok != 0 {
        return Err(io::Error::other(
            "GetTokenInformation unexpectedly succeeded with zero buffer",
        ));
    }
    let err = io::Error::last_os_error();
    if err.raw_os_error() != Some(ERROR_INSUFFICIENT_BUFFER as i32) || needed == 0 {
        return Err(err);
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
        return Err(io::Error::last_os_error());
    }
    Ok(buf)
}

unsafe fn sid_to_string(sid: PSID) -> io::Result<String> {
    let mut raw_ptr: *mut u16 = ptr::null_mut();
    if ConvertSidToStringSidW(sid, &mut raw_ptr) == 0 || raw_ptr.is_null() {
        return Err(io::Error::last_os_error());
    }
    let _guard = LocalAllocGuard(raw_ptr.cast::<c_void>());
    let mut len = 0usize;
    while *raw_ptr.add(len) != 0 {
        len += 1;
    }
    Ok(String::from_utf16_lossy(std::slice::from_raw_parts(
        raw_ptr, len,
    )))
}

fn build_pipe_sddl(user_sid: &str, integrity_sid: &str) -> String {
    if user_sid.eq_ignore_ascii_case("S-1-5-18") {
        format!("D:P(A;;GA;;;SY)S:(ML;;NWNR;;;{integrity_sid})")
    } else {
        format!("D:P(A;;GA;;;SY)(A;;GA;;;{user_sid})S:(ML;;NWNR;;;{integrity_sid})")
    }
}

fn is_server_identity_allowed(client: &ProcessIdentity, server: &ProcessIdentity) -> bool {
    client.same_user(server) && server.integrity_level >= client.integrity_level
}

fn is_client_identity_allowed(server: &ProcessIdentity, client: &ProcessIdentity) -> bool {
    server.same_user(client) && client.integrity_level == server.integrity_level
}

/// Verifies that the connected named pipe client process belongs to the same user SID
/// and exact integrity level as the current daemon process, returning the client PID.
pub fn verify_pipe_client_identity(pipe: &File) -> io::Result<u32> {
    let mut client_pid: u32 = 0;
    unsafe {
        if GetNamedPipeClientProcessId(pipe.as_raw_handle() as HANDLE, &mut client_pid) == 0 {
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                format!(
                    "failed to query named pipe client PID: {}",
                    io::Error::last_os_error()
                ),
            ));
        }
    }
    if client_pid == std::process::id() {
        return Ok(client_pid);
    }

    let server_id = ProcessIdentity::current().map_err(|e| {
        io::Error::new(
            io::ErrorKind::PermissionDenied,
            format!("failed to query daemon process identity: {e}"),
        )
    })?;
    let client_id = ProcessIdentity::for_pid(client_pid).map_err(|e| {
        io::Error::new(
            io::ErrorKind::PermissionDenied,
            format!("failed to query client PID {client_pid} identity: {e}"),
        )
    })?;

    if !is_client_identity_allowed(&server_id, &client_id) {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            format!(
                "rejected pipe client PID {client_pid} (sid={}, il=0x{:x}); expected sid={}, il=0x{:x}",
                client_id.user_sid,
                client_id.integrity_level,
                server_id.user_sid,
                server_id.integrity_level
            ),
        ));
    }
    Ok(client_pid)
}

/// Returns whether `pid` equals or descends from any PID in `ancestors` by walking the current
/// Windows process table snapshot.
pub fn is_pid_descendant_of_any(pid: u32, ancestors: &[u32]) -> io::Result<bool> {
    if ancestors.is_empty() {
        return Ok(false);
    }
    if ancestors.contains(&pid) {
        return Ok(true);
    }

    let mut parent_by_pid: HashMap<u32, u32> = HashMap::new();
    unsafe {
        let snapshot = CreateToolhelp32Snapshot(TH32CS_SNAPPROCESS, 0);
        if snapshot == INVALID_HANDLE_VALUE {
            return Err(io::Error::last_os_error());
        }
        let _guard = OwnedHandle(snapshot);

        let mut entry: PROCESSENTRY32W = std::mem::zeroed();
        entry.dwSize = std::mem::size_of::<PROCESSENTRY32W>() as u32;
        if Process32FirstW(snapshot, &mut entry) == 0 {
            return Err(io::Error::last_os_error());
        }
        loop {
            parent_by_pid.insert(entry.th32ProcessID, entry.th32ParentProcessID);
            if Process32NextW(snapshot, &mut entry) == 0 {
                break;
            }
        }
    }

    let mut cur = pid;
    let mut visited = HashSet::new();
    visited.insert(cur);
    for _ in 0..64 {
        let Some(&ppid) = parent_by_pid.get(&cur) else {
            break;
        };
        if ppid == 0 || !visited.insert(ppid) {
            break;
        }
        if ancestors.contains(&ppid) {
            return Ok(true);
        }
        cur = ppid;
    }
    Ok(false)
}

/// Verifies that the named pipe server process belongs to the same user SID and at least
/// the integrity level of the current client process.
pub fn verify_pipe_server_identity(pipe: &File) -> io::Result<()> {
    let mut server_pid: u32 = 0;
    unsafe {
        if GetNamedPipeServerProcessId(pipe.as_raw_handle() as HANDLE, &mut server_pid) == 0 {
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                format!(
                    "failed to query named pipe server PID: {}",
                    io::Error::last_os_error()
                ),
            ));
        }
    }
    if server_pid == std::process::id() {
        return Ok(());
    }

    let client_id = ProcessIdentity::current().map_err(|e| {
        io::Error::new(
            io::ErrorKind::PermissionDenied,
            format!("failed to query client process identity: {e}"),
        )
    })?;
    let server_id = ProcessIdentity::for_pid(server_pid).map_err(|e| {
        io::Error::new(
            io::ErrorKind::PermissionDenied,
            format!("failed to query pipe server PID {server_pid} identity: {e}"),
        )
    })?;

    if !is_server_identity_allowed(&client_id, &server_id) {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            format!(
                "rejected pipe server PID {server_pid} (sid={}, il=0x{:x}); client requires sid={}, il>=0x{:x}",
                server_id.user_sid,
                server_id.integrity_level,
                client_id.user_sid,
                client_id.integrity_level
            ),
        ));
    }
    Ok(())
}

pub fn create_pipe_server(name: &str, first_instance: bool) -> io::Result<File> {
    let identity = ProcessIdentity::current()?;
    let sddl = build_pipe_sddl(&identity.user_sid, &identity.integrity_sid);
    let wide_sddl = to_wide_null(&sddl);
    let wide = to_wide_null(name);
    let mut open_mode = PIPE_ACCESS_DUPLEX;
    if first_instance {
        open_mode |= FILE_FLAG_FIRST_PIPE_INSTANCE;
    }

    unsafe {
        let mut sd: PSECURITY_DESCRIPTOR = ptr::null_mut();
        if ConvertStringSecurityDescriptorToSecurityDescriptorW(
            wide_sddl.as_ptr(),
            SDDL_REVISION_1,
            &mut sd,
            ptr::null_mut(),
        ) == 0
            || sd.is_null()
        {
            return Err(io::Error::last_os_error());
        }
        let _sd_guard = LocalAllocGuard(sd);

        let sa = SECURITY_ATTRIBUTES {
            nLength: std::mem::size_of::<SECURITY_ATTRIBUTES>() as u32,
            lpSecurityDescriptor: sd,
            bInheritHandle: 0,
        };

        let handle = CreateNamedPipeW(
            wide.as_ptr(),
            open_mode,
            PIPE_TYPE_BYTE | PIPE_READMODE_BYTE | PIPE_WAIT | PIPE_REJECT_REMOTE_CLIENTS,
            PIPE_UNLIMITED_INSTANCES,
            64 * 1024,
            64 * 1024,
            0,
            &sa,
        );
        if handle == INVALID_HANDLE_VALUE {
            return Err(io::Error::last_os_error());
        }
        Ok(File::from_raw_handle(handle as _))
    }
}

pub fn wait_for_client(pipe: &File) -> io::Result<()> {
    unsafe {
        let ok = ConnectNamedPipe(pipe.as_raw_handle() as _, ptr::null_mut());
        if ok != 0 {
            return Ok(());
        }
        let err = io::Error::last_os_error();
        if err.raw_os_error() == Some(ERROR_PIPE_CONNECTED as i32) {
            return Ok(());
        }
        Err(err)
    }
}

/// Attempts a single immediate connection (retrying only `ERROR_PIPE_BUSY`), returning
/// `ERROR_FILE_NOT_FOUND` right away if no daemon pipe exists yet.
pub fn try_connect_pipe_once(name: &str, busy_wait_ms: u32) -> io::Result<File> {
    let wide = to_wide_null(name);
    let deadline =
        std::time::Instant::now() + std::time::Duration::from_millis(busy_wait_ms as u64);
    unsafe {
        loop {
            let handle = CreateFileW(
                wide.as_ptr(),
                GENERIC_READ | GENERIC_WRITE,
                0,
                ptr::null(),
                OPEN_EXISTING,
                CLIENT_PIPE_OPEN_FLAGS,
                ptr::null_mut(),
            );
            if handle != INVALID_HANDLE_VALUE {
                let file = File::from_raw_handle(handle as _);
                verify_pipe_server_identity(&file)?;
                return Ok(file);
            }
            let err = io::Error::last_os_error();
            if err.raw_os_error() == Some(ERROR_PIPE_BUSY as i32)
                && std::time::Instant::now() < deadline
            {
                let remaining = deadline
                    .saturating_duration_since(std::time::Instant::now())
                    .as_millis()
                    .max(1) as u32;
                let _ = WaitNamedPipeW(wide.as_ptr(), remaining.min(20));
                continue;
            }
            return Err(err);
        }
    }
}

pub fn connect_pipe_client(name: &str, timeout_ms: u32) -> io::Result<File> {
    let wide = to_wide_null(name);
    let deadline = std::time::Instant::now() + std::time::Duration::from_millis(timeout_ms as u64);
    let mut backoff_ms: u64 = 1;
    unsafe {
        loop {
            let handle = CreateFileW(
                wide.as_ptr(),
                GENERIC_READ | GENERIC_WRITE,
                0,
                ptr::null(),
                OPEN_EXISTING,
                CLIENT_PIPE_OPEN_FLAGS,
                ptr::null_mut(),
            );
            if handle != INVALID_HANDLE_VALUE {
                let file = File::from_raw_handle(handle as _);
                verify_pipe_server_identity(&file)?;
                return Ok(file);
            }
            let err = io::Error::last_os_error();
            let raw = err.raw_os_error();
            if std::time::Instant::now() >= deadline {
                return Err(err);
            }
            if raw == Some(ERROR_PIPE_BUSY as i32) {
                let remaining = deadline
                    .saturating_duration_since(std::time::Instant::now())
                    .as_millis()
                    .max(1) as u32;
                let _ = WaitNamedPipeW(wide.as_ptr(), remaining.min(50));
                continue;
            }
            // Retry with short backoff (1 -> 2 -> 4 -> 8 -> 10 ms) while daemon starts up
            if raw == Some(ERROR_FILE_NOT_FOUND as i32) {
                std::thread::sleep(std::time::Duration::from_millis(backoff_ms));
                backoff_ms = (backoff_ms * 2).min(10);
                continue;
            }
            return Err(err);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use windows_sys::Win32::Foundation::ERROR_CANT_OPEN_ANONYMOUS;
    use windows_sys::Win32::Security::Authorization::{
        ConvertSecurityDescriptorToStringSecurityDescriptorW, GetSecurityInfo, SE_KERNEL_OBJECT,
    };
    use windows_sys::Win32::Security::{
        RevertToSelf, DACL_SECURITY_INFORMATION, LABEL_SECURITY_INFORMATION,
    };
    use windows_sys::Win32::System::Pipes::ImpersonateNamedPipeClient;
    use windows_sys::Win32::System::Threading::{GetCurrentThread, OpenThreadToken};

    fn make_test_identity(user_sid: &str, integrity_level: u32) -> ProcessIdentity {
        ProcessIdentity {
            user_sid: user_sid.to_string(),
            user_sid_words: Vec::new(),
            integrity_level,
            integrity_sid: format!("S-1-16-{integrity_level}"),
        }
    }

    /// Renders a security descriptor as SDDL, letting Windows pick its well-known aliases
    /// (for example `LA` for the built-in Administrator account, RID 500).
    unsafe fn sd_to_sddl(sd: PSECURITY_DESCRIPTOR, info: u32) -> String {
        let mut raw_sddl: *mut u16 = ptr::null_mut();
        let ok = ConvertSecurityDescriptorToStringSecurityDescriptorW(
            sd,
            SDDL_REVISION_1,
            info,
            &mut raw_sddl,
            ptr::null_mut(),
        );
        assert_ne!(
            ok,
            0,
            "ConvertSecurityDescriptorToStringSecurityDescriptorW failed: {}",
            io::Error::last_os_error()
        );
        assert!(!raw_sddl.is_null());
        let _sddl_guard = LocalAllocGuard(raw_sddl.cast::<c_void>());

        let mut len = 0usize;
        while *raw_sddl.add(len) != 0 {
            len += 1;
        }
        String::from_utf16_lossy(std::slice::from_raw_parts(raw_sddl, len))
    }

    fn query_pipe_sddl(pipe: &File) -> String {
        unsafe {
            let mut sd: PSECURITY_DESCRIPTOR = ptr::null_mut();
            let info = DACL_SECURITY_INFORMATION | LABEL_SECURITY_INFORMATION;
            let status = GetSecurityInfo(
                pipe.as_raw_handle() as HANDLE,
                SE_KERNEL_OBJECT,
                info,
                ptr::null_mut(),
                ptr::null_mut(),
                ptr::null_mut(),
                ptr::null_mut(),
                &mut sd,
            );
            assert_eq!(status, 0, "GetSecurityInfo failed with error {status}");
            assert!(!sd.is_null());
            let _sd_guard = LocalAllocGuard(sd);
            sd_to_sddl(sd, info)
        }
    }

    /// The full-access allow ACE for `sid` exactly as Windows prints it in a DACL, so the
    /// expectation survives alias substitution (a RID-500 user prints as `LA`, not `S-1-5-...-500`).
    fn expected_full_access_ace(sid: &str) -> String {
        let wide = to_wide_null(&format!("D:(A;;FA;;;{sid})"));
        unsafe {
            let mut sd: PSECURITY_DESCRIPTOR = ptr::null_mut();
            assert_ne!(
                ConvertStringSecurityDescriptorToSecurityDescriptorW(
                    wide.as_ptr(),
                    SDDL_REVISION_1,
                    &mut sd,
                    ptr::null_mut(),
                ),
                0,
                "failed to parse SDDL for SID {sid}: {}",
                io::Error::last_os_error()
            );
            let _sd_guard = LocalAllocGuard(sd);
            let sddl = sd_to_sddl(sd, DACL_SECURITY_INFORMATION);
            sddl.strip_prefix("D:")
                .unwrap_or_else(|| panic!("unexpected SDDL {sddl}"))
                .to_string()
        }
    }

    /// Has the pipe server impersonate its connected client, then tries to open the
    /// resulting thread token. `Ok` means the server learned the client's identity.
    fn impersonate_and_open_thread_token(server: &File) -> io::Result<()> {
        unsafe {
            if ImpersonateNamedPipeClient(server.as_raw_handle() as HANDLE) == 0 {
                return Err(io::Error::last_os_error());
            }
            let mut token: HANDLE = ptr::null_mut();
            let opened = OpenThreadToken(GetCurrentThread(), TOKEN_QUERY, 1, &mut token);
            let err = io::Error::last_os_error();
            RevertToSelf();
            if opened == 0 {
                return Err(err);
            }
            CloseHandle(token);
            Ok(())
        }
    }

    /// Connects with `connect`, lets the server read one probe byte and tries to impersonate.
    fn impersonation_probe(
        pipe_name: String,
        connect: fn(&str) -> io::Result<File>,
    ) -> io::Result<()> {
        use std::io::{Read, Write};

        let mut server = create_pipe_server(&pipe_name, true).expect("create pipe server");
        let client_handle = std::thread::spawn(move || {
            let mut conn = connect(&pipe_name).expect("client connected");
            // The server must have read data before impersonation can be attempted.
            conn.write_all(&[0x42]).expect("client wrote probe byte");
            let _ = conn.flush();
            std::thread::sleep(std::time::Duration::from_millis(300));
        });

        wait_for_client(&server).expect("server accepted client");
        let client_pid =
            verify_pipe_client_identity(&server).expect("same-user same-IL client accepted");
        assert_eq!(client_pid, std::process::id());
        let mut probe = [0u8; 1];
        server
            .read_exact(&mut probe)
            .expect("server read probe byte");
        assert_eq!(probe[0], 0x42);

        let result = impersonate_and_open_thread_token(&server);
        client_handle.join().expect("client thread finished");
        result
    }

    fn connect_with_default_impersonation(name: &str) -> io::Result<File> {
        let wide = to_wide_null(name);
        unsafe {
            let handle = CreateFileW(
                wide.as_ptr(),
                GENERIC_READ | GENERIC_WRITE,
                0,
                ptr::null(),
                OPEN_EXISTING,
                0,
                ptr::null_mut(),
            );
            if handle == INVALID_HANDLE_VALUE {
                return Err(io::Error::last_os_error());
            }
            Ok(File::from_raw_handle(handle as _))
        }
    }

    #[test]
    fn create_pipe_server_applies_owner_only_dacl_and_mandatory_label() {
        let pipe_name = format!(r"\\.\pipe\axish-acl-test-{}", std::process::id());
        let server = create_pipe_server(&pipe_name, true).expect("create pipe server");
        let current = ProcessIdentity::current().expect("query current identity");

        let sddl = query_pipe_sddl(&server);
        assert!(
            sddl.contains("D:P"),
            "expected protected DACL in SDDL: {sddl}"
        );
        assert!(sddl.contains("SY)"), "expected SYSTEM ACE in SDDL: {sddl}");
        if !current.user_sid.eq_ignore_ascii_case("S-1-5-18") {
            let user_ace = expected_full_access_ace(&current.user_sid);
            assert!(
                sddl.contains(&user_ace),
                "expected current user ACE {user_ace} (SID {}) in SDDL: {sddl}",
                current.user_sid
            );
        }
        for forbidden in [";;;WD)", ";;;AU)", ";;;BU)", ";;;AN)"] {
            assert!(
                !sddl.contains(forbidden),
                "unexpected broad principal {forbidden} in SDDL: {sddl}"
            );
        }
        assert!(
            sddl.contains("(ML;"),
            "expected Mandatory Integrity Label SACL in SDDL: {sddl}"
        );
    }

    #[test]
    fn client_connect_uses_security_anonymous_and_blocks_impersonation() {
        assert_eq!(
            CLIENT_PIPE_OPEN_FLAGS,
            SECURITY_SQOS_PRESENT | SECURITY_ANONYMOUS
        );

        // Control: a client using the default impersonation level is readable by the server,
        // so a failure for the anonymous client below is caused by the SQOS flags.
        let control = impersonation_probe(
            format!(r"\\.\pipe\axish-imp-ctl-{}", std::process::id()),
            connect_with_default_impersonation,
        );
        assert!(
            control.is_ok(),
            "default-level client should be impersonable: {control:?}"
        );

        // The production client path must not leak its identity to the server.
        let anonymous = impersonation_probe(
            format!(r"\\.\pipe\axish-anon-test-{}", std::process::id()),
            |name| try_connect_pipe_once(name, 500),
        );
        let err = anonymous.expect_err("server read the identity of an anonymous pipe client");
        assert_eq!(
            err.raw_os_error(),
            Some(ERROR_CANT_OPEN_ANONYMOUS as i32),
            "expected ERROR_CANT_OPEN_ANONYMOUS (1347), got {err:?}"
        );
    }

    #[test]
    fn server_identity_policy_rejects_mismatched_user_or_lower_integrity() {
        let client_med = make_test_identity("S-1-5-21-1-2-3-1001", 0x2000);
        let client_high = make_test_identity("S-1-5-21-1-2-3-1001", 0x3000);

        let server_same_med = make_test_identity("S-1-5-21-1-2-3-1001", 0x2000);
        let server_same_high = make_test_identity("S-1-5-21-1-2-3-1001", 0x3000);
        let server_same_low = make_test_identity("S-1-5-21-1-2-3-1001", 0x1000);
        let server_other_user = make_test_identity("S-1-5-21-1-2-3-1002", 0x2000);

        assert!(is_server_identity_allowed(&client_med, &server_same_med));
        assert!(is_server_identity_allowed(&client_med, &server_same_high));
        assert!(!is_server_identity_allowed(&client_med, &server_same_low));
        assert!(!is_server_identity_allowed(&client_high, &server_same_med));
        assert!(!is_server_identity_allowed(&client_med, &server_other_user));
    }

    #[test]
    fn client_identity_policy_requires_exact_user_and_integrity_match() {
        let server_med = make_test_identity("S-1-5-21-1-2-3-1001", 0x2000);
        let client_same_med = make_test_identity("S-1-5-21-1-2-3-1001", 0x2000);
        let client_same_low = make_test_identity("S-1-5-21-1-2-3-1001", 0x1000);
        let client_same_high = make_test_identity("S-1-5-21-1-2-3-1001", 0x3000);
        let client_other_user = make_test_identity("S-1-5-21-1-2-3-1002", 0x2000);

        assert!(is_client_identity_allowed(&server_med, &client_same_med));
        assert!(!is_client_identity_allowed(&server_med, &client_same_low));
        assert!(!is_client_identity_allowed(&server_med, &client_same_high));
        assert!(!is_client_identity_allowed(&server_med, &client_other_user));
    }
}
