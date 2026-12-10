use std::collections::BTreeMap;
use std::env;
use std::ffi::OsStr;
use std::fs::File;
use std::io::{self, Read, Write};
use std::os::windows::ffi::OsStrExt;
use std::os::windows::io::FromRawHandle;
use std::path::{Path, PathBuf};
use std::ptr;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::thread;
use std::time::{Duration, Instant};

use windows_sys::Win32::Foundation::{
    CloseHandle, SetHandleInformation, GENERIC_READ, GENERIC_WRITE, HANDLE, HANDLE_FLAG_INHERIT,
    INVALID_HANDLE_VALUE, WAIT_OBJECT_0,
};
use windows_sys::Win32::Security::SECURITY_ATTRIBUTES;
use windows_sys::Win32::Storage::FileSystem::{
    CreateFileW, FILE_ATTRIBUTE_NORMAL, FILE_SHARE_READ, FILE_SHARE_WRITE, OPEN_EXISTING,
};
use windows_sys::Win32::System::Pipes::CreatePipe;
use windows_sys::Win32::System::Threading::{
    CreateProcessW, DeleteProcThreadAttributeList, GetExitCodeProcess, GetProcessId,
    InitializeProcThreadAttributeList, OpenProcess, ResumeThread, TerminateProcess,
    UpdateProcThreadAttribute, WaitForSingleObject, CREATE_BREAKAWAY_FROM_JOB,
    CREATE_NEW_PROCESS_GROUP, CREATE_NO_WINDOW, CREATE_SUSPENDED, CREATE_UNICODE_ENVIRONMENT,
    DETACHED_PROCESS, EXTENDED_STARTUPINFO_PRESENT, LPPROC_THREAD_ATTRIBUTE_LIST,
    PROCESS_INFORMATION, PROCESS_SYNCHRONIZE, PROC_THREAD_ATTRIBUTE_HANDLE_LIST,
    STARTF_USESTDHANDLES, STARTUPINFOEXW, STARTUPINFOW,
};

use crate::job::JobGuard;

/// Spawns a detached background process with `bInheritHandles = FALSE` so it never holds the
/// caller's stdout/stderr pipes open, attempting `CREATE_BREAKAWAY_FROM_JOB` when permitted.
pub fn spawn_detached_no_inherit(exe: &Path, args: &[&str]) -> io::Result<()> {
    spawn_detached_with_env(exe, args, None)
}

/// Like [`spawn_detached_no_inherit`], but gives the child `env_overrides` merged over the
/// caller's environment through the process environment block (nothing is written to disk).
pub fn spawn_detached_with_env(
    exe: &Path,
    args: &[&str],
    env_overrides: Option<&BTreeMap<String, String>>,
) -> io::Result<()> {
    let env_block = env_overrides.map(|e| build_unicode_env_block(Some(e)));
    let env_ptr = env_block
        .as_ref()
        .map_or(ptr::null(), |b| b.as_ptr() as *const std::ffi::c_void);
    let env_flag = if env_block.is_some() {
        CREATE_UNICODE_ENVIRONMENT
    } else {
        0
    };
    let mut cmdline = quote_win32_arg(&exe.to_string_lossy());
    for a in args {
        cmdline.push(' ');
        cmdline.push_str(&quote_win32_arg(a));
    }

    let mut wide_cmd: Vec<u16> = OsStr::new(&cmdline)
        .encode_wide()
        .chain(std::iter::once(0))
        .collect();
    let wide_exe: Vec<u16> = exe
        .as_os_str()
        .encode_wide()
        .chain(std::iter::once(0))
        .collect();

    unsafe {
        let mut si: STARTUPINFOW = std::mem::zeroed();
        si.cb = std::mem::size_of::<STARTUPINFOW>() as u32;
        let mut pi: PROCESS_INFORMATION = std::mem::zeroed();

        let base_flags = DETACHED_PROCESS | CREATE_NEW_PROCESS_GROUP | env_flag;
        let ok = CreateProcessW(
            wide_exe.as_ptr(),
            wide_cmd.as_mut_ptr(),
            ptr::null(),
            ptr::null(),
            0,
            base_flags | CREATE_BREAKAWAY_FROM_JOB,
            env_ptr,
            ptr::null(),
            &si,
            &mut pi,
        );

        let ok = if ok == 0 && io::Error::last_os_error().raw_os_error() == Some(5) {
            CreateProcessW(
                wide_exe.as_ptr(),
                wide_cmd.as_mut_ptr(),
                ptr::null(),
                ptr::null(),
                0,
                base_flags,
                env_ptr,
                ptr::null(),
                &si,
                &mut pi,
            )
        } else {
            ok
        };

        if ok == 0 {
            return Err(io::Error::last_os_error());
        }
        CloseHandle(pi.hThread);
        CloseHandle(pi.hProcess);
        Ok(())
    }
}

