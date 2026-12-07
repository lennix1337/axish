use std::ffi::OsStr;
use std::os::windows::ffi::OsStrExt;
use std::path::Path;
use std::ptr;

use windows_sys::Win32::Foundation::ERROR_MORE_DATA;
use windows_sys::Win32::System::RestartManager::{
    RmEndSession, RmGetList, RmRegisterResources, RmStartSession, CCH_RM_SESSION_KEY,
    RM_PROCESS_INFO,
};

#[derive(Debug, Clone)]
pub struct FileLocker {
    pub pid: u32,
    pub app_name: String,
}

fn to_wide_null(s: &OsStr) -> Vec<u16> {
    s.encode_wide().chain(std::iter::once(0)).collect()
}

/// Queries the Windows Restart Manager for processes currently locking `path`.
pub fn find_file_lockers(path: &Path) -> Vec<FileLocker> {
    unsafe {
        let mut session: u32 = 0;
        let mut session_key = [0u16; (CCH_RM_SESSION_KEY as usize) + 1];
        let status = RmStartSession(&mut session, 0, session_key.as_mut_ptr());
        if status != 0 {
            return Vec::new();
        }

        let wide_path = to_wide_null(path.as_os_str());
        let file_ptrs = [wide_path.as_ptr()];
        let reg_status = RmRegisterResources(
            session,
            1,
            file_ptrs.as_ptr(),
            0,
            ptr::null(),
            0,
            ptr::null(),
        );
        if reg_status != 0 {
            RmEndSession(session);
            return Vec::new();
        }

        let mut needed: u32 = 0;
        let mut count: u32 = 0;
        let mut reboot_reasons: u32 = 0;
        let mut res = RmGetList(
            session,
            &mut needed,
            &mut count,
            ptr::null_mut(),
            &mut reboot_reasons,
        );

        let mut lockers = Vec::new();
        if res == ERROR_MORE_DATA && needed > 0 {
            let mut infos: Vec<RM_PROCESS_INFO> = vec![std::mem::zeroed(); needed as usize];
            count = needed;
            res = RmGetList(
                session,
                &mut needed,
                &mut count,
                infos.as_mut_ptr(),
                &mut reboot_reasons,
            );
            if res == 0 {
                for info in infos.into_iter().take(count as usize) {
                    let len = info
                        .strAppName
                        .iter()
                        .position(|&c| c == 0)
                        .unwrap_or(info.strAppName.len());
                    let app_name = String::from_utf16_lossy(&info.strAppName[..len]);
                    lockers.push(FileLocker {
                        pid: info.Process.dwProcessId,
                        app_name,
                    });
                }
            }
        }

        RmEndSession(session);
        lockers
    }
}

pub fn describe_file_locks(path: &Path) -> Option<String> {
    let lockers = find_file_lockers(path);
    if lockers.is_empty() {
        return None;
    }
    let summary: Vec<String> = lockers
        .into_iter()
        .map(|l| format!("{} (PID {})", l.app_name, l.pid))
        .collect();
    Some(summary.join(", "))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::job::JobGuard;
    use std::process::{Command, Stdio};
    use std::thread;
    use std::time::{Duration, Instant};

    #[test]
    fn rm_get_list_reports_exclusive_lock_holder_pid() {
        let dir = std::env::temp_dir().join(format!("axish-rmtest-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let locked_file = dir.join("locked.txt");
        let ready_file = dir.join("ready.txt");

        let script = format!(
            "$fs = [System.IO.File]::Open('{}', 'OpenOrCreate', 'ReadWrite', 'None'); \
             Set-Content -Path '{}' -Value $PID; \
             Start-Sleep -Seconds 30; \
             $fs.Close()",
            locked_file.display(),
            ready_file.display()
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

        let holder_pid = child.id();
        let deadline = Instant::now() + Duration::from_secs(10);
        while Instant::now() < deadline {
            if let Ok(s) = std::fs::read_to_string(&ready_file) {
                if s.trim().parse::<u32>().ok() == Some(holder_pid) {
                    break;
                }
            }
            thread::sleep(Duration::from_millis(20));
        }

        // Confirm reading fails with ERROR_SHARING_VIOLATION (32)
        let read_err = std::fs::read(&locked_file).unwrap_err();
        assert_eq!(read_err.raw_os_error(), Some(32));

        let desc = describe_file_locks(&locked_file).expect("RmGetList detected lock");
        let expected_pid = format!("PID {holder_pid}");
        assert!(
            desc.contains(&expected_pid),
            "expected '{expected_pid}' in lock summary, got: {desc}"
        );

        drop(job);
        let _ = child.wait();
        let _ = std::fs::remove_dir_all(&dir);
    }
}
