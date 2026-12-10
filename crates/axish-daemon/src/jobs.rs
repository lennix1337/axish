//! Background jobs: long-running processes (dev servers, watchers) that outlive one `exec` call.
//!
//! Each job runs under its own detached supervisor process (`axish --job-host <dir> <id>`), so
//! a daemon restart or an `axish` upgrade does not stop it. The supervisor owns the job's Job
//! Object (whole process tree killed on `kill`, on main-process exit, or if the supervisor
//! dies) and streams merged stdout/stderr into `<id>.log`.
//!
//! Files per job in the jobs directory:
//! - `<id>.json`: state record (written atomically by daemon and supervisor).
//! - `<id>.spec.json`: program, args, and cwd; the supervisor deletes it once read. The
//!   environment never touches disk: it travels in the supervisor's process environment block.
//! - `<id>.log`: merged output.
//! - `<id>.lock`: held exclusively by a live supervisor; an openable lock means it is gone.
//! - `<id>.kill`: kill request the supervisor polls for.

use std::fs::{self, File, OpenOptions};
use std::io::{self, Read, Write};
use std::os::windows::fs::OpenOptionsExt;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use axish_builtins::LineMatcher;
use axish_core::axi::{clean_output, default_data_dir};
use axish_win32::runner::{spawn_detached_with_env, spawn_piped_in_job, ProcessHandle};
use serde::{Deserialize, Serialize};

use crate::shell::BackgroundPlan;

/// A job log stops growing past this size; the child keeps running and its pipes keep draining.
const MAX_JOB_LOG_BYTES: u64 = 64 * 1024 * 1024;
/// Finished jobs kept for `list`/`output` before the oldest are removed.
const MAX_FINISHED_JOBS: usize = 32;
/// Finished jobs older than this are removed.
const FINISHED_JOB_TTL: Duration = Duration::from_secs(24 * 3600);
/// A job still `starting` after this long without a live supervisor is reported as lost.
const START_GRACE: Duration = Duration::from_secs(10);
/// Supervisor poll interval for the kill request.
const KILL_POLL_MS: u32 = 50;
/// Most lines one `output` call returns.
pub const MAX_OUTPUT_LINES: usize = 200;
pub const DEFAULT_TAIL_LINES: usize = 40;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum JobStatus {
    Starting,
    Running,
    Exited,
    Killed,
    Failed,
    /// The supervisor disappeared without recording an end state.
    Lost,
}

impl JobStatus {
    fn is_live(self) -> bool {
        matches!(self, JobStatus::Starting | JobStatus::Running)
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct JobRecord {
    id: String,
    command: String,
    cwd: String,
    #[serde(default)]
    pid: u32,
    started_ms: u64,
    status: JobStatus,
    #[serde(default)]
    exit_code: Option<i32>,
    #[serde(default)]
    ended_ms: Option<u64>,
    /// Process (an `axish --mcp` session) whose exit ends this job; `None` keeps it running.
    #[serde(default)]
    owner_pid: Option<u32>,
    /// Why a job was killed when it was not an explicit `kill`.
    #[serde(default)]
    reason: Option<String>,
}

#[derive(Debug, Serialize, Deserialize)]
struct JobSpec {
    program: String,
    args: Vec<String>,
    cwd: PathBuf,
}

fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis() as u64
}

fn file(dir: &Path, id: &str, ext: &str) -> PathBuf {
    dir.join(format!("{id}.{ext}"))
}

fn write_record(dir: &Path, rec: &JobRecord) -> io::Result<()> {
    let tmp = file(dir, &rec.id, "json.tmp");
    fs::write(&tmp, serde_json::to_vec(rec).map_err(io::Error::other)?)?;
    fs::rename(&tmp, file(dir, &rec.id, "json"))
}

fn read_record(dir: &Path, id: &str) -> Option<JobRecord> {
    // A concurrent rename can make one read fail; retry briefly.
    for _ in 0..5 {
        if let Ok(bytes) = fs::read(file(dir, id, "json")) {
            if let Ok(rec) = serde_json::from_slice(&bytes) {
                return Some(rec);
            }
        }
        thread::sleep(Duration::from_millis(10));
    }
    None
}

/// True while a supervisor holds the job's exclusive lock file.
fn host_alive(dir: &Path, id: &str) -> bool {
    match OpenOptions::new()
        .write(true)
        .share_mode(0)
        .open(file(dir, id, "lock"))
    {
        Ok(_) => false,
        Err(e) => e.raw_os_error() == Some(32), // ERROR_SHARING_VIOLATION
    }
}

/// Status as seen now: a live status without a live supervisor becomes `Lost`.
fn effective_status(dir: &Path, rec: &JobRecord) -> JobStatus {
    if !rec.status.is_live() || host_alive(dir, &rec.id) {
        return rec.status;
    }
    // Re-read: the supervisor may have written its end state and released the lock meanwhile.
    if let Some(fresh) = read_record(dir, &rec.id) {
        if !fresh.status.is_live() {
            return fresh.status;
        }
    }
    let age = Duration::from_millis(now_ms().saturating_sub(rec.started_ms));
    if rec.status == JobStatus::Starting && age < START_GRACE {
        JobStatus::Starting
    } else {
        JobStatus::Lost
    }
}

fn job_number(id: &str) -> Option<u64> {
    id.strip_prefix('j')?.parse().ok()
}

fn truncate(s: &str, max: usize) -> String {
    s.chars().take(max).collect()
}

pub struct JobRegistry {
    dir: PathBuf,
    /// Serializes id allocation within this daemon; `create_new` guards across processes.
    alloc: Mutex<()>,
}

impl JobRegistry {
    pub fn new() -> Self {
        Self::with_dir(default_data_dir().join("jobs"))
    }

