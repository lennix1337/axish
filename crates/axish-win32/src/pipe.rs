use std::ffi::OsStr;
use std::fs::File;
use std::io;
use std::os::windows::ffi::OsStrExt;
use std::os::windows::io::{AsRawHandle, FromRawHandle};
use std::ptr;

use windows_sys::Win32::Foundation::{
    CloseHandle, ERROR_PIPE_BUSY, ERROR_PIPE_CONNECTED, GENERIC_READ, GENERIC_WRITE,
    INVALID_HANDLE_VALUE,
};
use windows_sys::Win32::Storage::FileSystem::{
    CreateFileW, FILE_FLAG_FIRST_PIPE_INSTANCE, OPEN_EXISTING, PIPE_ACCESS_DUPLEX,
};
use windows_sys::Win32::System::Pipes::{
    ConnectNamedPipe, CreateNamedPipeW, DisconnectNamedPipe, WaitNamedPipeW, PIPE_READMODE_BYTE,
    PIPE_REJECT_REMOTE_CLIENTS, PIPE_TYPE_BYTE, PIPE_UNLIMITED_INSTANCES, PIPE_WAIT,
};

fn to_wide_null(s: &str) -> Vec<u16> {
    OsStr::new(s).encode_wide().chain(std::iter::once(0)).collect()
}

pub fn create_pipe_server(name: &str, first_instance: bool) -> io::Result<File> {
    let wide = to_wide_null(name);
    let mut open_mode = PIPE_ACCESS_DUPLEX;
    if first_instance {
        open_mode |= FILE_FLAG_FIRST_PIPE_INSTANCE;
    }

    unsafe {
        let handle = CreateNamedPipeW(
            wide.as_ptr(),
            open_mode,
            PIPE_TYPE_BYTE | PIPE_READMODE_BYTE | PIPE_WAIT | PIPE_REJECT_REMOTE_CLIENTS,
            PIPE_UNLIMITED_INSTANCES,
            64 * 1024,
            64 * 1024,
            0,
            ptr::null(),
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

pub fn disconnect_client(pipe: &File) {
    unsafe {
        let _ = DisconnectNamedPipe(pipe.as_raw_handle() as _);
    }
}

/// Attempts a single immediate connection (retrying only `ERROR_PIPE_BUSY`), returning
/// `ERROR_FILE_NOT_FOUND` right away if no daemon pipe exists yet.
pub fn try_connect_pipe_once(name: &str, busy_wait_ms: u32) -> io::Result<File> {
    let wide = to_wide_null(name);
    let deadline = std::time::Instant::now() + std::time::Duration::from_millis(busy_wait_ms as u64);
    unsafe {
        loop {
            let handle = CreateFileW(
                wide.as_ptr(),
                GENERIC_READ | GENERIC_WRITE,
                0,
                ptr::null(),
                OPEN_EXISTING,
                0,
                ptr::null_mut(),
            );
            if handle != INVALID_HANDLE_VALUE {
                return Ok(File::from_raw_handle(handle as _));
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
                0,
                ptr::null_mut(),
            );
            if handle != INVALID_HANDLE_VALUE {
                return Ok(File::from_raw_handle(handle as _));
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
            if raw == Some(2) {
                std::thread::sleep(std::time::Duration::from_millis(backoff_ms));
                backoff_ms = (backoff_ms * 2).min(10);
                continue;
            }
            return Err(err);
        }
    }
}

pub fn close_raw_handle(handle: windows_sys::Win32::Foundation::HANDLE) {
    unsafe {
        CloseHandle(handle);
    }
}