#[derive(Debug, Clone)]
pub struct ExecResult {
    pub exit_code: i32,
    pub stdout: Vec<u8>,
    pub stderr: Vec<u8>,
    pub timed_out: bool,
    /// True when the caller's cancel flag stopped the process tree before it exited.
    pub cancelled: bool,
    pub duration_ms: u128,
}

/// Exit code reported for a process tree killed by cancellation (128 + SIGINT, as in POSIX shells).
pub const CANCELLED_EXIT_CODE: i32 = 130;
/// Poll interval for the cancel flag while waiting on a child process.
const CANCEL_POLL: Duration = Duration::from_millis(20);

/// Outcome of waiting on a child until it exits, its deadline passes, or `cancel` is raised.
pub enum WaitOutcome {
    Exited(i32),
    TimedOut,
    Cancelled,
}

/// Waits for `process` until `timeout` elapses or `cancel` becomes true. On timeout or cancel
/// the whole Job Object tree is terminated before returning.
pub fn wait_or_kill(
    process: &ProcessHandle,
    job: &JobGuard,
    timeout: Duration,
    cancel: Option<&AtomicBool>,
) -> WaitOutcome {
    let deadline = Instant::now() + timeout;
    loop {
        let now = Instant::now();
        if now >= deadline {
            let _ = job.terminate_tree(124);
            let _ = process.wait_ms(1000);
            return WaitOutcome::TimedOut;
        }
        let mut slice = deadline - now;
        if cancel.is_some() {
            slice = slice.min(CANCEL_POLL);
        }
        if process.wait_ms(slice.as_millis().clamp(1, u32::MAX as u128) as u32) {
            return WaitOutcome::Exited(process.exit_code());
        }
        if cancel.is_some_and(|c| c.load(Ordering::SeqCst)) {
            let _ = job.terminate_tree(CANCELLED_EXIT_CODE as u32);
            let _ = process.wait_ms(1000);
            return WaitOutcome::Cancelled;
        }
    }
}

pub struct ProcessHandle {
    raw: HANDLE,
}

unsafe impl Send for ProcessHandle {}
unsafe impl Sync for ProcessHandle {}

impl ProcessHandle {
    /// Opens an existing process only to wait on it. `None` when it no longer exists.
    pub fn open_for_wait(pid: u32) -> Option<Self> {
        let raw = unsafe { OpenProcess(PROCESS_SYNCHRONIZE, 0, pid) };
        (!raw.is_null()).then_some(Self { raw })
    }

    pub fn wait_ms(&self, timeout_ms: u32) -> bool {
        unsafe { WaitForSingleObject(self.raw, timeout_ms) == WAIT_OBJECT_0 }
    }

    pub fn pid(&self) -> u32 {
        unsafe { GetProcessId(self.raw) }
    }

    pub fn exit_code(&self) -> i32 {
        let mut code: u32 = 1;
        unsafe {
            GetExitCodeProcess(self.raw, &mut code);
        }
        code as i32
    }
}

impl Drop for ProcessHandle {
    fn drop(&mut self) {
        unsafe {
            CloseHandle(self.raw);
        }
    }
}

pub struct SpawnedProcess {
    pub process: ProcessHandle,
    pub job: Arc<JobGuard>,
    pub stdin: Option<File>,
    pub stdout: File,
    pub stderr: Option<File>,
}

/// Resolves an executable on PATH while skipping any directory containing our own shim binary.
pub fn resolve_real_binary(name: &str) -> Option<PathBuf> {
    let path_var = env::var_os("PATH");
    resolve_real_binary_with_path(name, path_var.as_deref())
}