    pub fn with_dir(dir: PathBuf) -> Self {
        Self {
            dir,
            alloc: Mutex::new(()),
        }
    }

    fn ids(&self) -> Vec<String> {
        let mut nums: Vec<u64> = fs::read_dir(&self.dir)
            .into_iter()
            .flatten()
            .flatten()
            .filter_map(|e| {
                let name = e.file_name().to_string_lossy().into_owned();
                job_number(name.strip_suffix(".json")?)
            })
            .collect();
        nums.sort_unstable();
        nums.into_iter().map(|n| format!("j{n}")).collect()
    }

    /// Removes finished jobs past the TTL and the oldest beyond `MAX_FINISHED_JOBS`.
    fn gc(&self) {
        let mut finished: Vec<JobRecord> = Vec::new();
        for id in self.ids() {
            let Some(rec) = read_record(&self.dir, &id) else {
                continue;
            };
            if effective_status(&self.dir, &rec).is_live() {
                continue;
            }
            let ended = rec.ended_ms.unwrap_or(rec.started_ms);
            if Duration::from_millis(now_ms().saturating_sub(ended)) > FINISHED_JOB_TTL {
                self.remove_files(&rec.id);
            } else {
                finished.push(rec);
            }
        }
        if finished.len() > MAX_FINISHED_JOBS {
            finished.sort_by_key(|r| r.ended_ms.unwrap_or(r.started_ms));
            for rec in &finished[..finished.len() - MAX_FINISHED_JOBS] {
                self.remove_files(&rec.id);
            }
        }
    }

    fn remove_files(&self, id: &str) {
        for ext in ["log", "kill", "lock", "spec.json", "json.tmp", "json"] {
            let _ = fs::remove_file(file(&self.dir, id, ext));
        }
    }

    /// Claims the next free id by creating its record with `create_new`.
    fn claim(
        &self,
        command: &str,
        cwd: &Path,
        owner_pid: Option<u32>,
    ) -> Result<JobRecord, String> {
        let _guard = self.alloc.lock().unwrap();
        let mut n = self.ids().last().and_then(|id| job_number(id)).unwrap_or(0) + 1;
        loop {
            let id = format!("j{n}");
            match OpenOptions::new()
                .write(true)
                .create_new(true)
                .open(file(&self.dir, &id, "json"))
            {
                Ok(_) => {
                    let rec = JobRecord {
                        id,
                        command: command.to_string(),
                        cwd: cwd.display().to_string(),
                        pid: 0,
                        started_ms: now_ms(),
                        status: JobStatus::Starting,
                        exit_code: None,
                        ended_ms: None,
                        owner_pid,
                        reason: None,
                    };
                    write_record(&self.dir, &rec).map_err(|e| format!("write job record: {e}"))?;
                    return Ok(rec);
                }
                Err(e) if e.kind() == io::ErrorKind::AlreadyExists => n += 1,
                Err(e) => return Err(format!("create job record: {e}")),
            }
        }
    }

