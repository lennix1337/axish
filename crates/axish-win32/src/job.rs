use std::io;
use std::mem::size_of;
use std::os::windows::io::AsRawHandle;
use std::process::Child;
use std::ptr;

use windows_sys::Win32::Foundation::{CloseHandle, HANDLE};
use windows_sys::Win32::System::JobObjects::{
    AssignProcessToJobObject, CreateJobObjectW, IsProcessInJob,
    JobObjectBasicAccountingInformation, JobObjectExtendedLimitInformation,
    QueryInformationJobObject, SetInformationJobObject, TerminateJobObject,
    JOBOBJECT_BASIC_ACCOUNTING_INFORMATION, JOBOBJECT_EXTENDED_LIMIT_INFORMATION,
    JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE,
};
use windows_sys::Win32::System::Threading::{
    GetCurrentProcess, OpenProcess, PROCESS_QUERY_LIMITED_INFORMATION,
};

pub struct JobGuard {
    handle: HANDLE,
}

unsafe impl Send for JobGuard {}
unsafe impl Sync for JobGuard {}

impl JobGuard {
    pub fn new() -> io::Result<Self> {
        unsafe {
            let handle = CreateJobObjectW(ptr::null(), ptr::null());
            if handle.is_null() {
                return Err(io::Error::last_os_error());
            }

            let mut info: JOBOBJECT_EXTENDED_LIMIT_INFORMATION = std::mem::zeroed();
            info.BasicLimitInformation.LimitFlags = JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE;

            let ok = SetInformationJobObject(
                handle,
                JobObjectExtendedLimitInformation,
                &info as *const _ as *const _,
                size_of::<JOBOBJECT_EXTENDED_LIMIT_INFORMATION>() as u32,
            );

            if ok == 0 {
                let err = io::Error::last_os_error();
                CloseHandle(handle);
                return Err(err);
            }

            Ok(Self { handle })
        }
    }

    /// Creates a Job Object without `JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE`, used only to track
    /// membership of detached background job trees without terminating them if the daemon exits.
    pub fn new_tracking() -> io::Result<Self> {
        unsafe {
            let handle = CreateJobObjectW(ptr::null(), ptr::null());
            if handle.is_null() {
                return Err(io::Error::last_os_error());
            }
            Ok(Self { handle })
        }
    }

    pub fn assign(&self, child: &Child) -> io::Result<()> {
        unsafe { self.assign_raw_handle(child.as_raw_handle() as HANDLE) }
    }

    /// Assigns the current process to this Job Object.
    pub fn assign_current_process(&self) -> io::Result<()> {
        unsafe { self.assign_raw_handle(GetCurrentProcess()) }
    }

    /// Assigns an existing process handle (e.g. from `CreateProcessW(..., CREATE_SUSPENDED)`)
    /// to this Job Object.
    ///
    /// # Safety
    /// `proc_handle` must be a valid Windows process handle with `PROCESS_SET_QUOTA` and
    /// `PROCESS_TERMINATE` rights.
    pub unsafe fn assign_raw_handle(&self, proc_handle: HANDLE) -> io::Result<()> {
        let ok = unsafe { AssignProcessToJobObject(self.handle, proc_handle) };
        if ok == 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(())
    }

    /// Returns whether the process identified by `pid` belongs to this Job Object.
    pub fn contains_pid(&self, pid: u32) -> io::Result<bool> {
        unsafe {
            let proc_handle = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid);
            if proc_handle.is_null() {
                return Err(io::Error::last_os_error());
            }
            let mut in_job: i32 = 0;
            let ok = IsProcessInJob(proc_handle, self.handle, &mut in_job);
            let err = io::Error::last_os_error();
            CloseHandle(proc_handle);
            if ok == 0 {
                return Err(err);
            }
            Ok(in_job != 0)
        }
    }

    /// Returns the number of active processes currently associated with this Job Object.
    pub fn active_process_count(&self) -> io::Result<u32> {
        unsafe {
            let mut info: JOBOBJECT_BASIC_ACCOUNTING_INFORMATION = std::mem::zeroed();
            let ok = QueryInformationJobObject(
                self.handle,
                JobObjectBasicAccountingInformation,
                &mut info as *mut _ as *mut _,
                size_of::<JOBOBJECT_BASIC_ACCOUNTING_INFORMATION>() as u32,
                ptr::null_mut(),
            );
            if ok == 0 {
                return Err(io::Error::last_os_error());
            }
            Ok(info.ActiveProcesses)
        }
    }

    pub fn terminate_tree(&self, exit_code: u32) -> io::Result<()> {
        unsafe {
            let ok = TerminateJobObject(self.handle, exit_code);
            if ok == 0 {
                return Err(io::Error::last_os_error());
            }
            Ok(())
        }
    }
}

impl Drop for JobGuard {
    fn drop(&mut self) {
        unsafe {
            CloseHandle(self.handle);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::process::{Command, Stdio};
    use std::thread;
    use std::time::{Duration, Instant};

    #[test]
    fn job_guard_terminates_descendant_processes() {
        let marker_dir = std::env::temp_dir().join(format!("axish-jobtest-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&marker_dir);
        std::fs::create_dir_all(&marker_dir).unwrap();
        let child_pid_file = marker_dir.join("grandchild.pid");

        // Parent powershell spawns a detached-sleeping powershell grandchild, writes grandchild PID, then waits
        let script = format!(
            "$p = Start-Process -FilePath 'pwsh' -ArgumentList '-NoProfile','-Command','Start-Sleep -Seconds 30' -WindowStyle Hidden -PassThru; \
             Set-Content -Path '{}' -Value $p.Id; \
             Start-Sleep -Seconds 30",
            child_pid_file.display()
        );

        let job = JobGuard::new().unwrap();
        let mut child = Command::new("pwsh")
            .args(["-NoProfile", "-Command", &script])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .unwrap();
        job.assign(&child).unwrap();

        // Set-Content creates the file before flushing its bytes, so poll until the PID parses.
        let deadline = Instant::now() + Duration::from_secs(10);
        let grandchild_pid: u32 = loop {
            if let Ok(raw) = std::fs::read_to_string(&child_pid_file) {
                if let Ok(pid) = raw.trim().parse::<u32>() {
                    break pid;
                }
            }
            assert!(
                Instant::now() < deadline,
                "timed out waiting for grandchild pid in {}",
                child_pid_file.display()
            );
            thread::sleep(Duration::from_millis(50));
        };

        // Dropping the JobGuard must kill both parent and grandchild
        drop(job);
        let _ = child.wait();

        // Give OS a tiny moment to reap, then confirm grandchild PID is gone
        thread::sleep(Duration::from_millis(100));
        let check = Command::new("pwsh")
            .args([
                "-NoProfile",
                "-Command",
                &format!("if (Get-Process -Id {grandchild_pid} -ErrorAction SilentlyContinue) {{ exit 1 }} else {{ exit 0 }}"),
            ])
            .output()
            .unwrap();
        let _ = std::fs::remove_dir_all(&marker_dir);
        assert!(
            check.status.success(),
            "grandchild PID {grandchild_pid} survived JobGuard drop!"
        );
    }
}