pub fn resolve_real_binary_with_path(name: &str, path_var: Option<&OsStr>) -> Option<PathBuf> {
    let self_exe = env::current_exe()
        .ok()
        .and_then(|p| std::fs::canonicalize(p).ok());
    let self_dir = self_exe
        .as_ref()
        .and_then(|p| p.parent().map(|d| d.to_path_buf()));
    let self_len = self_exe
        .as_ref()
        .and_then(|p| std::fs::metadata(p).ok())
        .map(|m| m.len());

    let candidate_path = Path::new(name);
    if candidate_path.components().count() > 1 {
        if let Ok(canon) = std::fs::canonicalize(candidate_path) {
            if !is_self_binary(&canon, self_exe.as_ref(), self_len) {
                return Some(candidate_path.to_path_buf());
            }
        }
        return None;
    }

    let path_var = path_var?;
    let pathext_var = env::var("PATHEXT").unwrap_or_else(|_| ".COM;.EXE;.BAT;.CMD".to_string());
    let exts: Vec<String> = if candidate_path.extension().is_some() {
        vec![String::new()]
    } else {
        pathext_var
            .split(';')
            .filter(|s| !s.is_empty())
            .map(|s| s.to_string())
            .collect()
    };

    for dir in env::split_paths(path_var) {
        if let Some(ref sd) = self_dir {
            if let Ok(canon_dir) = std::fs::canonicalize(&dir) {
                if &canon_dir == sd {
                    continue;
                }
            }
        }
        if dir.join(".axish-shim-dir").is_file()
            || dir
                .to_string_lossy()
                .to_ascii_lowercase()
                .ends_with(r"axish\shims")
        {
            continue;
        }

        for ext in &exts {
            let file_name = if ext.is_empty() {
                name.to_string()
            } else {
                format!("{name}{ext}")
            };
            let full = dir.join(&file_name);
            if full.is_file() {
                // Canonicalize only to detect our own binary. Return the PATH entry itself:
                // multi-call binaries behind symlinks (rustup's cargo.exe -> rustup.exe)
                // dispatch on argv[0] and must not see the link target's name.
                if let Ok(canon) = std::fs::canonicalize(&full) {
                    if is_self_binary(&canon, self_exe.as_ref(), self_len) {
                        continue;
                    }
                }
                return Some(full);
            }
        }
    }
    None
}

fn is_self_binary(candidate: &Path, self_exe: Option<&PathBuf>, self_len: Option<u64>) -> bool {
    let Some(se) = self_exe else {
        return false;
    };
    if candidate == se {
        return true;
    }
    if let Some(expected_len) = self_len {
        if let Ok(meta) = std::fs::metadata(candidate) {
            if meta.len() == expected_len {
                if let (Ok(a), Ok(b)) = (std::fs::read(se), std::fs::read(candidate)) {
                    return a == b;
                }
            }
        }
    }
    false
}

/// Quotes a single argument according to Windows `CommandLineToArgvW` rules.
fn quote_win32_arg(arg: &str) -> String {
    if !arg.is_empty()
        && !arg
            .bytes()
            .any(|b| matches!(b, b' ' | b'\t' | b'"' | b'\n' | b'\r'))
    {
        return arg.to_string();
    }
    let mut out = String::with_capacity(arg.len() + 2);
    out.push('"');
    let mut backslashes = 0usize;
    for ch in arg.chars() {
        if ch == '\\' {
            backslashes += 1;
        } else if ch == '"' {
            out.extend(std::iter::repeat_n('\\', backslashes * 2 + 1));
            out.push('"');
            backslashes = 0;
        } else {
            out.extend(std::iter::repeat_n('\\', backslashes));
            out.push(ch);
            backslashes = 0;
        }
    }
    out.extend(std::iter::repeat_n('\\', backslashes * 2));
    out.push('"');
    out
}

/// Quotes an argument passed to `cmd.exe /D /S /C "..."` for `.cmd`/`.bat` execution.
fn quote_cmd_arg(arg: &str) -> String {
    let needs_quotes = arg.is_empty()
        || arg.bytes().any(|b| {
            matches!(
                b,
                b' ' | b'\t' | b'"' | b'&' | b'|' | b'<' | b'>' | b'(' | b')' | b'^'
            )
        });
    if !needs_quotes {
        return arg.to_string();
    }
    let mut out = String::with_capacity(arg.len() + 2);
    out.push('"');
    for ch in arg.chars() {
        if ch == '"' {
            out.push_str("\\\"");
        } else {
            out.push(ch);
        }
    }
    out.push('"');
    out
}

fn is_batch_file(path: &Path) -> bool {
    path.extension()
        .and_then(|e| e.to_str())
        .is_some_and(|e| e.eq_ignore_ascii_case("cmd") || e.eq_ignore_ascii_case("bat"))
}

