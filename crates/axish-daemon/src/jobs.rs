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

use std::collections::{HashMap, HashSet};
use std::fmt::Write as _;
use std::fs::{self, File, OpenOptions};
use std::io::{self, BufRead, BufReader, Read, Seek, SeekFrom, Write};
use std::os::windows::fs::OpenOptionsExt;
use std::path::{Path, PathBuf};
#[cfg(test)]
use std::sync::atomic::AtomicU64;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{mpsc, Arc, Condvar, Mutex};
use std::thread;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use axish_builtins::LineMatcher;
use axish_core::axi::{
    clean_output, clip_line_to_bytes, default_data_dir, OutputBudget, TrailingLineTracker,
    DEFAULT_LOG_READ_MAX_BYTES,
};
use axish_core::ipc::{
    job_input_pipe_name, read_frame, write_frame, CallerInterface, JobInputAck, JobInputFrame,
    DEFAULT_TTY_COLS, DEFAULT_TTY_ROWS, MAX_TTY_DIM,
};
use axish_win32::conpty::{check_available as check_conpty_available, PseudoConsole};
use axish_win32::dir_watch::{DirWatchEvent, DirWatchStop, DirWatcher};
use axish_win32::pipe::{
    connect_pipe_client, create_pipe_server, try_connect_pipe_once, wait_for_client,
};
use axish_win32::runner::{
    running_exe, spawn_conpty_in_job, spawn_detached_with_env, spawn_piped_in_job,
    spawn_verbatim_conpty_in_job, spawn_verbatim_in_job, ProcessHandle, YieldedProcess,
};
use axish_win32::SpillBuffer;
use serde::{Deserialize, Serialize};

use crate::prompt::{self, MAX_PROMPT_LINE_BYTES};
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
/// Default time `job input` waits for new output, `wait_for`, or job exit.
pub const DEFAULT_JOB_INPUT_WAIT_MS: u64 = 1_000;
/// Default time `job output` waits when `wait_for` is provided without `wait_ms`.
pub const DEFAULT_JOB_OUTPUT_WAIT_FOR_MS: u64 = 30_000;
/// Quiet period after new output arrives before `job input` / `job output` settles and returns early.
const INPUT_SETTLE_QUIET: Duration = Duration::from_millis(150);
/// Safety fallback cap for `Condvar::wait_timeout` so cooperative cancellation and delayed OS
/// directory notifications remain bounded.
const WAIT_FALLBACK_INTERVAL: Duration = Duration::from_millis(250);
/// Coalesced fallback interval for checking `<id>.lock` liveness during idle waits when no
/// `.lock` directory notification has fired.
const LIVE_LOCK_FALLBACK_INTERVAL: Duration = Duration::from_millis(1_500);
/// Coalescing window for fallback `<id>.log` metadata checks across concurrent waiters on the
/// same job when no directory notification has fired since the last check.
const META_COALESCE_WINDOW: Duration = Duration::from_millis(200);
/// Streaming read chunk size when scanning `<id>.log` for newline byte offsets.
const INDEX_CHUNK_SIZE: usize = 64 * 1024;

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
    /// Whether the job was started with a pipe-backed writable stdin.
    #[serde(default)]
    interactive: bool,
    /// Whether the job was started inside a native Windows ConPTY pseudoconsole.
    #[serde(default)]
    tty: bool,
    /// Initial ConPTY width in columns (when `tty` is true).
    #[serde(default)]
    cols: Option<u16>,
    /// Initial ConPTY height in rows (when `tty` is true).
    #[serde(default)]
    rows: Option<u16>,
    /// Final cleaned line count persisted when the job finishes.
    #[serde(default)]
    line_count: Option<usize>,
    /// Final `<id>.log` byte length matching `line_count`.
    #[serde(default)]
    log_bytes: Option<u64>,
}

#[derive(Debug, Serialize, Deserialize)]
struct JobSpec {
    program: String,
    args: Vec<String>,
    cwd: PathBuf,
    #[serde(default)]
    interactive: bool,
    #[serde(default)]
    tty: bool,
    #[serde(default)]
    cols: Option<u16>,
    #[serde(default)]
    rows: Option<u16>,
    #[serde(default)]
    raw_cmdline: Option<String>,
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

/// Resolves the live/finished status of `rec`, returning the refreshed record if the supervisor
/// wrote its final state while releasing `<id>.lock`.
fn resolve_status(dir: &Path, mut rec: JobRecord) -> (JobRecord, JobStatus) {
    if !rec.status.is_live() || host_alive(dir, &rec.id) {
        let status = rec.status;
        return (rec, status);
    }
    // Re-read: the supervisor may have written its end state and released the lock meanwhile.
    if let Some(fresh) = read_record(dir, &rec.id) {
        if !fresh.status.is_live() {
            let status = fresh.status;
            return (fresh, status);
        }
    }
    let age = Duration::from_millis(now_ms().saturating_sub(rec.started_ms));
    if rec.status == JobStatus::Starting && age < START_GRACE {
        (rec, JobStatus::Starting)
    } else {
        rec.status = JobStatus::Lost;
        (rec, JobStatus::Lost)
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

#[derive(Debug, Clone, Copy, Default)]
struct AdvanceStats {
    bytes_read: u64,
    metadata_checked: bool,
}

/// Incremental line counter and on-demand byte-offset index for a single job's `<id>.log`.
#[derive(Debug)]
struct LogIndex {
    /// Start byte offset of each line when byte spans have been requested.
    /// `None` while only line counts have been tracked (avoids allocating `Vec<u64>`).
    /// When `Some(offsets)`, always starts with `0`; each `\n` at byte `pos` appends `pos + 1`.
    line_offsets: Option<Vec<u64>>,
    /// Number of `\n`-terminated lines observed so far.
    completed_lines: usize,
    /// Byte offset immediately after the final `\n` observed.
    committed_offset: u64,
    /// Total file length covered by the most recent scan.
    scanned_len: u64,
    /// Bounded incremental state for the current incomplete line (`committed_offset..scanned_len`).
    tail_tracker: TrailingLineTracker,
    /// Whether the bytes in `committed_offset..scanned_len` produce a non-empty cleaned line.
    trailing_non_empty: bool,
    /// ANSI-cleaned trailing line (`committed_offset..scanned_len`), bounded to
    /// `MAX_PROMPT_LINE_BYTES` for read-only prompt detection.
    trailing_line: String,
    /// Per-job watcher `log_gen` observed during the most recent `fs::metadata` call in a wait loop.
    last_meta_gen: Option<u64>,
    /// Timestamp of the most recent `fs::metadata` call for coalescing concurrent fallback probes.
    last_meta_at: Option<Instant>,
}

impl Default for LogIndex {
    fn default() -> Self {
        Self::new()
    }
}

impl LogIndex {
    fn new() -> Self {
        Self {
            line_offsets: None,
            completed_lines: 0,
            committed_offset: 0,
            scanned_len: 0,
            tail_tracker: TrailingLineTracker::new(MAX_PROMPT_LINE_BYTES),
            trailing_non_empty: false,
            trailing_line: String::new(),
            last_meta_gen: None,
            last_meta_at: None,
        }
    }

    fn reset(&mut self) {
        self.line_offsets = None;
        self.completed_lines = 0;
        self.committed_offset = 0;
        self.scanned_len = 0;
        self.tail_tracker.reset();
        self.trailing_non_empty = false;
        self.trailing_line.clear();
        self.last_meta_gen = None;
        self.last_meta_at = None;
    }

    fn completed_lines(&self) -> usize {
        self.completed_lines
    }

    fn total_lines(&self) -> usize {
        self.completed_lines + usize::from(self.trailing_non_empty)
    }

    fn trailing_line(&self) -> &str {
        &self.trailing_line
    }

    fn byte_span(&self, start: usize, end: usize) -> Option<(u64, u64)> {
        let offsets = self.line_offsets.as_ref()?;
        if start >= end || end > self.total_lines() {
            return None;
        }
        let start_byte = offsets[start];
        let end_byte = if end <= self.completed_lines {
            offsets[end]
        } else {
            self.scanned_len
        };
        Some((start_byte, end_byte))
    }

    /// Advances line counts without allocating a `Vec<u64>` offset table (if one is already built,
    /// keeps it in sync).
    fn advance_count_only(&mut self, path: &Path) -> AdvanceStats {
        self.advance_inner(path, false, None)
    }

    /// Advances line counts inside a wait loop, coalescing fallback metadata checks across
    /// concurrent waiters when `log_gen` has not changed within `META_COALESCE_WINDOW`.
    fn advance_count_only_with_gen(&mut self, path: &Path, log_gen: Option<u64>) -> AdvanceStats {
        self.advance_inner(path, false, log_gen)
    }

    /// Advances the index and ensures the `Vec<u64>` byte-offset table is populated.
    fn advance_with_offsets(&mut self, path: &Path) -> AdvanceStats {
        self.advance_inner(path, true, None)
    }

    /// Records the result of a full-file count-only scan from byte 0 to EOF without allocating
    /// `line_offsets`. If `line_offsets` is already populated, it is left untouched so the offset
    /// table stays synchronized with `completed_lines`/`committed_offset`/`scanned_len`.
    fn record_count_only_scan(
        &mut self,
        completed_lines: usize,
        committed_offset: u64,
        scanned_len: u64,
        tail_tracker: TrailingLineTracker,
    ) {
        if self.line_offsets.is_none() {
            let (trailing_non_empty, trailing_line) = tail_tracker.resolve_trailing();
            self.completed_lines = completed_lines;
            self.committed_offset = committed_offset;
            self.scanned_len = scanned_len;
            self.tail_tracker = tail_tracker;
            self.trailing_non_empty = trailing_non_empty;
            self.trailing_line = trailing_line;
        }
    }

    /// Advances the index with offsets inside a wait loop, coalescing fallback metadata checks
    /// across concurrent waiters when `log_gen` has not changed within `META_COALESCE_WINDOW`.
    fn advance_with_offsets_with_gen(&mut self, path: &Path, log_gen: Option<u64>) -> AdvanceStats {
        self.advance_inner(path, true, log_gen)
    }

    fn advance_inner(
        &mut self,
        path: &Path,
        need_offsets: bool,
        log_gen: Option<u64>,
    ) -> AdvanceStats {
        if log_gen.is_some()
            && log_gen == self.last_meta_gen
            && self
                .last_meta_at
                .is_some_and(|t| t.elapsed() < META_COALESCE_WINDOW)
            && (!need_offsets || self.line_offsets.is_some())
        {
            return AdvanceStats {
                bytes_read: 0,
                metadata_checked: false,
            };
        }

        let meta_res = fs::metadata(path);
        let now = Instant::now();
        let meta_len = match meta_res {
            Ok(m) => m.len(),
            Err(e) if e.kind() == io::ErrorKind::NotFound => {
                self.reset();
                self.last_meta_gen = log_gen;
                self.last_meta_at = Some(now);
                if need_offsets {
                    self.line_offsets = Some(vec![0]);
                }
                return AdvanceStats {
                    bytes_read: 0,
                    metadata_checked: true,
                };
            }
            Err(_) => {
                self.last_meta_gen = log_gen;
                self.last_meta_at = Some(now);
                return AdvanceStats {
                    bytes_read: 0,
                    metadata_checked: true,
                };
            }
        };
        self.last_meta_gen = log_gen;
        self.last_meta_at = Some(now);

        if meta_len < self.scanned_len {
            self.reset();
            self.last_meta_gen = log_gen;
            self.last_meta_at = Some(now);
        }
        if need_offsets && self.line_offsets.is_none() {
            // Promote from count-only mode to full offset indexing from byte 0.
            self.reset();
            self.last_meta_gen = log_gen;
            self.last_meta_at = Some(now);
            self.line_offsets = Some(vec![0]);
            if meta_len == 0 {
                return AdvanceStats {
                    bytes_read: 0,
                    metadata_checked: true,
                };
            }
        } else if meta_len == self.scanned_len {
            return AdvanceStats {
                bytes_read: 0,
                metadata_checked: true,
            };
        } else if meta_len == 0 {
            self.reset();
            self.last_meta_gen = log_gen;
            self.last_meta_at = Some(now);
            if need_offsets {
                self.line_offsets = Some(vec![0]);
            }
            return AdvanceStats {
                bytes_read: 0,
                metadata_checked: true,
            };
        }

        let Ok(mut f) = File::open(path) else {
            return AdvanceStats {
                bytes_read: 0,
                metadata_checked: true,
            };
        };
        if f.seek(SeekFrom::Start(self.scanned_len)).is_err() {
            return AdvanceStats {
                bytes_read: 0,
                metadata_checked: true,
            };
        }

        let mut buf = [0u8; INDEX_CHUNK_SIZE];
        let mut pos = self.scanned_len;
        let mut bytes_read: u64 = 0;

        loop {
            match f.read(&mut buf) {
                Ok(0) => break,
                Ok(n) => {
                    bytes_read += n as u64;
                    let chunk = &buf[..n];
                    let mut last_nl_end = None;
                    for (i, &b) in chunk.iter().enumerate() {
                        if b == b'\n' {
                            let next = pos + i as u64 + 1;
                            if let Some(offsets) = self.line_offsets.as_mut() {
                                offsets.push(next);
                            }
                            self.completed_lines += 1;
                            self.committed_offset = next;
                            last_nl_end = Some(i + 1);
                        }
                    }
                    if let Some(after_nl) = last_nl_end {
                        self.tail_tracker.reset();
                        self.tail_tracker.feed_without_newlines(&chunk[after_nl..]);
                    } else {
                        self.tail_tracker.feed_without_newlines(chunk);
                    }
                    pos += n as u64;
                }
                Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
                Err(_) => break,
            }
        }

        self.scanned_len = pos;
        if bytes_read > 0 {
            let (trailing_non_empty, trailing_line) = self.tail_tracker.resolve_trailing();
            self.trailing_non_empty = trailing_non_empty;
            self.trailing_line = trailing_line;
        }
        AdvanceStats {
            bytes_read,
            metadata_checked: true,
        }
    }
}

/// Computes exact `(line_count, log_bytes)` for `<id>.log` using the same `clean_output`
/// trailing-line rule as `LogIndex` without allocating a byte-offset table.
fn measure_log_metrics(path: &Path) -> (usize, u64) {
    let mut idx = LogIndex::new();
    let _ = idx.advance_count_only(path);
    (idx.total_lines(), idx.scanned_len)
}

/// Returns the persisted `line_count` when the job is finished and `<id>.log` still matches
/// `rec.log_bytes` on disk.
fn persisted_line_count(log_path: &Path, rec: &JobRecord, status: JobStatus) -> Option<usize> {
    if status.is_live() {
        return None;
    }
    let line_count = rec.line_count?;
    let expected_bytes = rec.log_bytes?;
    let actual_bytes = match fs::metadata(log_path) {
        Ok(m) => m.len(),
        Err(e) if e.kind() == io::ErrorKind::NotFound => 0,
        Err(_) => return None,
    };
    (actual_bytes == expected_bytes).then_some(line_count)
}

fn read_byte_range(path: &Path, start: u64, end: u64) -> io::Result<Vec<u8>> {
    if end <= start {
        return Ok(Vec::new());
    }
    let len = (end - start) as usize;
    let mut f = File::open(path)?;
    f.seek(SeekFrom::Start(start))?;
    let mut buf = Vec::with_capacity(len);
    f.take(end - start).read_to_end(&mut buf)?;
    Ok(buf)
}

/// Cached immutable finished job metadata, known live job IDs, and job-number watermark.
#[derive(Debug, Default)]
struct JobMetaCache {
    finished: HashMap<String, JobRecord>,
    live: HashSet<String>,
    max_job_num: u64,
    watermark_seeded: bool,
}

impl JobMetaCache {
    fn remember_finished(&mut self, rec: JobRecord) {
        self.live.remove(&rec.id);
        // `Lost` is inferred, not recorded: a slow supervisor may still take the lock and run.
        if rec.status != JobStatus::Lost {
            self.finished.insert(rec.id.clone(), rec);
        }
    }
}

fn ids_in_dir(dir: &Path) -> Vec<String> {
    let mut nums: Vec<u64> = fs::read_dir(dir)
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

fn remove_files_in(
    dir: &Path,
    log_index: &Mutex<HashMap<String, Arc<Mutex<LogIndex>>>>,
    meta: &Mutex<JobMetaCache>,
    live_probes: &Mutex<HashMap<String, LiveLockProbe>>,
    waiters: &WaiterHub,
    id: &str,
) {
    for ext in ["log", "kill", "lock", "spec.json", "json.tmp", "json"] {
        let _ = fs::remove_file(file(dir, id, ext));
    }
    log_index.lock().unwrap().remove(id);
    live_probes.lock().unwrap().remove(id);
    waiters.evict_job(id);
    let mut cache = meta.lock().unwrap();
    cache.finished.remove(id);
    cache.live.remove(id);
}

/// Removes finished jobs past the TTL and the oldest beyond `MAX_FINISHED_JOBS`.
fn run_gc(
    dir: &Path,
    log_index: &Mutex<HashMap<String, Arc<Mutex<LogIndex>>>>,
    meta: &Mutex<JobMetaCache>,
    live_probes: &Mutex<HashMap<String, LiveLockProbe>>,
    waiters: &WaiterHub,
) {
    let disk_ids = ids_in_dir(dir);
    let mut finished: Vec<JobRecord> = Vec::new();
    for id in disk_ids {
        let cached = { meta.lock().unwrap().finished.get(&id).cloned() };
        let rec = if let Some(rec) = cached {
            rec
        } else {
            let Some(rec) = read_record(dir, &id) else {
                continue;
            };
            let (rec, status) = resolve_status(dir, rec);
            if status.is_live() {
                continue;
            }
            {
                let mut cache = meta.lock().unwrap();
                cache.remember_finished(rec.clone());
            }
            rec
        };
        let ended = rec.ended_ms.unwrap_or(rec.started_ms);
        if Duration::from_millis(now_ms().saturating_sub(ended)) > FINISHED_JOB_TTL {
            remove_files_in(dir, log_index, meta, live_probes, waiters, &rec.id);
        } else {
            finished.push(rec);
        }
    }
    if finished.len() > MAX_FINISHED_JOBS {
        finished.sort_by_key(|r| r.ended_ms.unwrap_or(r.started_ms));
        for rec in &finished[..finished.len() - MAX_FINISHED_JOBS] {
            remove_files_in(dir, log_index, meta, live_probes, waiters, &rec.id);
        }
    }
}

#[derive(Debug, Clone, Copy)]
struct WaitSnapshot {
    dir_gen: u64,
    log_gen: u64,
    json_gen: u64,
    lock_gen: u64,
}

#[derive(Debug)]
struct JobWaiterEntry {
    condvar: Arc<Condvar>,
    waiters: usize,
}

#[derive(Debug, Default)]
struct WaiterState {
    dir_gen: u64,
    log_gen: u64,
    json_gen: u64,
    lock_gen: u64,
    job_log_gen: HashMap<String, u64>,
    global_log_gen: u64,
    job_json_gen: HashMap<String, u64>,
    global_json_gen: u64,
    job_lock_gen: HashMap<String, u64>,
    global_lock_gen: u64,
    job_waiters: HashMap<String, JobWaiterEntry>,
    watcher_running: bool,
    shutting_down: bool,
}

impl WaiterState {
    fn log_gen_for(&self, id: &str) -> u64 {
        self.job_log_gen
            .get(id)
            .copied()
            .unwrap_or(0)
            .max(self.global_log_gen)
    }

    fn json_gen_for(&self, id: &str) -> u64 {
        self.job_json_gen
            .get(id)
            .copied()
            .unwrap_or(0)
            .max(self.global_json_gen)
    }

    fn lock_gen_for(&self, id: &str) -> u64 {
        self.job_lock_gen
            .get(id)
            .copied()
            .unwrap_or(0)
            .max(self.global_lock_gen)
    }

    fn snapshot_for(&self, id: &str) -> WaitSnapshot {
        WaitSnapshot {
            dir_gen: self.dir_gen,
            log_gen: self.log_gen_for(id),
            json_gen: self.json_gen_for(id),
            lock_gen: self.lock_gen_for(id),
        }
    }

    fn has_changed(&self, id: &str, snapshot: WaitSnapshot) -> bool {
        self.dir_gen != snapshot.dir_gen
            || self.log_gen_for(id) != snapshot.log_gen
            || self.json_gen_for(id) != snapshot.json_gen
            || self.lock_gen_for(id) != snapshot.lock_gen
    }
}

struct JobWaiterGuard<'a> {
    state: &'a Mutex<WaiterState>,
    id: &'a str,
    active: bool,
}

impl<'a> JobWaiterGuard<'a> {
    fn unregister_locked(&mut self, state: &mut WaiterState) {
        if !self.active {
            return;
        }
        self.active = false;
        if let Some(entry) = state.job_waiters.get_mut(self.id) {
            entry.waiters = entry.waiters.saturating_sub(1);
            if entry.waiters == 0 {
                state.job_waiters.remove(self.id);
            }
        }
    }
}

impl Drop for JobWaiterGuard<'_> {
    fn drop(&mut self) {
        if !self.active {
            return;
        }
        let mut state = match self.state.lock() {
            Ok(s) => s,
            Err(poisoned) => poisoned.into_inner(),
        };
        self.unregister_locked(&mut state);
    }
}

struct WatcherThread {
    stop: DirWatchStop,
    handle: thread::JoinHandle<()>,
}

/// Shared, lazy directory-change coordinator for all blocking job waiters on a `JobRegistry`.
///
/// Lock ordering:
/// - Never hold `state` while performing filesystem I/O, locking `log_index`, locking `live_probes`,
///   locking `meta`, or calling `host_alive`.
/// - Never acquire `watcher` while holding `state`.
/// - Always release `state` before calling `notify_all` on per-job condvars.
struct WaiterHub {
    state: Mutex<WaiterState>,
    watcher_active: AtomicBool,
    watcher: Mutex<Option<WatcherThread>>,
}

impl WaiterHub {
    fn new() -> Arc<Self> {
        Arc::new(Self {
            state: Mutex::new(WaiterState::default()),
            watcher_active: AtomicBool::new(false),
            watcher: Mutex::new(None),
        })
    }

    fn snapshot(&self, id: &str) -> WaitSnapshot {
        self.state.lock().unwrap().snapshot_for(id)
    }

    fn ensure_watcher(self: &Arc<Self>, dir: &Path) {
        if self.watcher_active.load(Ordering::Acquire) {
            return;
        }
        let mut slot = self.watcher.lock().unwrap();
        if self.watcher_active.load(Ordering::Acquire) {
            return;
        }
        {
            let s = self.state.lock().unwrap();
            if s.shutting_down || s.watcher_running {
                return;
            }
        }
        // Join any previously exited watcher thread before starting a replacement.
        if let Some(old) = slot.take() {
            old.stop.stop();
            let _ = old.handle.join();
        }
        let Ok((dir_watcher, stop)) = DirWatcher::new(dir) else {
            return;
        };
        let hub = Arc::clone(self);
        let spawned = thread::Builder::new()
            .name("axish-job-watch".to_string())
            .spawn(move || run_watcher_loop(dir_watcher, hub));
        if let Ok(handle) = spawned {
            {
                let mut s = self.state.lock().unwrap();
                s.watcher_running = true;
            }
            self.watcher_active.store(true, Ordering::Release);
            *slot = Some(WatcherThread { stop, handle });
        }
    }

    fn wait_since(
        self: &Arc<Self>,
        dir: &Path,
        id: &str,
        snapshot: WaitSnapshot,
        timeout: Duration,
    ) -> bool {
        self.ensure_watcher(dir);
        // Declared before `guard` so that on unwind, `guard` releases `self.state` before
        // `waiter_guard`'s `Drop` re-acquires `self.state` to decrement the waiter count.
        let mut waiter_guard = JobWaiterGuard {
            state: &self.state,
            id,
            active: false,
        };
        let mut guard = self.state.lock().unwrap();
        if guard.has_changed(id, snapshot) {
            return true;
        }
        if timeout.is_zero() || guard.shutting_down {
            return false;
        }
        let condvar = {
            let entry = guard
                .job_waiters
                .entry(id.to_string())
                .or_insert_with(|| JobWaiterEntry {
                    condvar: Arc::new(Condvar::new()),
                    waiters: 0,
                });
            entry.waiters += 1;
            waiter_guard.active = true;
            Arc::clone(&entry.condvar)
        };
        let target = Instant::now() + timeout;
        let changed = loop {
            let rem = target.saturating_duration_since(Instant::now());
            if rem.is_zero() {
                break guard.has_changed(id, snapshot);
            }
            let (next_guard, wait_res) = condvar.wait_timeout(guard, rem).unwrap();
            guard = next_guard;
            if guard.has_changed(id, snapshot) {
                break true;
            }
            if wait_res.timed_out() || guard.shutting_down {
                break false;
            }
        };
        waiter_guard.unregister_locked(&mut guard);
        changed
    }

    fn notify_dir_change(
        &self,
        changed_log_ids: &[String],
        changed_json_ids: &[String],
        changed_lock_ids: &[String],
        overflow: bool,
    ) {
        let to_wake: Vec<Arc<Condvar>> = {
            let mut s = self.state.lock().unwrap();
            if overflow {
                s.dir_gen = s.dir_gen.wrapping_add(1);
                s.log_gen = s.log_gen.wrapping_add(1);
                s.global_log_gen = s.log_gen;
                s.json_gen = s.json_gen.wrapping_add(1);
                s.global_json_gen = s.json_gen;
                s.lock_gen = s.lock_gen.wrapping_add(1);
                s.global_lock_gen = s.lock_gen;
                s.job_waiters
                    .values()
                    .map(|e| Arc::clone(&e.condvar))
                    .collect()
            } else {
                if !changed_log_ids.is_empty() {
                    s.log_gen = s.log_gen.wrapping_add(1);
                    let g = s.log_gen;
                    for id in changed_log_ids {
                        s.job_log_gen.insert(id.clone(), g);
                    }
                }
                if !changed_json_ids.is_empty() {
                    s.json_gen = s.json_gen.wrapping_add(1);
                    let g = s.json_gen;
                    for id in changed_json_ids {
                        s.job_json_gen.insert(id.clone(), g);
                    }
                }
                if !changed_lock_ids.is_empty() {
                    s.lock_gen = s.lock_gen.wrapping_add(1);
                    let g = s.lock_gen;
                    for id in changed_lock_ids {
                        s.job_lock_gen.insert(id.clone(), g);
                    }
                }
                let mut cvs: Vec<Arc<Condvar>> = Vec::new();
                for id in changed_log_ids
                    .iter()
                    .chain(changed_json_ids.iter())
                    .chain(changed_lock_ids.iter())
                {
                    if let Some(entry) = s.job_waiters.get(id) {
                        if !cvs
                            .iter()
                            .any(|existing| Arc::ptr_eq(existing, &entry.condvar))
                        {
                            cvs.push(Arc::clone(&entry.condvar));
                        }
                    }
                }
                cvs
            }
        };
        for cv in to_wake {
            cv.notify_all();
        }
    }

    fn notify_job_record_written(&self, id: &str) {
        let cv = {
            let mut s = self.state.lock().unwrap();
            s.json_gen = s.json_gen.wrapping_add(1);
            let jg = s.json_gen;
            s.job_json_gen.insert(id.to_string(), jg);
            s.lock_gen = s.lock_gen.wrapping_add(1);
            let lg = s.lock_gen;
            s.job_lock_gen.insert(id.to_string(), lg);
            s.job_waiters.get(id).map(|e| Arc::clone(&e.condvar))
        };
        if let Some(cv) = cv {
            cv.notify_all();
        }
    }

    fn notify_all(&self) {
        let to_wake: Vec<Arc<Condvar>> = {
            let mut s = self.state.lock().unwrap();
            s.dir_gen = s.dir_gen.wrapping_add(1);
            s.job_waiters
                .values()
                .map(|e| Arc::clone(&e.condvar))
                .collect()
        };
        for cv in to_wake {
            cv.notify_all();
        }
    }

    fn evict_job(&self, id: &str) {
        let mut s = self.state.lock().unwrap();
        s.job_log_gen.remove(id);
        s.job_json_gen.remove(id);
        s.job_lock_gen.remove(id);
    }

    fn shutdown(&self) {
        let to_wake: Vec<Arc<Condvar>> = {
            let mut s = self.state.lock().unwrap();
            s.shutting_down = true;
            s.watcher_running = false;
            s.dir_gen = s.dir_gen.wrapping_add(1);
            s.job_waiters
                .values()
                .map(|e| Arc::clone(&e.condvar))
                .collect()
        };
        self.watcher_active.store(false, Ordering::Release);
        for cv in to_wake {
            cv.notify_all();
        }
        if let Some(wt) = self.watcher.lock().unwrap().take() {
            wt.stop.stop();
            let _ = wt.handle.join();
        }
    }
}

fn run_watcher_loop(mut watcher: DirWatcher, hub: Arc<WaiterHub>) {
    loop {
        match watcher.wait_changes(None) {
            Ok(DirWatchEvent::Changed(names)) => {
                let mut changed_log_ids = Vec::new();
                let mut changed_json_ids = Vec::new();
                let mut changed_lock_ids = Vec::new();
                for name in names {
                    let lower = name.to_ascii_lowercase();
                    if let Some(id) = lower.strip_suffix(".json") {
                        if job_number(id).is_some() {
                            changed_json_ids.push(id.to_string());
                        }
                    } else if let Some(id) = lower.strip_suffix(".lock") {
                        if job_number(id).is_some() {
                            changed_lock_ids.push(id.to_string());
                        }
                    } else if let Some(id) = lower.strip_suffix(".log") {
                        if job_number(id).is_some() {
                            changed_log_ids.push(id.to_string());
                        }
                    }
                }
                if !changed_log_ids.is_empty()
                    || !changed_json_ids.is_empty()
                    || !changed_lock_ids.is_empty()
                {
                    hub.notify_dir_change(
                        &changed_log_ids,
                        &changed_json_ids,
                        &changed_lock_ids,
                        false,
                    );
                }
            }
            Ok(DirWatchEvent::Overflow) => {
                hub.notify_dir_change(&[], &[], &[], true);
            }
            Ok(DirWatchEvent::Stopped) => break,
            Ok(DirWatchEvent::Timeout) => continue,
            Err(_) => {
                {
                    let mut s = hub.state.lock().unwrap();
                    s.watcher_running = false;
                }
                hub.watcher_active.store(false, Ordering::Release);
                break;
            }
        }
    }
}

#[derive(Debug, Clone, Copy)]
struct LiveLockProbe {
    last_checked: Instant,
    last_lock_gen: u64,
    alive: bool,
}

struct WaitStatusTracker {
    rec: Option<JobRecord>,
    last_json_gen: u64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum WaitReadinessMode {
    None,
    Prompt,
    SettleQuiet,
}

impl WaitReadinessMode {
    fn for_wait(enabled: bool, use_prompt: bool) -> Self {
        match (enabled, use_prompt) {
            (false, _) => Self::None,
            (true, true) => Self::Prompt,
            (true, false) => Self::SettleQuiet,
        }
    }
}

struct JobWaitConfig<'a> {
    rec: &'a JobRecord,
    initial_json_gen: u64,
    cancel: Option<&'a AtomicBool>,
    wait_matcher: Option<&'a LineMatcher>,
    wait_for_pattern: Option<&'a str>,
    min_line: usize,
    checked_lines: usize,
    last_scanned_len: u64,
    baseline_scanned_len: u64,
    since_line: Option<usize>,
    wait: Duration,
    deadline: Instant,
    readiness: WaitReadinessMode,
}

struct JobWaitOutcome {
    ready_note: String,
    cancelled: bool,
}

fn next_wait_timeout(deadline: Instant, last_change: Option<Instant>, now: Instant) -> Duration {
    let mut timeout = deadline
        .saturating_duration_since(now)
        .min(WAIT_FALLBACK_INTERVAL);
    if let Some(changed_at) = last_change {
        let settle_deadline = changed_at + INPUT_SETTLE_QUIET;
        timeout = timeout.min(settle_deadline.saturating_duration_since(now));
    }
    timeout
}

pub struct JobRegistry {
    dir: PathBuf,
    /// Serializes id allocation within this daemon; `create_new` guards across processes.
    alloc: Mutex<()>,
    /// Per-job incremental byte-offset line index for `<id>.log`.
    ///
    /// Sharded with per-job mutexes so scanning one job's log never blocks unrelated jobs
    /// or garbage collection. Never nest the outer map lock with a per-job mutex.
    log_index: Arc<Mutex<HashMap<String, Arc<Mutex<LogIndex>>>>>,
    /// Cached immutable finished job metadata, known live job IDs, and allocation watermark.
    meta: Arc<Mutex<JobMetaCache>>,
    /// Coalesced `<id>.lock` liveness probe cache shared across concurrent waiters on the same job.
    live_probes: Arc<Mutex<HashMap<String, LiveLockProbe>>>,
    /// Shared lazy directory watcher and `Condvar` hub for all blocking job waiters.
    waiters: Arc<WaiterHub>,
    /// Coalesces concurrent background GC triggers into at most one in-flight pass.
    gc_in_flight: Arc<AtomicBool>,
    /// Number of promoted foreground jobs currently supervised by in-daemon threads.
    in_daemon_jobs: Arc<AtomicUsize>,
    /// Signals in-daemon promoted job supervisors to terminate cleanly during forced daemon shutdown.
    daemon_stopping: Arc<AtomicBool>,
    #[cfg(test)]
    bytes_read: AtomicU64,
    #[cfg(test)]
    json_reads: AtomicU64,
    #[cfg(test)]
    lock_opens: AtomicU64,
    #[cfg(test)]
    metadata_checks: AtomicU64,
}

impl Drop for JobRegistry {
    fn drop(&mut self) {
        self.waiters.shutdown();
    }
}

struct InDaemonJobGuard(Arc<AtomicUsize>);

impl Drop for InDaemonJobGuard {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::SeqCst);
    }
}

