use std::collections::{HashMap, HashSet, VecDeque};
use std::fmt;
use std::io;
use std::mem::{size_of, zeroed};
use std::path::PathBuf;

use windows_sys::Win32::Foundation::{
    CloseHandle, ERROR_ACCESS_DENIED, ERROR_INVALID_PARAMETER, FILETIME, HANDLE,
    INVALID_HANDLE_VALUE, WAIT_OBJECT_0,
};
use windows_sys::Win32::System::Diagnostics::ToolHelp::{
    CreateToolhelp32Snapshot, Process32FirstW, Process32NextW, PROCESSENTRY32W, TH32CS_SNAPPROCESS,
};
use windows_sys::Win32::System::ProcessStatus::{K32GetProcessMemoryInfo, PROCESS_MEMORY_COUNTERS};
use windows_sys::Win32::System::Threading::{
    GetProcessTimes, OpenProcess, TerminateProcess, WaitForSingleObject,
    PROCESS_QUERY_LIMITED_INFORMATION, PROCESS_SYNCHRONIZE, PROCESS_TERMINATE,
};

use crate::lock::find_file_lockers;

/// Critical Windows OS process names (lowercase) that must never be terminated.
const CRITICAL_PROCESS_NAMES: &[&str] = &[
    "system",
    "system idle process",
    "registry",
    "memory compression",
    "secure system",
    "ntoskrnl.exe",
    "smss.exe",
    "csrss.exe",
    "wininit.exe",
    "services.exe",
    "lsass.exe",
    "lsm.exe",
    "winlogon.exe",
];

/// Maximum time to wait for a terminated process handle to signal exit so file locks are released.
const TERMINATE_WAIT_MS: u32 = 2_000;

struct HandleGuard(HANDLE);

impl HandleGuard {
    fn new(handle: HANDLE) -> Option<Self> {
        if handle.is_null() || handle == INVALID_HANDLE_VALUE {
            None
        } else {
            Some(Self(handle))
        }
    }

    fn raw(&self) -> HANDLE {
        self.0
    }
}

impl Drop for HandleGuard {
    fn drop(&mut self) {
        if !self.0.is_null() && self.0 != INVALID_HANDLE_VALUE {
            unsafe {
                CloseHandle(self.0);
            }
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProcessInfo {
    pub pid: u32,
    pub parent_pid: u32,
    pub name: String,
    pub cpu_ms: Option<u64>,
    pub memory_bytes: Option<u64>,
}

#[derive(Debug, Clone, Default)]
pub struct ProcessFilter {
    pub pid: Option<u32>,
    pub name: Option<String>,
    pub file_path: Option<PathBuf>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct KillOutcome {
    pub pid: u32,
    pub name: Option<String>,
    pub already_exited: bool,
    pub terminated_pids: Vec<u32>,
    pub failed_children: Vec<(u32, String)>,
}

#[derive(Debug)]
pub enum KillError {
    Protected { pid: u32, reason: String },
    AccessDenied { pid: u32 },
    OsError { pid: u32, source: io::Error },
}

impl KillError {
    pub fn format_axi(&self) -> String {
        match self {
            KillError::Protected { pid, reason } => {
                format!(
                    "[AXI: permission_denied] Refusing to terminate protected PID {pid}: {reason}"
                )
            }
            KillError::AccessDenied { pid } => {
                format!("[AXI: permission_denied] Access denied terminating PID {pid} (process may be elevated or protected by the OS)")
            }
            KillError::OsError { pid, source } => {
                format!("[AXI: process_error] Failed to terminate PID {pid}: {source}")
            }
        }
    }
}

impl fmt::Display for KillError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.format_axi())
    }
}

impl std::error::Error for KillError {}

#[derive(Debug, Clone)]
struct SnapshotEntry {
    pid: u32,
    parent_pid: u32,
    name: String,
}

fn filetime_to_u64(ft: FILETIME) -> u64 {
    ((ft.dwHighDateTime as u64) << 32) | (ft.dwLowDateTime as u64)
}

fn wide_buf_to_string(buf: &[u16]) -> String {
    let len = buf.iter().position(|&c| c == 0).unwrap_or(buf.len());
    String::from_utf16_lossy(&buf[..len])
}

fn snapshot_processes() -> io::Result<Vec<SnapshotEntry>> {
    unsafe {
        let raw_snap = CreateToolhelp32Snapshot(TH32CS_SNAPPROCESS, 0);
        let Some(snap) = HandleGuard::new(raw_snap) else {
            return Err(io::Error::last_os_error());
        };

        let mut entry: PROCESSENTRY32W = zeroed();
        entry.dwSize = size_of::<PROCESSENTRY32W>() as u32;

        if Process32FirstW(snap.raw(), &mut entry) == 0 {
            return Err(io::Error::last_os_error());
        }

        let mut entries = Vec::with_capacity(256);
        loop {
            entries.push(SnapshotEntry {
                pid: entry.th32ProcessID,
                parent_pid: entry.th32ParentProcessID,
                name: wide_buf_to_string(&entry.szExeFile),
            });

            if Process32NextW(snap.raw(), &mut entry) == 0 {
                break;
            }
        }

        Ok(entries)
    }
}

fn query_process_metrics(pid: u32) -> (Option<u64>, Option<u64>) {
    if pid == 0 || pid == 4 {
        return (None, None);
    }
    unsafe {
        let raw_handle = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid);
        let Some(handle) = HandleGuard::new(raw_handle) else {
            // Do not fail listing on ERROR_ACCESS_DENIED or exited processes.
            return (None, None);
        };

        let mut creation: FILETIME = zeroed();
        let mut exit: FILETIME = zeroed();
        let mut kernel: FILETIME = zeroed();
        let mut user: FILETIME = zeroed();
        let cpu_ms = if GetProcessTimes(
            handle.raw(),
            &mut creation,
            &mut exit,
            &mut kernel,
            &mut user,
        ) != 0
        {
            let total_100ns = filetime_to_u64(kernel).saturating_add(filetime_to_u64(user));
            Some(total_100ns / 10_000)
        } else {
            None
        };

        let mut pmc: PROCESS_MEMORY_COUNTERS = zeroed();
        pmc.cb = size_of::<PROCESS_MEMORY_COUNTERS>() as u32;
        let memory_bytes = if K32GetProcessMemoryInfo(
            handle.raw(),
            &mut pmc,
            size_of::<PROCESS_MEMORY_COUNTERS>() as u32,
        ) != 0
        {
            Some(pmc.WorkingSetSize as u64)
        } else {
            None
        };

        (cpu_ms, memory_bytes)
    }
}