fn build_unicode_env_block(env_overrides: Option<&BTreeMap<String, String>>) -> Vec<u16> {
    let mut merged: BTreeMap<String, (String, String)> = BTreeMap::new();
    for (k, v) in env::vars() {
        merged.insert(k.to_ascii_uppercase(), (k, v));
    }
    let defaults = [
        ("NO_COLOR", "1"),
        ("FORCE_COLOR", "0"),
        ("CLICOLOR", "0"),
        ("TERM", "dumb"),
        ("PYTHONUTF8", "1"),
        ("PYTHONIOENCODING", "utf-8"),
    ];
    for (k, v) in defaults {
        merged.insert(k.to_string(), (k.to_string(), v.to_string()));
    }
    if let Some(overrides) = env_overrides {
        for (k, v) in overrides {
            merged.insert(k.to_ascii_uppercase(), (k.clone(), v.clone()));
        }
    }

    let mut block = Vec::new();
    for (_, (k, v)) in merged {
        block.extend(OsStr::new(&k).encode_wide());
        block.push(b'=' as u16);
        block.extend(OsStr::new(&v).encode_wide());
        block.push(0);
    }
    block.push(0);
    block
}

fn to_wide_null(s: &OsStr) -> Vec<u16> {
    s.encode_wide().chain(std::iter::once(0)).collect()
}

unsafe fn create_inheritable_pipe() -> io::Result<(HANDLE, HANDLE)> {
    let mut read_h: HANDLE = ptr::null_mut();
    let mut write_h: HANDLE = ptr::null_mut();
    let sa = SECURITY_ATTRIBUTES {
        nLength: std::mem::size_of::<SECURITY_ATTRIBUTES>() as u32,
        lpSecurityDescriptor: ptr::null_mut(),
        bInheritHandle: 1,
    };
    if CreatePipe(&mut read_h, &mut write_h, &sa, 0) == 0 {
        return Err(io::Error::last_os_error());
    }
    Ok((read_h, write_h))
}

unsafe fn open_inheritable_nul(write_access: bool) -> io::Result<HANDLE> {
    let nul = to_wide_null(OsStr::new("NUL"));
    let sa = SECURITY_ATTRIBUTES {
        nLength: std::mem::size_of::<SECURITY_ATTRIBUTES>() as u32,
        lpSecurityDescriptor: ptr::null_mut(),
        bInheritHandle: 1,
    };
    let access = if write_access {
        GENERIC_WRITE
    } else {
        GENERIC_READ
    };
    let h = CreateFileW(
        nul.as_ptr(),
        access,
        FILE_SHARE_READ | FILE_SHARE_WRITE,
        &sa,
        OPEN_EXISTING,
        FILE_ATTRIBUTE_NORMAL,
        ptr::null_mut(),
    );
    if h == INVALID_HANDLE_VALUE {
        return Err(io::Error::last_os_error());
    }
    Ok(h)
}