impl JobRegistry {
    pub fn new() -> Self {
        Self::with_dir(default_data_dir().join("jobs"))
    }

    pub fn with_dir(dir: PathBuf) -> Self {
        Self {
            dir,
            alloc: Mutex::new(()),
            log_index: Arc::new(Mutex::new(HashMap::new())),
            meta: Arc::new(Mutex::new(JobMetaCache::default())),
            live_probes: Arc::new(Mutex::new(HashMap::new())),
            waiters: WaiterHub::new(),
            gc_in_flight: Arc::new(AtomicBool::new(false)),
            in_daemon_jobs: Arc::new(AtomicUsize::new(0)),
            daemon_stopping: Arc::new(AtomicBool::new(false)),
            #[cfg(test)]
            bytes_read: AtomicU64::new(0),
            #[cfg(test)]
            json_reads: AtomicU64::new(0),
            #[cfg(test)]
            lock_opens: AtomicU64::new(0),
            #[cfg(test)]
            metadata_checks: AtomicU64::new(0),
        }
    }

    /// Wakes all threads currently blocked in a job wait loop (e.g., on cooperative cancellation).
    pub fn notify_waiters(&self) {
        self.waiters.notify_all();
    }

    /// Number of promoted foreground jobs still supervised by threads inside this daemon.
    pub fn in_daemon_live_count(&self) -> usize {
        self.in_daemon_jobs.load(Ordering::SeqCst)
    }

    /// Signals all in-daemon promoted job supervisors to terminate their process trees with
    /// reason `"daemon stopped"` and waits up to `timeout` for them to finish cleanup.
    /// Returns `(initial_live_count, all_stopped)`.
    pub fn stop_in_daemon_jobs(&self, timeout: Duration) -> (usize, bool) {
        let initial = self.in_daemon_live_count();
        self.daemon_stopping.store(true, Ordering::SeqCst);
        let deadline = Instant::now() + timeout;
        while self.in_daemon_live_count() > 0 && Instant::now() < deadline {
            thread::sleep(Duration::from_millis(10));
        }
        (initial, self.in_daemon_live_count() == 0)
    }

    #[cfg(test)]
    pub(crate) fn in_daemon_jobs_counter(&self) -> Arc<AtomicUsize> {
        Arc::clone(&self.in_daemon_jobs)
    }

    #[cfg(test)]
    fn record_bytes_read(&self, n: u64) {
        self.bytes_read.fetch_add(n, Ordering::Relaxed);
    }

    #[cfg(not(test))]
    fn record_bytes_read(&self, _n: u64) {}

    #[cfg(test)]
    fn take_bytes_read(&self) -> u64 {
        self.bytes_read.swap(0, Ordering::Relaxed)
    }

    #[cfg(test)]
    fn record_json_read(&self) {
        self.json_reads.fetch_add(1, Ordering::Relaxed);
    }

    #[cfg(not(test))]
    fn record_json_read(&self) {}

    #[cfg(test)]
    fn take_json_reads(&self) -> u64 {
        self.json_reads.swap(0, Ordering::Relaxed)
    }

    #[cfg(test)]
    fn record_lock_open(&self) {
        self.lock_opens.fetch_add(1, Ordering::Relaxed);
    }

    #[cfg(not(test))]
    fn record_lock_open(&self) {}

    #[cfg(test)]
    fn take_lock_opens(&self) -> u64 {
        self.lock_opens.swap(0, Ordering::Relaxed)
    }

    #[cfg(test)]
    fn record_metadata_check(&self) {
        self.metadata_checks.fetch_add(1, Ordering::Relaxed);
    }

    #[cfg(not(test))]
    fn record_metadata_check(&self) {}

    #[cfg(test)]
    fn take_metadata_checks(&self) -> u64 {
        self.metadata_checks.swap(0, Ordering::Relaxed)
    }

    fn record_advance_stats(&self, stats: AdvanceStats) {
        self.record_bytes_read(stats.bytes_read);
        if stats.metadata_checked {
            self.record_metadata_check();
        }
    }

    fn read_record_tracked(&self, id: &str) -> Option<JobRecord> {
        self.record_json_read();
        read_record(&self.dir, id)
    }

    fn host_alive_tracked(&self, id: &str) -> bool {
        self.record_lock_open();
        host_alive(&self.dir, id)
    }

    fn resolve_status_tracked(&self, mut rec: JobRecord) -> (JobRecord, JobStatus) {
        if !rec.status.is_live() || self.host_alive_tracked(&rec.id) {
            let status = rec.status;
            return (rec, status);
        }
        if let Some(fresh) = self.read_record_tracked(&rec.id) {
            if !fresh.status.is_live() {
                let status = fresh.status;
                return (fresh, status);
            }
        }
        let age = Duration::from_millis(now_ms().saturating_sub(rec.started_ms));
        if rec.status == JobStatus::Starting && age < START_GRACE {
            (rec, JobStatus::Starting)
        } else {
            rec.status = JobStatus::Lost;
            (rec, JobStatus::Lost)
        }
    }

    fn is_host_alive_for_wait(&self, id: &str, lock_gen: u64) -> bool {
        {
            let probes = self.live_probes.lock().unwrap();
            if let Some(probe) = probes.get(id) {
                if probe.alive
                    && probe.last_lock_gen == lock_gen
                    && probe.last_checked.elapsed() < LIVE_LOCK_FALLBACK_INTERVAL
                {
                    return true;
                }
            }
        }
        let alive = self.host_alive_tracked(id);
        self.live_probes.lock().unwrap().insert(
            id.to_string(),
            LiveLockProbe {
                last_checked: Instant::now(),
                last_lock_gen: lock_gen,
                alive,
            },
        );
        alive
    }

    /// Checks a job's status inside a wait loop while skipping repeated `<id>.json` reads once
    /// the job is observed in `JobStatus::Running` and `host_alive` remains true.
    fn check_wait_status(
        &self,
        id: &str,
        tracker: &mut WaitStatusTracker,
        snap: WaitSnapshot,
    ) -> JobStatus {
        let should_reread = match &tracker.rec {
            None => true,
            Some(r) if !r.status.is_live() => return r.status,
            Some(r) => r.status == JobStatus::Starting || snap.json_gen != tracker.last_json_gen,
        };
        if should_reread {
            tracker.rec = self.read_record_tracked(id);
            tracker.last_json_gen = snap.json_gen;
        }
        let Some(rec_status) = tracker.rec.as_ref().map(|r| (r.status, r.started_ms)) else {
            return JobStatus::Lost;
        };
        let (status, started_ms) = rec_status;
        if !status.is_live() {
            return status;
        }
        if self.is_host_alive_for_wait(id, snap.lock_gen) {
            return status;
        }
        // Re-read: the supervisor may have written its end state and released the lock meanwhile.
        let reread_gen = self.waiters.snapshot(id).json_gen;
        if let Some(fresh) = self.read_record_tracked(id) {
            tracker.last_json_gen = reread_gen;
            if !fresh.status.is_live() {
                let st = fresh.status;
                tracker.rec = Some(fresh);
                return st;
            }
            tracker.rec = Some(fresh);
        }
        let age = Duration::from_millis(now_ms().saturating_sub(started_ms));
        if status == JobStatus::Starting && age < START_GRACE {
            JobStatus::Starting
        } else {
            JobStatus::Lost
        }
    }

    fn wait_for_change(
        &self,
        id: &str,
        snapshot: WaitSnapshot,
        deadline: Instant,
        last_change: Option<Instant>,
    ) -> bool {
        let timeout = next_wait_timeout(deadline, last_change, Instant::now());
        self.waiters.wait_since(&self.dir, id, snapshot, timeout)
    }

    fn cache_finished_record(&self, rec: JobRecord) {
        let mut cache = self.meta.lock().unwrap();
        if let Some(n) = job_number(&rec.id) {
            cache.max_job_num = cache.max_job_num.max(n);
        }
        cache.remember_finished(rec);
    }

    fn ids(&self) -> Vec<String> {
        ids_in_dir(&self.dir)
    }

    /// Triggers a deduplicated background GC pass without blocking the caller.
    fn trigger_gc(&self) {
        if self
            .gc_in_flight
            .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
            .is_err()
        {
            return;
        }
        let dir = self.dir.clone();
        let log_index = Arc::clone(&self.log_index);
        let meta = Arc::clone(&self.meta);
        let live_probes = Arc::clone(&self.live_probes);
        let waiters = Arc::clone(&self.waiters);
        let gc_in_flight = Arc::clone(&self.gc_in_flight);
        let spawned = thread::Builder::new()
            .name("axish-job-gc".to_string())
            .spawn(move || {
                struct GcGuard(Arc<AtomicBool>);
                impl Drop for GcGuard {
                    fn drop(&mut self) {
                        self.0.store(false, Ordering::Release);
                    }
                }
                let _guard = GcGuard(gc_in_flight);
                run_gc(&dir, &log_index, &meta, &live_probes, &waiters);
            });
        if spawned.is_err() {
            self.gc_in_flight.store(false, Ordering::Release);
        }
    }

    fn log_index_for(&self, id: &str) -> Arc<Mutex<LogIndex>> {
        let mut map = self.log_index.lock().unwrap();
        if let Some(entry) = map.get(id) {
            return Arc::clone(entry);
        }
        let entry = Arc::new(Mutex::new(LogIndex::new()));
        map.insert(id.to_string(), Arc::clone(&entry));
        entry
    }

    #[cfg(test)]
    fn remove_files(&self, id: &str) {
        remove_files_in(
            &self.dir,
            &self.log_index,
            &self.meta,
            &self.live_probes,
            &self.waiters,
            id,
        );
    }