/// Enumerates running OS processes using Win32 Toolhelp32, optionally filtered by exact PID,
/// case-insensitive name substring, or file path (reusing Restart Manager `find_file_lockers`).
pub fn list_processes(filter: &ProcessFilter) -> io::Result<Vec<ProcessInfo>> {
    let locker_pids: Option<HashSet<u32>> = match &filter.file_path {
        Some(path) => {
            let lockers = find_file_lockers(path);
            if lockers.is_empty() {
                return Ok(Vec::new());
            }
            Some(lockers.into_iter().map(|l| l.pid).collect())
        }
        None => None,
    };

    let name_needle = filter
        .name
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_ascii_lowercase);

    let mut entries = snapshot_processes()?;
    entries.sort_by_key(|e| e.pid);

    let mut results = Vec::new();
    for entry in entries {
        if let Some(target_pid) = filter.pid {
            if entry.pid != target_pid {
                continue;
            }
        }
        if let Some(ref pids) = locker_pids {
            if !pids.contains(&entry.pid) {
                continue;
            }
        }
        if let Some(ref needle) = name_needle {
            if !entry.name.to_ascii_lowercase().contains(needle) {
                continue;
            }
        }

        let (cpu_ms, memory_bytes) = query_process_metrics(entry.pid);
        results.push(ProcessInfo {
            pid: entry.pid,
            parent_pid: entry.parent_pid,
            name: entry.name,
            cpu_ms,
            memory_bytes,
        });
    }

    Ok(results)
}

/// Formats a slice of `ProcessInfo` into a compact, deterministic aligned table.
pub fn format_process_table(processes: &[ProcessInfo]) -> String {
    if processes.is_empty() {
        return "(no matching processes)\n".to_string();
    }

    let mut out = String::with_capacity(processes.len() * 64 + 64);
    out.push_str(&format!(
        "{:<8} {:<8} {:>10} {:>10}  {}\n",
        "PID", "PPID", "CPU_MS", "MEM_MB", "NAME"
    ));
    for p in processes {
        let cpu = match p.cpu_ms {
            Some(ms) => ms.to_string(),
            None => "-".to_string(),
        };
        let mem = match p.memory_bytes {
            Some(bytes) => format!("{:.1}", bytes as f64 / (1024.0 * 1024.0)),
            None => "-".to_string(),
        };
        out.push_str(&format!(
            "{:<8} {:<8} {:>10} {:>10}  {}\n",
            p.pid, p.parent_pid, cpu, mem, p.name
        ));
    }
    out
}

fn is_critical_process_name(name: &str) -> bool {
    let lower = name.trim().to_ascii_lowercase();
    CRITICAL_PROCESS_NAMES.contains(&lower.as_str())
}