/// Spawns a child process suspended with `PROC_THREAD_ATTRIBUTE_HANDLE_LIST` (preventing
/// cross-thread pipe handle leaks), assigns it to a fresh `JobGuard`, and resumes execution.
pub fn spawn_piped_in_job(
    program: &str,
    args: &[String],
    cwd: Option<&Path>,
    env_overrides: Option<&BTreeMap<String, String>>,
    pipe_stdin: bool,
    pipe_stderr: bool,
) -> io::Result<SpawnedProcess> {
    let job = Arc::new(JobGuard::new()?);
    let resolved = resolve_real_binary(program);
    let target_path = resolved.clone().unwrap_or_else(|| PathBuf::from(program));

    let (app_path, cmdline) = if is_batch_file(&target_path) {
        let cmd_exe = resolve_real_binary("cmd")
            .unwrap_or_else(|| PathBuf::from(r"C:\Windows\System32\cmd.exe"));
        let mut inner = quote_cmd_arg(&target_path.to_string_lossy());
        for a in args {
            inner.push(' ');
            inner.push_str(&quote_cmd_arg(a));
        }
        let full = format!(
            "{} /D /S /C \"{inner}\"",
            quote_win32_arg(&cmd_exe.to_string_lossy())
        );
        (Some(cmd_exe), full)
    } else {
        let mut full = quote_win32_arg(&target_path.to_string_lossy());
        for a in args {
            full.push(' ');
            full.push_str(&quote_win32_arg(a));
        }
        (resolved, full)
    };

    let env_block = build_unicode_env_block(env_overrides);
    let mut wide_cmd: Vec<u16> = OsStr::new(&cmdline)
        .encode_wide()
        .chain(std::iter::once(0))
        .collect();
    let wide_app = app_path.as_ref().map(|p| to_wide_null(p.as_os_str()));
    let wide_cwd = cwd.map(|d| to_wide_null(d.as_os_str()));

    unsafe {
        let (out_read, out_write) = create_inheritable_pipe()?;
        let (err_read_opt, err_write) = if pipe_stderr {
            match create_inheritable_pipe() {
                Ok((r, w)) => (Some(r), w),
                Err(e) => {
                    CloseHandle(out_read);
                    CloseHandle(out_write);
                    return Err(e);
                }
            }
        } else {
            match open_inheritable_nul(true) {
                Ok(h) => (None, h),
                Err(e) => {
                    CloseHandle(out_read);
                    CloseHandle(out_write);
                    return Err(e);
                }
            }
        };
        let (in_read, in_write_opt) = if pipe_stdin {
            match create_inheritable_pipe() {
                Ok((r, w)) => (r, Some(w)),
                Err(e) => {
                    CloseHandle(out_read);
                    CloseHandle(out_write);
                    if let Some(er) = err_read_opt {
                        CloseHandle(er);
                    }
                    CloseHandle(err_write);
                    return Err(e);
                }
            }
        } else {
            match open_inheritable_nul(false) {
                Ok(h) => (h, None),
                Err(e) => {
                    CloseHandle(out_read);
                    CloseHandle(out_write);
                    if let Some(er) = err_read_opt {
                        CloseHandle(er);
                    }
                    CloseHandle(err_write);
                    return Err(e);
                }
            }
        };

        SetHandleInformation(out_read, HANDLE_FLAG_INHERIT, 0);
        if let Some(er) = err_read_opt {
            SetHandleInformation(er, HANDLE_FLAG_INHERIT, 0);
        }
        if let Some(in_w) = in_write_opt {
            SetHandleInformation(in_w, HANDLE_FLAG_INHERIT, 0);
        }

        // Restrict inherited handles exclusively to the child's 3 stdio handles
        let mut attr_size: usize = 0;
        InitializeProcThreadAttributeList(ptr::null_mut(), 1, 0, &mut attr_size);
        let mut attr_buf = vec![0u8; attr_size];
        let attr_list = attr_buf.as_mut_ptr() as LPPROC_THREAD_ATTRIBUTE_LIST;
        if InitializeProcThreadAttributeList(attr_list, 1, 0, &mut attr_size) == 0 {
            let err = io::Error::last_os_error();
            CloseHandle(in_read);
            CloseHandle(out_write);
            CloseHandle(err_write);
            CloseHandle(out_read);
            if let Some(er) = err_read_opt {
                CloseHandle(er);
            }
            if let Some(in_w) = in_write_opt {
                CloseHandle(in_w);
            }
            return Err(err);
        }

        let inherit_handles = [in_read, out_write, err_write];
        if UpdateProcThreadAttribute(
            attr_list,
            0,
            PROC_THREAD_ATTRIBUTE_HANDLE_LIST as usize,
            inherit_handles.as_ptr() as *const _,
            std::mem::size_of_val(&inherit_handles),
            ptr::null_mut(),
            ptr::null(),
        ) == 0
        {
            let err = io::Error::last_os_error();
            DeleteProcThreadAttributeList(attr_list);
            CloseHandle(in_read);
            CloseHandle(out_write);
            CloseHandle(err_write);
            CloseHandle(out_read);
            if let Some(er) = err_read_opt {
                CloseHandle(er);
            }
            if let Some(in_w) = in_write_opt {
                CloseHandle(in_w);
            }
            return Err(err);
        }

        let mut si_ex: STARTUPINFOEXW = std::mem::zeroed();
        si_ex.StartupInfo.cb = std::mem::size_of::<STARTUPINFOEXW>() as u32;
        si_ex.StartupInfo.dwFlags = STARTF_USESTDHANDLES;
        si_ex.StartupInfo.hStdInput = in_read;
        si_ex.StartupInfo.hStdOutput = out_write;
        si_ex.StartupInfo.hStdError = err_write;
        si_ex.lpAttributeList = attr_list;

        let mut pi: PROCESS_INFORMATION = std::mem::zeroed();
        let ok = CreateProcessW(
            wide_app.as_ref().map_or(ptr::null(), |v| v.as_ptr()),
            wide_cmd.as_mut_ptr(),
            ptr::null(),
            ptr::null(),
            1,
            EXTENDED_STARTUPINFO_PRESENT
                | CREATE_SUSPENDED
                | CREATE_NO_WINDOW
                | CREATE_UNICODE_ENVIRONMENT,
            env_block.as_ptr() as *const _,
            wide_cwd.as_ref().map_or(ptr::null(), |v| v.as_ptr()),
            &si_ex.StartupInfo,
            &mut pi,
        );

        DeleteProcThreadAttributeList(attr_list);
        CloseHandle(in_read);
        CloseHandle(out_write);
        CloseHandle(err_write);

        if ok == 0 {
            let err = io::Error::last_os_error();
            CloseHandle(out_read);
            if let Some(er) = err_read_opt {
                CloseHandle(er);
            }
            if let Some(in_w) = in_write_opt {
                CloseHandle(in_w);
            }
            return Err(err);
        }

        if let Err(err) = job.assign_raw_handle(pi.hProcess) {
            TerminateProcess(pi.hProcess, 1);
            CloseHandle(pi.hThread);
            CloseHandle(pi.hProcess);
            CloseHandle(out_read);
            if let Some(er) = err_read_opt {
                CloseHandle(er);
            }
            if let Some(in_w) = in_write_opt {
                CloseHandle(in_w);
            }
            return Err(err);
        }

        ResumeThread(pi.hThread);
        CloseHandle(pi.hThread);

        Ok(SpawnedProcess {
            process: ProcessHandle { raw: pi.hProcess },
            job,
            stdin: in_write_opt.map(|h| File::from_raw_handle(h as _)),
            stdout: File::from_raw_handle(out_read as _),
            stderr: err_read_opt.map(|h| File::from_raw_handle(h as _)),
        })
    }
}