    /// Claims the next free id by creating its record with `create_new`.
    #[allow(clippy::too_many_arguments)]
    fn claim(
        &self,
        command: &str,
        cwd: &Path,
        owner_pid: Option<u32>,
        interactive: bool,
        tty: bool,
        cols: Option<u16>,
        rows: Option<u16>,
    ) -> Result<JobRecord, String> {
        let _guard = self.alloc.lock().unwrap();
        let mut n = {
            let seeded = self.meta.lock().unwrap().watermark_seeded;
            if !seeded {
                let disk_max = self.ids().last().and_then(|id| job_number(id)).unwrap_or(0);
                let mut cache = self.meta.lock().unwrap();
                cache.max_job_num = cache.max_job_num.max(disk_max);
                cache.watermark_seeded = true;
                cache.max_job_num + 1
            } else {
                self.meta.lock().unwrap().max_job_num + 1
            }
        };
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
                        interactive,
                        tty,
                        cols,
                        rows,
                        line_count: None,
                        log_bytes: None,
                    };
                    write_record(&self.dir, &rec).map_err(|e| format!("write job record: {e}"))?;
                    let mut cache = self.meta.lock().unwrap();
                    cache.max_job_num = cache.max_job_num.max(n);
                    cache.finished.remove(&rec.id);
                    cache.live.insert(rec.id.clone());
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
    #[allow(clippy::too_many_arguments)]
    pub fn start(
        &self,
        command: &str,
        plan: &BackgroundPlan,
        wait_for: Option<&str>,
        wait: Duration,
        wait_for_prompt: Option<bool>,
        owner_pid: Option<u32>,
        interactive: bool,
        tty: bool,
        cols: Option<u16>,
        rows: Option<u16>,
        caller: CallerInterface,
    ) -> Result<String, String> {
        let matcher = wait_for
            .map(|p| LineMatcher::new(p, false).map_err(|e| format!("invalid wait_for: {e}")))
            .transpose()?;
        let (effective_cols, effective_rows) = if tty {
            let c = cols.unwrap_or(DEFAULT_TTY_COLS);
            let r = rows.unwrap_or(DEFAULT_TTY_ROWS);
            validate_tty_dims(c, r)?;
            check_conpty_available().map_err(|e| e.to_string())?;
            (Some(c), Some(r))
        } else {
            (None, None)
        };
        let effective_interactive = interactive || tty;
        let use_prompt_detection =
            resolve_wait_for_prompt(wait_for_prompt, matcher.is_some(), effective_interactive);
        fs::create_dir_all(&self.dir).map_err(|e| format!("create {}: {e}", self.dir.display()))?;
        self.trigger_gc();

        let mut rec = self.claim(
            command,
            &plan.cwd,
            owner_pid,
            effective_interactive,
            tty,
            effective_cols,
            effective_rows,
        )?;
        let id = rec.id.clone();
        let spec = JobSpec {
            program: plan.program.clone(),
            args: plan.args.clone(),
            cwd: plan.cwd.clone(),
            interactive: effective_interactive,
            tty,
            cols: effective_cols,
            rows: effective_rows,
            raw_cmdline: plan.raw_cmdline.clone(),
        };
        let spawn = fs::write(
            file(&self.dir, &id, "spec.json"),
            serde_json::to_vec(&spec).map_err(|e| e.to_string())?,
        )
        .map_err(|e| format!("write job spec: {e}"))
        .and_then(|()| {
            let exe = running_exe().map_err(|e| format!("job supervisor: {e}"))?;
            let dir = self.dir.to_string_lossy().into_owned();
            spawn_detached_with_env(&exe, &["--job-host", &dir, &id], Some(&plan.env))
                .map_err(|e| format!("spawn job supervisor: {e}"))
        });
        if let Err(e) = spawn {
            let _ = fs::remove_file(file(&self.dir, &id, "spec.json"));
            rec.status = JobStatus::Failed;
            rec.ended_ms = Some(now_ms());
            rec.line_count = Some(0);
            rec.log_bytes = Some(0);
            let _ = write_record(&self.dir, &rec);
            self.cache_finished_record(rec);
            self.waiters.notify_job_record_written(&id);
            return Err(e);
        }

        self.waiters.ensure_watcher(&self.dir);
        let initial_snap = self.waiters.snapshot(&id);
        let mut status_tracker = WaitStatusTracker {
            rec: Some(rec),
            last_json_gen: initial_snap.json_gen,
        };
        let deadline = Instant::now() + wait;
        let mut ready_note = String::new();
        let mut checked_lines: usize = 0;
        let mut last_scanned_len: u64 = 0;
        loop {
            let snap = self.waiters.snapshot(&id);
            let status = self.check_wait_status(&id, &mut status_tracker, snap);
            if let Some(m) = &matcher {
                if let Some(hit) = self.find_match_from_line_with_gen(
                    &id,
                    m,
                    0,
                    &mut checked_lines,
                    &mut last_scanned_len,
                    Some(snap.log_gen),
                ) {
                    ready_note = format!("[AXI: ready — matched: {}]\n", truncate(&hit, 160));
                    break;
                }
            }
            // Without wait_for, return once the job runs (pid known) and the wait is over, or
            // as soon as it ends, or as soon as a prompt appears when wait_for_prompt is active.
            if !status.is_live() {
                break;
            }
            if use_prompt_detection {
                let (cur_len, prompt_ready) =
                    self.advance_len_and_prompt_with_gen(&id, Some(snap.log_gen));
                if cur_len > 0 && prompt_ready {
                    break;
                }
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
            self.wait_for_change(&id, snap, deadline, None);
        }

        let mut text = self.render(&id, None, DEFAULT_TAIL_LINES, caller)?;
        text.push_str(&ready_note);
        if read_record(&self.dir, &id).is_some_and(|r| effective_status(&self.dir, &r).is_live()) {
            text.push_str(&format_job_start_hint(&id, caller, effective_interactive));
        }
        Ok(text)
    }

    /// Promotes a live yielded foreground process into a tracked background job.
    ///
    /// Flushes any prefix output (from earlier commands in a POSIX chain) and all buffered bytes
    /// from the yielded process into `<id>.log` atomically before switching the live pipe reader
    /// threads to stream directly into `<id>.log`. Starts the per-job interactive stdin pipe when
    /// `interactive` is true, and spawns an in-daemon supervisor thread enforcing `owner_pid`,
    /// `<id>.kill`, and any optional `hard_timeout` ceiling.
    #[allow(clippy::too_many_arguments)]
    pub fn promote(
        &self,
        command: &str,
        cwd: &Path,
        mut yielded: YieldedProcess,
        prefix_stdout: &mut SpillBuffer,
        prefix_stderr: &mut SpillBuffer,
        owner_pid: Option<u32>,
        interactive: bool,
        tty: bool,
        cols: Option<u16>,
        rows: Option<u16>,
        yielded_after_ms: u64,
        hard_timeout: Option<(Instant, u64)>,
        output_budget: Option<OutputBudget>,
        caller: CallerInterface,
    ) -> Result<String, String> {
        let abort_yielded = |mut yielded: YieldedProcess| {
            let _ = yielded.job.terminate_tree(1);
            let _ = yielded.process.wait_ms(1000);
            drop(yielded.stdin);
            drop(yielded.process);
            drop(yielded.job);
            if let Some(pty) = yielded.pty.take() {
                pty.close();
            }
            if let Some(mut cancel) = yielded.stdin_cancel.take() {
                cancel.cancel();
            }
            for h in yielded.io_threads {
                let _ = h.join();
            }
        };

        let effective_tty = tty || yielded.pty.is_some();
        let (effective_cols, effective_rows) = if effective_tty {
            (
                Some(cols.unwrap_or(DEFAULT_TTY_COLS)),
                Some(rows.unwrap_or(DEFAULT_TTY_ROWS)),
            )
        } else {
            (None, None)
        };
        let effective_interactive = interactive || effective_tty;

        if let Err(e) = fs::create_dir_all(&self.dir) {
            abort_yielded(yielded);
            return Err(format!("create {}: {e}", self.dir.display()));
        }
        self.trigger_gc();

        let mut rec = match self.claim(
            command,
            cwd,
            owner_pid,
            effective_interactive,
            effective_tty,
            effective_cols,
            effective_rows,
        ) {
            Ok(r) => r,
            Err(e) => {
                abort_yielded(yielded);
                return Err(e);
            }
        };
        let id = rec.id.clone();

        let lock = match OpenOptions::new()
            .write(true)
            .create(true)
            .truncate(true)
            .share_mode(0)
            .open(file(&self.dir, &id, "lock"))
        {
            Ok(f) => f,
            Err(e) => {
                abort_yielded(yielded);
                rec.status = JobStatus::Failed;
                rec.ended_ms = Some(now_ms());
                rec.line_count = Some(0);
                rec.log_bytes = Some(0);
                let _ = write_record(&self.dir, &rec);
                self.cache_finished_record(rec);
                return Err(format!("lock promoted job {id}: {e}"));
            }
        };

        let log_path = file(&self.dir, &id, "log");
        let log = match File::create(&log_path) {
            Ok(f) => Arc::new(Mutex::new(f)),
            Err(e) => {
                abort_yielded(yielded);
                rec.status = JobStatus::Failed;
                rec.ended_ms = Some(now_ms());
                rec.line_count = Some(0);
                rec.log_bytes = Some(0);
                let _ = write_record(&self.dir, &rec);
                self.cache_finished_record(rec);
                return Err(format!("create log for promoted job {id}: {e}"));
            }
        };

        let mut initial_written: u64 = 0;
        {
            let mut f = log.lock().unwrap();
            for prefix in [prefix_stdout, prefix_stderr] {
                if !prefix.is_empty() && initial_written < MAX_JOB_LOG_BYTES {
                    let cap = MAX_JOB_LOG_BYTES - initial_written;
                    match prefix.copy_to_capped(&mut *f, cap) {
                        Ok(n) => initial_written += n,
                        Err(e) => {
                            let _ = f.flush();
                            drop(f);
                            abort_yielded(yielded);
                            let (lines, bytes) = measure_log_metrics(&log_path);
                            rec.status = JobStatus::Failed;
                            rec.ended_ms = Some(now_ms());
                            rec.line_count = Some(lines);
                            rec.log_bytes = Some(bytes);
                            let _ = write_record(&self.dir, &rec);
                            self.cache_finished_record(rec);
                            return Err(format!("write prefix log for promoted job {id}: {e}"));
                        }
                    }
                }
            }
            let _ = f.flush();
        }

        if let Err(e) =
            yielded
                .capture
                .switch_to_log(log.clone(), initial_written, MAX_JOB_LOG_BYTES)
        {
            abort_yielded(yielded);
            let _ = log.lock().unwrap().flush();
            let (lines, bytes) = measure_log_metrics(&log_path);
            rec.status = JobStatus::Failed;
            rec.ended_ms = Some(now_ms());
            rec.line_count = Some(lines);
            rec.log_bytes = Some(bytes);
            let _ = write_record(&self.dir, &rec);
            self.cache_finished_record(rec);
            return Err(format!("flush promoted job {id} log: {e}"));
        }

        let owner = match rec.owner_pid {
            Some(pid) => match ProcessHandle::open_for_wait(pid) {
                Some(handle) => Some(handle),
                None => {
                    abort_yielded(yielded);
                    let _ = log.lock().unwrap().flush();
                    let (lines, bytes) = measure_log_metrics(&log_path);
                    rec.status = JobStatus::Killed;
                    rec.reason = Some("session ended".to_string());
                    rec.ended_ms = Some(now_ms());
                    rec.line_count = Some(lines);
                    rec.log_bytes = Some(bytes);
                    let _ = write_record(&self.dir, &rec);
                    self.cache_finished_record(rec);
                    return self.render_with_budget(
                        &id,
                        None,
                        DEFAULT_TAIL_LINES,
                        output_budget,
                        caller,
                    );
                }
            },
            None => None,
        };

        let input_server = if effective_interactive {
            let pipe = job_input_pipe_name(&rec.id, rec.started_ms);
            match start_input_pipe_server(pipe, yielded.stdin.take(), yielded.pty.clone()) {
                Ok(srv) => Some(srv),
                Err(e) => {
                    {
                        let mut f = log.lock().unwrap();
                        let _ = writeln!(f, "[AXI: pipe_error] {e}");
                        let _ = f.flush();
                    }
                    abort_yielded(yielded);
                    let (lines, bytes) = measure_log_metrics(&log_path);
                    rec.status = JobStatus::Failed;
                    rec.exit_code = Some(1);
                    rec.ended_ms = Some(now_ms());
                    rec.line_count = Some(lines);
                    rec.log_bytes = Some(bytes);
                    let _ = write_record(&self.dir, &rec);
                    self.cache_finished_record(rec);
                    return Err(format!("start stdin pipe for promoted job {id}: {e}"));
                }
            }
        } else {
            drop(yielded.stdin.take());
            None
        };

        rec.pid = yielded.process.pid();
        rec.status = JobStatus::Running;
        if let Err(e) = write_record(&self.dir, &rec) {
            if let Some(srv) = input_server {
                srv.stop();
            }
            abort_yielded(yielded);
            return Err(format!("write promoted job {id} record: {e}"));
        }
        self.waiters.notify_job_record_written(&id);

        let dir = self.dir.clone();
        let meta = Arc::clone(&self.meta);
        let waiters = Arc::clone(&self.waiters);
        let daemon_stopping = Arc::clone(&self.daemon_stopping);
        let mut supervisor_rec = rec;
        self.in_daemon_jobs.fetch_add(1, Ordering::SeqCst);
        let in_daemon_guard = InDaemonJobGuard(Arc::clone(&self.in_daemon_jobs));
        thread::spawn(move || {
            // Declare `_guard` before `_lock` so `_lock` is released before `in_daemon_jobs`
            // decrements, ensuring `live_count()` never sees a finished promoted job as live.
            let _guard = in_daemon_guard;
            let _lock = lock;
            let kill_path = file(&dir, &supervisor_rec.id, "kill");
            loop {
                let wait_slice = if daemon_stopping.load(Ordering::SeqCst) {
                    0
                } else {
                    match hard_timeout {
                        Some((deadline, _)) => {
                            let rem = deadline.saturating_duration_since(Instant::now());
                            if rem.is_zero() {
                                0
                            } else {
                                KILL_POLL_MS.min(rem.as_millis().clamp(1, u32::MAX as u128) as u32)
                            }
                        }
                        None => KILL_POLL_MS,
                    }
                };
                if yielded.process.wait_ms(wait_slice) {
                    supervisor_rec.status = JobStatus::Exited;
                    supervisor_rec.exit_code = Some(yielded.process.exit_code());
                    break;
                }
                let timed_out =
                    hard_timeout.is_some_and(|(deadline, _)| Instant::now() >= deadline);
                let session_ended = owner.as_ref().is_some_and(|o| o.wait_ms(0));
                let daemon_stopped = daemon_stopping.load(Ordering::SeqCst);
                if timed_out || session_ended || daemon_stopped || kill_path.exists() {
                    let kill_code = if timed_out { 124 } else { 1 };
                    let _ = yielded.job.terminate_tree(kill_code);
                    let _ = yielded.process.wait_ms(2000);
                    supervisor_rec.status = JobStatus::Killed;
                    if let Some((_, total_ms)) = hard_timeout.filter(|_| timed_out) {
                        supervisor_rec.reason = Some(format!("timeout after {total_ms}ms"));
                    } else if session_ended {
                        supervisor_rec.reason = Some("session ended".to_string());
                    } else if daemon_stopped {
                        supervisor_rec.reason = Some("daemon stopped".to_string());
                    }
                    break;
                }
            }
            if let Some(ref srv) = input_server {
                srv.shutdown.store(true, Ordering::SeqCst);
            }
            let _ = yielded.job.terminate_tree(1);
            // Close the ConPTY handle while `yielded.io_threads` is actively draining the output
            // pipe so ClosePseudoConsole flushes remaining bytes without deadlocking and signals EOF.
            if let Some(pty) = yielded.pty.take() {
                pty.close();
            }
            if let Some(srv) = input_server {
                srv.stop();
            }
            drop(yielded.process);
            drop(yielded.job);
            if let Some(mut cancel) = yielded.stdin_cancel.take() {
                cancel.cancel();
            }
            for h in yielded.io_threads {
                let _ = h.join();
            }
            let _ = log.lock().unwrap().flush();
            let (lines, bytes) = measure_log_metrics(&file(&dir, &supervisor_rec.id, "log"));
            supervisor_rec.ended_ms = Some(now_ms());
            supervisor_rec.line_count = Some(lines);
            supervisor_rec.log_bytes = Some(bytes);
            let _ = write_record(&dir, &supervisor_rec);
            let finished_id = supervisor_rec.id.clone();
            {
                let mut cache = meta.lock().unwrap();
                cache.live.remove(&finished_id);
                cache.finished.insert(finished_id.clone(), supervisor_rec);
            }
            waiters.notify_job_record_written(&finished_id);
            let _ = fs::remove_file(kill_path);
        });

        let mut text =
            self.render_with_budget(&id, None, DEFAULT_TAIL_LINES, output_budget, caller)?;
        match hard_timeout {
            Some((_, total_ms)) => text.push_str(&format!(
                "[AXI: yielded after {yielded_after_ms}ms — continuing as background job {id} (timeout ceiling {total_ms}ms)]\n"
            )),
            None => text.push_str(&format!(
                "[AXI: yielded after {yielded_after_ms}ms — continuing as background job {id}]\n"
            )),
        }
        if read_record(&self.dir, &id).is_some_and(|r| effective_status(&self.dir, &r).is_live()) {
            text.push_str(&format_job_start_hint(&id, caller, effective_interactive));
        }
        Ok(text)
    }

    #[cfg(test)]
    fn lines(&self, id: &str) -> Vec<String> {
        let raw = fs::read(file(&self.dir, id, "log")).unwrap_or_default();
        clean_output(&raw).lines().map(str::to_string).collect()
    }

    fn line_count_and_prompt_for_record(
        &self,
        rec: &JobRecord,
        status: JobStatus,
    ) -> (usize, Option<String>) {
        let log_path = file(&self.dir, &rec.id, "log");
        if let Some(lines) = persisted_line_count(&log_path, rec, status) {
            return (lines, None);
        }
        let entry = self.log_index_for(&rec.id);
        let mut idx = entry.lock().unwrap();
        let stats = idx.advance_count_only(&log_path);
        let total = idx.total_lines();
        let detected_prompt = if status.is_live() && rec.interactive {
            prompt::find_prompt(idx.trailing_line())
        } else {
            None
        };
        drop(idx);
        self.record_advance_stats(stats);
        (total, detected_prompt)
    }

    #[cfg(test)]
    fn line_count_for_record(&self, rec: &JobRecord, status: JobStatus) -> usize {
        self.line_count_and_prompt_for_record(rec, status).0
    }

    #[cfg(test)]
    fn line_count(&self, id: &str) -> usize {
        if let Ok(rec) = self.record(id) {
            let status = if !rec.status.is_live() {
                rec.status
            } else {
                let (resolved, status) = self.resolve_status_tracked(rec);
                if !status.is_live() {
                    self.cache_finished_record(resolved.clone());
                }
                return self.line_count_for_record(&resolved, status);
            };
            return self.line_count_for_record(&rec, status);
        }
        let log_path = file(&self.dir, id, "log");
        let entry = self.log_index_for(id);
        let mut idx = entry.lock().unwrap();
        let stats = idx.advance_count_only(&log_path);
        let total = idx.total_lines();
        drop(idx);
        self.record_advance_stats(stats);
        total
    }

    fn find_match_from_line_with_gen(
        &self,
        id: &str,
        matcher: &LineMatcher,
        min_line: usize,
        checked_lines: &mut usize,
        last_scanned_len: &mut u64,
        log_gen: Option<u64>,
    ) -> Option<String> {
        let log_path = file(&self.dir, id, "log");
        let (span, index_stats) = {
            let entry = self.log_index_for(id);
            let mut idx = entry.lock().unwrap();
            let stats = idx.advance_with_offsets_with_gen(&log_path, log_gen);
            let completed = idx.completed_lines();
            let total = idx.total_lines();
            let scanned_len = idx.scanned_len;
            if total <= min_line {
                *checked_lines = min_line;
                *last_scanned_len = scanned_len;
                (None, stats)
            } else {
                let start_line = (*checked_lines).clamp(min_line, completed);
                let span = if scanned_len == *last_scanned_len && start_line == completed {
                    None
                } else {
                    idx.byte_span(start_line, total)
                };
                *checked_lines = completed.max(min_line);
                *last_scanned_len = scanned_len;
                (span, stats)
            }
        };
        self.record_advance_stats(index_stats);
        let (start_byte, end_byte) = span?;
        let Ok(mut f) = File::open(&log_path) else {
            return None;
        };
        if f.seek(SeekFrom::Start(start_byte)).is_err() {
            return None;
        }
        let mut reader = BufReader::new(f.take(end_byte.saturating_sub(start_byte)));
        let mut line_buf = Vec::new();
        let mut bytes_read = 0u64;
        loop {
            line_buf.clear();
            match reader.read_until(b'\n', &mut line_buf) {
                Ok(0) => break,
                Ok(n) => {
                    bytes_read += n as u64;
                    let cleaned = clean_single_line(&line_buf);
                    if matcher.is_match(&cleaned) {
                        self.record_bytes_read(bytes_read);
                        return Some(cleaned);
                    }
                }
                Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
                Err(_) => break,
            }
        }
        self.record_bytes_read(bytes_read);
        None
    }

    #[cfg(test)]
    fn find_match_since(
        &self,
        id: &str,
        matcher: &LineMatcher,
        checked_lines: &mut usize,
        last_scanned_len: &mut u64,
    ) -> Option<String> {
        self.find_match_from_line_with_gen(id, matcher, 0, checked_lines, last_scanned_len, None)
    }

    fn record(&self, id: &str) -> Result<JobRecord, String> {
        let id = id.trim();
        let Some(_) = job_number(id) else {
            return Err(format!("unknown job id: {id} (see job list)"));
        };
        // Bound first: a guard inside the `if let` would still be held at the second lock below.
        let cached = self.meta.lock().unwrap().finished.get(id).cloned();
        if let Some(cached) = cached {
            if file(&self.dir, id, "json").exists() {
                return Ok(cached);
            }
            let mut cache = self.meta.lock().unwrap();
            cache.finished.remove(id);
            cache.live.remove(id);
            return Err(format!("unknown job id: {id} (see job list)"));
        }
        let rec = self
            .read_record_tracked(id)
            .ok_or_else(|| format!("unknown job id: {id} (see job list)"))?;
        if !rec.status.is_live() {
            self.cache_finished_record(rec.clone());
        }
        Ok(rec)
    }

    pub fn output(
        &self,
        id: &str,
        since_line: Option<usize>,
        tail: Option<usize>,
        caller: CallerInterface,
    ) -> Result<String, String> {
        self.output_with_options(
            id,
            JobOutputOptions {
                since_line,
                tail,
                ..JobOutputOptions::default()
            },
            caller,
        )
        .map(|res| res.text)
    }

    /// Reads job output with optional blocking wait (`wait_ms` / `wait_for`), regex filtering
    /// (`pattern` / `ignore_case`), and cooperative cancellation (`cancel`).
    pub fn output_with_options(
        &self,
        id: &str,
        opts: JobOutputOptions<'_>,
        caller: CallerInterface,
    ) -> Result<JobOutputResult, String> {
        if opts.since_line.is_some() && opts.tail.is_some() {
            return Err("cannot combine 'since_line' and 'tail'; pass only one".to_string());
        }
        if let Some(budget) = opts.output_budget {
            budget.validate()?;
        }
        let wait_matcher = opts
            .wait_for
            .map(|p| {
                LineMatcher::new(p, opts.ignore_case).map_err(|e| format!("invalid wait_for: {e}"))
            })
            .transpose()?;
        let filter_matcher = opts
            .pattern
            .map(|p| {
                LineMatcher::new(p, opts.ignore_case).map_err(|e| format!("invalid pattern: {e}"))
            })
            .transpose()?;

        let initial_snap = self.waiters.snapshot(id.trim());
        let rec = self.record(id)?;
        let use_prompt_detection = resolve_wait_for_prompt(
            opts.wait_for_prompt,
            wait_matcher.is_some(),
            rec.interactive,
        );
        let should_wait = wait_matcher.is_some() || opts.wait_ms.is_some_and(|ms| ms > 0);
        let mut ready_note = String::new();
        let mut cancelled = false;

        if should_wait {
            let wait_ms = match (opts.wait_ms, wait_matcher.is_some()) {
                (Some(ms), _) => ms,
                (None, true) => DEFAULT_JOB_OUTPUT_WAIT_FOR_MS,
                (None, false) => 0,
            };
            let wait = Duration::from_millis(wait_ms);
            let deadline = Instant::now() + wait;
            let pre_meta_snap = self.waiters.snapshot(&rec.id);
            let (initial_total, baseline_scanned_len, initial_prompt_ready) = self
                .advance_log_progress_with_gen(
                    &rec.id,
                    Some(pre_meta_snap.log_gen),
                    wait_matcher.is_some(),
                    use_prompt_detection,
                );
            let min_line = opts.since_line.unwrap_or(initial_total);

            // If caller asked for unread lines after `since_line` without `wait_for` and unread
            // lines already exist, return immediately without sleeping (unless `wait_for_prompt`
            // is active on a live job that has not yet reached a prompt).
            let unread_already_present = wait_matcher.is_none()
                && opts.since_line.is_some_and(|since| initial_total > since)
                && (!use_prompt_detection || initial_prompt_ready || !rec.status.is_live());

            if !unread_already_present {
                let outcome = self.wait_for_job_ready(JobWaitConfig {
                    rec: &rec,
                    initial_json_gen: initial_snap.json_gen,
                    cancel: opts.cancel,
                    wait_matcher: wait_matcher.as_ref(),
                    wait_for_pattern: opts.wait_for,
                    min_line,
                    checked_lines: min_line,
                    last_scanned_len: 0,
                    baseline_scanned_len,
                    since_line: opts.since_line,
                    wait,
                    deadline,
                    readiness: WaitReadinessMode::for_wait(
                        wait_matcher.is_none(),
                        use_prompt_detection,
                    ),
                });
                ready_note = outcome.ready_note;
                cancelled = outcome.cancelled;
            }
        }

        let mut text = if let Some(m) = &filter_matcher {
            self.render_filtered(
                &rec.id,
                opts.since_line,
                opts.tail,
                opts.output_budget,
                m,
                caller,
            )?
        } else {
            let effective_tail = opts
                .tail
                .or(opts.output_budget.and_then(|b| b.max_lines))
                .unwrap_or(DEFAULT_TAIL_LINES);
            self.render_with_budget(
                &rec.id,
                opts.since_line,
                effective_tail,
                opts.output_budget,
                caller,
            )?
        };
        text.push_str(&ready_note);
        Ok(JobOutputResult { text, cancelled })
    }

    /// Writes `input` bytes (and optionally closes stdin when `eof` is true) to an interactive
    /// background job, waits up to `wait` for `wait_for`, job exit, or output settling, and
    /// returns incremental output produced since before the write.
    #[allow(clippy::too_many_arguments)]
    pub fn input(
        &self,
        id: &str,
        input: Option<&str>,
        eof: bool,
        wait_for: Option<&str>,
        wait: Duration,
        wait_for_prompt: Option<bool>,
        output_budget: Option<OutputBudget>,
        caller: CallerInterface,
    ) -> Result<String, String> {
        if let Some(budget) = output_budget {
            budget.validate()?;
        }
        let matcher = wait_for
            .map(|p| LineMatcher::new(p, false).map_err(|e| format!("invalid wait_for: {e}")))
            .transpose()?;
        let initial_snap = self.waiters.snapshot(id.trim());
        let rec = self.record(id)?;
        let use_prompt_detection =
            resolve_wait_for_prompt(wait_for_prompt, matcher.is_some(), rec.interactive);
        if !rec.interactive {
            let hint = match caller {
                CallerInterface::Mcp => {
                    "restart with exec(command=..., background=true, interactive=true)"
                }
                CallerInterface::Cli => "restart the job with interactive=true",
            };
            return Err(format!(
                "job {} is not interactive (stdin is NUL); {hint}",
                rec.id
            ));
        }
        let status = effective_status(&self.dir, &rec);
        if !status.is_live() {
            return Err(format!(
                "job {} is not running ({})",
                rec.id,
                format_job_status(&rec, status)
            ));
        }
        let data = input.unwrap_or("").as_bytes().to_vec();
        if data.is_empty() && !eof {
            return Err("job input requires non-empty input or eof=true".to_string());
        }

        // Record baseline LogIndex position before writing so incomplete trailing prompts (e.g.
        // `>>> `) stay attached to the response lines written onto them.
        let log_path = file(&self.dir, &rec.id, "log");
        let (baseline_line, checked_lines, last_scanned_len) = {
            let entry = self.log_index_for(&rec.id);
            let mut idx = entry.lock().unwrap();
            let stats = idx.advance_with_offsets(&log_path);
            let completed = idx.completed_lines();
            let scanned = idx.scanned_len;
            drop(idx);
            self.record_advance_stats(stats);
            (completed, completed, scanned)
        };
        let baseline_scanned_len = last_scanned_len;

        let pipe = job_input_pipe_name(&rec.id, rec.started_ms);
        let mut conn = connect_pipe_client(&pipe, 2_000).map_err(|e| {
            let fresh_status = read_record(&self.dir, &rec.id)
                .map(|r| format_job_status(&r, effective_status(&self.dir, &r)))
                .unwrap_or_else(|| "unavailable".to_string());
            format!("connect to job {} stdin pipe ({fresh_status}): {e}", rec.id)
        })?;
        let frame = JobInputFrame {
            data,
            eof,
            resize: None,
        };
        write_frame(&mut conn, &frame).map_err(|e| format!("send input to job {}: {e}", rec.id))?;
        let ack: JobInputAck = read_frame(&mut conn)
            .map_err(|e| format!("read input ack from job {}: {e}", rec.id))?;
        if !ack.ok {
            return Err(ack
                .error
                .unwrap_or_else(|| format!("job {} rejected stdin input", rec.id)));
        }
        drop(conn);

        let outcome = self.wait_for_job_ready(JobWaitConfig {
            rec: &rec,
            initial_json_gen: initial_snap.json_gen,
            cancel: None,
            wait_matcher: matcher.as_ref(),
            wait_for_pattern: wait_for,
            min_line: 0,
            checked_lines,
            last_scanned_len,
            baseline_scanned_len,
            since_line: None,
            wait,
            deadline: Instant::now() + wait,
            readiness: WaitReadinessMode::for_wait(matcher.is_none() && !eof, use_prompt_detection),
        });

        let (max_lines, _) = effective_job_limits(output_budget);
        let mut text = self.render_with_budget(
            &rec.id,
            Some(baseline_line),
            max_lines,
            output_budget,
            caller,
        )?;
        text.push_str(&outcome.ready_note);
        Ok(text)
    }

    /// Resizes the ConPTY pseudoconsole of a running `tty=true` background job.
    pub fn resize(
        &self,
        id: &str,
        cols: u16,
        rows: u16,
        caller: CallerInterface,
    ) -> Result<String, String> {
        validate_tty_dims(cols, rows)?;
        let rec = self.record(id)?;
        if !rec.tty {
            let hint = match caller {
                CallerInterface::Mcp => {
                    "restart with exec(command=..., background=true, interactive=true, tty=true)"
                }
                CallerInterface::Cli => "restart the job with tty=true",
            };
            return Err(format!(
                "job {} was not started with tty=true; {hint}",
                rec.id
            ));
        }
        let status = effective_status(&self.dir, &rec);
        if !status.is_live() {
            return Err(format!(
                "job {} is not running ({})",
                rec.id,
                format_job_status(&rec, status)
            ));
        }
        let pipe = job_input_pipe_name(&rec.id, rec.started_ms);
        let mut conn = connect_pipe_client(&pipe, 2_000).map_err(|e| {
            let fresh_status = read_record(&self.dir, &rec.id)
                .map(|r| format_job_status(&r, effective_status(&self.dir, &r)))
                .unwrap_or_else(|| "unavailable".to_string());
            format!(
                "connect to job {} control pipe ({fresh_status}): {e}",
                rec.id
            )
        })?;
        let frame = JobInputFrame {
            data: Vec::new(),
            eof: false,
            resize: Some((cols, rows)),
        };
        write_frame(&mut conn, &frame)
            .map_err(|e| format!("send resize to job {}: {e}", rec.id))?;
        let ack: JobInputAck = read_frame(&mut conn)
            .map_err(|e| format!("read resize ack from job {}: {e}", rec.id))?;
        if !ack.ok {
            return Err(ack
                .error
                .unwrap_or_else(|| format!("job {} rejected resize request", rec.id)));
        }
        Ok(format!(
            "[AXI: job {} · resized to {cols}x{rows}]\n",
            rec.id
        ))
    }

    fn wait_for_job_ready(&self, cfg: JobWaitConfig<'_>) -> JobWaitOutcome {
        self.waiters.ensure_watcher(&self.dir);
        let mut status_tracker = WaitStatusTracker {
            rec: Some(cfg.rec.clone()),
            last_json_gen: cfg.initial_json_gen,
        };
        let mut ready_note = String::new();
        let mut cancelled = false;
        let mut checked_lines = cfg.checked_lines;
        let mut last_scanned_len = cfg.last_scanned_len;
        let mut prev_len = cfg.baseline_scanned_len;
        let mut last_change: Option<Instant> = None;

        loop {
            if cfg.cancel.is_some_and(|c| c.load(Ordering::SeqCst)) {
                cancelled = true;
                break;
            }
            let snap = self.waiters.snapshot(&cfg.rec.id);
            let cur_status = self.check_wait_status(&cfg.rec.id, &mut status_tracker, snap);
            if let Some(m) = cfg.wait_matcher {
                if let Some(hit) = self.find_match_from_line_with_gen(
                    &cfg.rec.id,
                    m,
                    cfg.min_line,
                    &mut checked_lines,
                    &mut last_scanned_len,
                    Some(snap.log_gen),
                ) {
                    ready_note = format!("[AXI: ready — matched: {}]\n", truncate(&hit, 160));
                    break;
                }
            }
            if !cur_status.is_live() {
                break;
            }
            if cfg.readiness != WaitReadinessMode::None {
                let check_prompt = cfg.readiness == WaitReadinessMode::Prompt;
                let (cur_total, cur_len, prompt_ready) = self.advance_log_progress_with_gen(
                    &cfg.rec.id,
                    Some(snap.log_gen),
                    false,
                    check_prompt,
                );
                let ref_len = if check_prompt {
                    cfg.baseline_scanned_len
                } else {
                    prev_len
                };
                let has_new =
                    cfg.since_line.is_some_and(|since| cur_total > since) || cur_len > ref_len;
                if check_prompt {
                    if has_new && prompt_ready {
                        break;
                    }
                } else {
                    if has_new && (cur_len > prev_len || last_change.is_none()) {
                        prev_len = cur_len;
                        last_change = Some(Instant::now());
                    }
                    if last_change.is_some_and(|at| at.elapsed() >= INPUT_SETTLE_QUIET) {
                        break;
                    }
                }
            }
            if Instant::now() >= cfg.deadline {
                if let Some(p) = cfg.wait_for_pattern {
                    ready_note = format!(
                        "[AXI: wait_for {p:?} not matched after {}ms; job still running]\n",
                        cfg.wait.as_millis()
                    );
                }
                break;
            }
            self.wait_for_change(&cfg.rec.id, snap, cfg.deadline, last_change);
        }

        JobWaitOutcome {
            ready_note,
            cancelled,
        }
    }

    fn advance_log_progress_with_gen(
        &self,
        id: &str,
        log_gen: Option<u64>,
        with_offsets: bool,
        check_prompt: bool,
    ) -> (usize, u64, bool) {
        let log_path = file(&self.dir, id, "log");
        let entry = self.log_index_for(id);
        let mut idx = entry.lock().unwrap();
        let stats = if with_offsets {
            idx.advance_with_offsets_with_gen(&log_path, log_gen)
        } else {
            idx.advance_count_only_with_gen(&log_path, log_gen)
        };
        let total = idx.total_lines();
        let len = idx.scanned_len;
        let prompt_ready =
            check_prompt && prompt::analyze_trailing_line(idx.trailing_line()).waiting_for_input;
        drop(idx);
        self.record_advance_stats(stats);
        (total, len, prompt_ready)
    }

    fn advance_len_and_prompt_with_gen(&self, id: &str, log_gen: Option<u64>) -> (u64, bool) {
        let (_, len, prompt_ready) = self.advance_log_progress_with_gen(id, log_gen, false, true);
        (len, prompt_ready)
    }

    #[cfg(test)]
    fn advance_scanned_len(&self, id: &str) -> u64 {
        self.advance_log_progress_with_gen(id, None, false, false).1
    }

    /// Kills one job (or every live job for `all`) and waits for its supervisor to confirm.
    pub fn kill(&self, id: &str, caller: CallerInterface) -> Result<String, String> {
        if id.trim() == "all" {
            let mut out = String::new();
            for jid in self.ids() {
                if self.meta.lock().unwrap().finished.contains_key(&jid) {
                    continue;
                }
                if let Some(rec) = self.read_record_tracked(&jid) {
                    let (resolved, status) = resolve_status(&self.dir, rec);
                    if status.is_live() {
                        out.push_str(self.kill(&jid, caller)?.lines().next().unwrap_or_default());
                        out.push('\n');
                    } else {
                        self.cache_finished_record(resolved);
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
        self.render(&rec.id, None, 10, caller)
    }

    /// Number of jobs whose supervisor is alive.
    pub fn live_count(&self) -> usize {
        let disk_ids = self.ids();
        let disk_set: HashSet<&str> = disk_ids.iter().map(String::as_str).collect();
        let to_check: Vec<String> = {
            let mut cache = self.meta.lock().unwrap();
            if let Some(max_n) = disk_ids.last().and_then(|id| job_number(id)) {
                cache.max_job_num = cache.max_job_num.max(max_n);
            }
            cache.watermark_seeded = true;
            cache
                .finished
                .retain(|id, _| disk_set.contains(id.as_str()));
            cache.live.retain(|id| disk_set.contains(id.as_str()));
            disk_ids
                .iter()
                .filter(|id| !cache.finished.contains_key(id.as_str()))
                .cloned()
                .collect()
        };

        let mut live_count = 0usize;
        let mut newly_finished: Vec<JobRecord> = Vec::new();
        let mut still_live: Vec<String> = Vec::new();
        for id in to_check {
            let Some(rec) = self.read_record_tracked(&id) else {
                continue;
            };
            let (resolved, status) = resolve_status(&self.dir, rec);
            if status.is_live() {
                live_count += 1;
                still_live.push(id);
            } else {
                newly_finished.push(resolved);
            }
        }

        if !newly_finished.is_empty() || !still_live.is_empty() {
            let mut cache = self.meta.lock().unwrap();
            for rec in newly_finished {
                cache.remember_finished(rec);
            }
            for id in still_live {
                cache.live.insert(id);
            }
        }

        live_count
    }

    pub fn list(&self) -> String {
        let disk_ids = self.ids();
        let disk_set: HashSet<&str> = disk_ids.iter().map(String::as_str).collect();
        let entries: Vec<(String, Option<JobRecord>)> = {
            let mut cache = self.meta.lock().unwrap();
            if let Some(max_n) = disk_ids.last().and_then(|id| job_number(id)) {
                cache.max_job_num = cache.max_job_num.max(max_n);
            }
            cache.watermark_seeded = true;
            cache
                .finished
                .retain(|id, _| disk_set.contains(id.as_str()));
            cache.live.retain(|id| disk_set.contains(id.as_str()));
            disk_ids
                .iter()
                .map(|id| (id.clone(), cache.finished.get(id).cloned()))
                .collect()
        };

        let mut out = String::new();
        let mut newly_finished: Vec<JobRecord> = Vec::new();
        let mut still_live: Vec<String> = Vec::new();
        for (id, cached) in entries {
            let (rec, status) = if let Some(rec) = cached {
                let status = rec.status;
                (rec, status)
            } else {
                let Some(rec) = self.read_record_tracked(&id) else {
                    continue;
                };
                let (resolved, status) = resolve_status(&self.dir, rec);
                if status.is_live() {
                    still_live.push(id);
                } else {
                    newly_finished.push(resolved.clone());
                }
                (resolved, status)
            };
            let (lines, detected_prompt) = self.line_count_and_prompt_for_record(&rec, status);
            out.push_str(&self.header_with_status(&rec, status, lines, detected_prompt.as_deref()));
            out.push_str(&format!(" cwd={}\n", rec.cwd));
        }

        if !newly_finished.is_empty() || !still_live.is_empty() {
            let mut cache = self.meta.lock().unwrap();
            for rec in newly_finished {
                cache.remember_finished(rec);
            }
            for id in still_live {
                cache.live.insert(id);
            }
        }

        if out.is_empty() {
            out.push_str("(no background jobs)\n");
        }
        out
    }

    fn header_with_status(
        &self,
        rec: &JobRecord,
        status: JobStatus,
        line_count: usize,
        detected_prompt: Option<&str>,
    ) -> String {
        let state = format_job_status_with_prompt(rec, status, detected_prompt);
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
    fn render(
        &self,
        id: &str,
        since_line: Option<usize>,
        tail: usize,
        caller: CallerInterface,
    ) -> Result<String, String> {
        self.render_with_budget(id, since_line, tail, None, caller)
    }

    /// Renders the header plus either lines after `since_line` (capped) or the last `tail` lines,
    /// applying optional per-call line and byte budgets.
    fn render_with_budget(
        &self,
        id: &str,
        since_line: Option<usize>,
        tail: usize,
        output_budget: Option<OutputBudget>,
        caller: CallerInterface,
    ) -> Result<String, String> {
        let (max_lines, max_bytes) = effective_job_limits(output_budget);
        let rec = self.record(id)?;
        let (rec, status) = if !rec.status.is_live() {
            let status = rec.status;
            (rec, status)
        } else {
            let (resolved, status) = self.resolve_status_tracked(rec);
            if !status.is_live() {
                self.cache_finished_record(resolved.clone());
            }
            (resolved, status)
        };
        let log_path = file(&self.dir, id, "log");
        let (total, start, end, span, detected_prompt, index_stats) = {
            let entry = self.log_index_for(id);
            let mut idx = entry.lock().unwrap();
            let stats = idx.advance_with_offsets(&log_path);
            let total = idx.total_lines();
            let (start, end) = match since_line {
                Some(n) => {
                    let s = n.min(total);
                    (s, (s + max_lines).min(total))
                }
                None => (total.saturating_sub(tail.min(max_lines)), total),
            };
            let span = idx.byte_span(start, end);
            let detected_prompt = if status.is_live() && rec.interactive {
                prompt::find_prompt(idx.trailing_line())
            } else {
                None
            };
            (total, start, end, span, detected_prompt, stats)
        };
        self.record_advance_stats(index_stats);
        let raw = match span {
            Some((start_byte, end_byte)) => {
                let bytes = read_byte_range(&log_path, start_byte, end_byte).unwrap_or_default();
                self.record_bytes_read(bytes.len() as u64);
                bytes
            }
            None => Vec::new(),
        };
        let cleaned = clean_output(&raw);
        let mut body_out = String::new();
        let mut body_bytes = 0usize;
        let mut emitted_start = start + 1;
        let mut emitted_end = start;
        let mut byte_capped = false;
        let mut clipped_line_no: Option<usize> = None;
        if since_line.is_none() {
            let lines: Vec<&str> = cleaned.lines().collect();
            let mut selected: Vec<std::borrow::Cow<'_, str>> = Vec::new();
            let mut shown_start = 0usize;
            let mut shown_end = 0usize;
            for (idx, line) in lines.iter().enumerate().rev() {
                let line_no = start + idx + 1;
                let needed = line.len() + 1;
                if body_bytes.saturating_add(needed) <= max_bytes {
                    selected.push(std::borrow::Cow::Borrowed(*line));
                    body_bytes += needed;
                    if shown_end == 0 {
                        shown_end = line_no;
                    }
                    shown_start = line_no;
                } else if body_bytes == 0 {
                    let avail = max_bytes.saturating_sub(1);
                    let clipped = clip_line_to_bytes(line, avail);
                    selected.push(std::borrow::Cow::Owned(clipped));
                    shown_start = line_no;
                    shown_end = line_no;
                    clipped_line_no = Some(line_no);
                    byte_capped = true;
                    break;
                } else {
                    byte_capped = true;
                    break;
                }
            }
            selected.reverse();
            for line in selected {
                body_out.push_str(&line);
                body_out.push('\n');
            }
            emitted_start = shown_start;
            emitted_end = shown_end;
        } else {
            for (idx, line) in cleaned.lines().enumerate() {
                let line_no = start + idx + 1;
                let needed = line.len() + 1;
                if body_bytes.saturating_add(needed) <= max_bytes {
                    body_out.push_str(line);
                    body_out.push('\n');
                    body_bytes += needed;
                    emitted_end = line_no;
                } else if body_bytes == 0 {
                    let avail = max_bytes.saturating_sub(1);
                    let clipped = clip_line_to_bytes(line, avail);
                    body_out.push_str(&clipped);
                    body_out.push('\n');
                    emitted_end = line_no;
                    clipped_line_no = Some(line_no);
                    byte_capped = true;
                    break;
                } else {
                    byte_capped = true;
                    break;
                }
            }
        }
        let mut out = self.header_with_status(&rec, status, total, detected_prompt.as_deref());
        out.push('\n');
        if since_line.is_none() && emitted_start > 1 {
            out.push_str(&format!(
                "[AXI: showing lines {emitted_start}..{emitted_end}]\n"
            ));
        }
        out.push_str(&body_out);
        if byte_capped {
            if since_line.is_none() {
                let range_hint = match caller {
                    CallerInterface::Cli => format!("axish job output {id} --since-line 0"),
                    CallerInterface::Mcp => {
                        format!("job(action=\"output\", id=\"{id}\", since_line=0)")
                    }
                };
                if let Some(clipped_no) = clipped_line_no {
                    let _ = writeln!(
                        out,
                        "[AXI: output capped at {max_bytes} bytes (line {clipped_no} clipped) -> {range_hint}]"
                    );
                } else {
                    let earlier = emitted_start.saturating_sub(1);
                    let _ = writeln!(
                        out,
                        "[AXI: output capped at {max_bytes} bytes ({earlier} earlier lines) -> {range_hint}]"
                    );
                }
            } else {
                let range_hint = match caller {
                    CallerInterface::Cli => {
                        format!("axish job output {id} --since-line {emitted_end}")
                    }
                    CallerInterface::Mcp => {
                        format!("job(action=\"output\", id=\"{id}\", since_line={emitted_end})")
                    }
                };
                if let Some(clipped_no) = clipped_line_no {
                    let _ = writeln!(
                        out,
                        "[AXI: output capped at {max_bytes} bytes (line {clipped_no} clipped) -> {range_hint}]"
                    );
                } else {
                    let remaining = total.saturating_sub(emitted_end);
                    let _ = writeln!(
                        out,
                        "[AXI: output capped at {max_bytes} bytes ({remaining} more lines) -> {range_hint}]"
                    );
                }
            }
        } else if end < total {
            out.push_str(&format_job_more_lines_hint(id, total - end, end, caller));
        }
        Ok(out)
    }

    /// Streams the requested line range and returns up to `max_lines` matching lines
    /// bounded by `max_bytes`, with 1-based line numbers and a summary or
    /// continuation hint when truncated.
    fn render_filtered(
        &self,
        id: &str,
        since_line: Option<usize>,
        tail: Option<usize>,
        output_budget: Option<OutputBudget>,
        matcher: &LineMatcher,
        caller: CallerInterface,
    ) -> Result<String, String> {
        let (max_lines, max_bytes) = effective_job_limits(output_budget);
        let rec = self.record(id)?;
        let (rec, status) = if !rec.status.is_live() {
            let status = rec.status;
            (rec, status)
        } else {
            let (resolved, status) = self.resolve_status_tracked(rec);
            if !status.is_live() {
                self.cache_finished_record(resolved.clone());
            }
            (resolved, status)
        };
        let log_path = file(&self.dir, id, "log");

        let (total, collector, detected_prompt) = if since_line.is_none() && tail.is_none() {
            self.scan_filtered_single_pass(
                id, &log_path, &rec, status, matcher, max_lines, max_bytes,
            )
        } else {
            self.scan_filtered_indexed(
                id, &log_path, &rec, status, since_line, tail, matcher, max_lines, max_bytes,
            )
        };

        let mut out = self.header_with_status(&rec, status, total, detected_prompt.as_deref());
        out.push('\n');
        if collector.hits == 0 {
            out.push_str("(no matches)\n");
        } else {
            out.push_str(&collector.matches_out);
            if let Some(continue_since) = collector.continue_since {
                let range_hint = match caller {
                    CallerInterface::Cli => format!("--since-line {continue_since}"),
                    CallerInterface::Mcp => format!("since_line={continue_since}"),
                };
                if let Some(clipped_no) = collector.clipped_line_no {
                    let _ = writeln!(
                        out,
                        "[AXI: output capped at {max_bytes} bytes (line {clipped_no} clipped); narrow the pattern or use {range_hint}]"
                    );
                } else {
                    let _ = writeln!(
                        out,
                        "[AXI: output capped at {max_bytes} bytes; narrow the pattern or use {range_hint}]"
                    );
                }
            } else if collector.hits > max_lines {
                let range_hint = match caller {
                    CallerInterface::Cli => format!("--since-line {}", collector.last_shown_line),
                    CallerInterface::Mcp => format!("since_line={}", collector.last_shown_line),
                };
                let _ = writeln!(
                    out,
                    "[AXI: {} matches, first {max_lines} shown; narrow the pattern or use {range_hint}]",
                    collector.hits
                );
            }
        }
        Ok(out)
    }

    /// Streams `<id>.log` from byte 0 in a single `BufReader` pass without building `line_offsets`.
    /// Updates `LogIndex` in count-only mode when scanning reaches EOF.
    #[allow(clippy::too_many_arguments)]
    fn scan_filtered_single_pass(
        &self,
        id: &str,
        log_path: &Path,
        rec: &JobRecord,
        status: JobStatus,
        matcher: &LineMatcher,
        max_lines: usize,
        max_bytes: usize,
    ) -> (usize, MatchCollector, Option<String>) {
        let mut collector = MatchCollector::new(0, max_lines, max_bytes);
        let f = match File::open(log_path) {
            Ok(f) => f,
            Err(e) if e.kind() == io::ErrorKind::NotFound => {
                let entry = self.log_index_for(id);
                entry.lock().unwrap().reset();
                return (0, collector, None);
            }
            Err(_) => {
                let total = persisted_line_count(log_path, rec, status).unwrap_or(0);
                return (total, collector, None);
            }
        };

        let mut reader = BufReader::with_capacity(INDEX_CHUNK_SIZE, f);
        let mut line_buf = Vec::new();
        let mut line_no = 1usize;
        let mut completed_lines = 0usize;
        let mut committed_offset = 0u64;
        let mut scanned_len = 0u64;
        let mut tail_tracker = TrailingLineTracker::new(MAX_PROMPT_LINE_BYTES);
        let mut bytes_read = 0u64;
        let mut byte_capped = false;

        loop {
            line_buf.clear();
            match reader.read_until(b'\n', &mut line_buf) {
                Ok(0) => break,
                Ok(n) => {
                    bytes_read += n as u64;
                    scanned_len += n as u64;
                    let ends_with_nl = line_buf.ends_with(b"\n");
                    let cleaned = clean_single_line(&line_buf);
                    if ends_with_nl {
                        completed_lines += 1;
                        committed_offset = scanned_len;
                        tail_tracker.reset();
                    } else {
                        tail_tracker.feed_without_newlines(&line_buf);
                        if cleaned.is_empty() {
                            break;
                        }
                    }
                    if matcher.is_match(&cleaned) && collector.record_match(line_no, &cleaned) {
                        byte_capped = true;
                        break;
                    }
                    line_no += 1;
                }
                Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
                Err(_) => break,
            }
        }

        let (total, detected_prompt) = if byte_capped {
            if let Some(persisted) = persisted_line_count(log_path, rec, status) {
                (persisted, None)
            } else {
                let file_len = reader.get_ref().metadata().ok().map(|m| m.len());
                let cached_info = {
                    let entry = self.log_index_for(id);
                    let idx = entry.lock().unwrap();
                    (file_len.is_some() && file_len == Some(idx.scanned_len)).then(|| {
                        let prompt = if status.is_live() && rec.interactive {
                            prompt::find_prompt(idx.trailing_line())
                        } else {
                            None
                        };
                        (idx.total_lines(), prompt)
                    })
                };
                if let Some(cached) = cached_info {
                    cached
                } else {
                    // Finish counting raw '\n' bytes in the same open handle without running
                    // `clean_single_line` or `LineMatcher` on skipped tail bytes.
                    let mut chunk = [0u8; INDEX_CHUNK_SIZE];
                    let mut pos = scanned_len;
                    loop {
                        match reader.read(&mut chunk) {
                            Ok(0) => break,
                            Ok(n) => {
                                bytes_read += n as u64;
                                let slice = &chunk[..n];
                                let mut last_nl_end = None;
                                for (i, &b) in slice.iter().enumerate() {
                                    if b == b'\n' {
                                        completed_lines += 1;
                                        committed_offset = pos + i as u64 + 1;
                                        last_nl_end = Some(i + 1);
                                    }
                                }
                                if let Some(after_nl) = last_nl_end {
                                    tail_tracker.reset();
                                    tail_tracker.feed_without_newlines(&slice[after_nl..]);
                                } else {
                                    tail_tracker.feed_without_newlines(slice);
                                }
                                pos += n as u64;
                            }
                            Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
                            Err(_) => break,
                        }
                    }
                    scanned_len = pos;
                    let (trailing_non_empty, trailing_line) = tail_tracker.resolve_trailing();
                    let detected = if status.is_live() && rec.interactive {
                        prompt::find_prompt(&trailing_line)
                    } else {
                        None
                    };
                    let entry = self.log_index_for(id);
                    entry.lock().unwrap().record_count_only_scan(
                        completed_lines,
                        committed_offset,
                        scanned_len,
                        tail_tracker,
                    );
                    (completed_lines + usize::from(trailing_non_empty), detected)
                }
            }
        } else {
            let (trailing_non_empty, trailing_line) = tail_tracker.resolve_trailing();
            let detected = if status.is_live() && rec.interactive {
                prompt::find_prompt(&trailing_line)
            } else {
                None
            };
            let entry = self.log_index_for(id);
            entry.lock().unwrap().record_count_only_scan(
                completed_lines,
                committed_offset,
                scanned_len,
                tail_tracker,
            );
            (completed_lines + usize::from(trailing_non_empty), detected)
        };

        self.record_bytes_read(bytes_read);
        (total, collector, detected_prompt)
    }

    /// Uses `LogIndex` byte offsets to seek directly to the requested `since_line` or `tail`
    /// range and filters matching lines under `max_lines` and `max_bytes`.
    #[allow(clippy::too_many_arguments)]
    fn scan_filtered_indexed(
        &self,
        id: &str,
        log_path: &Path,
        rec: &JobRecord,
        status: JobStatus,
        since_line: Option<usize>,
        tail: Option<usize>,
        matcher: &LineMatcher,
        max_lines: usize,
        max_bytes: usize,
    ) -> (usize, MatchCollector, Option<String>) {
        let (total, start, span, detected_prompt, index_stats) = {
            let entry = self.log_index_for(id);
            let mut idx = entry.lock().unwrap();
            let stats = idx.advance_with_offsets(log_path);
            let total = idx.total_lines();
            let start = match (since_line, tail) {
                (Some(n), _) => n.min(total),
                (None, Some(t)) => total.saturating_sub(t),
                (None, None) => 0,
            };
            let span = idx.byte_span(start, total);
            let detected_prompt = if status.is_live() && rec.interactive {
                prompt::find_prompt(idx.trailing_line())
            } else {
                None
            };
            (total, start, span, detected_prompt, stats)
        };
        self.record_advance_stats(index_stats);

        let mut collector = MatchCollector::new(start, max_lines, max_bytes);
        if let Some((start_byte, end_byte)) = span {
            if let Ok(mut f) = File::open(log_path) {
                if f.seek(SeekFrom::Start(start_byte)).is_ok() {
                    let mut reader = BufReader::with_capacity(
                        INDEX_CHUNK_SIZE,
                        f.take(end_byte.saturating_sub(start_byte)),
                    );
                    let mut line_buf = Vec::new();
                    let mut line_no = start + 1;
                    let mut bytes_read = 0u64;
                    loop {
                        line_buf.clear();
                        match reader.read_until(b'\n', &mut line_buf) {
                            Ok(0) => break,
                            Ok(n) => {
                                bytes_read += n as u64;
                                let cleaned = clean_single_line(&line_buf);
                                if matcher.is_match(&cleaned)
                                    && collector.record_match(line_no, &cleaned)
                                {
                                    break;
                                }
                                line_no += 1;
                            }
                            Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
                            Err(_) => break,
                        }
                    }
                    self.record_bytes_read(bytes_read);
                }
            }
        }
        (total, collector, detected_prompt)
    }
}

fn effective_job_limits(output_budget: Option<OutputBudget>) -> (usize, usize) {
    let budget = output_budget.unwrap_or_default().clamped();
    let max_lines = budget.max_lines.unwrap_or(MAX_OUTPUT_LINES);
    let max_bytes = budget.max_bytes.unwrap_or(DEFAULT_LOG_READ_MAX_BYTES);
    (max_lines, max_bytes)
}

/// Accumulates numbered filtered matches while enforcing both line and byte budgets.
struct MatchCollector {
    matches_out: String,
    hits: usize,
    last_shown_line: usize,
    continue_since: Option<usize>,
    clipped_line_no: Option<usize>,
    max_lines: usize,
    max_bytes: usize,
}

impl MatchCollector {
    fn new(start: usize, max_lines: usize, max_bytes: usize) -> Self {
        Self {
            matches_out: String::new(),
            hits: 0,
            last_shown_line: start,
            continue_since: None,
            clipped_line_no: None,
            max_lines,
            max_bytes,
        }
    }

    /// Records a matching line (1-based `line_no`). Returns `true` when the byte budget is
    /// reached and matching should stop immediately.
    fn record_match(&mut self, line_no: usize, cleaned: &str) -> bool {
        self.hits += 1;
        if self.hits > self.max_lines {
            return false;
        }
        let prefix = format!("{line_no}: ");
        let needed = prefix.len() + cleaned.len() + 1;
        if self.matches_out.len().saturating_add(needed) <= self.max_bytes {
            self.matches_out.push_str(&prefix);
            self.matches_out.push_str(cleaned);
            self.matches_out.push('\n');
            self.last_shown_line = line_no;
            false
        } else if self.matches_out.is_empty() {
            let avail = self.max_bytes.saturating_sub(prefix.len() + 1);
            let clipped = clip_line_to_bytes(cleaned, avail);
            self.matches_out.push_str(&prefix);
            self.matches_out.push_str(&clipped);
            self.matches_out.push('\n');
            self.last_shown_line = line_no;
            self.clipped_line_no = Some(line_no);
            self.continue_since = Some(line_no);
            true
        } else {
            self.continue_since = Some(line_no.saturating_sub(1));
            true
        }
    }
}

/// Options controlling `JobRegistry::output_with_options`.
#[derive(Debug, Default)]
pub struct JobOutputOptions<'a> {
    pub since_line: Option<usize>,
    pub tail: Option<usize>,
    pub wait_for: Option<&'a str>,
    pub wait_ms: Option<u64>,
    pub wait_for_prompt: Option<bool>,
    pub pattern: Option<&'a str>,
    pub ignore_case: bool,
    pub cancel: Option<&'a AtomicBool>,
    pub output_budget: Option<OutputBudget>,
}

/// Resolves whether built-in prompt detection is active for a wait loop.
///
/// Explicit `wait_for` always takes precedence and disables built-in prompt heuristics.
/// Otherwise `wait_for_prompt` defaults to `true` for interactive/tty jobs and `false`
/// for non-interactive background jobs.
fn resolve_wait_for_prompt(
    explicit: Option<bool>,
    has_wait_for: bool,
    is_interactive: bool,
) -> bool {
    if has_wait_for {
        return false;
    }
    explicit.unwrap_or(is_interactive)
}

/// Output returned by `JobRegistry::output_with_options`.
#[derive(Debug)]
pub struct JobOutputResult {
    pub text: String,
    pub cancelled: bool,
}

fn clean_single_line(raw_line: &[u8]) -> String {
    let trimmed = raw_line.strip_suffix(b"\n").unwrap_or(raw_line);
    let trimmed = trimmed.strip_suffix(b"\r").unwrap_or(trimmed);
    clean_output(trimmed)
}

fn format_job_status(rec: &JobRecord, status: JobStatus) -> String {
    match status {
        JobStatus::Exited => format!("exited {}", rec.exit_code.unwrap_or(-1)),
        JobStatus::Killed if rec.reason.is_some() => {
            format!("killed ({})", rec.reason.as_deref().unwrap_or_default())
        }
        other => serde_json::to_value(other)
            .ok()
            .and_then(|v| v.as_str().map(str::to_string))
            .unwrap_or_default(),
    }
}

fn format_job_status_with_prompt(
    rec: &JobRecord,
    status: JobStatus,
    detected_prompt: Option<&str>,
) -> String {
    if status.is_live() && rec.interactive {
        if let Some(prompt) = detected_prompt {
            return format!("waiting_for_input (prompt: {})", truncate(prompt, 40));
        }
    }
    format_job_status(rec, status)
}

fn format_job_start_hint(id: &str, caller: CallerInterface, interactive: bool) -> String {
    match (caller, interactive) {
        (CallerInterface::Cli, false) => format!(
            "[AXI: wait for output with axish job output {id} --since-line <n> --wait-ms <ms> (or --wait-for <regex>); stop with axish job kill {id}]\n"
        ),
        (CallerInterface::Cli, true) => format!(
            "[AXI: send input with axish job input {id} <text>; wait for output with axish job output {id} --since-line <n> --wait-ms <ms> (or --wait-for <regex>); stop with axish job kill {id}]\n"
        ),
        (CallerInterface::Mcp, false) => format!(
            "[AXI: wait for output with job(action=\"output\", id=\"{id}\", since_line=<n>) using wait_ms=<ms> or wait_for=<regex>; stop with job(action=\"kill\", id=\"{id}\")]\n"
        ),
        (CallerInterface::Mcp, true) => format!(
            "[AXI: send input with job(action=\"input\", id=\"{id}\", input=<text>); wait for output with job(action=\"output\", id=\"{id}\", since_line=<n>) using wait_ms=<ms> or wait_for=<regex>; stop with job(action=\"kill\", id=\"{id}\")]\n"
        ),
    }
}

fn format_job_more_lines_hint(
    id: &str,
    remaining: usize,
    end: usize,
    caller: CallerInterface,
) -> String {
    match caller {
        CallerInterface::Cli => {
            format!("[AXI: {remaining} more lines -> axish job output {id} --since-line {end}]\n")
        }
        CallerInterface::Mcp => format!(
            "[AXI: {remaining} more lines -> job(action=\"output\", id=\"{id}\", since_line={end})]\n"
        ),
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
    let log_path = file(dir, id, "log");
    let log = Arc::new(Mutex::new(File::create(&log_path)?));

    // A job owned by an agent session ends with it, so a forgotten dev server cannot leak.
    let owner = match rec.owner_pid {
        Some(pid) => match ProcessHandle::open_for_wait(pid) {
            Some(handle) => Some(handle),
            None => {
                drop(log);
                rec.status = JobStatus::Killed;
                rec.reason = Some("session ended".to_string());
                rec.ended_ms = Some(now_ms());
                rec.line_count = Some(0);
                rec.log_bytes = Some(0);
                return write_record(dir, &rec);
            }
        },
        None => None,
    };

    let spawn_result = if spec.tty {
        let cols = spec.cols.unwrap_or(DEFAULT_TTY_COLS);
        let rows = spec.rows.unwrap_or(DEFAULT_TTY_ROWS);
        match spec.raw_cmdline.as_deref() {
            Some(raw_cmdline) => spawn_verbatim_conpty_in_job(
                Path::new(&spec.program),
                raw_cmdline,
                Some(&spec.cwd),
                None, // the supervisor's own environment is the job's environment
                cols,
                rows,
            ),
            None => spawn_conpty_in_job(
                &spec.program,
                &spec.args,
                Some(&spec.cwd),
                None, // the supervisor's own environment is the job's environment
                cols,
                rows,
            ),
        }
    } else {
        match spec.raw_cmdline.as_deref() {
            Some(raw_cmdline) => spawn_verbatim_in_job(
                Path::new(&spec.program),
                raw_cmdline,
                Some(&spec.cwd),
                None, // the supervisor's own environment is the job's environment
                spec.interactive,
                true,
            ),
            None => spawn_piped_in_job(
                &spec.program,
                &spec.args,
                Some(&spec.cwd),
                None, // the supervisor's own environment is the job's environment
                spec.interactive,
                true,
            ),
        }
    };
    let mut spawned = match spawn_result {
        Ok(s) => s,
        Err(e) => {
            {
                let mut f = log.lock().unwrap();
                let _ = writeln!(f, "[AXI: spawn_error] {}: {e}", spec.program);
                let _ = f.flush();
            }
            drop(log);
            let (lines, bytes) = measure_log_metrics(&log_path);
            rec.status = JobStatus::Failed;
            rec.exit_code = Some(127);
            rec.ended_ms = Some(now_ms());
            rec.line_count = Some(lines);
            rec.log_bytes = Some(bytes);
            return write_record(dir, &rec);
        }
    };

    // Host the per-job Named Pipe before advertising `Running` so immediate `job input` /
    // `job resize` calls never race supervisor startup.
    let input_server = if spec.interactive || spec.tty {
        let pipe = job_input_pipe_name(&rec.id, rec.started_ms);
        match start_input_pipe_server(pipe, spawned.stdin.take(), spawned.pty.clone()) {
            Ok(srv) => Some(srv),
            Err(e) => {
                {
                    let mut f = log.lock().unwrap();
                    let _ = writeln!(f, "[AXI: pipe_error] {e}");
                    let _ = f.flush();
                }
                drop(log);
                drop(spawned.stdin.take());
                drop(spawned.stdout);
                let _ = spawned.job.terminate_tree(1);
                if let Some(pty) = spawned.pty.take() {
                    pty.close();
                }
                let _ = spawned.process.wait_ms(2000);
                let (lines, bytes) = measure_log_metrics(&log_path);
                rec.status = JobStatus::Failed;
                rec.exit_code = Some(1);
                rec.ended_ms = Some(now_ms());
                rec.line_count = Some(lines);
                rec.log_bytes = Some(bytes);
                return write_record(dir, &rec);
            }
        }
    } else {
        None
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
    if let Some(ref srv) = input_server {
        srv.shutdown.store(true, Ordering::SeqCst);
    }
    // The job ends with its main process: stop leftover children so nothing leaks, and close the
    // child's stdin read handle so any stalled stdin write unblocks immediately.
    let _ = spawned.job.terminate_tree(1);
    // Close the ConPTY handle while `readers` is actively draining the output pipe so
    // ClosePseudoConsole flushes remaining bytes without deadlocking and signals EOF.
    if let Some(pty) = spawned.pty.take() {
        pty.close();
    }
    if let Some(srv) = input_server {
        srv.stop();
    }
    for r in readers {
        let _ = r.join();
    }
    let (lines, bytes) = measure_log_metrics(&log_path);
    rec.ended_ms = Some(now_ms());
    rec.line_count = Some(lines);
    rec.log_bytes = Some(bytes);
    write_record(dir, &rec)?;
    let _ = fs::remove_file(kill_path);
    Ok(())
}

fn validate_tty_dims(cols: u16, rows: u16) -> Result<(), String> {
    if cols == 0 || rows == 0 || cols > MAX_TTY_DIM || rows > MAX_TTY_DIM {
        return Err(format!(
            "invalid terminal size {cols}x{rows}: cols and rows must be between 1 and {MAX_TTY_DIM}"
        ));
    }
    Ok(())
}

/// Normalizes `\r\n` and standalone `\n` to `\r` for ConPTY input so newline-terminated commands
/// submit cleanly while raw control bytes (such as `0x03` for Ctrl+C) pass through unchanged.
fn normalize_tty_input(data: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(data.len());
    let mut i = 0;
    while i < data.len() {
        if data[i] == b'\r' && i + 1 < data.len() && data[i + 1] == b'\n' {
            out.push(b'\r');
            i += 2;
        } else if data[i] == b'\n' {
            out.push(b'\r');
            i += 1;
        } else {
            out.push(data[i]);
            i += 1;
        }
    }
    out
}

type InputCommand = (JobInputFrame, mpsc::Sender<JobInputAck>);

struct InputPipeServer {
    pipe_name: String,
    shutdown: Arc<AtomicBool>,
    listener: thread::JoinHandle<()>,
    writer: thread::JoinHandle<()>,
}

impl InputPipeServer {
    fn stop(self) {
        self.shutdown.store(true, Ordering::SeqCst);
        let _ = try_connect_pipe_once(&self.pipe_name, 50);
        let _ = self.listener.join();
        let _ = self.writer.join();
    }
}

fn start_input_pipe_server(
    pipe_name: String,
    mut stdin: Option<File>,
    pty: Option<Arc<PseudoConsole>>,
) -> io::Result<InputPipeServer> {
    let first_pipe = create_pipe_server(&pipe_name, true)?;
    let spare_pipe = create_pipe_server(&pipe_name, false)?;
    let shutdown = Arc::new(AtomicBool::new(false));
    let (tx, rx) = mpsc::channel::<InputCommand>();
    let is_tty = pty.is_some();

    let writer = thread::spawn(move || {
        while let Ok((frame, ack_tx)) = rx.recv() {
            let ack = handle_input_frame(&mut stdin, pty.as_deref(), is_tty, &frame);
            let _ = ack_tx.send(ack);
        }
    });

    let listener_pipe = pipe_name.clone();
    let listener_shutdown = shutdown.clone();
    let listener = thread::spawn(move || {
        let mut current_pipe = first_pipe;
        let mut spare_pipe = spare_pipe;
        loop {
            if wait_for_client(&current_pipe).is_err() {
                if listener_shutdown.load(Ordering::SeqCst) {
                    break;
                }
                current_pipe = spare_pipe;
                match create_pipe_server(&listener_pipe, false) {
                    Ok(p) => spare_pipe = p,
                    Err(_) => break,
                }
                continue;
            }
            if listener_shutdown.load(Ordering::SeqCst) {
                break;
            }
            let connected = current_pipe;
            current_pipe = spare_pipe;
            let next_spare = create_pipe_server(&listener_pipe, false);
            let conn_tx = tx.clone();
            thread::spawn(move || handle_input_connection(connected, conn_tx));
            match next_spare {
                Ok(p) => spare_pipe = p,
                Err(_) => break,
            }
        }
    });

    Ok(InputPipeServer {
        pipe_name,
        shutdown,
        listener,
        writer,
    })
}

fn handle_input_frame(
    stdin: &mut Option<File>,
    pty: Option<&PseudoConsole>,
    is_tty: bool,
    frame: &JobInputFrame,
) -> JobInputAck {
    if let Some((cols, rows)) = frame.resize {
        match pty {
            Some(pty) => {
                if let Err(e) = pty.resize(cols, rows) {
                    return JobInputAck {
                        ok: false,
                        error: Some(format!("resize pseudoconsole failed: {e}")),
                    };
                }
            }
            None => {
                return JobInputAck {
                    ok: false,
                    error: Some("job does not have a ConPTY pseudoconsole".to_string()),
                };
            }
        }
    }

    if frame.data.is_empty() && !frame.eof {
        return JobInputAck {
            ok: true,
            error: None,
        };
    }

    match stdin.as_mut() {
        None => JobInputAck {
            ok: false,
            error: Some("job stdin is already closed (EOF was sent)".to_string()),
        },
        Some(file) => {
            let write_res = if frame.data.is_empty() {
                Ok(())
            } else if is_tty {
                let normalized = normalize_tty_input(&frame.data);
                file.write_all(&normalized).and_then(|()| file.flush())
            } else {
                file.write_all(&frame.data).and_then(|()| file.flush())
            };
            match write_res {
                Ok(()) => {
                    if frame.eof {
                        *stdin = None;
                    }
                    JobInputAck {
                        ok: true,
                        error: None,
                    }
                }
                Err(e) => {
                    *stdin = None;
                    JobInputAck {
                        ok: false,
                        error: Some(format!("write to job stdin failed: {e}")),
                    }
                }
            }
        }
    }
}

fn handle_input_connection(mut conn: File, tx: mpsc::Sender<InputCommand>) {
    let Ok(frame) = read_frame::<_, JobInputFrame>(&mut conn) else {
        return;
    };
    let (ack_tx, ack_rx) = mpsc::channel();
    let ack = if tx.send((frame, ack_tx)).is_err() {
        JobInputAck {
            ok: false,
            error: Some("job stdin closed".to_string()),
        }
    } else {
        ack_rx.recv().unwrap_or(JobInputAck {
            ok: false,
            error: Some("job stdin closed".to_string()),
        })
    };
    let _ = write_frame(&mut conn, &ack);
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
            raw_cmdline: None,
        };
        // Here current_exe is the test harness: it rejects `--job-host` and exits, so the spec
        // file stays on disk exactly as `start` wrote it.
        let _ = reg.start(
            "ping",
            &plan,
            None,
            Duration::from_millis(200),
            None,
            None,
            false,
            false,
            None,
            None,
            CallerInterface::Cli,
        );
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

    fn temp_job_dir(tag: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "axish-jobidx-{tag}-{}-{}",
            std::process::id(),
            now_ms()
        ));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn seed_job(dir: &Path, id: &str, content: &[u8]) {
        let rec = JobRecord {
            id: id.to_string(),
            command: "echo test".to_string(),
            cwd: dir.display().to_string(),
            pid: 1234,
            started_ms: now_ms(),
            status: JobStatus::Exited,
            exit_code: Some(0),
            ended_ms: Some(now_ms()),
            owner_pid: None,
            reason: None,
            interactive: false,
            tty: false,
            cols: None,
            rows: None,
            line_count: None,
            log_bytes: None,
        };
        write_record(dir, &rec).unwrap();
        fs::write(file(dir, id, "log"), content).unwrap();
    }

    fn seed_job_with_metrics(dir: &Path, id: &str, content: &[u8], ended_ms: u64) {
        let log_path = file(dir, id, "log");
        fs::write(&log_path, content).unwrap();
        let (lines, bytes) = measure_log_metrics(&log_path);
        let rec = JobRecord {
            id: id.to_string(),
            command: "echo test".to_string(),
            cwd: dir.display().to_string(),
            pid: 1234,
            started_ms: ended_ms.saturating_sub(1_000),
            status: JobStatus::Exited,
            exit_code: Some(0),
            ended_ms: Some(ended_ms),
            owner_pid: None,
            reason: None,
            interactive: false,
            tty: false,
            cols: None,
            rows: None,
            line_count: Some(lines),
            log_bytes: Some(bytes),
        };
        write_record(dir, &rec).unwrap();
    }

    fn render_body_lines(rendered: &str) -> Vec<&str> {
        rendered
            .lines()
            .skip(1) // header
            .filter(|l| !l.starts_with("[AXI: showing lines ") && !l.starts_with("[AXI: "))
            .collect()
    }

    #[test]
    fn log_index_matches_clean_output_across_edge_cases() {
        let dir = temp_job_dir("parity");
        let reg = JobRegistry::with_dir(dir.clone());

        let cases: &[(&str, &[u8])] = &[
            ("empty", b""),
            ("single_lf", b"hello\n"),
            ("single_crlf", b"hello\r\n"),
            ("unterminated", b"hello without newline"),
            ("multi_mixed", b"one\ntwo\r\nthree\nfour"),
            ("blank_lines", b"\n\r\n\n"),
            (
                "cr_overwrite",
                b"step 1\rstep 2\rstep 3\nprog 10%\rprog 90%\r\npartial 1\rpartial 2",
            ),
            ("trailing_bare_cr", b"line1\n\r\r\r"),
            ("only_bare_cr", b"\r\r"),
            (
                "ansi_sequences",
                b"\x1b[32mgreen\x1b[0m\n\x1b[31m\n\x1b[1mbold tail\x1b[0m",
            ),
            ("ansi_only_tail", b"visible\n\x1b[32m\x1b[0m"),
            ("ansi_only_file", b"\x1b[32m\x1b[0m"),
            ("cp1252_bytes", b"caf\xe9\r\n\x80100\n\x93quoted\x94"),
        ];

        for (i, (name, raw)) in cases.iter().enumerate() {
            let id = format!("j{}", i + 1);
            seed_job(&dir, &id, raw);
            let expected: Vec<String> = clean_output(raw).lines().map(str::to_string).collect();

            assert_eq!(
                reg.line_count(&id),
                expected.len(),
                "line_count mismatch for case {name}"
            );
            assert_eq!(
                reg.lines(&id),
                expected,
                "baseline mismatch for case {name}"
            );

            let full_rendered = reg
                .render(&id, Some(0), MAX_OUTPUT_LINES, CallerInterface::Cli)
                .unwrap();
            let actual_lines: Vec<String> = render_body_lines(&full_rendered)
                .into_iter()
                .map(str::to_string)
                .collect();
            assert_eq!(
                actual_lines, expected,
                "render(since_line=0) mismatch for {name}"
            );

            let tail_rendered = reg.render(&id, None, 2, CallerInterface::Cli).unwrap();
            let expected_tail = &expected[expected.len().saturating_sub(2)..];
            let actual_tail: Vec<String> = render_body_lines(&tail_rendered)
                .into_iter()
                .map(str::to_string)
                .collect();
            assert_eq!(
                actual_tail, expected_tail,
                "render(tail=2) mismatch for {name}"
            );
        }

        // Verify truncation resets LogIndex safely.
        let id = "j99";
        seed_job(&dir, id, b"a\nb\nc\nd\n");
        assert_eq!(reg.line_count(id), 4);
        fs::write(file(&dir, id, "log"), b"short\n").unwrap();
        assert_eq!(reg.line_count(id), 1);
        let rendered = reg.render(id, Some(0), 10, CallerInterface::Cli).unwrap();
        assert_eq!(render_body_lines(&rendered), vec!["short"]);

        // Verify remove_files evicts cached LogIndex entry.
        assert!(reg.log_index.lock().unwrap().contains_key(id));
        reg.remove_files(id);
        assert!(!reg.log_index.lock().unwrap().contains_key(id));

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn wait_for_polling_reads_only_new_bytes_and_matches_split_writes() {
        let dir = temp_job_dir("waitfor");
        let reg = JobRegistry::with_dir(dir.clone());
        let id = "j1";
        seed_job(&dir, id, b"");
        let log_path = file(&dir, id, "log");

        let matcher = LineMatcher::new("listening on :8080", false).unwrap();
        let mut checked_lines = 0usize;
        let mut last_scanned_len = 0u64;

        // Tick 1: append 1000 non-matching lines (~60 KiB).
        {
            let mut f = OpenOptions::new().append(true).open(&log_path).unwrap();
            for i in 0..1000 {
                writeln!(
                    f,
                    "boot line {i:04}: initializing subsystem component alpha"
                )
                .unwrap();
            }
        }
        reg.take_bytes_read();
        assert!(reg
            .find_match_since(id, &matcher, &mut checked_lines, &mut last_scanned_len)
            .is_none());
        assert_eq!(checked_lines, 1000);
        let first_read = reg.take_bytes_read();
        assert!(first_read > 0);

        // Tick 2: no new bytes -> zero reads.
        assert!(reg
            .find_match_since(id, &matcher, &mut checked_lines, &mut last_scanned_len)
            .is_none());
        assert_eq!(reg.take_bytes_read(), 0);

        // Tick 3: append 5 more lines -> reads only the new ~300 bytes, not the earlier 60 KiB.
        {
            let mut f = OpenOptions::new().append(true).open(&log_path).unwrap();
            for i in 1000..1005 {
                writeln!(f, "boot line {i:04}: still starting up").unwrap();
            }
        }
        assert!(reg
            .find_match_since(id, &matcher, &mut checked_lines, &mut last_scanned_len)
            .is_none());
        assert_eq!(checked_lines, 1005);
        let inc_read = reg.take_bytes_read();
        assert!(
            inc_read < 2048,
            "expected incremental read < 2 KiB, got {inc_read} bytes"
        );

        // Tick 4: partial write containing first half of readiness pattern (no newline).
        {
            let mut f = OpenOptions::new().append(true).open(&log_path).unwrap();
            f.write_all(b"\x1b[32mserver listening ").unwrap();
        }
        assert!(reg
            .find_match_since(id, &matcher, &mut checked_lines, &mut last_scanned_len)
            .is_none());
        // Partial line is not committed yet, so checked_lines stays at 1005.
        assert_eq!(checked_lines, 1005);
        let partial_read = reg.take_bytes_read();
        assert!(partial_read < 256, "partial read too large: {partial_read}");

        // Tick 5: no new bytes while partial line sits unchanged -> zero reads.
        assert!(reg
            .find_match_since(id, &matcher, &mut checked_lines, &mut last_scanned_len)
            .is_none());
        assert_eq!(reg.take_bytes_read(), 0);

        // Tick 6: second half of readiness pattern arrives and completes the line.
        {
            let mut f = OpenOptions::new().append(true).open(&log_path).unwrap();
            f.write_all(b"on :8080\x1b[0m\n").unwrap();
        }
        let hit = reg
            .find_match_since(id, &matcher, &mut checked_lines, &mut last_scanned_len)
            .expect("should match pattern split across partial writes");
        assert_eq!(hit, "server listening on :8080");
        assert_eq!(checked_lines, 1006);
        let final_read = reg.take_bytes_read();
        assert!(
            final_read < 256,
            "final match read too large (re-scanned earlier lines?): {final_read}"
        );

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn list_and_render_on_multi_megabyte_log_avoid_full_file_reads() {
        let dir = temp_job_dir("multimb");
        let reg = JobRegistry::with_dir(dir.clone());
        let id = "j1";

        // Build a ~4 MiB log (60,000 lines * ~70 bytes).
        let total_lines = 60_000usize;
        let mut raw = Vec::with_capacity(total_lines * 72);
        for i in 0..total_lines {
            writeln!(
                raw,
                "line-{i:06}: payload 0123456789abcdef0123456789abcdef0123456789"
            )
            .unwrap();
        }
        let file_len = raw.len() as u64;
        assert!(file_len > 3 * 1024 * 1024);
        seed_job(&dir, id, &raw);

        // Cold list on a legacy record scans once via the lightweight line counter without
        // allocating a Vec<u64> offset table.
        reg.take_bytes_read();
        let list_out = reg.list();
        assert!(list_out.contains("60000 lines"), "{list_out}");
        assert_eq!(reg.take_bytes_read(), file_len);
        assert!(
            reg.log_index_for(id).lock().unwrap().line_offsets.is_none(),
            "list() must not allocate line_offsets table"
        );

        // Warm list performs zero reads.
        let list_out_warm = reg.list();
        assert!(list_out_warm.contains("60000 lines"), "{list_out_warm}");
        assert_eq!(
            reg.take_bytes_read(),
            0,
            "cached list must perform zero file reads"
        );

        // First render builds line_offsets on demand; subsequent render(tail=40) reads only the
        // last 40 lines (~3 KiB), far below file_len.
        let first_tail_out = reg
            .render(id, None, DEFAULT_TAIL_LINES, CallerInterface::Cli)
            .unwrap();
        let _ = reg.take_bytes_read();
        assert!(
            reg.log_index_for(id).lock().unwrap().line_offsets.is_some(),
            "render() must populate line_offsets on demand"
        );
        let tail_out = reg
            .render(id, None, DEFAULT_TAIL_LINES, CallerInterface::Cli)
            .unwrap();
        assert_eq!(first_tail_out, tail_out);
        let tail_read = reg.take_bytes_read();
        assert!(
            tail_read < 16 * 1024,
            "render(tail=40) read {tail_read} bytes (expected < 16 KiB)"
        );
        let tail_lines = render_body_lines(&tail_out);
        assert_eq!(tail_lines.len(), DEFAULT_TAIL_LINES);
        assert!(tail_lines[0].starts_with("line-059960:"));
        assert!(tail_lines[39].starts_with("line-059999:"));

        // Render since_line=12345 reads only 200 lines (~14 KiB), far below file_len.
        let slice_out = reg
            .render(id, Some(12_345), DEFAULT_TAIL_LINES, CallerInterface::Cli)
            .unwrap();
        let slice_read = reg.take_bytes_read();
        assert!(
            slice_read < 64 * 1024,
            "render(since_line=12345) read {slice_read} bytes (expected < 64 KiB)"
        );
        let slice_lines = render_body_lines(&slice_out);
        assert_eq!(slice_lines.len(), MAX_OUTPUT_LINES);
        assert!(slice_lines[0].starts_with("line-012345:"));
        assert!(slice_lines[199].starts_with("line-012544:"));
        assert!(
            slice_out.contains("axish job output j1 --since-line 12545"),
            "{slice_out}"
        );
        assert!(!slice_out.contains("read_log"), "{slice_out}");

        let mcp_slice = reg
            .render(id, Some(12_345), DEFAULT_TAIL_LINES, CallerInterface::Mcp)
            .unwrap();
        assert!(
            mcp_slice.contains("job(action=\"output\", id=\"j1\", since_line=12545)"),
            "{mcp_slice}"
        );
        assert!(!mcp_slice.contains("axish job"), "{mcp_slice}");
        assert!(!mcp_slice.contains("job output"), "{mcp_slice}");

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn start_and_more_lines_hints_match_caller_interface() {
        let cli_start = format_job_start_hint("j3", CallerInterface::Cli, false);
        assert!(cli_start.contains("axish job output j3 --since-line <n>"));
        assert!(cli_start.contains("axish job kill j3"));
        assert!(!cli_start.contains("axish job input"));
        assert!(!cli_start.contains("read_log"));

        let cli_interactive = format_job_start_hint("j3", CallerInterface::Cli, true);
        assert!(cli_interactive.contains("axish job input j3 <text>"));
        assert!(cli_interactive.contains("axish job output j3 --since-line <n>"));
        assert!(cli_interactive.contains("axish job kill j3"));

        let mcp_start = format_job_start_hint("j3", CallerInterface::Mcp, false);
        assert!(mcp_start.contains("job(action=\"output\", id=\"j3\", since_line=<n>)"));
        assert!(mcp_start.contains("job(action=\"kill\", id=\"j3\")"));
        assert!(!mcp_start.contains("action=\"input\""));
        assert!(!mcp_start.contains("axish "));
        assert!(!mcp_start.contains("job output"));

        let mcp_interactive = format_job_start_hint("j3", CallerInterface::Mcp, true);
        assert!(mcp_interactive.contains("job(action=\"input\", id=\"j3\", input=<text>)"));
        assert!(mcp_interactive.contains("job(action=\"output\", id=\"j3\", since_line=<n>)"));
        assert!(mcp_interactive.contains("job(action=\"kill\", id=\"j3\")"));
        assert!(!mcp_interactive.contains("axish "));
    }

    #[test]
    fn input_rejects_non_interactive_and_exited_jobs() {
        let dir = temp_job_dir("inputerr");
        let reg = JobRegistry::with_dir(dir.clone());

        // Non-interactive job (even if exited) explains interactive=true.
        seed_job(&dir, "j1", b"hello\n");
        let err = reg
            .input(
                "j1",
                Some("y\n"),
                false,
                None,
                Duration::from_millis(100),
                None,
                None,
                CallerInterface::Mcp,
            )
            .unwrap_err();
        assert!(err.contains("not interactive"), "{err}");
        assert!(err.contains("interactive=true"), "{err}");

        // Interactive but exited job reports exited status.
        let mut exited_rec = read_record(&dir, "j1").unwrap();
        exited_rec.id = "j2".to_string();
        exited_rec.interactive = true;
        exited_rec.status = JobStatus::Exited;
        exited_rec.exit_code = Some(0);
        write_record(&dir, &exited_rec).unwrap();
        let err = reg
            .input(
                "j2",
                Some("y\n"),
                false,
                None,
                Duration::from_millis(100),
                None,
                None,
                CallerInterface::Cli,
            )
            .unwrap_err();
        assert!(err.contains("not running"), "{err}");
        assert!(err.contains("exited 0"), "{err}");

        // Unknown job id returns unknown job error.
        let err = reg
            .input(
                "j99",
                Some("y\n"),
                false,
                None,
                Duration::from_millis(100),
                None,
                None,
                CallerInterface::Cli,
            )
            .unwrap_err();
        assert!(err.contains("unknown job id"), "{err}");

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn per_job_log_index_mutex_does_not_block_other_jobs_or_gc() {
        let dir = temp_job_dir("sharded");
        let reg = Arc::new(JobRegistry::with_dir(dir.clone()));

        seed_job(&dir, "j1", b"job1 line1\njob1 line2\n");
        let j2_body = b"job2 alpha\njob2 ready\njob2 omega\n";
        seed_job(&dir, "j2", j2_body);

        // Hold j1's per-job mutex across all operations on j2 and GC eviction.
        let j1_entry = reg.log_index_for("j1");
        let _j1_guard = j1_entry.lock().unwrap();

        let (tx, rx) = mpsc::channel();
        let reg_bg = Arc::clone(&reg);
        let handle = thread::spawn(move || {
            assert_eq!(reg_bg.line_count("j2"), 3);
            assert_eq!(reg_bg.advance_scanned_len("j2"), j2_body.len() as u64);

            let matcher = LineMatcher::new("ready", false).unwrap();
            let mut checked_lines = 0usize;
            let mut last_scanned_len = 0u64;
            let hit = reg_bg
                .find_match_since("j2", &matcher, &mut checked_lines, &mut last_scanned_len)
                .expect("should match line in j2 without blocking on j1");
            assert_eq!(hit, "job2 ready");

            let rendered = reg_bg
                .render("j2", Some(0), MAX_OUTPUT_LINES, CallerInterface::Cli)
                .unwrap();
            assert_eq!(
                render_body_lines(&rendered),
                vec!["job2 alpha", "job2 ready", "job2 omega"]
            );

            assert!(reg_bg.log_index.lock().unwrap().contains_key("j2"));
            reg_bg.remove_files("j2");
            assert!(!reg_bg.log_index.lock().unwrap().contains_key("j2"));

            // Removing j1 detaches its map entry without acquiring j1's held per-job mutex.
            reg_bg.remove_files("j1");
            assert!(!reg_bg.log_index.lock().unwrap().contains_key("j1"));

            tx.send(()).unwrap();
        });

        rx.recv_timeout(Duration::from_secs(2))
            .expect("operations on j2 or remove_files blocked while j1 mutex was held");
        drop(_j1_guard);
        handle.join().unwrap();

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    #[ignore = "benchmark: run with cargo test -p axish-daemon --release -- --ignored --nocapture"]
    fn bench_16mib_log_baseline_vs_indexed() {
        let dir = temp_job_dir("bench16m");
        let reg = JobRegistry::with_dir(dir.clone());
        let id = "j1";

        let line =
            b"\x1b[36m[info]\x1b[0m 2026-01-01T00:00:00Z worker=01 processed batch=42 status=ok\n";
        let target_bytes = 16 * 1024 * 1024;
        let line_count = target_bytes / line.len();
        let mut raw = Vec::with_capacity(line_count * line.len());
        for _ in 0..line_count {
            raw.extend_from_slice(line);
        }
        seed_job(&dir, id, &raw);

        // Baseline: full-file lines()
        let t0 = Instant::now();
        let base_lines = reg.lines(id);
        let base_single = t0.elapsed();
        assert_eq!(base_lines.len(), line_count);

        // Indexed cold build + warm list
        let t1 = Instant::now();
        let _ = reg.list();
        let indexed_cold_list = t1.elapsed();

        let t2 = Instant::now();
        let _ = reg.list();
        let indexed_warm_list = t2.elapsed();

        // Indexed render (tail=40)
        let t3 = Instant::now();
        let _ = reg
            .render(id, None, DEFAULT_TAIL_LINES, CallerInterface::Cli)
            .unwrap();
        let indexed_render = t3.elapsed();

        // 20-tick wait_for polling (baseline vs indexed)
        let matcher = LineMatcher::new("NEVER_MATCHES_THIS_SENTINEL", false).unwrap();
        let t4 = Instant::now();
        for _ in 0..20 {
            let _ = reg.lines(id).iter().find(|l| matcher.is_match(l));
        }
        let base_poll_20 = t4.elapsed();

        let mut checked_lines = 0usize;
        let mut last_scanned_len = 0u64;
        let log_path = file(&dir, id, "log");
        let t5 = Instant::now();
        for i in 0..20 {
            if i > 0 {
                let mut f = OpenOptions::new().append(true).open(&log_path).unwrap();
                writeln!(f, "tick {i} heartbeat").unwrap();
            }
            let _ = reg.find_match_since(id, &matcher, &mut checked_lines, &mut last_scanned_len);
        }
        let indexed_poll_20 = t5.elapsed();

        eprintln!(
            "16 MiB benchmark ({line_count} lines):\n  \
             baseline lines():      {base_single:?}\n  \
             indexed cold list():   {indexed_cold_list:?}\n  \
             indexed warm list():   {indexed_warm_list:?}\n  \
             indexed render(40):    {indexed_render:?}\n  \
             baseline 20-tick poll: {base_poll_20:?}\n  \
             indexed  20-tick poll: {indexed_poll_20:?}"
        );

        let _ = fs::remove_dir_all(&dir);

        // 32-job cold list, live_count, and gc-loaded start/claim benchmark.
        let dir32 = temp_job_dir("bench32");
        let per_job_bytes = 4 * 1024 * 1024;
        let lines_per_job = per_job_bytes / line.len();
        let mut raw4m = Vec::with_capacity(lines_per_job * line.len());
        for _ in 0..lines_per_job {
            raw4m.extend_from_slice(line);
        }
        let now = now_ms();
        for i in 1..=MAX_FINISHED_JOBS {
            let jid = format!("j{i}");
            seed_job_with_metrics(&dir32, &jid, &raw4m, now - 1_000);
        }

        let mut cold_list_times = Vec::new();
        let mut cold_list_bytes = 0u64;
        for _ in 0..5 {
            let fresh_reg = JobRegistry::with_dir(dir32.clone());
            fresh_reg.take_bytes_read();
            let t = Instant::now();
            let out = fresh_reg.list();
            cold_list_times.push(t.elapsed());
            assert!(out.contains(&format!("{lines_per_job} lines")));
            cold_list_bytes = fresh_reg.take_bytes_read();
        }
        cold_list_times.sort();

        let reg32 = JobRegistry::with_dir(dir32.clone());
        assert_eq!(reg32.live_count(), 0);
        reg32.take_json_reads();
        let t_live = Instant::now();
        for _ in 0..100 {
            assert_eq!(reg32.live_count(), 0);
        }
        let live_100 = t_live.elapsed();
        let live_json_reads = reg32.take_json_reads();

        // Seed 48 expired jobs to compare sync gc+claim vs async trigger_gc+claim.
        let expired_ms = now.saturating_sub(FINISHED_JOB_TTL.as_millis() as u64 + 60_000);
        for i in (MAX_FINISHED_JOBS + 1)..=(MAX_FINISHED_JOBS + 48) {
            let jid = format!("j{i}");
            seed_job_with_metrics(&dir32, &jid, b"expired log\n", expired_ms);
        }
        let t_async_start = Instant::now();
        reg32.trigger_gc();
        let claimed = reg32
            .claim("echo bench", &dir32, None, false, false, None, None)
            .unwrap();
        let async_start_elapsed = t_async_start.elapsed();
        assert!(job_number(&claimed.id).is_some());

        eprintln!(
            "32x4MiB job registry benchmark:\n  \
             cold list median (5 runs): {:?} (bytes_read={cold_list_bytes})\n  \
             warm live_count x100:      {live_100:?} ({:?}/call, json_reads={live_json_reads})\n  \
             async trigger_gc + claim:  {async_start_elapsed:?}",
            cold_list_times[2],
            live_100 / 100
        );

        // Wait briefly for background GC to finish before removing temp dir.
        let deadline = Instant::now() + Duration::from_secs(2);
        while reg32.gc_in_flight.load(Ordering::Acquire) && Instant::now() < deadline {
            thread::sleep(Duration::from_millis(5));
        }
        let _ = fs::remove_dir_all(&dir32);
    }

    #[test]
    fn cold_list_uses_persisted_line_counts_with_zero_log_reads_and_detects_truncation() {
        let dir = temp_job_dir("persisted");
        let now = now_ms();

        seed_job_with_metrics(&dir, "j1", b"alpha\nbeta\ngamma\n", now - 2_000);
        seed_job_with_metrics(&dir, "j2", b"visible\n\x1b[32m\x1b[0m", now - 1_500);
        seed_job_with_metrics(&dir, "j3", b"", now - 1_000);
        seed_job_with_metrics(&dir, "j4", b"line1\npartial tail", now - 500);

        let reg = JobRegistry::with_dir(dir.clone());
        reg.take_bytes_read();
        let listed = reg.list();
        assert_eq!(
            reg.take_bytes_read(),
            0,
            "cold list over persisted finished jobs must perform zero log byte reads"
        );
        assert!(
            listed.contains("j1 · exited 0") && listed.contains("3 lines"),
            "{listed}"
        );
        assert!(
            listed.contains("j2 · exited 0") && listed.contains("1 lines"),
            "{listed}"
        );
        assert!(
            listed.contains("j3 · exited 0") && listed.contains("0 lines"),
            "{listed}"
        );
        assert!(
            listed.contains("j4 · exited 0") && listed.contains("2 lines"),
            "{listed}"
        );
        assert_eq!(reg.line_count("j1"), 3);
        assert_eq!(reg.line_count("j2"), 1);
        assert_eq!(reg.line_count("j3"), 0);
        assert_eq!(reg.line_count("j4"), 2);
        assert_eq!(reg.take_bytes_read(), 0);

        // External truncation changes file length -> persisted log_bytes mismatch triggers rescan.
        fs::write(file(&dir, "j1", "log"), b"only one\n").unwrap();
        assert_eq!(reg.line_count("j1"), 1);
        assert!(reg.take_bytes_read() > 0);
        let listed_after = reg.list();
        assert!(
            listed_after
                .lines()
                .find(|l| l.contains("job j1 ·"))
                .unwrap()
                .contains("1 lines"),
            "{listed_after}"
        );

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn live_count_caches_finished_records_and_tracks_supervisor_exit_and_external_seeding() {
        let dir = temp_job_dir("livecache");
        let now = now_ms();

        for i in 1..=6 {
            seed_job_with_metrics(&dir, &format!("j{i}"), b"done\n", now - 5_000);
        }

        // Seed live job j7 with an exclusively held lock file (simulating detached supervisor).
        let j7_lock = OpenOptions::new()
            .write(true)
            .create(true)
            .truncate(true)
            .share_mode(0)
            .open(file(&dir, "j7", "lock"))
            .unwrap();
        let mut j7_rec = JobRecord {
            id: "j7".to_string(),
            command: "sleep 60".to_string(),
            cwd: dir.display().to_string(),
            pid: 7777,
            started_ms: now - 1_000,
            status: JobStatus::Running,
            exit_code: None,
            ended_ms: None,
            owner_pid: None,
            reason: None,
            interactive: false,
            tty: false,
            cols: None,
            rows: None,
            line_count: None,
            log_bytes: None,
        };
        write_record(&dir, &j7_rec).unwrap();

        let reg = JobRegistry::with_dir(dir.clone());
        assert_eq!(reg.live_count(), 1);
        assert_eq!(reg.take_json_reads(), 7);

        // Subsequent live_count only checks live job j7, never re-reading cached j1..j6.
        assert_eq!(reg.live_count(), 1);
        assert_eq!(
            reg.take_json_reads(),
            1,
            "warm live_count must not re-read cached finished JSON records"
        );

        // Simulate detached supervisor exit: write final record and release lock.
        j7_rec.status = JobStatus::Exited;
        j7_rec.exit_code = Some(0);
        j7_rec.ended_ms = Some(now_ms());
        j7_rec.line_count = Some(0);
        j7_rec.log_bytes = Some(0);
        write_record(&dir, &j7_rec).unwrap();
        drop(j7_lock);

        assert_eq!(reg.live_count(), 0);
        assert_eq!(reg.take_json_reads(), 1);

        // Now all 7 are cached finished -> zero JSON reads.
        assert_eq!(reg.live_count(), 0);
        assert_eq!(reg.take_json_reads(), 0);

        // External seeding of a new live job j8 and finished job j9.
        let _j8_lock = OpenOptions::new()
            .write(true)
            .create(true)
            .truncate(true)
            .share_mode(0)
            .open(file(&dir, "j8", "lock"))
            .unwrap();
        let j8_rec = JobRecord {
            id: "j8".to_string(),
            command: "dev server".to_string(),
            cwd: dir.display().to_string(),
            pid: 8888,
            started_ms: now_ms(),
            status: JobStatus::Running,
            exit_code: None,
            ended_ms: None,
            owner_pid: None,
            reason: None,
            interactive: false,
            tty: false,
            cols: None,
            rows: None,
            line_count: None,
            log_bytes: None,
        };
        write_record(&dir, &j8_rec).unwrap();
        seed_job_with_metrics(&dir, "j9", b"ext\n", now_ms());

        assert_eq!(reg.live_count(), 1);
        assert_eq!(
            reg.take_json_reads(),
            2,
            "live_count must only read newly seeded j8 and j9, not cached j1..j7"
        );

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn async_gc_coalesces_and_enforces_ttl_and_max_finished_jobs() {
        let dir = temp_job_dir("asyncgc");
        let now = now_ms();
        let expired_ms = now.saturating_sub(FINISHED_JOB_TTL.as_millis() as u64 + 60_000);

        // Seed 5 expired jobs (j1..j5) and 38 recent finished jobs (j6..j43).
        for i in 1..=5 {
            seed_job_with_metrics(&dir, &format!("j{i}"), b"expired\n", expired_ms + i as u64);
        }
        for i in 6..=43 {
            seed_job_with_metrics(
                &dir,
                &format!("j{i}"),
                b"recent\n",
                now.saturating_sub(10_000) + i as u64,
            );
        }

        let reg = JobRegistry::with_dir(dir.clone());
        // Populate log_index and meta cache so we verify eviction.
        let _ = reg.list();
        let _ = reg.log_index_for("j1");
        assert!(reg.meta.lock().unwrap().finished.contains_key("j1"));
        assert!(reg.log_index.lock().unwrap().contains_key("j1"));

        // Verify in-flight guard coalesces triggers when already active.
        reg.gc_in_flight.store(true, Ordering::Release);
        reg.trigger_gc();
        assert!(file(&dir, "j1", "json").exists());
        reg.gc_in_flight.store(false, Ordering::Release);

        // Trigger async GC and immediately claim a new job without waiting for deletion.
        reg.trigger_gc();
        let claimed = reg
            .claim("echo fast", &dir, None, false, false, None, None)
            .unwrap();
        assert_eq!(claimed.id, "j44");

        // Wait for background GC thread to complete.
        let deadline = Instant::now() + Duration::from_secs(5);
        while reg.gc_in_flight.load(Ordering::Acquire) && Instant::now() < deadline {
            thread::sleep(Duration::from_millis(5));
        }
        assert!(
            !reg.gc_in_flight.load(Ordering::Acquire),
            "background GC did not complete within 5s"
        );

        // All 5 expired jobs and the 6 oldest recent finished jobs (j6..j11) must be removed,
        // leaving 32 recent finished jobs (j12..j43) plus the live claimed job j44.
        for i in 1..=11 {
            let id = format!("j{i}");
            assert!(
                !file(&dir, &id, "json").exists(),
                "{id}.json should be deleted"
            );
            assert!(!reg.log_index.lock().unwrap().contains_key(&id));
            assert!(!reg.meta.lock().unwrap().finished.contains_key(&id));
        }
        for i in 12..=43 {
            let id = format!("j{i}");
            assert!(
                file(&dir, &id, "json").exists(),
                "{id}.json should be retained"
            );
        }
        assert!(file(&dir, "j44", "json").exists());

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn normalize_tty_input_converts_newlines_and_preserves_control_bytes() {
        assert_eq!(normalize_tty_input(b"print(1)\n"), b"print(1)\r");
        assert_eq!(normalize_tty_input(b"print(1)\r\n"), b"print(1)\r");
        assert_eq!(normalize_tty_input(b"a\nb\r\nc\r"), b"a\rb\rc\r");
        assert_eq!(normalize_tty_input(b"\x03"), b"\x03");
        assert_eq!(normalize_tty_input(b"\x1b[A"), b"\x1b[A");
        assert_eq!(normalize_tty_input(b""), b"");
    }

    #[test]
    fn validate_tty_dims_rejects_zero_and_overflow() {
        assert!(validate_tty_dims(120, 30).is_ok());
        assert!(validate_tty_dims(1, 1).is_ok());
        assert!(validate_tty_dims(MAX_TTY_DIM, MAX_TTY_DIM).is_ok());
        assert!(validate_tty_dims(0, 30).is_err());
        assert!(validate_tty_dims(120, 0).is_err());
        assert!(validate_tty_dims(MAX_TTY_DIM + 1, 30).is_err());
    }

    #[test]
    fn output_with_options_rejects_invalid_regexes_before_waiting_or_scanning() {
        let dir = temp_job_dir("outbadre");
        let reg = JobRegistry::with_dir(dir.clone());
        seed_job(&dir, "j1", b"hello\n");

        let err_wait = reg
            .output_with_options(
                "j1",
                JobOutputOptions {
                    wait_for: Some("[unclosed"),
                    wait_ms: Some(5000),
                    ..JobOutputOptions::default()
                },
                CallerInterface::Mcp,
            )
            .unwrap_err();
        assert!(err_wait.contains("invalid wait_for"), "{err_wait}");

        let err_pat = reg
            .output_with_options(
                "j1",
                JobOutputOptions {
                    pattern: Some("(unclosed"),
                    ..JobOutputOptions::default()
                },
                CallerInterface::Cli,
            )
            .unwrap_err();
        assert!(err_pat.contains("invalid pattern"), "{err_pat}");

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn output_pattern_filters_large_logs_with_line_numbers_and_cap() {
        let dir = temp_job_dir("outfilter");
        let reg = JobRegistry::with_dir(dir.clone());

        let mut content = String::new();
        for i in 1..=350 {
            if i == 10 {
                content.push_str("\x1b[31mError: mixed case failure\x1b[0m\n");
            } else if i % 2 == 0 {
                content.push_str(&format!("FAIL item {i}\n"));
            } else {
                content.push_str(&format!("ok line {i}\n"));
            }
        }
        seed_job(&dir, "j1", content.as_bytes());

        // Case-insensitive search across all 350 lines finds line 10 and even lines > 200.
        let res = reg
            .output_with_options(
                "j1",
                JobOutputOptions {
                    pattern: Some("error|fail"),
                    ignore_case: true,
                    ..JobOutputOptions::default()
                },
                CallerInterface::Mcp,
            )
            .unwrap();
        assert!(!res.cancelled);
        assert!(
            res.text.contains("10: Error: mixed case failure\n"),
            "{}",
            res.text
        );
        assert!(res.text.contains("350: FAIL item 350\n"), "{}", res.text);
        assert!(!res.text.contains("ok line"), "{}", res.text);

        // Case-sensitive skips line 10 ("Error:").
        let sensitive = reg
            .output_with_options(
                "j1",
                JobOutputOptions {
                    pattern: Some("^FAIL"),
                    ignore_case: false,
                    ..JobOutputOptions::default()
                },
                CallerInterface::Cli,
            )
            .unwrap();
        assert!(!sensitive.text.contains("10: Error:"), "{}", sensitive.text);
        assert!(
            sensitive.text.contains("2: FAIL item 2\n"),
            "{}",
            sensitive.text
        );

        // Exceeding MAX_OUTPUT_LINES (200) caps output and emits caller-specific hint.
        let mut many = String::new();
        for i in 1..=250 {
            let _ = writeln!(many, "ERROR line {i}");
        }
        seed_job(&dir, "j2", many.as_bytes());
        let mcp_capped = reg
            .output_with_options(
                "j2",
                JobOutputOptions {
                    pattern: Some("^ERROR"),
                    ..JobOutputOptions::default()
                },
                CallerInterface::Mcp,
            )
            .unwrap();
        assert!(
            mcp_capped.text.contains(
                "[AXI: 250 matches, first 200 shown; narrow the pattern or use since_line=200]"
            ),
            "{}",
            mcp_capped.text
        );
        assert!(
            !mcp_capped.text.contains("201: ERROR"),
            "{}",
            mcp_capped.text
        );

        let cli_capped = reg
            .output_with_options(
                "j2",
                JobOutputOptions {
                    pattern: Some("^ERROR"),
                    ..JobOutputOptions::default()
                },
                CallerInterface::Cli,
            )
            .unwrap();
        assert!(
            cli_capped.text.contains(
                "[AXI: 250 matches, first 200 shown; narrow the pattern or use --since-line 200]"
            ),
            "{}",
            cli_capped.text
        );

        // No matches emits (no matches).
        let none = reg
            .output_with_options(
                "j1",
                JobOutputOptions {
                    pattern: Some("NO_SUCH_TOKEN"),
                    ..JobOutputOptions::default()
                },
                CallerInterface::Mcp,
            )
            .unwrap();
        assert!(none.text.contains("(no matches)"), "{}", none.text);

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn output_wait_blocks_for_new_lines_wait_for_timeout_and_cancel() {
        let dir = temp_job_dir("outwait");
        let reg = Arc::new(JobRegistry::with_dir(dir.clone()));

        // Seed a live job with an exclusive lock held by this test.
        seed_job(&dir, "j1", b"line 1\n");
        let mut rec = read_record(&dir, "j1").unwrap();
        rec.status = JobStatus::Running;
        rec.exit_code = None;
        rec.ended_ms = None;
        write_record(&dir, &rec).unwrap();
        let _lock = OpenOptions::new()
            .create(true)
            .truncate(false)
            .write(true)
            .share_mode(0)
            .open(file(&dir, "j1", "lock"))
            .unwrap();

        // 1. wait_for returns as soon as matching line is appended.
        let dir_w = dir.clone();
        let writer = thread::spawn(move || {
            thread::sleep(Duration::from_millis(80));
            let mut f = OpenOptions::new()
                .append(true)
                .open(file(&dir_w, "j1", "log"))
                .unwrap();
            writeln!(f, "server listening on 127.0.0.1:8080").unwrap();
        });
        let t0 = Instant::now();
        let res = reg
            .output_with_options(
                "j1",
                JobOutputOptions {
                    since_line: Some(1),
                    wait_for: Some("listening on"),
                    wait_ms: Some(5000),
                    ..JobOutputOptions::default()
                },
                CallerInterface::Mcp,
            )
            .unwrap();
        writer.join().unwrap();
        assert!(!res.cancelled);
        assert!(t0.elapsed() < Duration::from_secs(3), "{:?}", t0.elapsed());
        assert!(
            res.text.contains("server listening on 127.0.0.1:8080"),
            "{}",
            res.text
        );
        assert!(
            res.text
                .contains("[AXI: ready — matched: server listening on 127.0.0.1:8080]"),
            "{}",
            res.text
        );

        // 2. wait_for timeout reports timeout note while job stays running.
        let timeout_res = reg
            .output_with_options(
                "j1",
                JobOutputOptions {
                    since_line: Some(2),
                    wait_for: Some("NEVER_APPEARS"),
                    wait_ms: Some(80),
                    ..JobOutputOptions::default()
                },
                CallerInterface::Mcp,
            )
            .unwrap();
        assert!(!timeout_res.cancelled);
        assert!(
            timeout_res.text.contains(
                "[AXI: wait_for \"NEVER_APPEARS\" not matched after 80ms; job still running]"
            ),
            "{}",
            timeout_res.text
        );

        // 3. Cancellation unblocks promptly without creating <id>.kill.
        let cancel = Arc::new(AtomicBool::new(false));
        let cancel_bg = cancel.clone();
        let canceller = thread::spawn(move || {
            thread::sleep(Duration::from_millis(80));
            cancel_bg.store(true, Ordering::SeqCst);
        });
        let t1 = Instant::now();
        let cancelled_res = reg
            .output_with_options(
                "j1",
                JobOutputOptions {
                    since_line: Some(2),
                    wait_ms: Some(10_000),
                    cancel: Some(&cancel),
                    ..JobOutputOptions::default()
                },
                CallerInterface::Mcp,
            )
            .unwrap();
        canceller.join().unwrap();
        assert!(cancelled_res.cancelled);
        assert!(t1.elapsed() < Duration::from_secs(3), "{:?}", t1.elapsed());
        assert!(
            !file(&dir, "j1", "kill").exists(),
            "cancelling output wait must never kill the job"
        );

        drop(_lock);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn output_pattern_default_scans_single_pass_without_line_offsets() {
        let dir = temp_job_dir("outfilter_single_pass");
        let reg = JobRegistry::with_dir(dir.clone());

        let total_lines = 60_000usize;
        let mut raw = Vec::with_capacity(total_lines * 72);
        for i in 1..=total_lines {
            if i == 100 || i == 30_000 || i == 60_000 {
                writeln!(
                    raw,
                    "ERROR-{i:06}: payload 0123456789abcdef0123456789abcdef0123456789"
                )
                .unwrap();
            } else {
                writeln!(
                    raw,
                    "line-{i:06}: payload 0123456789abcdef0123456789abcdef0123456789"
                )
                .unwrap();
            }
        }
        let file_len = raw.len() as u64;
        assert!(file_len > 3 * 1024 * 1024);
        seed_job(&dir, "j1", &raw);

        // Cold LogIndex: default pattern query reads at most 1x file_len and keeps line_offsets None.
        reg.take_bytes_read();
        let cold = reg
            .output_with_options(
                "j1",
                JobOutputOptions {
                    pattern: Some("^ERROR-"),
                    ..JobOutputOptions::default()
                },
                CallerInterface::Cli,
            )
            .unwrap();
        let cold_read = reg.take_bytes_read();
        assert!(
            cold_read <= file_len,
            "cold pattern query read {cold_read} bytes, expected <= {file_len}"
        );
        assert!(
            reg.log_index_for("j1")
                .lock()
                .unwrap()
                .line_offsets
                .is_none(),
            "default pattern query must not allocate line_offsets"
        );
        assert!(cold.text.contains("60000 lines"), "{}", cold.text);
        assert!(cold.text.contains("100: ERROR-000100:"), "{}", cold.text);
        assert!(cold.text.contains("30000: ERROR-030000:"), "{}", cold.text);
        assert!(cold.text.contains("60000: ERROR-060000:"), "{}", cold.text);

        // Count-only LogIndex (after list()): still single-pass and line_offsets stays None.
        let _ = reg.list();
        assert_eq!(reg.take_bytes_read(), 0);
        let warm = reg
            .output_with_options(
                "j1",
                JobOutputOptions {
                    pattern: Some("^ERROR-"),
                    ..JobOutputOptions::default()
                },
                CallerInterface::Mcp,
            )
            .unwrap();
        let warm_read = reg.take_bytes_read();
        assert!(
            warm_read <= file_len,
            "count-only pattern query read {warm_read} bytes, expected <= {file_len}"
        );
        assert!(
            reg.log_index_for("j1")
                .lock()
                .unwrap()
                .line_offsets
                .is_none(),
            "count-only pattern query must keep line_offsets None"
        );
        assert_eq!(warm.text, cold.text);

        // Wait setup with wait_ms > 0 and wait_for: None uses advance_count_only, keeping line_offsets None.
        let waited = reg
            .output_with_options(
                "j1",
                JobOutputOptions {
                    wait_ms: Some(1),
                    pattern: Some("^ERROR-"),
                    ..JobOutputOptions::default()
                },
                CallerInterface::Cli,
            )
            .unwrap();
        assert!(
            reg.log_index_for("j1")
                .lock()
                .unwrap()
                .line_offsets
                .is_none(),
            "wait setup without wait_for must not allocate line_offsets"
        );
        assert_eq!(waited.text, cold.text);

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn output_pattern_byte_cap_bounds_large_matches_and_hints() {
        let dir = temp_job_dir("outfilter_bytecap");
        let reg = JobRegistry::with_dir(dir.clone());

        // 200 matching lines of 1 MiB each (~200 MiB total) must cap near DEFAULT_LOG_READ_MAX_BYTES
        // and never approach the 64 MiB IPC frame limit.
        let one_mib_line = format!("MATCH {}\n", "x".repeat(1024 * 1024 - 7));
        let mut huge = Vec::with_capacity(200 * one_mib_line.len());
        for _ in 0..200 {
            huge.extend_from_slice(one_mib_line.as_bytes());
        }
        seed_job_with_metrics(&dir, "j1", &huge, now_ms());

        reg.take_bytes_read();
        let cli_res = reg
            .output_with_options(
                "j1",
                JobOutputOptions {
                    pattern: Some("^MATCH"),
                    ..JobOutputOptions::default()
                },
                CallerInterface::Cli,
            )
            .unwrap();
        let cli_read = reg.take_bytes_read();
        assert!(
            cli_res.text.len() <= DEFAULT_LOG_READ_MAX_BYTES + 1024,
            "CLI output len {} exceeded budget",
            cli_res.text.len()
        );
        assert!(cli_res.text.contains("200 lines"), "{}", cli_res.text);
        assert!(cli_res.text.contains(" ... [clipped]"), "{}", cli_res.text);
        assert!(
            cli_res.text.contains(&format!(
                "[AXI: output capped at {DEFAULT_LOG_READ_MAX_BYTES} bytes (line 1 clipped); narrow the pattern or use --since-line 1]"
            )),
            "{}",
            cli_res.text
        );
        assert!(
            cli_read <= 2 * 1024 * 1024,
            "persisted_line_count should stop reading early (read {cli_read} bytes)"
        );

        let mcp_res = reg
            .output_with_options(
                "j1",
                JobOutputOptions {
                    pattern: Some("^MATCH"),
                    ..JobOutputOptions::default()
                },
                CallerInterface::Mcp,
            )
            .unwrap();
        assert!(
            mcp_res.text.len() <= DEFAULT_LOG_READ_MAX_BYTES + 1024,
            "MCP output len {} exceeded budget",
            mcp_res.text.len()
        );
        assert!(
            mcp_res.text.contains(&format!(
                "[AXI: output capped at {DEFAULT_LOG_READ_MAX_BYTES} bytes (line 1 clipped); narrow the pattern or use since_line=1]"
            )),
            "{}",
            mcp_res.text
        );

        // Multi-line byte cap (between lines, no clipping) on a cold unpersisted job:
        // counts exact total lines in a single pass and provides accurate continuation hint.
        let mut multi = String::new();
        let pad = "a".repeat(4000);
        for i in 1..=30 {
            let _ = writeln!(multi, "ERR-{i:02} {pad}");
        }
        let multi_len = multi.len() as u64;
        seed_job(&dir, "j2", multi.as_bytes());

        reg.take_bytes_read();
        let page1 = reg
            .output_with_options(
                "j2",
                JobOutputOptions {
                    pattern: Some("^ERR-"),
                    ..JobOutputOptions::default()
                },
                CallerInterface::Cli,
            )
            .unwrap();
        let page1_read = reg.take_bytes_read();
        assert!(
            page1_read <= multi_len,
            "cold multi-line capped scan read {page1_read} bytes, expected <= {multi_len}"
        );
        assert!(
            reg.log_index_for("j2")
                .lock()
                .unwrap()
                .line_offsets
                .is_none(),
            "byte-capped single-pass scan must keep line_offsets None"
        );
        assert!(page1.text.contains("30 lines"), "{}", page1.text);
        assert!(page1.text.contains("1: ERR-01 "), "{}", page1.text);
        assert!(page1.text.contains("8: ERR-08 "), "{}", page1.text);
        assert!(!page1.text.contains("9: ERR-09 "), "{}", page1.text);
        assert!(
            page1.text.contains(&format!(
                "[AXI: output capped at {DEFAULT_LOG_READ_MAX_BYTES} bytes; narrow the pattern or use --since-line 8]"
            )),
            "{}",
            page1.text
        );

        // Following the continuation hint resumes at line 9 via indexed path and enforces the same byte cap.
        let page2 = reg
            .output_with_options(
                "j2",
                JobOutputOptions {
                    since_line: Some(8),
                    pattern: Some("^ERR-"),
                    ..JobOutputOptions::default()
                },
                CallerInterface::Mcp,
            )
            .unwrap();
        assert!(page2.text.contains("9: ERR-09 "), "{}", page2.text);
        assert!(!page2.text.contains("8: ERR-08 "), "{}", page2.text);
        assert!(
            page2.text.contains(&format!(
                "[AXI: output capped at {DEFAULT_LOG_READ_MAX_BYTES} bytes; narrow the pattern or use since_line=16]"
            )),
            "{}",
            page2.text
        );

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn output_pattern_clips_oversized_first_match_on_utf8_boundary() {
        let dir = temp_job_dir("outfilter_utf8_clip");
        let reg = JobRegistry::with_dir(dir.clone());

        // Single ~100 KiB matching line filled with multi-byte UTF-8 characters.
        let unit = "é🚀"; // 6 UTF-8 bytes
        let mut line = String::from("BOOM ");
        while line.len() < 100 * 1024 {
            line.push_str(unit);
        }
        line.push('\n');
        seed_job(&dir, "j1", line.as_bytes());

        let res = reg
            .output_with_options(
                "j1",
                JobOutputOptions {
                    pattern: Some("^BOOM"),
                    ..JobOutputOptions::default()
                },
                CallerInterface::Cli,
            )
            .unwrap();
        assert!(
            res.text.len() <= DEFAULT_LOG_READ_MAX_BYTES + 1024,
            "clipped output len {} exceeded budget",
            res.text.len()
        );
        assert!(res.text.contains("1 lines"), "{}", res.text);
        let matched_line = res.text.lines().nth(1).expect("matched line");
        assert!(matched_line.starts_with("1: BOOM "), "{matched_line}");
        assert!(matched_line.ends_with(" ... [clipped]"), "{matched_line}");
        assert!(
            matched_line.len() < DEFAULT_LOG_READ_MAX_BYTES,
            "matched line payload {} exceeded DEFAULT_LOG_READ_MAX_BYTES",
            matched_line.len() + 1
        );
        assert!(
            res.text.contains(&format!(
                "[AXI: output capped at {DEFAULT_LOG_READ_MAX_BYTES} bytes (line 1 clipped); narrow the pattern or use --since-line 1]"
            )),
            "{}",
            res.text
        );

        // Indexed path (since_line: Some(0)) applies the same UTF-8 clipping and hint.
        let indexed = reg
            .output_with_options(
                "j1",
                JobOutputOptions {
                    since_line: Some(0),
                    pattern: Some("^BOOM"),
                    ..JobOutputOptions::default()
                },
                CallerInterface::Mcp,
            )
            .unwrap();
        assert!(
            indexed.text.contains(&format!(
                "[AXI: output capped at {DEFAULT_LOG_READ_MAX_BYTES} bytes (line 1 clipped); narrow the pattern or use since_line=1]"
            )),
            "{}",
            indexed.text
        );

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn output_with_options_rejects_combining_since_line_and_tail() {
        let dir = temp_job_dir("outconflict");
        let reg = JobRegistry::with_dir(dir.clone());
        seed_job(&dir, "j1", b"line 1\nline 2\n");

        let err = reg
            .output_with_options(
                "j1",
                JobOutputOptions {
                    since_line: Some(1),
                    tail: Some(5),
                    ..JobOutputOptions::default()
                },
                CallerInterface::Mcp,
            )
            .unwrap_err();
        assert!(
            err.contains("since_line") && err.contains("tail"),
            "expected error naming since_line and tail: {err}"
        );

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn output_wait_for_without_since_line_ignores_stale_lines_and_honors_ignore_case() {
        let dir = temp_job_dir("outwaitnew");
        let reg = Arc::new(JobRegistry::with_dir(dir.clone()));

        // Seed a live job whose log already contains a matching "READY" line.
        seed_job(&dir, "j1", b"old READY v1\n");
        let mut rec = read_record(&dir, "j1").unwrap();
        rec.status = JobStatus::Running;
        rec.exit_code = None;
        rec.ended_ms = None;
        write_record(&dir, &rec).unwrap();
        let _lock = OpenOptions::new()
            .create(true)
            .truncate(false)
            .write(true)
            .share_mode(0)
            .open(file(&dir, "j1", "lock"))
            .unwrap();

        // 1. Omitting since_line ignores stale "old READY v1" and times out if nothing new arrives.
        let stale_miss = reg
            .output_with_options(
                "j1",
                JobOutputOptions {
                    wait_for: Some("ready"),
                    ignore_case: true,
                    wait_ms: Some(60),
                    ..JobOutputOptions::default()
                },
                CallerInterface::Mcp,
            )
            .unwrap();
        assert!(
            stale_miss
                .text
                .contains("[AXI: wait_for \"ready\" not matched after 60ms; job still running]"),
            "stale line should not match when since_line is omitted: {}",
            stale_miss.text
        );

        // 2. Explicit since_line=0 still matches pre-existing lines (and honors ignore_case).
        let explicit_zero = reg
            .output_with_options(
                "j1",
                JobOutputOptions {
                    since_line: Some(0),
                    wait_for: Some("ready"),
                    ignore_case: true,
                    wait_ms: Some(1000),
                    ..JobOutputOptions::default()
                },
                CallerInterface::Mcp,
            )
            .unwrap();
        assert!(
            explicit_zero
                .text
                .contains("[AXI: ready — matched: old READY v1]"),
            "since_line=0 should match pre-existing output case-insensitively: {}",
            explicit_zero.text
        );

        // 3. Omitting since_line waits for a new line and applies ignore_case to wait_for.
        let dir_w = dir.clone();
        let writer = thread::spawn(move || {
            thread::sleep(Duration::from_millis(60));
            let mut f = OpenOptions::new()
                .append(true)
                .open(file(&dir_w, "j1", "log"))
                .unwrap();
            writeln!(f, "Server READY v2").unwrap();
        });
        let matched = reg
            .output_with_options(
                "j1",
                JobOutputOptions {
                    wait_for: Some("ready v2"),
                    ignore_case: true,
                    wait_ms: Some(5000),
                    ..JobOutputOptions::default()
                },
                CallerInterface::Cli,
            )
            .unwrap();
        writer.join().unwrap();
        assert!(
            matched
                .text
                .contains("[AXI: ready — matched: Server READY v2]"),
            "expected case-insensitive match on new line: {}",
            matched.text
        );

        // 4. Case-sensitive wait_for (ignore_case=false) does not match wrong-case new output.
        let dir_w2 = dir.clone();
        let writer2 = thread::spawn(move || {
            thread::sleep(Duration::from_millis(30));
            let mut f = OpenOptions::new()
                .append(true)
                .open(file(&dir_w2, "j1", "log"))
                .unwrap();
            writeln!(f, "Server READY v3").unwrap();
        });
        let sensitive_miss = reg
            .output_with_options(
                "j1",
                JobOutputOptions {
                    wait_for: Some("ready v3"),
                    ignore_case: false,
                    wait_ms: Some(100),
                    ..JobOutputOptions::default()
                },
                CallerInterface::Mcp,
            )
            .unwrap();
        writer2.join().unwrap();
        assert!(
            sensitive_miss.text.contains(
                "[AXI: wait_for \"ready v3\" not matched after 100ms; job still running]"
            ),
            "case-sensitive wait_for should not match READY v3: {}",
            sensitive_miss.text
        );

        drop(_lock);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn next_wait_timeout_bounds_by_deadline_settle_and_fallback() {
        let now = Instant::now();

        // Far deadline without output settles at the 250ms safety fallback cap.
        assert_eq!(
            next_wait_timeout(now + Duration::from_secs(30), None, now),
            WAIT_FALLBACK_INTERVAL
        );

        // Near deadline caps below the safety fallback.
        assert_eq!(
            next_wait_timeout(now + Duration::from_millis(80), None, now),
            Duration::from_millis(80)
        );

        // Recent output caps by remaining INPUT_SETTLE_QUIET (150ms).
        assert_eq!(
            next_wait_timeout(
                now + Duration::from_secs(10),
                Some(now - Duration::from_millis(50)),
                now,
            ),
            Duration::from_millis(100)
        );

        // Expired settle window or deadline yields zero.
        assert_eq!(
            next_wait_timeout(
                now + Duration::from_secs(10),
                Some(now - Duration::from_millis(200)),
                now,
            ),
            Duration::ZERO
        );
        assert_eq!(next_wait_timeout(now, None, now), Duration::ZERO);
    }

    #[test]
    fn idle_wait_uses_event_driven_wakeup_with_bounded_fs_ops() {
        let dir = temp_job_dir("idlewait");
        let reg = Arc::new(JobRegistry::with_dir(dir.clone()));

        // Seed a live Running job with an exclusively held lock file.
        seed_job(&dir, "j1", b"boot ok\n");
        let mut rec = read_record(&dir, "j1").unwrap();
        rec.status = JobStatus::Running;
        rec.exit_code = None;
        rec.ended_ms = None;
        write_record(&dir, &rec).unwrap();
        let _lock = OpenOptions::new()
            .create(true)
            .truncate(false)
            .write(true)
            .share_mode(0)
            .open(file(&dir, "j1", "lock"))
            .unwrap();

        // 1. Single waiter idle for 1s: fails immediately if 25ms polling returns (~40 json reads,
        // ~40 lock opens, ~40 metadata checks = ~120 ops).
        reg.take_json_reads();
        reg.take_lock_opens();
        reg.take_metadata_checks();
        let res = reg
            .output_with_options(
                "j1",
                JobOutputOptions {
                    since_line: Some(1),
                    wait_for: Some("NEVER_APPEARS"),
                    wait_ms: Some(1_000),
                    ..JobOutputOptions::default()
                },
                CallerInterface::Mcp,
            )
            .unwrap();
        assert!(!res.cancelled);
        let json_1 = reg.take_json_reads();
        let lock_1 = reg.take_lock_opens();
        let meta_1 = reg.take_metadata_checks();
        let total_1 = json_1 + lock_1 + meta_1;
        assert!(
            json_1 <= 2,
            "expected <= 2 JSON reads during 1s idle wait, got {json_1}"
        );
        assert!(
            lock_1 <= 6,
            "expected <= 6 lock opens during 1s idle wait, got {lock_1}"
        );
        assert!(
            meta_1 <= 10,
            "expected <= 10 metadata checks during 1s idle wait, got {meta_1}"
        );
        assert!(
            total_1 < 18,
            "expected < 18 total fs ops during 1s idle wait (baseline ~120), got {total_1} \
             (json={json_1}, lock={lock_1}, meta={meta_1})"
        );
        assert!(
            reg.waiters.watcher_active.load(Ordering::Acquire),
            "shared directory watcher should be active after blocking wait"
        );

        // 2. Four concurrent waiters on the same idle Running job for 1s share one watcher
        // and coalesce fallback probes rather than scaling disk probes 4x linearly.
        reg.take_json_reads();
        reg.take_lock_opens();
        reg.take_metadata_checks();
        let handles: Vec<_> = (0..4)
            .map(|_| {
                let reg_bg = Arc::clone(&reg);
                thread::spawn(move || {
                    reg_bg
                        .output_with_options(
                            "j1",
                            JobOutputOptions {
                                since_line: Some(1),
                                wait_for: Some("NEVER_APPEARS"),
                                wait_ms: Some(1_000),
                                ..JobOutputOptions::default()
                            },
                            CallerInterface::Mcp,
                        )
                        .unwrap()
                })
            })
            .collect();
        for h in handles {
            assert!(!h.join().unwrap().cancelled);
        }
        let json_4 = reg.take_json_reads();
        let lock_4 = reg.take_lock_opens();
        let meta_4 = reg.take_metadata_checks();
        let total_4 = json_4 + lock_4 + meta_4;
        assert!(
            json_4 <= 8,
            "expected <= 8 JSON reads across 4 concurrent 1s idle waiters, got {json_4}"
        );
        assert!(
            lock_4 <= 12,
            "expected <= 12 lock opens across 4 concurrent 1s idle waiters, got {lock_4}"
        );
        assert!(
            meta_4 <= 18,
            "expected <= 18 metadata checks across 4 concurrent 1s idle waiters, got {meta_4}"
        );
        assert!(
            total_4 < 38,
            "expected < 38 total fs ops across 4 concurrent 1s idle waiters (baseline ~480), \
             got {total_4} (json={json_4}, lock={lock_4}, meta={meta_4})"
        );

        drop(_lock);
        drop(reg);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn event_driven_wait_wakes_promptly_on_output_and_exit() {
        let dir = temp_job_dir("eventwake");
        let reg = Arc::new(JobRegistry::with_dir(dir.clone()));

        seed_job(&dir, "j1", b"boot\n");
        let mut rec = read_record(&dir, "j1").unwrap();
        rec.status = JobStatus::Running;
        rec.exit_code = None;
        rec.ended_ms = None;
        write_record(&dir, &rec).unwrap();
        let lock = OpenOptions::new()
            .create(true)
            .truncate(false)
            .write(true)
            .share_mode(0)
            .open(file(&dir, "j1", "lock"))
            .unwrap();

        // 1. Output arrival wakes `wait_for` promptly via directory notification.
        let dir_w = dir.clone();
        let writer = thread::spawn(move || {
            thread::sleep(Duration::from_millis(60));
            let mut f = OpenOptions::new()
                .append(true)
                .open(file(&dir_w, "j1", "log"))
                .unwrap();
            writeln!(f, "READY port=9000").unwrap();
            f.flush().unwrap();
        });
        let t0 = Instant::now();
        let res = reg
            .output_with_options(
                "j1",
                JobOutputOptions {
                    since_line: Some(1),
                    wait_for: Some("READY port=9000"),
                    wait_ms: Some(10_000),
                    ..JobOutputOptions::default()
                },
                CallerInterface::Mcp,
            )
            .unwrap();
        writer.join().unwrap();
        assert!(
            res.text.contains("[AXI: ready — matched: READY port=9000]"),
            "{}",
            res.text
        );
        assert!(
            t0.elapsed() < Duration::from_secs(2),
            "output wakeup too slow: {:?}",
            t0.elapsed()
        );

        // 2. Terminal record write + lock release wakes waiter promptly without waiting for deadline.
        let dir_e = dir.clone();
        let mut exit_rec = rec.clone();
        let exiter = thread::spawn(move || {
            thread::sleep(Duration::from_millis(60));
            exit_rec.status = JobStatus::Exited;
            exit_rec.exit_code = Some(0);
            exit_rec.ended_ms = Some(now_ms());
            write_record(&dir_e, &exit_rec).unwrap();
            drop(lock);
        });
        let t1 = Instant::now();
        let exit_res = reg
            .output_with_options(
                "j1",
                JobOutputOptions {
                    since_line: Some(2),
                    wait_ms: Some(10_000),
                    ..JobOutputOptions::default()
                },
                CallerInterface::Mcp,
            )
            .unwrap();
        exiter.join().unwrap();
        assert!(exit_res.text.contains("exited 0"), "{}", exit_res.text);
        assert!(
            t1.elapsed() < Duration::from_secs(2),
            "exit wakeup too slow: {:?}",
            t1.elapsed()
        );

        drop(reg);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    #[ignore = "benchmark: run with cargo test -p axish-daemon --release -- --ignored --nocapture"]
    fn bench_idle_wait_fs_ops_1s_and_5s_single_and_concurrent() {
        let dir = temp_job_dir("benchidle");
        let reg = Arc::new(JobRegistry::with_dir(dir.clone()));

        seed_job(&dir, "j1", b"started\n");
        let mut rec = read_record(&dir, "j1").unwrap();
        rec.status = JobStatus::Running;
        rec.exit_code = None;
        rec.ended_ms = None;
        write_record(&dir, &rec).unwrap();
        let _lock = OpenOptions::new()
            .create(true)
            .truncate(false)
            .write(true)
            .share_mode(0)
            .open(file(&dir, "j1", "lock"))
            .unwrap();

        for (secs, waiters) in [(1u64, 1usize), (5, 1), (1, 4), (5, 4)] {
            reg.take_json_reads();
            reg.take_lock_opens();
            reg.take_metadata_checks();
            let t0 = Instant::now();
            let handles: Vec<_> = (0..waiters)
                .map(|_| {
                    let reg_bg = Arc::clone(&reg);
                    thread::spawn(move || {
                        reg_bg
                            .output_with_options(
                                "j1",
                                JobOutputOptions {
                                    since_line: Some(1),
                                    wait_for: Some("NEVER_APPEARS"),
                                    wait_ms: Some(secs * 1_000),
                                    ..JobOutputOptions::default()
                                },
                                CallerInterface::Mcp,
                            )
                            .unwrap()
                    })
                })
                .collect();
            for h in handles {
                assert!(!h.join().unwrap().cancelled);
            }
            let elapsed = t0.elapsed();
            let json_reads = reg.take_json_reads();
            let lock_opens = reg.take_lock_opens();
            let meta_checks = reg.take_metadata_checks();
            let total_ops = json_reads + lock_opens + meta_checks;

            let baseline_parses = 40.0 * (secs as f64) * (waiters as f64);
            let baseline_ops = 120.0 * (secs as f64) * (waiters as f64);
            let parse_reduction = (1.0 - (json_reads as f64) / baseline_parses) * 100.0;
            let ops_reduction = (1.0 - (total_ops as f64) / baseline_ops) * 100.0;

            eprintln!(
                "idle wait {secs}s x {waiters} waiter(s) ({elapsed:?}): \
                 json_reads={json_reads} (-{parse_reduction:.1}%), \
                 lock_opens={lock_opens}, meta_checks={meta_checks}, \
                 total_ops={total_ops} (-{ops_reduction:.1}%)"
            );
            assert!(
                parse_reduction + 1e-9 >= 95.0,
                "expected >= 95% JSON parse reduction, got {parse_reduction:.1}%"
            );
            assert!(
                ops_reduction + 1e-9 >= 85.0,
                "expected >= 85% total fs ops reduction, got {ops_reduction:.1}%"
            );
        }

        drop(_lock);
        drop(reg);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn waiter_hub_routes_notifications_only_to_target_job() {
        let dir = temp_job_dir("waiterroute");
        let hub = WaiterHub::new();

        // Unrelated .log, .json, .lock, and record-written notifications for j2 must not wake j1.
        let snap = hub.snapshot("j1");
        let hub_bg = Arc::clone(&hub);
        let notifier = thread::spawn(move || {
            thread::sleep(Duration::from_millis(25));
            hub_bg.notify_dir_change(&["j2".to_string()], &[], &[], false);
            thread::sleep(Duration::from_millis(25));
            hub_bg.notify_dir_change(&[], &["j2".to_string()], &[], false);
            thread::sleep(Duration::from_millis(25));
            hub_bg.notify_dir_change(&[], &[], &["j2".to_string()], false);
            thread::sleep(Duration::from_millis(25));
            hub_bg.notify_job_record_written("j2");
        });
        let t0 = Instant::now();
        let woke = hub.wait_since(&dir, "j1", snap, Duration::from_millis(200));
        notifier.join().unwrap();
        assert!(
            !woke,
            "unrelated notifications for j2 must not wake waiter on j1"
        );
        assert!(
            t0.elapsed() >= Duration::from_millis(160),
            "waiter on j1 should have slept until timeout, elapsed={:?}",
            t0.elapsed()
        );
        let after_j2 = hub.snapshot("j1");
        assert_eq!(after_j2.dir_gen, snap.dir_gen);
        assert_eq!(after_j2.log_gen, snap.log_gen);
        assert_eq!(after_j2.json_gen, snap.json_gen);
        assert_eq!(after_j2.lock_gen, snap.lock_gen);

        // Targeted .log, .json, .lock, and notify_job_record_written for j1 must wake j1 promptly.
        for case in 0..4 {
            let snap = hub.snapshot("j1");
            let hub_bg = Arc::clone(&hub);
            let notifier = thread::spawn(move || {
                thread::sleep(Duration::from_millis(30));
                match case {
                    0 => hub_bg.notify_dir_change(&["j1".to_string()], &[], &[], false),
                    1 => hub_bg.notify_dir_change(&[], &["j1".to_string()], &[], false),
                    2 => hub_bg.notify_dir_change(&[], &[], &["j1".to_string()], false),
                    _ => hub_bg.notify_job_record_written("j1"),
                }
            });
            let t = Instant::now();
            let woke = hub.wait_since(&dir, "j1", snap, Duration::from_secs(5));
            notifier.join().unwrap();
            assert!(woke, "targeted case {case} should wake waiter on j1");
            assert!(
                t.elapsed() < Duration::from_secs(2),
                "targeted case {case} woke too slowly: {:?}",
                t.elapsed()
            );
        }

        hub.shutdown();
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn idle_waiters_do_not_wake_or_poll_metadata_during_noisy_job_log_bursts() {
        let dir = temp_job_dir("noisyisolation");
        let reg = Arc::new(JobRegistry::with_dir(dir.clone()));

        let idle_ids = ["j1", "j2", "j3", "j4"];
        let noisy_id = "j5";
        let mut locks = Vec::new();
        for id in idle_ids.iter().chain(std::iter::once(&noisy_id)) {
            seed_job(&dir, id, b"boot\n");
            let mut rec = read_record(&dir, id).unwrap();
            rec.status = JobStatus::Running;
            rec.exit_code = None;
            rec.ended_ms = None;
            write_record(&dir, &rec).unwrap();
            let lock = OpenOptions::new()
                .create(true)
                .truncate(false)
                .write(true)
                .share_mode(0)
                .open(file(&dir, id, "lock"))
                .unwrap();
            locks.push(lock);
        }

        // 1. Direct WaiterHub check: W idle waiters stay asleep with 0 spurious wakeups
        //    during R rapid log notifications for an unrelated noisy job.
        let hub = Arc::clone(&reg.waiters);
        let dir_w = dir.clone();
        let direct_handles: Vec<_> = idle_ids
            .iter()
            .map(|&id| {
                let hub_bg = Arc::clone(&hub);
                let dir_bg = dir_w.clone();
                let snap = hub_bg.snapshot(id);
                thread::spawn(move || {
                    hub_bg.wait_since(&dir_bg, id, snap, Duration::from_millis(300))
                })
            })
            .collect();
        for _ in 0..40 {
            thread::sleep(Duration::from_millis(5));
            hub.notify_dir_change(&[noisy_id.to_string()], &[], &[], false);
        }
        for (id, h) in idle_ids.iter().zip(direct_handles) {
            assert!(
                !h.join().unwrap(),
                "idle waiter on {id} had a spurious wakeup from noisy job {noisy_id}"
            );
        }

        // 2. End-to-end JobRegistry wait-loop check: W=4 idle waiters for 1s while noisy job j5
        //    writes R=40 log bursts. Metadata checks must stay bounded by fallback intervals
        //    rather than scaling as O(W * R).
        reg.take_json_reads();
        reg.take_lock_opens();
        reg.take_metadata_checks();

        let waiter_handles: Vec<_> = idle_ids
            .iter()
            .map(|&id| {
                let reg_bg = Arc::clone(&reg);
                thread::spawn(move || {
                    reg_bg
                        .output_with_options(
                            id,
                            JobOutputOptions {
                                since_line: Some(1),
                                wait_for: Some("NEVER_APPEARS"),
                                wait_ms: Some(1_000),
                                ..JobOutputOptions::default()
                            },
                            CallerInterface::Mcp,
                        )
                        .unwrap()
                })
            })
            .collect();

        let noisy_log = file(&dir, noisy_id, "log");
        let writer = thread::spawn(move || {
            let mut f = OpenOptions::new().append(true).open(&noisy_log).unwrap();
            for i in 0..40 {
                writeln!(f, "noisy burst line {i}").unwrap();
                f.flush().unwrap();
                thread::sleep(Duration::from_millis(20));
            }
        });

        writer.join().unwrap();
        for h in waiter_handles {
            assert!(!h.join().unwrap().cancelled);
        }

        let json_reads = reg.take_json_reads();
        let lock_opens = reg.take_lock_opens();
        let meta_checks = reg.take_metadata_checks();
        assert!(
            meta_checks <= 32,
            "expected <= 32 fallback metadata checks across 4 idle 1s waiters during 40 noisy \
             bursts (O(W*R) would be ~160+), got {meta_checks}"
        );
        assert!(
            json_reads <= 8,
            "expected <= 8 JSON reads across 4 idle waiters, got {json_reads}"
        );
        assert!(
            lock_opens <= 16,
            "expected <= 16 lock opens across 4 idle waiters, got {lock_opens}"
        );

        drop(locks);
        drop(reg);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn cancel_overflow_and_shutdown_wake_blocked_waiters_immediately() {
        let dir = temp_job_dir("globalwake");
        let reg = Arc::new(JobRegistry::with_dir(dir.clone()));

        seed_job(&dir, "j1", b"boot\n");
        let mut rec = read_record(&dir, "j1").unwrap();
        rec.status = JobStatus::Running;
        rec.exit_code = None;
        rec.ended_ms = None;
        write_record(&dir, &rec).unwrap();
        let _lock = OpenOptions::new()
            .create(true)
            .truncate(false)
            .write(true)
            .share_mode(0)
            .open(file(&dir, "j1", "lock"))
            .unwrap();

        // 1. Cooperative cancellation (same path as DaemonRequest::Cancel: set flag + notify_waiters).
        let cancel = Arc::new(AtomicBool::new(false));
        let cancel_bg = Arc::clone(&cancel);
        let reg_bg = Arc::clone(&reg);
        let canceller = thread::spawn(move || {
            thread::sleep(Duration::from_millis(50));
            cancel_bg.store(true, Ordering::SeqCst);
            reg_bg.notify_waiters();
        });
        let t_cancel = Instant::now();
        let res = reg
            .output_with_options(
                "j1",
                JobOutputOptions {
                    since_line: Some(1),
                    wait_for: Some("NEVER_APPEARS"),
                    wait_ms: Some(10_000),
                    cancel: Some(cancel.as_ref()),
                    ..JobOutputOptions::default()
                },
                CallerInterface::Mcp,
            )
            .unwrap();
        canceller.join().unwrap();
        assert!(res.cancelled, "expected cancelled=true");
        assert!(
            t_cancel.elapsed() < Duration::from_secs(2),
            "cancel wakeup too slow: {:?}",
            t_cancel.elapsed()
        );

        // 2. DirWatchEvent::Overflow wakes all blocked per-job waiters and advances all generations.
        let hub = WaiterHub::new();
        let snap1 = hub.snapshot("j1");
        let snap2 = hub.snapshot("j2");
        let h1 = {
            let hub_bg = Arc::clone(&hub);
            let dir_bg = dir.clone();
            thread::spawn(move || hub_bg.wait_since(&dir_bg, "j1", snap1, Duration::from_secs(10)))
        };
        let h2 = {
            let hub_bg = Arc::clone(&hub);
            let dir_bg = dir.clone();
            thread::spawn(move || hub_bg.wait_since(&dir_bg, "j2", snap2, Duration::from_secs(10)))
        };
        thread::sleep(Duration::from_millis(50));
        let t_overflow = Instant::now();
        hub.notify_dir_change(&[], &[], &[], true);
        assert!(h1.join().unwrap(), "overflow must wake j1");
        assert!(h2.join().unwrap(), "overflow must wake j2");
        assert!(
            t_overflow.elapsed() < Duration::from_secs(2),
            "overflow wakeup too slow: {:?}",
            t_overflow.elapsed()
        );
        let post1 = hub.snapshot("j1");
        assert!(post1.dir_gen > snap1.dir_gen);
        assert!(post1.log_gen > snap1.log_gen);
        assert!(post1.json_gen > snap1.json_gen);
        assert!(post1.lock_gen > snap1.lock_gen);

        // 3. WaiterHub::shutdown wakes all blocked per-job waiters immediately.
        let snap1 = hub.snapshot("j1");
        let snap2 = hub.snapshot("j2");
        let s1 = {
            let hub_bg = Arc::clone(&hub);
            let dir_bg = dir.clone();
            thread::spawn(move || hub_bg.wait_since(&dir_bg, "j1", snap1, Duration::from_secs(10)))
        };
        let s2 = {
            let hub_bg = Arc::clone(&hub);
            let dir_bg = dir.clone();
            thread::spawn(move || hub_bg.wait_since(&dir_bg, "j2", snap2, Duration::from_secs(10)))
        };
        thread::sleep(Duration::from_millis(50));
        let t_shut = Instant::now();
        hub.shutdown();
        let _ = s1.join().unwrap();
        let _ = s2.join().unwrap();
        assert!(
            t_shut.elapsed() < Duration::from_secs(2),
            "shutdown wakeup too slow: {:?}",
            t_shut.elapsed()
        );

        drop(_lock);
        drop(reg);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn waiter_hub_prunes_condvars_and_evicts_job_log_gen() {
        let dir = temp_job_dir("waiterprune");
        let hub = WaiterHub::new();

        // 1. Concurrent waiters on the same job share one entry, which is removed when count hits 0.
        let snap = hub.snapshot("j1");
        let h1 = {
            let hub_bg = Arc::clone(&hub);
            let dir_bg = dir.clone();
            thread::spawn(move || hub_bg.wait_since(&dir_bg, "j1", snap, Duration::from_secs(10)))
        };
        let h2 = {
            let hub_bg = Arc::clone(&hub);
            let dir_bg = dir.clone();
            thread::spawn(move || hub_bg.wait_since(&dir_bg, "j1", snap, Duration::from_secs(10)))
        };
        let wait_until = Instant::now() + Duration::from_secs(2);
        loop {
            let count = hub
                .state
                .lock()
                .unwrap()
                .job_waiters
                .get("j1")
                .map(|e| e.waiters)
                .unwrap_or(0);
            if count == 2 {
                break;
            }
            assert!(
                Instant::now() < wait_until,
                "expected 2 registered waiters for j1, got {count}"
            );
            thread::sleep(Duration::from_millis(5));
        }
        hub.notify_dir_change(&["j1".to_string()], &[], &[], false);
        assert!(h1.join().unwrap());
        assert!(h2.join().unwrap());
        assert!(
            !hub.state.lock().unwrap().job_waiters.contains_key("j1"),
            "per-job condvar entry should be pruned once all waiters exit"
        );

        // 2. Drop guard decrements waiter count and prunes the entry even when a thread unwinds.
        let unwind_hub = WaiterHub::new();
        let unwind_res = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            let mut waiter_guard = JobWaiterGuard {
                state: &unwind_hub.state,
                id: "j9",
                active: false,
            };
            let mut guard = unwind_hub.state.lock().unwrap();
            let entry = guard
                .job_waiters
                .entry("j9".to_string())
                .or_insert_with(|| JobWaiterEntry {
                    condvar: Arc::new(Condvar::new()),
                    waiters: 0,
                });
            entry.waiters += 1;
            waiter_guard.active = true;
            panic!("simulated unwind while waiting");
        }));
        assert!(unwind_res.is_err());
        let unwind_state = unwind_hub
            .state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        assert!(
            !unwind_state.job_waiters.contains_key("j9"),
            "JobWaiterGuard should prune condvar entry on unwind without deadlocking"
        );
        drop(unwind_state);

        // 3. evict_job removes job_log_gen, job_json_gen, and job_lock_gen entries.
        hub.notify_dir_change(
            &["j1".to_string()],
            &["j1".to_string()],
            &["j1".to_string()],
            false,
        );
        {
            let s = hub.state.lock().unwrap();
            assert!(s.job_log_gen.contains_key("j1"));
            assert!(s.job_json_gen.contains_key("j1"));
            assert!(s.job_lock_gen.contains_key("j1"));
        }
        hub.evict_job("j1");
        {
            let s = hub.state.lock().unwrap();
            assert!(!s.job_log_gen.contains_key("j1"));
            assert!(!s.job_json_gen.contains_key("j1"));
            assert!(!s.job_lock_gen.contains_key("j1"));
        }

        hub.shutdown();
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn resolve_wait_for_prompt_respects_defaults_override_and_wait_for_precedence() {
        // Explicit wait_for always disables built-in prompt detection.
        assert!(!resolve_wait_for_prompt(None, true, true));
        assert!(!resolve_wait_for_prompt(Some(true), true, true));

        // Omitted wait_for_prompt defaults to interactive/tty flag.
        assert!(resolve_wait_for_prompt(None, false, true));
        assert!(!resolve_wait_for_prompt(None, false, false));

        // Explicit wait_for_prompt overrides defaults when wait_for is absent.
        assert!(!resolve_wait_for_prompt(Some(false), false, true));
        assert!(resolve_wait_for_prompt(Some(true), false, false));
    }

    #[test]
    fn log_index_tracks_ansi_cleaned_trailing_line_for_prompt_detection() {
        let dir = temp_job_dir("logidx_prompt");
        let log_path = file(&dir, "j1", "log");
        fs::write(&log_path, b"Python 3.13.0\r\n\x1b[32m>>> \x1b[0m").unwrap();

        let mut idx = LogIndex::new();
        idx.advance_count_only(&log_path);
        assert_eq!(idx.completed_lines(), 1);
        assert_eq!(idx.total_lines(), 2);
        assert_eq!(idx.trailing_line(), ">>> ");
        let analysis = prompt::analyze_trailing_line(idx.trailing_line());
        assert!(analysis.waiting_for_input);
        assert_eq!(analysis.detected_prompt.as_deref(), Some(">>>"));

        // Completing the line with a newline clears the trailing prompt until the next prompt appears.
        let mut f = OpenOptions::new().append(true).open(&log_path).unwrap();
        f.write_all(b"print(1)\r\n1\r\n").unwrap();
        f.flush().unwrap();
        drop(f);

        idx.advance_count_only(&log_path);
        assert_eq!(idx.trailing_line(), "");
        assert!(!prompt::analyze_trailing_line(idx.trailing_line()).waiting_for_input);

        // Next prompt without newline is detected again.
        let mut f = OpenOptions::new().append(true).open(&log_path).unwrap();
        f.write_all(b"PS C:\\work> ").unwrap();
        f.flush().unwrap();
        drop(f);

        idx.advance_count_only(&log_path);
        assert_eq!(
            prompt::find_prompt(idx.trailing_line()).as_deref(),
            Some("PS C:\\work>")
        );

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn log_index_incremental_cr_progress_reads_linear_bytes_and_bounds_memory() {
        let dir = temp_job_dir("logidx_cr_linear");
        let log_path = file(&dir, "j1", "log");
        fs::write(&log_path, b"").unwrap();

        let mut idx = LogIndex::new();
        let mut total_written = 0u64;
        let mut total_bytes_read = 0u64;

        // Write 500 carriage-return progress frames (~200 bytes each) incrementally without newlines.
        let frames = 500usize;
        for i in 0..frames {
            let pad = "=".repeat(160);
            let frame = format!("\x1b[32m[{i:03}/{frames}] {pad}\x1b[0m\r");
            let mut f = OpenOptions::new().append(true).open(&log_path).unwrap();
            f.write_all(frame.as_bytes()).unwrap();
            f.flush().unwrap();
            drop(f);

            total_written += frame.len() as u64;
            let stats = idx.advance_count_only(&log_path);
            total_bytes_read += stats.bytes_read;
            assert_eq!(
                stats.bytes_read,
                frame.len() as u64,
                "frame {i} should read only newly appended bytes"
            );
            assert_eq!(idx.completed_lines(), 0);
            assert_eq!(idx.total_lines(), 1);
            assert!(
                idx.tail_tracker.buffered_bytes() <= 16 * 1024,
                "tail_tracker memory {} exceeded O(1) bound",
                idx.tail_tracker.buffered_bytes()
            );
        }

        assert_eq!(
            total_bytes_read, total_written,
            "cumulative bytes_read must equal total written bytes (linear, not quadratic)"
        );

        // Final prompt after `\r` is detected immediately.
        let prompt_bytes = b">>> ";
        let mut f = OpenOptions::new().append(true).open(&log_path).unwrap();
        f.write_all(prompt_bytes).unwrap();
        f.flush().unwrap();
        drop(f);

        let stats = idx.advance_count_only(&log_path);
        assert_eq!(stats.bytes_read, prompt_bytes.len() as u64);
        assert_eq!(idx.trailing_line(), ">>> ");
        assert_eq!(
            prompt::find_prompt(idx.trailing_line()).as_deref(),
            Some(">>>")
        );

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn log_index_incremental_trailing_parity_oversized_ansi_and_split_writes() {
        let dir = temp_job_dir("logidx_tail_parity");
        let log_path = file(&dir, "j1", "log");
        fs::write(&log_path, b"").unwrap();

        let mut idx = LogIndex::new();
        let append_and_advance = |idx: &mut LogIndex, bytes: &[u8]| -> AdvanceStats {
            let mut f = OpenOptions::new().append(true).open(&log_path).unwrap();
            f.write_all(bytes).unwrap();
            f.flush().unwrap();
            drop(f);
            idx.advance_count_only(&log_path)
        };

        // 1. Oversized segment (> 4 KiB) sets trailing_non_empty=true, trailing_line="",
        // then `\r` + prompt recovers prompt detection cleanly.
        let oversized = vec![b'x'; 16 * 1024];
        let stats = append_and_advance(&mut idx, &oversized);
        assert_eq!(stats.bytes_read, oversized.len() as u64);
        assert!(idx.trailing_non_empty);
        assert_eq!(idx.trailing_line(), "");
        assert_eq!(idx.total_lines(), 1);

        append_and_advance(&mut idx, b"\rPS C:\\work> ");
        assert!(idx.trailing_non_empty);
        assert_eq!(idx.trailing_line(), "PS C:\\work> ");
        assert_eq!(
            prompt::find_prompt(idx.trailing_line()).as_deref(),
            Some("PS C:\\work>")
        );

        // 2. Trailing `\r` and ANSI-only bytes after a valid prompt preserve the prompt.
        append_and_advance(&mut idx, b"\r\x1b[32m\x1b[0m\r");
        assert!(idx.trailing_non_empty);
        assert_eq!(idx.trailing_line(), "PS C:\\work> ");
        assert_eq!(
            prompt::find_prompt(idx.trailing_line()).as_deref(),
            Some("PS C:\\work>")
        );

        // 3. Split ANSI escape sequence across two writes.
        append_and_advance(&mut idx, b"\x1b");
        assert_eq!(idx.trailing_line(), "PS C:\\work> ");
        append_and_advance(&mut idx, b"[32m>>> \x1b[0m");
        assert_eq!(idx.trailing_line(), ">>> ");
        assert_eq!(
            prompt::find_prompt(idx.trailing_line()).as_deref(),
            Some(">>>")
        );

        // 4. Newline clears trailing state, then split multi-byte UTF-8 across two writes.
        append_and_advance(&mut idx, b"\ncaf\xc3");
        assert_eq!(idx.completed_lines(), 1);
        append_and_advance(&mut idx, b"\xa9> ");
        assert!(idx.trailing_non_empty);
        assert_eq!(idx.trailing_line(), "café> ");
        assert_eq!(idx.total_lines(), 2);

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn live_interactive_job_reports_waiting_for_input_while_non_interactive_stays_running() {
        let dir = temp_job_dir("prompt_status");
        let reg = JobRegistry::with_dir(dir.clone());

        // 1. Live interactive job parked at a Python prompt reports waiting_for_input + prompt.
        seed_job(&dir, "j1", b"Python 3.13\n\x1b[32m>>> \x1b[0m");
        let mut rec1 = read_record(&dir, "j1").unwrap();
        rec1.status = JobStatus::Running;
        rec1.interactive = true;
        rec1.exit_code = None;
        rec1.ended_ms = None;
        write_record(&dir, &rec1).unwrap();
        let _lock1 = OpenOptions::new()
            .create(true)
            .truncate(false)
            .write(true)
            .share_mode(0)
            .open(file(&dir, "j1", "lock"))
            .unwrap();

        // 2. Live non-interactive job with the exact same trailing bytes stays `running`.
        seed_job(&dir, "j2", b"boot\n>>> ");
        let mut rec2 = read_record(&dir, "j2").unwrap();
        rec2.status = JobStatus::Running;
        rec2.interactive = false;
        rec2.exit_code = None;
        rec2.ended_ms = None;
        write_record(&dir, &rec2).unwrap();
        let _lock2 = OpenOptions::new()
            .create(true)
            .truncate(false)
            .write(true)
            .share_mode(0)
            .open(file(&dir, "j2", "lock"))
            .unwrap();

        let out1 = reg.output("j1", None, None, CallerInterface::Mcp).unwrap();
        assert!(
            out1.contains("waiting_for_input (prompt: >>>)"),
            "expected waiting_for_input header for interactive job: {out1}"
        );

        let out2 = reg.output("j2", None, None, CallerInterface::Mcp).unwrap();
        assert!(
            out2.contains("· running ·") && !out2.contains("waiting_for_input"),
            "non-interactive job must remain running: {out2}"
        );

        let listed = reg.list();
        assert!(
            listed.contains("job j1 · waiting_for_input (prompt: >>>)"),
            "list should report waiting_for_input for j1: {listed}"
        );
        assert!(
            listed.contains("job j2 · running ·"),
            "list should keep running for non-interactive j2: {listed}"
        );

        drop(_lock1);
        drop(_lock2);
        drop(reg);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn output_wait_for_prompt_waits_past_150ms_and_returns_early_on_prompt_and_supports_opt_out() {
        let dir = temp_job_dir("prompt_wait");
        let reg = Arc::new(JobRegistry::with_dir(dir.clone()));

        seed_job(&dir, "j1", b"Python 3.13\n>>> ");
        let mut rec = read_record(&dir, "j1").unwrap();
        rec.status = JobStatus::Running;
        rec.interactive = true;
        rec.exit_code = None;
        rec.ended_ms = None;
        write_record(&dir, &rec).unwrap();
        let _lock = OpenOptions::new()
            .create(true)
            .truncate(false)
            .write(true)
            .share_mode(0)
            .open(file(&dir, "j1", "lock"))
            .unwrap();

        // Writer simulates a slow REPL command: prints intermediate output immediately,
        // pauses 350ms (> 150ms quiet window), then prints result + prompt.
        let log_path = file(&dir, "j1", "log");
        let writer_path = log_path.clone();
        let writer = thread::spawn(move || {
            thread::sleep(Duration::from_millis(40));
            let mut f = OpenOptions::new().append(true).open(&writer_path).unwrap();
            f.write_all(b"working...\n").unwrap();
            f.flush().unwrap();
            thread::sleep(Duration::from_millis(350));
            f.write_all(b"42\n>>> ").unwrap();
            f.flush().unwrap();
        });

        let t0 = Instant::now();
        let res = reg
            .output_with_options(
                "j1",
                JobOutputOptions {
                    wait_ms: Some(3_000),
                    wait_for_prompt: None, // defaults to true for interactive job
                    ..JobOutputOptions::default()
                },
                CallerInterface::Mcp,
            )
            .unwrap();
        writer.join().unwrap();
        let elapsed = t0.elapsed();
        assert!(
            res.text.contains("working...") && res.text.contains("42"),
            "wait_for_prompt must not cut off at 150ms: {}",
            res.text
        );
        assert!(
            res.text.contains("waiting_for_input (prompt: >>>)"),
            "expected waiting_for_input status: {}",
            res.text
        );
        assert!(
            elapsed < Duration::from_millis(2_000),
            "expected early return once prompt appeared, took {elapsed:?}"
        );

        // Passing wait_for_prompt=false restores 150ms quiet-settle behavior even without a prompt.
        let writer_path2 = log_path.clone();
        let writer2 = thread::spawn(move || {
            thread::sleep(Duration::from_millis(40));
            let mut f = OpenOptions::new().append(true).open(&writer_path2).unwrap();
            f.write_all(b"custom-cli-ready\n").unwrap();
            f.flush().unwrap();
        });
        let t1 = Instant::now();
        let res2 = reg
            .output_with_options(
                "j1",
                JobOutputOptions {
                    wait_ms: Some(3_000),
                    wait_for_prompt: Some(false),
                    ..JobOutputOptions::default()
                },
                CallerInterface::Mcp,
            )
            .unwrap();
        writer2.join().unwrap();
        let elapsed2 = t1.elapsed();
        assert!(res2.text.contains("custom-cli-ready"), "{}", res2.text);
        assert!(
            elapsed2 < Duration::from_millis(1_500),
            "wait_for_prompt=false should settle on 150ms quiet window, took {elapsed2:?}"
        );

        drop(_lock);
        drop(reg);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn output_with_options_honors_per_call_line_and_byte_budgets() {
        let dir = temp_job_dir("budget");
        let reg = JobRegistry::with_dir(dir.clone());
        let mut log = String::new();
        for i in 1..=250 {
            let _ = writeln!(log, "entry-{i:03}: payload-data-0123456789");
        }
        seed_job(&dir, "j1", log.as_bytes());

        // Smaller per-call max_lines cap on since_line=0 returns exact slice and continuation hint.
        let small_lines = reg
            .output_with_options(
                "j1",
                JobOutputOptions {
                    since_line: Some(0),
                    output_budget: Some(OutputBudget {
                        max_lines: Some(5),
                        max_bytes: None,
                    }),
                    ..JobOutputOptions::default()
                },
                CallerInterface::Mcp,
            )
            .unwrap();
        let body = render_body_lines(&small_lines.text);
        assert_eq!(body.len(), 5);
        assert!(body[0].starts_with("entry-001:"));
        assert!(body[4].starts_with("entry-005:"));
        assert!(
            small_lines
                .text
                .contains("job(action=\"output\", id=\"j1\", since_line=5)"),
            "{}",
            small_lines.text
        );

        // Larger per-call max_lines cap (> MAX_OUTPUT_LINES = 200) returns all 250 lines.
        let large_lines = reg
            .output_with_options(
                "j1",
                JobOutputOptions {
                    since_line: Some(0),
                    output_budget: Some(OutputBudget {
                        max_lines: Some(250),
                        max_bytes: None,
                    }),
                    ..JobOutputOptions::default()
                },
                CallerInterface::Mcp,
            )
            .unwrap();
        let large_body = render_body_lines(&large_lines.text);
        assert_eq!(large_body.len(), 250);
        assert!(large_body[249].starts_with("entry-250:"));
        assert!(!large_lines.text.contains("more lines"));

        // Per-call max_bytes cap stops at line boundary and provides accurate since_line hint.
        let small_bytes = reg
            .output_with_options(
                "j1",
                JobOutputOptions {
                    since_line: Some(0),
                    output_budget: Some(OutputBudget {
                        max_lines: None,
                        max_bytes: Some(100),
                    }),
                    ..JobOutputOptions::default()
                },
                CallerInterface::Mcp,
            )
            .unwrap();
        let bytes_body = render_body_lines(&small_bytes.text);
        assert_eq!(bytes_body.len(), 2, "{}", small_bytes.text);
        assert!(
            small_bytes
                .text
                .contains("[AXI: output capped at 100 bytes (248 more lines) -> job(action=\"output\", id=\"j1\", since_line=2)]"),
            "{}",
            small_bytes.text
        );

        // Filtered output honors per-call max_lines and max_bytes caps.
        let filtered_lines = reg
            .output_with_options(
                "j1",
                JobOutputOptions {
                    pattern: Some("entry-"),
                    output_budget: Some(OutputBudget {
                        max_lines: Some(3),
                        max_bytes: None,
                    }),
                    ..JobOutputOptions::default()
                },
                CallerInterface::Mcp,
            )
            .unwrap();
        assert!(
            filtered_lines.text.contains(
                "[AXI: 250 matches, first 3 shown; narrow the pattern or use since_line=3]"
            ),
            "{}",
            filtered_lines.text
        );

        let filtered_bytes = reg
            .output_with_options(
                "j1",
                JobOutputOptions {
                    pattern: Some("entry-"),
                    output_budget: Some(OutputBudget {
                        max_lines: None,
                        max_bytes: Some(90),
                    }),
                    ..JobOutputOptions::default()
                },
                CallerInterface::Mcp,
            )
            .unwrap();
        assert!(
            filtered_bytes.text.contains(
                "[AXI: output capped at 90 bytes; narrow the pattern or use since_line=2]"
            ),
            "{}",
            filtered_bytes.text
        );

        // Zero and over-ceiling budgets are rejected with [AXI: invalid_config].
        let zero_err = reg
            .output_with_options(
                "j1",
                JobOutputOptions {
                    output_budget: Some(OutputBudget {
                        max_lines: Some(0),
                        max_bytes: None,
                    }),
                    ..JobOutputOptions::default()
                },
                CallerInterface::Mcp,
            )
            .unwrap_err();
        assert!(zero_err.contains("[AXI: invalid_config]"), "{zero_err}");

        let over_err = reg
            .output_with_options(
                "j1",
                JobOutputOptions {
                    output_budget: Some(OutputBudget {
                        max_lines: None,
                        max_bytes: Some(axish_core::axi::MAX_PER_CALL_OUTPUT_BYTES + 1),
                    }),
                    ..JobOutputOptions::default()
                },
                CallerInterface::Mcp,
            )
            .unwrap_err();
        assert!(over_err.contains("[AXI: invalid_config]"), "{over_err}");

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn tail_mode_byte_budget_retains_newest_lines_in_chronological_order() {
        let dir = temp_job_dir("tail-byte-budget");
        let reg = JobRegistry::with_dir(dir.clone());
        let mut log = String::new();
        for i in 1..=250 {
            let _ = writeln!(log, "entry-{i:03}: payload-data-0123456789");
        }
        seed_job(&dir, "j1", log.as_bytes());

        // Tail mode (since_line=None) with tight max_bytes keeps the newest lines in chronological order.
        let tail_capped = reg
            .output_with_options(
                "j1",
                JobOutputOptions {
                    since_line: None,
                    output_budget: Some(OutputBudget {
                        max_lines: None,
                        max_bytes: Some(100),
                    }),
                    ..JobOutputOptions::default()
                },
                CallerInterface::Mcp,
            )
            .unwrap();
        let body = render_body_lines(&tail_capped.text);
        assert_eq!(body.len(), 2, "{}", tail_capped.text);
        assert!(body[0].starts_with("entry-249:"), "{}", tail_capped.text);
        assert!(body[1].starts_with("entry-250:"), "{}", tail_capped.text);
        assert!(
            tail_capped.text.contains("[AXI: showing lines 249..250]"),
            "{}",
            tail_capped.text
        );
        assert!(
            tail_capped.text.contains(
                "[AXI: output capped at 100 bytes (248 earlier lines) -> job(action=\"output\", id=\"j1\", since_line=0)]"
            ),
            "{}",
            tail_capped.text
        );

        // When the single newest line alone exceeds max_bytes, clip that newest line and report its line number.
        let clipped_tail = reg
            .output_with_options(
                "j1",
                JobOutputOptions {
                    since_line: None,
                    output_budget: Some(OutputBudget {
                        max_lines: None,
                        max_bytes: Some(25),
                    }),
                    ..JobOutputOptions::default()
                },
                CallerInterface::Cli,
            )
            .unwrap();
        let clipped_body = render_body_lines(&clipped_tail.text);
        assert_eq!(clipped_body.len(), 1, "{}", clipped_tail.text);
        assert!(
            clipped_body[0].starts_with("entry-250:"),
            "{}",
            clipped_tail.text
        );
        assert!(
            clipped_tail.text.contains("[AXI: showing lines 250..250]"),
            "{}",
            clipped_tail.text
        );
        assert!(
            clipped_tail.text.contains(
                "[AXI: output capped at 25 bytes (line 250 clipped) -> axish job output j1 --since-line 0]"
            ),
            "{}",
            clipped_tail.text
        );

        // Even when total <= tail, byte capping still reports the exact retained tail range.
        let mut short_log = String::new();
        for i in 1..=10 {
            let _ = writeln!(short_log, "short-{i:02}: payload-data-0123456789");
        }
        seed_job(&dir, "j2", short_log.as_bytes());
        let short_capped = reg
            .output_with_options(
                "j2",
                JobOutputOptions {
                    since_line: None,
                    output_budget: Some(OutputBudget {
                        max_lines: None,
                        max_bytes: Some(100),
                    }),
                    ..JobOutputOptions::default()
                },
                CallerInterface::Mcp,
            )
            .unwrap();
        let short_body = render_body_lines(&short_capped.text);
        assert_eq!(short_body.len(), 2, "{}", short_capped.text);
        assert!(
            short_body[0].starts_with("short-09:"),
            "{}",
            short_capped.text
        );
        assert!(
            short_body[1].starts_with("short-10:"),
            "{}",
            short_capped.text
        );
        assert!(
            short_capped.text.contains("[AXI: showing lines 9..10]"),
            "{}",
            short_capped.text
        );
        assert!(
            short_capped.text.contains(
                "[AXI: output capped at 100 bytes (8 earlier lines) -> job(action=\"output\", id=\"j2\", since_line=0)]"
            ),
            "{}",
            short_capped.text
        );

        let _ = fs::remove_dir_all(&dir);
    }
}