fn check_protected_pid(
    pid: u32,
    name: Option<&str>,
    protected_pids: &[u32],
) -> Result<(), KillError> {
    if pid == 0 {
        return Err(KillError::Protected {
            pid,
            reason: "Windows System Idle Process (PID 0)".to_string(),
        });
    }
    if pid == 4 {
        return Err(KillError::Protected {
            pid,
            reason: "Windows System process (PID 4)".to_string(),
        });
    }
    if pid == std::process::id() {
        return Err(KillError::Protected {
            pid,
            reason: "active axish process".to_string(),
        });
    }
    if protected_pids.contains(&pid) {
        return Err(KillError::Protected {
            pid,
            reason: "active axish daemon or MCP session".to_string(),
        });
    }
    if let Some(n) = name {
        if is_critical_process_name(n) {
            return Err(KillError::Protected {
                pid,
                reason: format!("critical Windows OS process ({n})"),
            });
        }
    }
    Ok(())
}

fn collect_descendants(root_pid: u32, entries: &[SnapshotEntry]) -> Vec<SnapshotEntry> {
    let mut children_by_parent: HashMap<u32, Vec<&SnapshotEntry>> = HashMap::new();
    for entry in entries {
        if entry.pid != entry.parent_pid {
            children_by_parent
                .entry(entry.parent_pid)
                .or_default()
                .push(entry);
        }
    }

    let mut visited = HashSet::new();
    visited.insert(root_pid);
    let mut queue = VecDeque::new();
    queue.push_back(root_pid);
    let mut descendants = Vec::new();

    while let Some(current) = queue.pop_front() {
        if let Some(children) = children_by_parent.get(&current) {
            for child in children {
                if visited.insert(child.pid) {
                    descendants.push((*child).clone());
                    queue.push_back(child.pid);
                }
            }
        }
    }

    descendants
}

enum TerminateSingle {
    Terminated,
    AlreadyExited,
}

fn terminate_single_pid(pid: u32) -> Result<TerminateSingle, KillError> {
    unsafe {
        let raw_handle = OpenProcess(PROCESS_TERMINATE | PROCESS_SYNCHRONIZE, 0, pid);
        let Some(handle) = HandleGuard::new(raw_handle) else {
            let err = io::Error::last_os_error();
            return match err.raw_os_error().map(|c| c as u32) {
                Some(ERROR_INVALID_PARAMETER) => Ok(TerminateSingle::AlreadyExited),
                Some(ERROR_ACCESS_DENIED) => Err(KillError::AccessDenied { pid }),
                _ => Err(KillError::OsError { pid, source: err }),
            };
        };

        if TerminateProcess(handle.raw(), 1) == 0 {
            let err = io::Error::last_os_error();
            // Process may have exited concurrently right before TerminateProcess ran.
            if WaitForSingleObject(handle.raw(), 0) == WAIT_OBJECT_0 {
                return Ok(TerminateSingle::AlreadyExited);
            }
            return match err.raw_os_error().map(|c| c as u32) {
                Some(ERROR_ACCESS_DENIED) => Err(KillError::AccessDenied { pid }),
                _ => Err(KillError::OsError { pid, source: err }),
            };
        }

        let _ = WaitForSingleObject(handle.raw(), TERMINATE_WAIT_MS);
        Ok(TerminateSingle::Terminated)
    }
}