pub fn run_command(
    program: &str,
    args: &[String],
    cwd: Option<&Path>,
    env_overrides: Option<&BTreeMap<String, String>>,
    stdin_data: Option<&[u8]>,
    timeout: Duration,
) -> io::Result<ExecResult> {
    run_command_with_cancel(program, args, cwd, env_overrides, stdin_data, timeout, None)
}

/// Like [`run_command`], but kills the process tree as soon as `cancel` becomes true.
pub fn run_command_with_cancel(
    program: &str,
    args: &[String],
    cwd: Option<&Path>,
    env_overrides: Option<&BTreeMap<String, String>>,
    stdin_data: Option<&[u8]>,
    timeout: Duration,
    cancel: Option<&AtomicBool>,
) -> io::Result<ExecResult> {
    let start = Instant::now();
    let mut spawned = spawn_piped_in_job(
        program,
        args,
        cwd,
        env_overrides,
        stdin_data.is_some(),
        true,
    )?;

    let in_handle = spawned.stdin.take().map(|mut in_file| {
        let owned = stdin_data.unwrap_or(&[]).to_vec();
        thread::spawn(move || {
            let _ = in_file.write_all(&owned);
            let _ = in_file.flush();
        })
    });

    let mut out_file = spawned.stdout;
    let out_handle = thread::spawn(move || {
        let mut buf = Vec::new();
        let _ = out_file.read_to_end(&mut buf);
        buf
    });

    let err_handle = spawned.stderr.take().map(|mut err_file| {
        thread::spawn(move || {
            let mut buf = Vec::new();
            let _ = err_file.read_to_end(&mut buf);
            buf
        })
    });

    let (exit_code, timed_out, cancelled) =
        match wait_or_kill(&spawned.process, &spawned.job, timeout, cancel) {
            WaitOutcome::Exited(code) => (code, false, false),
            WaitOutcome::TimedOut => (124, true, false),
            WaitOutcome::Cancelled => (CANCELLED_EXIT_CODE, false, true),
        };

    drop(spawned.process);
    drop(spawned.job);

    if let Some(h) = in_handle {
        let _ = h.join();
    }
    let stdout = out_handle.join().unwrap_or_default();
    let stderr = err_handle.and_then(|h| h.join().ok()).unwrap_or_default();

    Ok(ExecResult {
        exit_code,
        stdout,
        stderr,
        timed_out,
        cancelled,
        duration_ms: start.elapsed().as_millis(),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cancel_flag_kills_running_process_tree_promptly() {
        let cancel = Arc::new(AtomicBool::new(false));
        let flag = cancel.clone();
        let raiser = thread::spawn(move || {
            thread::sleep(Duration::from_millis(300));
            flag.store(true, Ordering::SeqCst);
        });
        let t0 = Instant::now();
        let res = run_command_with_cancel(
            "ping",
            &["-n".into(), "30".into(), "127.0.0.1".into()],
            None,
            None,
            None,
            Duration::from_secs(60),
            Some(&cancel),
        )
        .expect("ping ran");
        raiser.join().unwrap();
        assert!(res.cancelled);
        assert!(!res.timed_out);
        assert_eq!(res.exit_code, CANCELLED_EXIT_CODE);
        assert!(t0.elapsed() < Duration::from_secs(3), "{:?}", t0.elapsed());
    }

    #[test]
    fn resolves_real_system_binary() {
        let cmd_path = resolve_real_binary("cmd").expect("cmd.exe found");
        assert!(cmd_path
            .to_string_lossy()
            .to_ascii_lowercase()
            .ends_with("cmd.exe"));
    }

    #[test]
    fn skips_shim_copy_even_when_first_on_path() {
        let shim_dir =
            std::env::temp_dir().join(format!("axish-shim-guard-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&shim_dir);
        std::fs::create_dir_all(&shim_dir).unwrap();

        let self_exe = env::current_exe().unwrap();
        let fake_cmd = shim_dir.join("cmd.exe");
        std::fs::copy(&self_exe, &fake_cmd).unwrap();

        let mut paths = vec![shim_dir.clone()];
        if let Some(p) = env::var_os("PATH") {
            paths.extend(env::split_paths(&p));
        }
        let joined = env::join_paths(paths).unwrap();

        let resolved =
            resolve_real_binary_with_path("cmd", Some(&joined)).expect("real cmd.exe resolved");
        let _ = std::fs::remove_dir_all(&shim_dir);
        assert_ne!(resolved.parent(), Some(shim_dir.as_path()));
        assert!(resolved
            .to_string_lossy()
            .to_ascii_lowercase()
            .ends_with("cmd.exe"));
    }

    #[test]
    fn keeps_symlink_name_for_argv0_dispatching_binaries() {
        // rustup installs cargo.exe as a symlink to rustup.exe; following the link would run rustup.
        let dir = std::env::temp_dir().join(format!("axish-symlink-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let target = resolve_real_binary("cmd").expect("cmd.exe found");
        let link = dir.join("axishlinktool.exe");
        if std::os::windows::fs::symlink_file(&target, &link).is_err() {
            let _ = std::fs::remove_dir_all(&dir);
            eprintln!("skipped: symlink creation needs Developer Mode or admin");
            return;
        }
        let resolved = resolve_real_binary_with_path("axishlinktool", Some(dir.as_os_str()))
            .expect("symlink resolved");
        let _ = std::fs::remove_dir_all(&dir);
        assert!(resolved
            .to_string_lossy()
            .eq_ignore_ascii_case(&link.to_string_lossy()));
    }

    #[test]
    fn runs_cmd_script_with_spaces_quotes_ampersand_percent_and_utf8_paths() {
        let base = std::env::temp_dir().join(format!("axish-cmdtest-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        let dir = base.join("ação & espaço");
        std::fs::create_dir_all(&dir).unwrap();
        let script = dir.join("fake_npm.cmd");
        std::fs::write(
            &script,
            "@echo off\r\necho A1=%1\r\necho A2=%2\r\necho A3=%3\r\n",
        )
        .unwrap();

        let args = vec![
            "a & b".to_string(),
            "100% ok".to_string(),
            "say \"hi\"".to_string(),
        ];
        let res = run_command(
            &script.to_string_lossy(),
            &args,
            Some(&dir),
            None,
            None,
            Duration::from_secs(5),
        )
        .expect("cmd script ran");

        let _ = std::fs::remove_dir_all(&base);
        assert_eq!(res.exit_code, 0);
        let out = String::from_utf8_lossy(&res.stdout).replace("\r\n", "\n");
        assert!(out.contains("A1=\"a & b\""), "out: {out}");
        assert!(out.contains("A2=\"100% ok\""), "out: {out}");
        assert!(out.contains("A3=\"say \\\"hi\\\"\""), "out: {out}");
    }
}