    /// Starts `plan` under a detached supervisor and waits up to `wait` for `wait_for` to match a
    /// line (or for the job to end). With `owner_pid`, the job ends when that process exits.
    /// Returns the status text for the agent.
    pub fn start(
        &self,
        command: &str,
        plan: &BackgroundPlan,
        wait_for: Option<&str>,
        wait: Duration,
        owner_pid: Option<u32>,
    ) -> Result<String, String> {
        let matcher = wait_for
            .map(|p| LineMatcher::new(p, false).map_err(|e| format!("invalid wait_for: {e}")))
            .transpose()?;
        fs::create_dir_all(&self.dir).map_err(|e| format!("create {}: {e}", self.dir.display()))?;
        self.gc();

        let mut rec = self.claim(command, &plan.cwd, owner_pid)?;
        let id = rec.id.clone();
        let spec = JobSpec {
            program: plan.program.clone(),
            args: plan.args.clone(),
            cwd: plan.cwd.clone(),
        };
        let spawn = fs::write(
            file(&self.dir, &id, "spec.json"),
            serde_json::to_vec(&spec).map_err(|e| e.to_string())?,
        )
        .map_err(|e| format!("write job spec: {e}"))
        .and_then(|()| {
            let exe = std::env::current_exe().map_err(|e| format!("current_exe: {e}"))?;
            let dir = self.dir.to_string_lossy().into_owned();
            spawn_detached_with_env(&exe, &["--job-host", &dir, &id], Some(&plan.env))
                .map_err(|e| format!("spawn job supervisor: {e}"))
        });
        if let Err(e) = spawn {
            let _ = fs::remove_file(file(&self.dir, &id, "spec.json"));
            rec.status = JobStatus::Failed;
            rec.ended_ms = Some(now_ms());
            let _ = write_record(&self.dir, &rec);
            return Err(e);
        }

        let deadline = Instant::now() + wait;
        let mut ready_note = String::new();
        loop {
            let rec = read_record(&self.dir, &id);
            let status = rec
                .as_ref()
                .map_or(JobStatus::Lost, |r| effective_status(&self.dir, r));
            if let Some(m) = &matcher {
                if let Some(hit) = self.lines(&id).iter().find(|l| m.is_match(l)) {
                    ready_note = format!("[AXI: ready — matched: {}]\n", truncate(hit, 160));
                    break;
                }
            }
            // Without wait_for, return once the job runs (pid known) and the wait is over, or
            // as soon as it ends.
            if !status.is_live() {
                break;
            }
            if Instant::now() >= deadline {
                if let Some(p) = wait_for {
                    ready_note = format!(
                        "[AXI: wait_for {p:?} not matched after {}ms; job still running]\n",
                        wait.as_millis()
                    );
                }
                break;
            }
            thread::sleep(Duration::from_millis(50));
        }

        let mut text = self.render(&id, None, DEFAULT_TAIL_LINES)?;
        text.push_str(&ready_note);
        if read_record(&self.dir, &id).is_some_and(|r| effective_status(&self.dir, &r).is_live()) {
            text.push_str(&format!(
                "[AXI: poll with job output {id} since_line=<n>; stop with job kill {id}]\n"
            ));
        }
        Ok(text)
    }

    fn lines(&self, id: &str) -> Vec<String> {
        let raw = fs::read(file(&self.dir, id, "log")).unwrap_or_default();
        clean_output(&raw).lines().map(str::to_string).collect()
    }

    fn record(&self, id: &str) -> Result<JobRecord, String> {
        let id = id.trim();
        job_number(id)
            .and_then(|_| read_record(&self.dir, id))
            .ok_or_else(|| format!("unknown job id: {id} (see job list)"))
    }

    pub fn output(
        &self,
        id: &str,
        since_line: Option<usize>,
        tail: Option<usize>,
    ) -> Result<String, String> {
        let rec = self.record(id)?;
        self.render(&rec.id, since_line, tail.unwrap_or(DEFAULT_TAIL_LINES))
    }