/// Terminates an OS process (and optionally its child tree) after enforcing protection guardrails.
/// Always blocks PID 0, PID 4, critical Windows OS processes, the current process, and any PID
/// listed in `protected_pids`.
pub fn kill_process(
    pid: u32,
    tree: bool,
    protected_pids: &[u32],
) -> Result<KillOutcome, KillError> {
    // Fast-path PID guardrail check before taking a snapshot.
    check_protected_pid(pid, None, protected_pids)?;

    let entries = snapshot_processes().map_err(|source| KillError::OsError { pid, source })?;
    let target = entries.iter().find(|e| e.pid == pid).cloned();

    let Some(target) = target else {
        return Ok(KillOutcome {
            pid,
            name: None,
            already_exited: true,
            terminated_pids: Vec::new(),
            failed_children: Vec::new(),
        });
    };

    check_protected_pid(pid, Some(&target.name), protected_pids)?;

    let descendants = if tree {
        let desc = collect_descendants(pid, &entries);
        for child in &desc {
            check_protected_pid(child.pid, Some(&child.name), protected_pids)?;
        }
        desc
    } else {
        Vec::new()
    };

    let mut terminated_pids = Vec::new();
    let mut failed_children = Vec::new();

    match terminate_single_pid(pid)? {
        TerminateSingle::AlreadyExited => {
            if descendants.is_empty() {
                return Ok(KillOutcome {
                    pid,
                    name: Some(target.name),
                    already_exited: true,
                    terminated_pids,
                    failed_children,
                });
            }
        }
        TerminateSingle::Terminated => {
            terminated_pids.push(pid);
        }
    }

    for child in descendants {
        match terminate_single_pid(child.pid) {
            Ok(TerminateSingle::Terminated) => terminated_pids.push(child.pid),
            Ok(TerminateSingle::AlreadyExited) => {}
            Err(err) => failed_children.push((child.pid, err.format_axi())),
        }
    }

    let already_exited = terminated_pids.is_empty() && failed_children.is_empty();
    Ok(KillOutcome {
        pid,
        name: Some(target.name),
        already_exited,
        terminated_pids,
        failed_children,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::job::JobGuard;
    use std::process::{Command, Stdio};
    use std::thread;
    use std::time::{Duration, Instant};

    #[test]
    fn list_processes_finds_current_pid_with_metrics() {
        let my_pid = std::process::id();
        let list = list_processes(&ProcessFilter {
            pid: Some(my_pid),
            ..Default::default()
        })
        .expect("list_processes should succeed");
        assert_eq!(list.len(), 1);
        let me = &list[0];
        assert_eq!(me.pid, my_pid);
        assert!(!me.name.is_empty());
        assert!(me.cpu_ms.is_some(), "expected cpu_ms for own process");
        assert!(
            me.memory_bytes.unwrap_or(0) > 0,
            "expected positive memory_bytes for own process"
        );
    }

    #[test]
    fn list_processes_filters_by_name_case_insensitively() {
        let my_pid = std::process::id();
        let me = list_processes(&ProcessFilter {
            pid: Some(my_pid),
            ..Default::default()
        })
        .unwrap()
        .pop()
        .unwrap();
        let upper_needle = me.name.to_ascii_uppercase();
        let matches = list_processes(&ProcessFilter {
            name: Some(upper_needle),
            ..Default::default()
        })
        .unwrap();
        assert!(
            matches.iter().any(|p| p.pid == my_pid),
            "expected own pid {my_pid} in name-filtered list"
        );
    }

    #[test]
    fn list_processes_filters_by_locked_file_path() {
        let dir = std::env::temp_dir().join(format!("axish-proclock-{}", std::process::id()));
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

        let lockers = list_processes(&ProcessFilter {
            file_path: Some(locked_file.clone()),
            ..Default::default()
        })
        .unwrap();
        assert!(
            lockers.iter().any(|p| p.pid == holder_pid),
            "expected holder pid {holder_pid} in file_path-filtered list, got: {lockers:?}"
        );

        drop(job);
        let _ = child.wait();
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn kill_process_terminates_external_process_and_handles_already_exited() {
        let mut child = Command::new("ping")
            .args(["-n", "30", "127.0.0.1"])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .unwrap();
        let pid = child.id();

        let outcome = kill_process(pid, false, &[]).expect("kill_process should stop child");
        assert!(!outcome.already_exited);
        assert_eq!(outcome.terminated_pids, vec![pid]);

        let status = child.wait().unwrap();
        assert!(!status.success());

        let second = kill_process(pid, false, &[]).expect("killing exited pid returns ok");
        assert!(second.already_exited);
    }

    #[test]
    fn kill_process_blocks_protected_pids() {
        for pid in [0u32, 4u32, std::process::id()] {
            let err = kill_process(pid, false, &[]).unwrap_err();
            assert!(
                matches!(err, KillError::Protected { .. }),
                "expected Protected error for PID {pid}, got {err:?}"
            );
            assert!(err.format_axi().starts_with("[AXI: permission_denied]"));
        }

        let err = kill_process(999_999, false, &[999_999]).unwrap_err();
        assert!(matches!(err, KillError::Protected { .. }));
    }

    #[test]
    fn format_process_table_handles_missing_metrics_and_empty_list() {
        assert_eq!(format_process_table(&[]), "(no matching processes)\n");

        let table = format_process_table(&[
            ProcessInfo {
                pid: 4,
                parent_pid: 0,
                name: "System".to_string(),
                cpu_ms: None,
                memory_bytes: None,
            },
            ProcessInfo {
                pid: 1234,
                parent_pid: 500,
                name: "node.exe".to_string(),
                cpu_ms: Some(42),
                memory_bytes: Some(10 * 1024 * 1024),
            },
        ]);
        assert!(table.contains("PID"));
        assert!(table.contains("System"));
        assert!(table.contains("-"));
        assert!(table.contains("node.exe"));
        assert!(table.contains("10.0"));
    }
}
