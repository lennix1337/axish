use std::collections::BTreeMap;
use std::env;
use std::io::{self, Read, Write};
use std::ffi::OsStr;
use std::os::windows::ffi::OsStrExt;
use std::os::windows::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::ptr;
use std::thread;
use std::time::{Duration, Instant};

use windows_sys::Win32::Foundation::CloseHandle;
use windows_sys::Win32::System::Threading::{
    CreateProcessW, CREATE_BREAKAWAY_FROM_JOB, CREATE_NEW_PROCESS_GROUP, DETACHED_PROCESS,
    PROCESS_INFORMATION, STARTUPINFOW,
};

use crate::job::JobGuard;

const CREATE_NO_WINDOW: u32 = 0x0800_0000;

/// Spawns a detached background process with `bInheritHandles = FALSE` so it never holds the
/// caller's stdout/stderr pipes open, attempting `CREATE_BREAKAWAY_FROM_JOB` when permitted.
pub fn spawn_detached_no_inherit(exe: &Path, args: &[&str]) -> io::Result<()> {
    let mut cmdline = format!("\"{}\"", exe.display());
    for a in args {
        cmdline.push(' ');
        if a.contains(' ') || a.contains('"') {
            cmdline.push('"');
            cmdline.push_str(&a.replace('"', "\\\""));
            cmdline.push('"');
        } else {
            cmdline.push_str(a);
        }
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

        let base_flags = DETACHED_PROCESS | CREATE_NEW_PROCESS_GROUP;
        let ok = CreateProcessW(
            wide_exe.as_ptr(),
            wide_cmd.as_mut_ptr(),
            ptr::null(),
            ptr::null(),
            0, // bInheritHandles = FALSE: never inherit caller's pipe handles
            base_flags | CREATE_BREAKAWAY_FROM_JOB,
            ptr::null(),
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
                ptr::null(),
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
    pub duration_ms: u128,
}

/// Resolves an executable on PATH while skipping any directory containing our own shim binary.
pub fn resolve_real_binary(name: &str) -> Option<PathBuf> {
    let path_var = env::var_os("PATH");
    resolve_real_binary_with_path(name, path_var.as_deref())
}

pub fn resolve_real_binary_with_path(
    name: &str,
    path_var: Option<&std::ffi::OsStr>,
) -> Option<PathBuf> {
    let self_exe = env::current_exe().ok().and_then(|p| std::fs::canonicalize(p).ok());
    let self_dir = self_exe.as_ref().and_then(|p| p.parent().map(|d| d.to_path_buf()));
    let self_len = self_exe
        .as_ref()
        .and_then(|p| std::fs::metadata(p).ok())
        .map(|m| m.len());

    let candidate_path = Path::new(name);
    if candidate_path.components().count() > 1 {
        if let Ok(canon) = std::fs::canonicalize(candidate_path) {
            if !is_self_binary(&canon, self_exe.as_ref(), self_len) {
                return Some(canon);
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
                if let Ok(canon) = std::fs::canonicalize(&full) {
                    if is_self_binary(&canon, self_exe.as_ref(), self_len) {
                        continue;
                    }
                    return Some(canon);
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

pub fn run_command(
    program: &str,
    args: &[String],
    cwd: Option<&Path>,
    env_overrides: Option<&BTreeMap<String, String>>,
    stdin_data: Option<&[u8]>,
    timeout: Duration,
) -> io::Result<ExecResult> {
    let start = Instant::now();
    let job = JobGuard::new()?;

    let resolved = resolve_real_binary(program)
        .map(|p| p.to_string_lossy().into_owned())
        .unwrap_or_else(|| program.to_string());

    let mut cmd = Command::new(&resolved);
    cmd.args(args)
        .creation_flags(CREATE_NO_WINDOW)
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .env("NO_COLOR", "1")
        .env("FORCE_COLOR", "0")
        .env("CLICOLOR", "0")
        .env("TERM", "dumb")
        .env("PYTHONUTF8", "1")
        .env("PYTHONIOENCODING", "utf-8");

    if stdin_data.is_some() {
        cmd.stdin(Stdio::piped());
    } else {
        cmd.stdin(Stdio::null());
    }

    if let Some(dir) = cwd {
        cmd.current_dir(dir);
    }

    if let Some(envs) = env_overrides {
        for (k, v) in envs {
            cmd.env(k, v);
        }
    }

    let mut child = cmd.spawn()?;
    let _ = job.assign(&child);

    let in_handle = if let Some(bytes) = stdin_data {
        let mut in_pipe = child.stdin.take().expect("stdin piped");
        let owned = bytes.to_vec();
        Some(thread::spawn(move || {
            let _ = in_pipe.write_all(&owned);
            let _ = in_pipe.flush();
        }))
    } else {
        None
    };

    let mut out_pipe = child.stdout.take().expect("stdout piped");
    let mut err_pipe = child.stderr.take().expect("stderr piped");

    let out_handle = thread::spawn(move || {
        let mut buf = Vec::new();
        let _ = out_pipe.read_to_end(&mut buf);
        buf
    });

    let err_handle = thread::spawn(move || {
        let mut buf = Vec::new();
        let _ = err_pipe.read_to_end(&mut buf);
        buf
    });

    let mut timed_out = false;
    let exit_code = loop {
        if let Some(status) = child.try_wait()? {
            break status.code().unwrap_or(1);
        }
        if start.elapsed() >= timeout {
            timed_out = true;
            let _ = job.terminate_tree(124);
            drop(job);
            let _ = child.wait();
            break 124;
        }
        thread::sleep(Duration::from_millis(2));
    };

    if let Some(h) = in_handle {
        let _ = h.join();
    }
    let stdout = out_handle.join().unwrap_or_default();
    let stderr = err_handle.join().unwrap_or_default();

    Ok(ExecResult {
        exit_code,
        stdout,
        stderr,
        timed_out,
        duration_ms: start.elapsed().as_millis(),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn resolves_real_system_binary() {
        let cmd_path = resolve_real_binary("cmd").expect("cmd.exe found");
        assert!(cmd_path.to_string_lossy().to_ascii_lowercase().ends_with("cmd.exe"));
    }

    #[test]
    fn skips_shim_copy_even_when_first_on_path() {
        let shim_dir = std::env::temp_dir().join(format!("axish-shim-guard-{}", std::process::id()));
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

        let resolved = resolve_real_binary_with_path("cmd", Some(&joined)).expect("real cmd.exe resolved");
        let _ = std::fs::remove_dir_all(&shim_dir);
        assert_ne!(
            resolved.parent().map(|p| p.to_path_buf()),
            Some(std::fs::canonicalize(&shim_dir).unwrap_or(shim_dir))
        );
        assert!(resolved.to_string_lossy().to_ascii_lowercase().ends_with("cmd.exe"));
    }
}