    /// Kills one job (or every live job for `all`) and waits for its supervisor to confirm.
    pub fn kill(&self, id: &str) -> Result<String, String> {
        if id.trim() == "all" {
            let mut out = String::new();
            for jid in self.ids() {
                if let Some(rec) = read_record(&self.dir, &jid) {
                    if effective_status(&self.dir, &rec).is_live() {
                        out.push_str(self.kill(&jid)?.lines().next().unwrap_or_default());
                        out.push('\n');
                    }
                }
            }
            if out.is_empty() {
                out.push_str("(no running jobs)\n");
            }
            return Ok(out);
        }

        let rec = self.record(id)?;
        if effective_status(&self.dir, &rec).is_live() {
            File::create(file(&self.dir, &rec.id, "kill"))
                .map_err(|e| format!("request kill: {e}"))?;
            let deadline = Instant::now() + Duration::from_secs(5);
            while Instant::now() < deadline {
                let still_live = read_record(&self.dir, &rec.id)
                    .is_some_and(|r| effective_status(&self.dir, &r).is_live());
                if !still_live {
                    break;
                }
                thread::sleep(Duration::from_millis(25));
            }
        }
        self.render(&rec.id, None, 10)
    }

    /// Number of jobs whose supervisor is alive.
    pub fn live_count(&self) -> usize {
        self.ids()
            .iter()
            .filter_map(|id| read_record(&self.dir, id))
            .filter(|r| effective_status(&self.dir, r).is_live())
            .count()
    }

    pub fn list(&self) -> String {
        let mut out = String::new();
        for id in self.ids() {
            if let Some(rec) = read_record(&self.dir, &id) {
                out.push_str(&self.header(&rec, self.lines(&id).len()));
                out.push_str(&format!(" cwd={}\n", rec.cwd));
            }
        }
        if out.is_empty() {
            out.push_str("(no background jobs)\n");
        }
        out
    }

    fn header(&self, rec: &JobRecord, line_count: usize) -> String {
        let status = effective_status(&self.dir, rec);
        let state = match status {
            JobStatus::Exited => format!("exited {}", rec.exit_code.unwrap_or(-1)),
            JobStatus::Killed if rec.reason.is_some() => {
                format!("killed ({})", rec.reason.as_deref().unwrap_or_default())
            }
            other => serde_json::to_value(other)
                .ok()
                .and_then(|v| v.as_str().map(str::to_string))
                .unwrap_or_default(),
        };
        let end = if status.is_live() {
            now_ms()
        } else {
            rec.ended_ms.unwrap_or_else(now_ms)
        };
        format!(
            "[AXI: job {} · {state} · pid {} · {:.1}s · {line_count} lines · {}]",
            rec.id,
            rec.pid,
            end.saturating_sub(rec.started_ms) as f64 / 1000.0,
            truncate(&rec.command, 80)
        )
    }

