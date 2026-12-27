//! Suspends the main thread of a child process.

use std::io;
use std::mem;

use windows_sys::Win32::Foundation::{CloseHandle, HANDLE, INVALID_HANDLE_VALUE};
use windows_sys::Win32::System::Diagnostics::ToolHelp::{
    CreateToolhelp32Snapshot, Thread32First, Thread32Next, TH32CS_SNAPTHREAD, THREADENTRY32,
};
use windows_sys::Win32::System::Threading::{
    OpenThread, ResumeThread, SuspendThread, THREAD_SUSPEND_RESUME,
};

/// A suspended thread. Dropping it leaves the thread suspended.
pub struct SuspendedThread(HANDLE);

// SAFETY: a thread handle can be used and closed from any thread.
unsafe impl Send for SuspendedThread {}

impl SuspendedThread {
    /// Suspends the first thread of `pid`, the one that runs `main`. The other threads keep running.
    pub fn main_of(pid: u32) -> io::Result<Self> {
        let id = first_thread(pid)?;
        // SAFETY: OpenThread has no preconditions; the handle is owned by the returned value.
        let thread = Self(unsafe { OpenThread(THREAD_SUSPEND_RESUME, 0, id) });
        // SAFETY: the handle is open with THREAD_SUSPEND_RESUME access.
        if thread.0.is_null() || unsafe { SuspendThread(thread.0) } == u32::MAX {
            return Err(io::Error::last_os_error());
        }
        Ok(thread)
    }

    pub fn resume(self) {
        // SAFETY: the handle is open with THREAD_SUSPEND_RESUME access.
        unsafe { ResumeThread(self.0) };
    }
}

impl Drop for SuspendedThread {
    fn drop(&mut self) {
        if !self.0.is_null() {
            // SAFETY: the handle is owned by this value and closed once.
            unsafe { CloseHandle(self.0) };
        }
    }
}

fn first_thread(pid: u32) -> io::Result<u32> {
    // SAFETY: the snapshot handle is checked and closed; the entry has its size set as required.
    unsafe {
        let snapshot = CreateToolhelp32Snapshot(TH32CS_SNAPTHREAD, 0);
        if snapshot == INVALID_HANDLE_VALUE {
            return Err(io::Error::last_os_error());
        }
        let mut entry: THREADENTRY32 = mem::zeroed();
        entry.dwSize = mem::size_of::<THREADENTRY32>() as u32;
        let mut more = Thread32First(snapshot, &mut entry);
        while more != 0 && entry.th32OwnerProcessID != pid {
            more = Thread32Next(snapshot, &mut entry);
        }
        CloseHandle(snapshot);
        if more == 0 {
            return Err(io::Error::other("the process has no thread"));
        }
        Ok(entry.th32ThreadID)
    }
}