    /// Renders the header plus either lines after `since_line` (capped) or the last `tail` lines.
    fn render(&self, id: &str, since_line: Option<usize>, tail: usize) -> Result<String, String> {
        let rec = self.record(id)?;
        let lines = self.lines(id);
        let total = lines.len();
        let (start, end) = match since_line {
            Some(n) => {
                let s = n.min(total);
                (s, (s + MAX_OUTPUT_LINES).min(total))
            }
            None => (total.saturating_sub(tail.min(MAX_OUTPUT_LINES)), total),
        };
        let mut out = self.header(&rec, total);
        out.push('\n');
        if start > 0 && since_line.is_none() {
            out.push_str(&format!("[AXI: showing lines {}..{total}]\n", start + 1));
        }
        for line in &lines[start..end] {
            out.push_str(line);
            out.push('\n');
        }
        if end < total {
            out.push_str(&format!(
                "[AXI: {} more lines -> job output {id} since_line={end}]\n",
                total - end
            ));
        }
        Ok(out)
    }
}

impl Default for JobRegistry {
    fn default() -> Self {
        Self::new()
    }
}

/// Entry point of `axish --job-host <dir> <id>`: runs one job to completion and records its end.
pub fn run_job_host(dir: &Path, id: &str) -> io::Result<()> {
    // Held for the supervisor's whole life: readers treat an openable lock as "supervisor gone".
    let _lock = OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(true)
        .share_mode(0)
        .open(file(dir, id, "lock"))?;
    let spec_path = file(dir, id, "spec.json");
    let spec: JobSpec = serde_json::from_slice(&fs::read(&spec_path)?).map_err(io::Error::other)?;
    // The spec holds the caller's environment: keep it on disk no longer than needed.
    let _ = fs::remove_file(&spec_path);
    let mut rec = read_record(dir, id)
        .ok_or_else(|| io::Error::new(io::ErrorKind::NotFound, format!("job record {id}")))?;
    let log = Arc::new(Mutex::new(File::create(file(dir, id, "log"))?));

    // A job owned by an agent session ends with it, so a forgotten dev server cannot leak.
    let owner = match rec.owner_pid {
        Some(pid) => match ProcessHandle::open_for_wait(pid) {
            Some(handle) => Some(handle),
            None => {
                rec.status = JobStatus::Killed;
                rec.reason = Some("session ended".to_string());
                rec.ended_ms = Some(now_ms());
                return write_record(dir, &rec);
            }
        },
        None => None,
    };

    let mut spawned = match spawn_piped_in_job(
        &spec.program,
        &spec.args,
        Some(&spec.cwd),
        None, // the supervisor's own environment is the job's environment
        false,
        true,
    ) {
        Ok(s) => s,
        Err(e) => {
            let _ = writeln!(
                log.lock().unwrap(),
                "[AXI: spawn_error] {}: {e}",
                spec.program
            );
            rec.status = JobStatus::Failed;
            rec.exit_code = Some(127);
            rec.ended_ms = Some(now_ms());
            return write_record(dir, &rec);
        }
    };
    rec.pid = spawned.process.pid();
    rec.status = JobStatus::Running;
    write_record(dir, &rec)?;

    let mut readers = vec![pump_to_log(spawned.stdout, log.clone())];
    if let Some(err) = spawned.stderr.take() {
        readers.push(pump_to_log(err, log));
    }

    let kill_path = file(dir, id, "kill");
    loop {
        if spawned.process.wait_ms(KILL_POLL_MS) {
            rec.status = JobStatus::Exited;
            rec.exit_code = Some(spawned.process.exit_code());
            break;
        }
        let session_ended = owner.as_ref().is_some_and(|o| o.wait_ms(0));
        if session_ended || kill_path.exists() {
            let _ = spawned.job.terminate_tree(1);
            let _ = spawned.process.wait_ms(2000);
            rec.status = JobStatus::Killed;
            if session_ended {
                rec.reason = Some("session ended".to_string());
            }
            break;
        }
    }
    // The job ends with its main process: stop leftover children so nothing leaks.
    let _ = spawned.job.terminate_tree(1);
    for r in readers {
        let _ = r.join();
    }
    rec.ended_ms = Some(now_ms());
    write_record(dir, &rec)?;
    let _ = fs::remove_file(kill_path);
    Ok(())
}

fn pump_to_log(mut src: File, log: Arc<Mutex<File>>) -> thread::JoinHandle<()> {
    thread::spawn(move || {
        let mut buf = [0u8; 8192];
        let mut written: u64 = 0;
        loop {
            match src.read(&mut buf) {
                Ok(0) | Err(_) => break,
                Ok(n) => {
                    if written < MAX_JOB_LOG_BYTES {
                        let mut f = log.lock().unwrap();
                        if f.write_all(&buf[..n]).is_ok() {
                            written += n as u64;
                        }
                    }
                }
            }
        }
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn start_never_writes_the_environment_to_disk() {
        let dir = std::env::temp_dir().join(format!("axish-jobspec-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        let reg = JobRegistry::with_dir(dir.clone());
        let secret = "env-secret-7f3a9c";
        let plan = BackgroundPlan {
            program: "ping".into(),
            args: vec!["-n".into(), "1".into(), "127.0.0.1".into()],
            cwd: std::env::temp_dir(),
            env: [("AXISH_SPEC_SECRET".to_string(), secret.to_string())].into(),
            via_pwsh: false,
        };
        // Here current_exe is the test harness: it rejects `--job-host` and exits, so the spec
        // file stays on disk exactly as `start` wrote it.
        let _ = reg.start("ping", &plan, None, Duration::from_millis(200), None);
        let spec = fs::read_to_string(file(&dir, "j1", "spec.json")).expect("spec written");
        assert!(spec.contains("ping"), "{spec}");
        for entry in fs::read_dir(&dir).unwrap().flatten() {
            let text = fs::read_to_string(entry.path()).unwrap_or_default();
            assert!(
                !text.contains(secret),
                "secret in {}",
                entry.path().display()
            );
        }
        let _ = fs::remove_dir_all(&dir);
    }
}
