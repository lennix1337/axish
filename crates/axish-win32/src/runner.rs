use std::collections::{BTreeMap, HashMap, HashSet};
use std::env;
use std::ffi::{OsStr, OsString};
use std::fs::File;
use std::io::{self, BufReader, Cursor, Read, Seek, SeekFrom, Write};
use std::os::windows::ffi::OsStrExt;
use std::os::windows::io::{AsRawHandle, FromRawHandle};
use std::path::{Path, PathBuf};
use std::ptr;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{mpsc, Arc, Mutex, OnceLock, RwLock};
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
use windows_sys::Win32::System::Console::HPCON;
use windows_sys::Win32::System::Threading::{
    CreateProcessW, DeleteProcThreadAttributeList, GetExitCodeProcess, GetProcessId,
    InitializeProcThreadAttributeList, OpenProcess, ResumeThread, TerminateProcess,
    UpdateProcThreadAttribute, WaitForSingleObject, CREATE_BREAKAWAY_FROM_JOB,
    CREATE_NEW_PROCESS_GROUP, CREATE_NO_WINDOW, CREATE_SUSPENDED, CREATE_UNICODE_ENVIRONMENT,
    DETACHED_PROCESS, EXTENDED_STARTUPINFO_PRESENT, LPPROC_THREAD_ATTRIBUTE_LIST,
    PROCESS_INFORMATION, PROCESS_SYNCHRONIZE, PROC_THREAD_ATTRIBUTE_HANDLE_LIST,
    PROC_THREAD_ATTRIBUTE_PSEUDOCONSOLE, STARTF_USESTDHANDLES, STARTUPINFOEXW, STARTUPINFOW,
};
use windows_sys::Win32::System::IO::CancelIoEx;

use crate::conpty::PseudoConsole;
use crate::job::JobGuard;
use crate::os_pipe::{self, PipeReader, PipeWriter};
use crate::spill::{
    SpillBuffer, TempSpillFile, DEFAULT_SPILL_MAX_BYTES, DEFAULT_SPILL_RAM_THRESHOLD,
    SPILL_WRITE_BUF_CAPACITY,
};

/// Spawns a detached background process with `bInheritHandles = FALSE` so it never holds the
/// caller's stdout/stderr pipes open, attempting `CREATE_BREAKAWAY_FROM_JOB` when permitted.
pub fn spawn_detached_no_inherit(exe: &Path, args: &[&str]) -> io::Result<()> {
    spawn_detached_with_env(exe, args, None)
}

/// Like [`spawn_detached_no_inherit`], but the child gets exactly `env`, through the process
/// environment block (nothing is written to disk).
pub fn spawn_detached_with_env(
    exe: &Path,
    args: &[&str],
    env: Option<&BTreeMap<String, String>>,
) -> io::Result<()> {
    let env_block = env.map(|e| build_unicode_env_block(Some(e)));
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

    let mut wide_cmd = crate::to_wide_null(cmdline);
    let wide_exe = crate::to_wide_null(exe);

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

#[derive(Debug)]
pub struct ExecResult {
    pub exit_code: i32,
    pub stdout: SpillBuffer,
    pub stderr: SpillBuffer,
    pub timed_out: bool,
    /// True when the caller's cancel flag stopped the process tree before it exited.
    pub cancelled: bool,
}

/// Exit code reported for a process tree killed by cancellation (128 + SIGINT, as in POSIX shells).
pub const CANCELLED_EXIT_CODE: i32 = 130;
/// Poll interval for the cancel flag while waiting on a child process.
const CANCEL_POLL: Duration = Duration::from_millis(20);

/// Outcome of waiting on a child until it exits, its deadline passes, or `cancel` is raised.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WaitOutcome {
    Exited(i32),
    TimedOut,
    Cancelled,
    /// The wait window expired while `kill_on_timeout` was false; the process tree is still alive.
    Yielded,
}

/// Waits for `process` until `timeout` elapses or `cancel` becomes true.
/// When `kill_on_timeout` is true, timeout terminates the whole Job Object tree and returns
/// [`WaitOutcome::TimedOut`]. When false, timeout leaves the process tree running and returns
/// [`WaitOutcome::Yielded`]. Explicit cancellation always terminates the process tree.
pub fn wait_or_yield(
    process: &ProcessHandle,
    job: &JobGuard,
    timeout: Duration,
    cancel: Option<&AtomicBool>,
    kill_on_timeout: bool,
) -> WaitOutcome {
    let deadline = Instant::now() + timeout;
    loop {
        let now = Instant::now();
        if now >= deadline {
            if kill_on_timeout {
                let _ = job.terminate_tree(124);
                let _ = process.wait_ms(1000);
                return WaitOutcome::TimedOut;
            }
            return WaitOutcome::Yielded;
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

/// Waits for `process` until `timeout` elapses or `cancel` becomes true. On timeout or cancel
/// the whole Job Object tree is terminated before returning.
pub fn wait_or_kill(
    process: &ProcessHandle,
    job: &JobGuard,
    timeout: Duration,
    cancel: Option<&AtomicBool>,
) -> WaitOutcome {
    wait_or_yield(process, job, timeout, cancel, true)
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
    pub pty: Option<Arc<PseudoConsole>>,
}

enum CaptureBacking {
    /// Collecting chronological `(is_stderr, chunk)` entries in RAM up to `ram_threshold`.
    Memory(Vec<(bool, Vec<u8>)>),
    /// Spilled tagged chronological records `[is_stderr: u8, len: u32 LE, payload: [u8; len]]`.
    Spilled(TempSpillFile),
}

struct BufferingCapture {
    backing: CaptureBacking,
    /// Total payload bytes currently stored (in memory or in the spill file).
    payload_bytes: u64,
    /// Total committed bytes (headers + payloads) written to the active spill file.
    committed_file_bytes: u64,
    /// First non-empty stdout byte ever observed (for O(1) `strip_leading_stdout_byte` after spill).
    first_stdout_byte: Option<u8>,
    /// When true, drop the first byte of the first non-empty stdout record when draining a spill file.
    strip_first_stdout_byte: bool,
    ram_threshold: usize,
    max_bytes: u64,
    disk_failed: bool,
}

impl BufferingCapture {
    fn new(ram_threshold: usize, max_bytes: u64) -> Self {
        Self {
            backing: CaptureBacking::Memory(Vec::new()),
            payload_bytes: 0,
            committed_file_bytes: 0,
            first_stdout_byte: None,
            strip_first_stdout_byte: false,
            ram_threshold,
            max_bytes,
            disk_failed: false,
        }
    }

    fn write_record<W: Write>(writer: &mut W, is_stderr: bool, data: &[u8]) -> io::Result<()> {
        let mut header = [0u8; 5];
        header[0] = u8::from(is_stderr);
        header[1..5].copy_from_slice(&(data.len() as u32).to_le_bytes());
        writer.write_all(&header)?;
        writer.write_all(data)
    }

    fn push(&mut self, is_stderr: bool, chunk: &[u8]) {
        if chunk.is_empty() || self.payload_bytes >= self.max_bytes {
            return;
        }
        let remaining = usize::try_from(self.max_bytes - self.payload_bytes).unwrap_or(usize::MAX);
        let slice = &chunk[..chunk.len().min(remaining)];
        if slice.is_empty() {
            return;
        }
        if !is_stderr && self.first_stdout_byte.is_none() {
            self.first_stdout_byte = Some(slice[0]);
        }

        if let CaptureBacking::Spilled(tmp) = &mut self.backing {
            if Self::write_record(tmp.writer_mut(), is_stderr, slice).is_ok() {
                self.payload_bytes += slice.len() as u64;
                self.committed_file_bytes += 5 + slice.len() as u64;
                return;
            }
            self.return_to_memory();
        }

        let CaptureBacking::Memory(chunks) = &mut self.backing else {
            return;
        };
        let total = self.payload_bytes.saturating_add(slice.len() as u64);
        if !self.disk_failed && total > self.ram_threshold as u64 {
            let mut file_bytes = 0u64;
            let spilled = TempSpillFile::create("axish-capture").and_then(|mut tmp| {
                let w = tmp.writer_mut();
                for (err_flag, data) in chunks.iter().filter(|(_, data)| !data.is_empty()) {
                    Self::write_record(w, *err_flag, data)?;
                    file_bytes += 5 + data.len() as u64;
                }
                Self::write_record(w, is_stderr, slice)?;
                file_bytes += 5 + slice.len() as u64;
                Ok(tmp)
            });
            if let Ok(tmp) = spilled {
                self.backing = CaptureBacking::Spilled(tmp);
                self.payload_bytes = total;
                self.committed_file_bytes = file_bytes;
                return;
            }
            self.disk_failed = true;
        }
        chunks.push((is_stderr, slice.to_vec()));
        self.payload_bytes = total;
    }

    /// Moves the records of a failed spill file back to memory, preserving all committed
    /// records from disk plus any unflushed buffer bytes without keeping a partial record.
    fn return_to_memory(&mut self) {
        self.disk_failed = true;
        let strip = std::mem::take(&mut self.strip_first_stdout_byte);
        let committed = std::mem::take(&mut self.committed_file_bytes);
        let CaptureBacking::Spilled(tmp) = &mut self.backing else {
            return;
        };
        let buffered = tmp.buffered_bytes().to_vec();
        let f = tmp.file_mut_unflushed();
        let mut raw = Vec::new();
        let _ = f
            .seek(SeekFrom::Start(0))
            .and_then(|_| f.take(committed).read_to_end(&mut raw));
        let remaining = usize::try_from(committed)
            .unwrap_or(usize::MAX)
            .saturating_sub(raw.len());
        raw.extend_from_slice(&buffered[..buffered.len().min(remaining)]);

        let mut chunks = Vec::new();
        let mut cursor = Cursor::new(raw.as_slice());
        let _ = Self::stream_records(&mut cursor, strip, |is_err, data| {
            chunks.push((is_err, data.to_vec()));
            Ok(())
        });
        self.payload_bytes = chunks.iter().map(|(_, data)| data.len() as u64).sum();
        self.backing = CaptureBacking::Memory(chunks);
    }

    fn strip_leading_stdout_byte(&mut self, expected: u8) -> bool {
        match &mut self.backing {
            CaptureBacking::Memory(chunks) => {
                if let Some((_, data)) = chunks
                    .iter_mut()
                    .find(|(is_err, d)| !*is_err && !d.is_empty())
                {
                    if data[0] == expected {
                        data.remove(0);
                        self.payload_bytes = self.payload_bytes.saturating_sub(1);
                        self.first_stdout_byte = chunks
                            .iter()
                            .find(|(is_err, d)| !*is_err && !d.is_empty())
                            .map(|(_, d)| d[0]);
                        return true;
                    }
                }
                false
            }
            CaptureBacking::Spilled(_) => {
                if !self.strip_first_stdout_byte && self.first_stdout_byte == Some(expected) {
                    self.strip_first_stdout_byte = true;
                    true
                } else {
                    false
                }
            }
        }
    }

    /// Streams tagged chronological records from a spilled temp file in 8 KiB chunks,
    /// applying `strip_first_stdout_byte` to the first non-empty stdout record if set.
    fn stream_spilled<F>(
        tmp: &mut TempSpillFile,
        strip_first_stdout: bool,
        on_chunk: F,
    ) -> io::Result<()>
    where
        F: FnMut(bool, &[u8]) -> io::Result<()>,
    {
        let f = tmp.flush_and_file_mut()?;
        f.seek(SeekFrom::Start(0))?;
        let mut reader = BufReader::with_capacity(SPILL_WRITE_BUF_CAPACITY, f);
        Self::stream_records(&mut reader, strip_first_stdout, on_chunk)
    }

    fn stream_records<R: Read, F>(
        reader: &mut R,
        mut strip_first_stdout: bool,
        mut on_chunk: F,
    ) -> io::Result<()>
    where
        F: FnMut(bool, &[u8]) -> io::Result<()>,
    {
        let mut header = [0u8; 5];
        let mut buf = [0u8; 8192];
        loop {
            match reader.read_exact(&mut header) {
                Ok(()) => {}
                Err(e) if e.kind() == io::ErrorKind::UnexpectedEof => break,
                Err(e) => return Err(e),
            }
            let is_stderr = header[0] != 0;
            let mut remaining =
                u32::from_le_bytes([header[1], header[2], header[3], header[4]]) as usize;
            while remaining > 0 {
                let to_read = remaining.min(buf.len());
                reader.read_exact(&mut buf[..to_read])?;
                remaining -= to_read;
                let mut slice = &buf[..to_read];
                if !is_stderr && strip_first_stdout && !slice.is_empty() {
                    slice = &slice[1..];
                    strip_first_stdout = false;
                }
                if !slice.is_empty() {
                    on_chunk(is_stderr, slice)?;
                }
            }
        }
        Ok(())
    }
}

enum CaptureState {
    /// Collecting chronological `(is_stderr, chunk)` entries while waiting in the foreground.
    Buffering(BufferingCapture),
    /// Streaming directly into a promoted background job's `<id>.log` file.
    Log {
        file: Arc<Mutex<File>>,
        written: u64,
        max_bytes: u64,
    },
}

/// Shared output sink for a detachable foreground process.
///
/// While waiting in the foreground, stdout and stderr reader threads append tagged chunks in
/// arrival order, spilling to a temporary file once buffered bytes exceed 64 KiB. If the process
/// exits before the wait window expires, [`take_spill_buffers`] separates them into bounded
/// `(stdout, stderr)` [`SpillBuffer`]s. If the process yields, [`switch_to_log`] atomically
/// flushes all buffered chunks (including any spilled temp file) in chronological order to
/// `<id>.log` and redirects all subsequent chunks from the live reader threads directly to
/// `<id>.log` with zero dropped or duplicated bytes.
#[derive(Clone)]
pub struct OutputCapture {
    state: Arc<Mutex<CaptureState>>,
}

impl OutputCapture {
    pub fn new() -> Self {
        Self::with_limits(DEFAULT_SPILL_RAM_THRESHOLD, DEFAULT_SPILL_MAX_BYTES)
    }

    pub fn with_limits(ram_threshold: usize, max_bytes: u64) -> Self {
        Self {
            state: Arc::new(Mutex::new(CaptureState::Buffering(BufferingCapture::new(
                ram_threshold,
                max_bytes,
            )))),
        }
    }

    pub fn push(&self, is_stderr: bool, chunk: &[u8]) {
        if chunk.is_empty() {
            return;
        }
        let mut guard = self.state.lock().unwrap();
        match &mut *guard {
            CaptureState::Buffering(buf) => buf.push(is_stderr, chunk),
            CaptureState::Log {
                file,
                written,
                max_bytes,
            } => {
                if *written < *max_bytes {
                    let take = (chunk.len() as u64).min(*max_bytes - *written) as usize;
                    if let Ok(mut f) = file.lock() {
                        let _ = f.write_all(&chunk[..take]);
                        let _ = f.flush();
                    }
                    *written += take as u64;
                }
            }
        }
    }

    /// Spawns a background reader thread that drains `src` into this capture sink until EOF.
    pub fn spawn_reader(&self, mut src: File, is_stderr: bool) -> thread::JoinHandle<()> {
        let sink = self.clone();
        thread::spawn(move || {
            let mut buf = [0u8; 8192];
            loop {
                match src.read(&mut buf) {
                    Ok(0) | Err(_) => break,
                    Ok(n) => sink.push(is_stderr, &buf[..n]),
                }
            }
        })
    }

    /// Removes a single leading marker byte (e.g. `PythonPool`'s `'S'` start byte) from the first
    /// buffered stdout chunk if present, whether still in RAM or already spilled to disk.
    pub fn strip_leading_stdout_byte(&self, expected: u8) -> bool {
        let mut guard = self.state.lock().unwrap();
        if let CaptureState::Buffering(buf) = &mut *guard {
            return buf.strip_leading_stdout_byte(expected);
        }
        false
    }

    /// Consumes buffered chunks into separate bounded `(stdout, stderr)` [`SpillBuffer`]s
    /// after the process exits, deleting any temporary capture file.
    pub fn take_spill_buffers(&self) -> (SpillBuffer, SpillBuffer) {
        let mut guard = self.state.lock().unwrap();
        let mut stdout = SpillBuffer::new();
        let mut stderr = SpillBuffer::new();
        let prev = std::mem::replace(
            &mut *guard,
            CaptureState::Buffering(BufferingCapture::new(
                DEFAULT_SPILL_RAM_THRESHOLD,
                DEFAULT_SPILL_MAX_BYTES,
            )),
        );
        if let CaptureState::Buffering(mut buf) = prev {
            if let CaptureBacking::Spilled(tmp) = &mut buf.backing {
                if tmp.flush().is_err() {
                    buf.return_to_memory();
                }
            }
            match &mut buf.backing {
                CaptureBacking::Memory(chunks) => {
                    for (is_err, data) in chunks.drain(..) {
                        if is_err {
                            stderr.write_bytes(&data);
                        } else {
                            stdout.write_bytes(&data);
                        }
                    }
                }
                CaptureBacking::Spilled(tmp) => {
                    let _ = BufferingCapture::stream_spilled(
                        tmp,
                        buf.strip_first_stdout_byte,
                        |is_err, slice| {
                            if is_err {
                                stderr.write_bytes(slice);
                            } else {
                                stdout.write_bytes(slice);
                            }
                            Ok(())
                        },
                    );
                }
            }
        }
        (stdout, stderr)
    }

    /// Atomically flushes all buffered chunks (including any spilled temp file) in chronological
    /// order into `file` and switches all live reader threads to stream subsequent bytes directly
    /// into `file`.
    pub fn switch_to_log(
        &self,
        file: Arc<Mutex<File>>,
        initial_written: u64,
        max_bytes: u64,
    ) -> io::Result<u64> {
        let mut guard = self.state.lock().unwrap();
        let mut written = initial_written;
        if let CaptureState::Buffering(buf) = &mut *guard {
            if let CaptureBacking::Spilled(tmp) = &mut buf.backing {
                if tmp.flush().is_err() {
                    buf.return_to_memory();
                }
            }
            let mut f = file.lock().unwrap();
            match &mut buf.backing {
                CaptureBacking::Memory(chunks) => {
                    for (_, data) in chunks.drain(..) {
                        if written < max_bytes {
                            let take = (data.len() as u64).min(max_bytes - written) as usize;
                            f.write_all(&data[..take])?;
                            written += take as u64;
                        }
                    }
                }
                CaptureBacking::Spilled(tmp) => {
                    BufferingCapture::stream_spilled(
                        tmp,
                        buf.strip_first_stdout_byte,
                        |_, slice| {
                            if written < max_bytes {
                                let take = (slice.len() as u64).min(max_bytes - written) as usize;
                                f.write_all(&slice[..take])?;
                                written += take as u64;
                            }
                            Ok(())
                        },
                    )?;
                }
            }
            f.flush()?;
        }
        // Replacing `CaptureState::Buffering` drops any `TempSpillFile`, deleting it from disk.
        *guard = CaptureState::Log {
            file,
            written,
            max_bytes,
        };
        Ok(written)
    }
}

impl Default for OutputCapture {
    fn default() -> Self {
        Self::new()
    }
}

/// Fixed chunk size (64 KiB) used when streaming file-backed stdin to a child process,
/// matching [`DEFAULT_SPILL_RAM_THRESHOLD`] to keep daemon memory bounded at O(1).
pub const STDIN_STREAM_CHUNK_SIZE: usize = DEFAULT_SPILL_RAM_THRESHOLD;

/// Structured stdin payload for [`finish_process_with_stdin`] and
/// [`finish_process_or_yield_with_stdin`].
pub enum ProcessStdin<'a> {
    /// No stdin payload; closes the child's stdin pipe immediately (unless kept open for ConPTY).
    None,
    /// Borrowed in-memory bytes written directly to the child's stdin pipe without extra copies
    /// on synchronous runs.
    Bytes(&'a [u8]),
    /// Owned OS file or pipe handle streamed to the child's stdin pipe in fixed 64 KiB chunks.
    File(File),
}

impl<'a> ProcessStdin<'a> {
    pub fn from_slice(data: Option<&'a [u8]>) -> Self {
        match data {
            Some(bytes) => Self::Bytes(bytes),
            None => Self::None,
        }
    }
}

/// Cancellation handle for an active stdin feeder thread.
///
/// Signals the feeder loop to stop and cancels any blocked Win32 `ReadFile` on an upstream
/// `File` / anonymous pipe via `CancelIoEx`, preventing deadlocks when a child exits early,
/// times out, or is cancelled while an upstream pipe is stalled.
pub struct StdinFeederCancel {
    stop: Arc<AtomicBool>,
    done: Arc<AtomicBool>,
    /// Shared reference to the upstream handle while the feeder thread is alive.
    /// Holding the lock briefly around `CancelIoEx` guarantees the raw `HANDLE` is never
    /// closed or reused while being cancelled.
    shared_source: Arc<Mutex<Option<Arc<File>>>>,
}

impl StdinFeederCancel {
    fn new(
        stop: Arc<AtomicBool>,
        done: Arc<AtomicBool>,
        shared_source: Arc<Mutex<Option<Arc<File>>>>,
    ) -> Self {
        Self {
            stop,
            done,
            shared_source,
        }
    }

    /// Signals the feeder thread to stop and unblocks any pending `ReadFile` on the upstream
    /// file/pipe handle until the feeder exits. Safe to call multiple times.
    pub fn cancel(&mut self) {
        self.stop.store(true, Ordering::SeqCst);
        let mut spins = 0u32;
        while !self.done.load(Ordering::Acquire) {
            {
                let guard = self.shared_source.lock().unwrap();
                if let Some(ref file) = *guard {
                    unsafe {
                        let _ = CancelIoEx(file.as_raw_handle() as HANDLE, ptr::null());
                    }
                }
            }
            if spins < 4 {
                thread::yield_now();
            } else {
                thread::sleep(Duration::from_millis(1));
            }
            spins = spins.saturating_add(1);
        }
        *self.shared_source.lock().unwrap() = None;
    }
}

impl Drop for StdinFeederCancel {
    fn drop(&mut self) {
        self.cancel();
    }
}

struct FeederDoneGuard {
    done: Arc<AtomicBool>,
    shared_source: Arc<Mutex<Option<Arc<File>>>>,
}

impl Drop for FeederDoneGuard {
    fn drop(&mut self) {
        self.done.store(true, Ordering::Release);
        *self.shared_source.lock().unwrap() = None;
    }
}

fn stream_file_to_stdin(
    src: Arc<File>,
    mut dst: File,
    stop: Arc<AtomicBool>,
    done: Arc<AtomicBool>,
    shared_source: Arc<Mutex<Option<Arc<File>>>>,
) {
    let _guard = FeederDoneGuard {
        done,
        shared_source,
    };
    let mut buf = vec![0u8; STDIN_STREAM_CHUNK_SIZE];
    loop {
        if stop.load(Ordering::Acquire) {
            break;
        }
        let n = match (&*src).read(&mut buf) {
            Ok(0) => break,
            Ok(n) => n,
            Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
            Err(_) => break,
        };
        if stop.load(Ordering::Acquire) {
            break;
        }
        if dst.write_all(&buf[..n]).is_err() {
            // Stop immediately on BrokenPipe / ERROR_NO_DATA or any write error without draining
            // the rest of the upstream source.
            break;
        }
    }
    let _ = dst.flush();
    // Explicitly drop both handles before `_guard` marks `done = true` and clears `shared_source`
    // so the child sees EOF and any upstream writer sees BrokenPipe immediately.
    drop(dst);
    drop(src);
}

fn write_bytes_to_stdin(
    data: &[u8],
    mut dst: File,
    stop: Arc<AtomicBool>,
    done: Arc<AtomicBool>,
    shared_source: Arc<Mutex<Option<Arc<File>>>>,
) {
    let _guard = FeederDoneGuard {
        done,
        shared_source,
    };
    for chunk in data.chunks(STDIN_STREAM_CHUNK_SIZE) {
        if stop.load(Ordering::Acquire) {
            break;
        }
        if dst.write_all(chunk).is_err() {
            break;
        }
    }
    let _ = dst.flush();
    drop(dst);
}

/// Live process tree returned when a foreground wait expires with `on_timeout = "detach"`.
pub struct YieldedProcess {
    pub process: ProcessHandle,
    pub job: Arc<JobGuard>,
    /// Writable stdin handle when the command was launched with `interactive = true` or `tty = true`.
    pub stdin: Option<File>,
    /// Native ConPTY handle when the command was launched with `tty = true`.
    pub pty: Option<Arc<PseudoConsole>>,
    /// Shared sink currently receiving bytes from the live stdout/stderr reader threads.
    pub capture: OutputCapture,
    /// Optional cancellation handle for a streaming stdin feeder thread (e.g. warm Python `< file`).
    pub stdin_cancel: Option<StdinFeederCancel>,
    /// Live background pipe reader/writer threads to join once the promoted job terminates.
    pub io_threads: Vec<thread::JoinHandle<()>>,
}

impl YieldedProcess {
    /// Signals any active streaming stdin feeder thread to stop and cancels pending upstream
    /// reads so joining `io_threads` never deadlocks.
    pub fn stop_stdin_feeder(&mut self) {
        if let Some(mut cancel) = self.stdin_cancel.take() {
            cancel.cancel();
        }
    }
}

/// Result of running a process that may either finish in the foreground or yield for promotion.
pub enum ProcessOutcome {
    Finished(ExecResult),
    Yielded(YieldedProcess),
}

/// Caller-supplied standard I/O handle configuration for [`spawn_with_stdio_in_job`].
pub enum ChildStdio {
    /// Connect the child stream to Windows `NUL`.
    Null,
    /// Pass an owned OS file or pipe handle directly to the child process.
    /// The parent's copy of this handle is closed immediately after `CreateProcessW`.
    Handle(File),
}

/// Handle to a child process spawned with custom stdio handles inside a `JobGuard`.
pub struct SpawnedChild {
    pub process: ProcessHandle,
    pub job: Arc<JobGuard>,
}

const DEFAULT_PATHEXT: &str = ".COM;.EXE;.BAT;.CMD";
const RESOLVE_CACHE_MAX_ENTRIES: usize = 512;
const POSITIVE_CACHE_TTL: Duration = Duration::from_secs(30);
const NEGATIVE_CACHE_TTL: Duration = Duration::from_secs(10);
const DIR_INDEX_CACHE_MAX_ENTRIES: usize = 256;
const DIR_INDEX_CACHE_TTL: Duration = Duration::from_secs(10);

struct SelfBinaryInfo {
    exe: Option<PathBuf>,
    dir: Option<PathBuf>,
    len: Option<u64>,
}

fn self_binary_info() -> &'static SelfBinaryInfo {
    static INFO: OnceLock<SelfBinaryInfo> = OnceLock::new();
    INFO.get_or_init(|| {
        let exe = env::current_exe()
            .ok()
            .and_then(|p| std::fs::canonicalize(p).ok());
        let dir = exe.as_ref().and_then(|p| p.parent().map(Path::to_path_buf));
        let len = exe
            .as_ref()
            .and_then(|p| std::fs::metadata(p).ok())
            .map(|m| m.len());
        SelfBinaryInfo { exe, dir, len }
    })
}

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
struct ResolveCacheKey {
    name_lower: String,
    path_var: OsString,
    pathext_var: String,
}

#[derive(Debug, Clone)]
struct ResolveCacheEntry {
    resolved: Option<PathBuf>,
    cached_at: Instant,
}

struct ResolveCache {
    entries: HashMap<ResolveCacheKey, ResolveCacheEntry>,
    max_entries: usize,
    positive_ttl: Duration,
    negative_ttl: Duration,
}

impl ResolveCache {
    fn new(max_entries: usize, positive_ttl: Duration, negative_ttl: Duration) -> Self {
        Self {
            entries: HashMap::new(),
            max_entries,
            positive_ttl,
            negative_ttl,
        }
    }

    fn is_expired(&self, entry: &ResolveCacheEntry, now: Instant) -> bool {
        let ttl = if entry.resolved.is_some() {
            self.positive_ttl
        } else {
            self.negative_ttl
        };
        now.saturating_duration_since(entry.cached_at) >= ttl
    }

    fn get(&self, key: &ResolveCacheKey, now: Instant) -> Option<Option<PathBuf>> {
        let entry = self.entries.get(key)?;
        if self.is_expired(entry, now) {
            return None;
        }
        Some(entry.resolved.clone())
    }

    fn insert(&mut self, key: ResolveCacheKey, resolved: Option<PathBuf>, now: Instant) {
        if self.max_entries == 0 {
            return;
        }
        if self.entries.len() >= self.max_entries && !self.entries.contains_key(&key) {
            let positive_ttl = self.positive_ttl;
            let negative_ttl = self.negative_ttl;
            self.entries.retain(|_, entry| {
                let ttl = if entry.resolved.is_some() {
                    positive_ttl
                } else {
                    negative_ttl
                };
                now.saturating_duration_since(entry.cached_at) < ttl
            });
            if self.entries.len() >= self.max_entries {
                if let Some(oldest_key) = self
                    .entries
                    .iter()
                    .min_by_key(|(_, entry)| entry.cached_at)
                    .map(|(k, _)| k.clone())
                {
                    self.entries.remove(&oldest_key);
                }
            }
        }
        self.entries.insert(
            key,
            ResolveCacheEntry {
                resolved,
                cached_at: now,
            },
        );
    }

    fn remove(&mut self, key: &ResolveCacheKey) {
        self.entries.remove(key);
    }
}

fn resolve_cache() -> &'static RwLock<ResolveCache> {
    static CACHE: OnceLock<RwLock<ResolveCache>> = OnceLock::new();
    CACHE.get_or_init(|| {
        RwLock::new(ResolveCache::new(
            RESOLVE_CACHE_MAX_ENTRIES,
            POSITIVE_CACHE_TTL,
            NEGATIVE_CACHE_TTL,
        ))
    })
}

#[derive(Debug, Clone)]
enum DirIndexState {
    Skipped,
    Missing,
    Files(Arc<HashSet<String>>),
}

#[derive(Debug, Clone)]
struct DirIndexEntry {
    state: DirIndexState,
    cached_at: Instant,
}

struct DirIndexCache {
    entries: HashMap<PathBuf, DirIndexEntry>,
    max_entries: usize,
    ttl: Duration,
    #[cfg(test)]
    build_counts: HashMap<PathBuf, usize>,
}

impl DirIndexCache {
    fn new(max_entries: usize, ttl: Duration) -> Self {
        Self {
            entries: HashMap::new(),
            max_entries,
            ttl,
            #[cfg(test)]
            build_counts: HashMap::new(),
        }
    }

    fn is_expired(&self, entry: &DirIndexEntry, now: Instant) -> bool {
        now.saturating_duration_since(entry.cached_at) >= self.ttl
    }

    fn get(&self, dir: &Path, now: Instant) -> Option<DirIndexState> {
        let entry = self.entries.get(dir)?;
        if self.is_expired(entry, now) {
            return None;
        }
        Some(entry.state.clone())
    }

    fn insert(&mut self, dir: PathBuf, state: DirIndexState, now: Instant) {
        if self.max_entries == 0 {
            return;
        }
        if self.entries.len() >= self.max_entries && !self.entries.contains_key(&dir) {
            let ttl = self.ttl;
            self.entries
                .retain(|_, entry| now.saturating_duration_since(entry.cached_at) < ttl);
            if self.entries.len() >= self.max_entries {
                if let Some(oldest_key) = self
                    .entries
                    .iter()
                    .min_by_key(|(_, entry)| entry.cached_at)
                    .map(|(k, _)| k.clone())
                {
                    self.entries.remove(&oldest_key);
                }
            }
        }
        self.entries.insert(
            dir,
            DirIndexEntry {
                state,
                cached_at: now,
            },
        );
    }

    fn remove(&mut self, dir: &Path) {
        self.entries.remove(dir);
    }
}

fn dir_index_cache() -> &'static RwLock<DirIndexCache> {
    static CACHE: OnceLock<RwLock<DirIndexCache>> = OnceLock::new();
    CACHE.get_or_init(|| {
        RwLock::new(DirIndexCache::new(
            DIR_INDEX_CACHE_MAX_ENTRIES,
            DIR_INDEX_CACHE_TTL,
        ))
    })
}

fn classify_dir(dir: &Path, self_info: &SelfBinaryInfo) -> DirIndexState {
    if dir.as_os_str().is_empty() {
        return DirIndexState::Skipped;
    }
    let dir_lower = dir.to_string_lossy().to_ascii_lowercase();
    let trimmed = dir_lower.trim_end_matches(['\\', '/']);
    if trimmed.ends_with(r"axish\shims") || trimmed.ends_with("axish/shims") {
        return DirIndexState::Skipped;
    }

    let canon_dir = match std::fs::canonicalize(dir) {
        Ok(p) => p,
        Err(_) => return DirIndexState::Missing,
    };
    if self_info.dir.as_ref() == Some(&canon_dir) {
        return DirIndexState::Skipped;
    }

    let read_dir = match std::fs::read_dir(dir) {
        Ok(rd) => rd,
        Err(_) => return DirIndexState::Missing,
    };

    let mut files = HashSet::new();
    for entry in read_dir.flatten() {
        let Ok(ft) = entry.file_type() else {
            continue;
        };
        if !ft.is_file() && !ft.is_symlink() {
            continue;
        }
        let file_name = entry.file_name().to_string_lossy().to_lowercase();
        if file_name == ".axish-shim-dir" {
            return DirIndexState::Skipped;
        }
        files.insert(file_name);
    }

    DirIndexState::Files(Arc::new(files))
}

fn get_or_build_dir_index(dir: &Path, self_info: &SelfBinaryInfo, now: Instant) -> DirIndexState {
    {
        let guard = dir_index_cache().read().unwrap_or_else(|e| e.into_inner());
        if let Some(state) = guard.get(dir, now) {
            return state;
        }
    }

    let state = classify_dir(dir, self_info);
    {
        let mut guard = dir_index_cache().write().unwrap_or_else(|e| e.into_inner());
        #[cfg(test)]
        {
            *guard.build_counts.entry(dir.to_path_buf()).or_insert(0) += 1;
        }
        guard.insert(dir.to_path_buf(), state.clone(), now);
    }
    state
}

/// Resolves an executable on PATH while skipping any directory containing our own shim binary.
pub fn resolve_real_binary(name: &str) -> Option<PathBuf> {
    let path_var = env::var_os("PATH");
    resolve_real_binary_with_path(name, path_var.as_deref())
}

/// Finds the program that a command means: `name` on the PATH of its environment, or a path relative
/// to its folder. The PATH and the folder of this process belong to another session.
pub fn resolve_program(
    name: &str,
    cwd: Option<&Path>,
    env: Option<&BTreeMap<String, String>>,
) -> Option<PathBuf> {
    if !name.contains(['/', '\\']) {
        let path = env
            .and_then(|vars| vars.iter().find(|(k, _)| k.eq_ignore_ascii_case("PATH")))
            .map(|(_, v)| OsString::from(v))
            .or_else(|| env::var_os("PATH"));
        return resolve_real_binary_with_path(name, path.as_deref());
    }
    let name = name.replace('/', "\\");
    let full = cwd.map_or_else(|| PathBuf::from(&name), |dir| dir.join(&name));
    let typed = full.to_string_lossy();
    let with_extension = full.extension().is_none().then(|| {
        let pathext = env::var("PATHEXT").unwrap_or_else(|_| DEFAULT_PATHEXT.to_string());
        pathext
            .split(';')
            .map(|ext| format!("{typed}{}", ext.to_ascii_lowercase()))
            .find(|file| Path::new(file).is_file())
    });
    resolve_real_binary(
        &with_extension
            .flatten()
            .unwrap_or_else(|| typed.into_owned()),
    )
}

pub fn resolve_real_binary_with_path(name: &str, path_var: Option<&OsStr>) -> Option<PathBuf> {
    let pathext_var = env::var("PATHEXT").unwrap_or_else(|_| DEFAULT_PATHEXT.to_string());
    resolve_real_binary_with_path_and_ext(name, path_var, &pathext_var)
}

fn resolve_real_binary_with_path_and_ext(
    name: &str,
    path_var: Option<&OsStr>,
    pathext_var: &str,
) -> Option<PathBuf> {
    let self_info = self_binary_info();

    let candidate_path = Path::new(name);
    if candidate_path.components().count() > 1 {
        if let Ok(canon) = std::fs::canonicalize(candidate_path) {
            if !is_self_binary(&canon, self_info.exe.as_ref(), self_info.len) {
                return Some(candidate_path.to_path_buf());
            }
        }
        return None;
    }

    let path_var = path_var?;
    let key = ResolveCacheKey {
        name_lower: name.to_lowercase(),
        path_var: path_var.to_os_string(),
        pathext_var: pathext_var.to_string(),
    };

    let cached = {
        let guard = resolve_cache().read().unwrap_or_else(|e| e.into_inner());
        guard.get(&key, Instant::now())
    };

    if let Some(hit) = cached {
        let path = hit?;
        if path.is_file() {
            return Some(path);
        }
        let mut guard = resolve_cache().write().unwrap_or_else(|e| e.into_inner());
        guard.remove(&key);
    }

    let resolved = resolve_real_binary_uncached(name, path_var, pathext_var, self_info);
    {
        let mut guard = resolve_cache().write().unwrap_or_else(|e| e.into_inner());
        guard.insert(key, resolved.clone(), Instant::now());
    }
    resolved
}

fn resolve_real_binary_uncached(
    name: &str,
    path_var: &OsStr,
    pathext_var: &str,
    self_info: &SelfBinaryInfo,
) -> Option<PathBuf> {
    let candidate_path = Path::new(name);
    let exts: Vec<&str> = if candidate_path.extension().is_some() {
        vec![""]
    } else {
        pathext_var.split(';').filter(|s| !s.is_empty()).collect()
    };
    let candidates: Vec<(String, String)> = exts
        .iter()
        .map(|ext| {
            let file_name = if ext.is_empty() {
                name.to_string()
            } else {
                format!("{name}{ext}")
            };
            let lower = file_name.to_lowercase();
            (file_name, lower)
        })
        .collect();

    let now = Instant::now();
    for dir in env::split_paths(path_var) {
        let state = get_or_build_dir_index(&dir, self_info, now);
        let DirIndexState::Files(files) = state else {
            continue;
        };

        for (file_name, candidate_lower) in &candidates {
            if !files.contains(candidate_lower) {
                continue;
            }
            let full = dir.join(file_name);
            if full.is_file() {
                // Canonicalize only to detect our own binary. Return the PATH entry itself:
                // multi-call binaries behind symlinks (rustup's cargo.exe -> rustup.exe)
                // dispatch on argv[0] and must not see the link target's name.
                if let Ok(canon) = std::fs::canonicalize(&full) {
                    if is_self_binary(&canon, self_info.exe.as_ref(), self_info.len) {
                        continue;
                    }
                }
                return Some(full);
            } else {
                let mut guard = dir_index_cache().write().unwrap_or_else(|e| e.into_inner());
                guard.remove(&dir);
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
///
/// Rejects `\r`, `\n`, and `\0` with [`io::ErrorKind::InvalidInput`]. Keeps all non-`%`
/// characters strictly inside double quotes (escaping embedded `"` as `""` and doubling
/// immediately preceding backslashes for `CommandLineToArgvW` compatibility), and
/// neutralizes `%` outside quotes as `^%` so `cmd.exe` cannot expand `%VAR%` references
/// or break out of quotes to execute injected commands.
fn quote_cmd_arg(arg: &str) -> io::Result<String> {
    if arg.bytes().any(|b| matches!(b, b'\r' | b'\n' | b'\0')) {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "batch arguments cannot contain CR, LF, or NUL",
        ));
    }

    let needs_quoting = arg.is_empty()
        || arg.bytes().any(|b| {
            matches!(
                b,
                b' ' | b'\t'
                    | b'"'
                    | b'&'
                    | b'|'
                    | b'<'
                    | b'>'
                    | b'('
                    | b')'
                    | b'^'
                    | b'%'
                    | b'!'
                    | b','
                    | b';'
                    | b'='
            )
        });
    if !needs_quoting {
        return Ok(arg.to_string());
    }

    let mut out = String::with_capacity(arg.len() + 2);
    let mut in_quotes = false;
    let mut backslashes = 0usize;

    for ch in arg.chars() {
        match ch {
            '\\' => {
                if !in_quotes {
                    out.push('"');
                    in_quotes = true;
                }
                backslashes += 1;
            }
            '"' => {
                if !in_quotes {
                    out.push('"');
                    in_quotes = true;
                }
                out.extend(std::iter::repeat_n('\\', backslashes * 2));
                out.push_str("\"\"");
                backslashes = 0;
            }
            '%' => {
                if in_quotes {
                    out.extend(std::iter::repeat_n('\\', backslashes * 2));
                    out.push('"');
                    in_quotes = false;
                    backslashes = 0;
                }
                out.push_str("^%");
            }
            _ => {
                if !in_quotes {
                    out.push('"');
                    in_quotes = true;
                }
                out.extend(std::iter::repeat_n('\\', backslashes));
                out.push(ch);
                backslashes = 0;
            }
        }
    }

    if in_quotes {
        out.extend(std::iter::repeat_n('\\', backslashes * 2));
        out.push('"');
    } else if out.is_empty() {
        out.push_str("\"\"");
    }

    Ok(out)
}

/// Validates and quotes the batch script target path for `cmd.exe /D /S /C "..."`.
///
/// Rejects empty paths as well as `\r`, `\n`, `\0`, and `"` (all illegal in Windows paths
/// and capable of breaking out of the quoted target token to inject `&`/`|` commands), then
/// delegates to [`quote_cmd_arg`] so paths containing spaces, `&`, `%`, or UTF-8 characters
/// remain safely quoted.
fn quote_cmd_target(target: &str) -> io::Result<String> {
    if target.is_empty()
        || target
            .bytes()
            .any(|b| matches!(b, b'\r' | b'\n' | b'\0' | b'"'))
    {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "batch target path cannot be empty or contain CR, LF, NUL, or double quotes",
        ));
    }
    quote_cmd_arg(target)
}

/// Builds the full `cmd.exe /D /S /C "..."` command line for executing a `.cmd`/`.bat` file.
fn build_batch_command_line(
    cmd_exe: &Path,
    target_path: &Path,
    args: &[String],
) -> io::Result<String> {
    let mut inner = quote_cmd_target(&target_path.to_string_lossy())?;
    for a in args {
        inner.push(' ');
        inner.push_str(&quote_cmd_arg(a)?);
    }
    Ok(format!(
        "{} /D /S /C \"{inner}\"",
        quote_win32_arg(&cmd_exe.to_string_lossy())
    ))
}

/// Builds a `cmd.exe /D /S /C "<command>"` command line with verbatim command text.
///
/// With `/S`, `cmd.exe` unconditionally strips the outermost pair of double quotes and
/// executes everything inside verbatim, preserving inner quotes, `&&`, `||`, `%VAR%`, and `call`.
pub fn build_verbatim_cmd_command_line(cmd_exe: &Path, command: &str) -> io::Result<String> {
    if command.bytes().any(|b| b == b'\0') {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "cmd command cannot contain NUL bytes",
        ));
    }
    Ok(format!(
        "{} /D /S /C \"{command}\"",
        quote_win32_arg(&cmd_exe.to_string_lossy())
    ))
}

fn is_batch_file(path: &Path) -> bool {
    path.extension()
        .and_then(|e| e.to_str())
        .is_some_and(|e| e.eq_ignore_ascii_case("cmd") || e.eq_ignore_ascii_case("bat"))
}

/// `env` is the whole environment of the child. Without it, the child gets the one of this process.
fn build_unicode_env_block(env: Option<&BTreeMap<String, String>>) -> Vec<u16> {
    let mut merged: BTreeMap<String, (String, String)> = BTreeMap::new();
    if env.is_none() {
        for (k, v) in env::vars() {
            merged.insert(k.to_ascii_uppercase(), (k, v));
        }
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
    if let Some(env) = env {
        for (k, v) in env {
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

unsafe fn open_inheritable_nul(write_access: bool) -> io::Result<File> {
    let nul = crate::to_wide_null("NUL");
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
    Ok(File::from_raw_handle(h as _))
}

fn resolve_app_and_cmdline(
    program: &str,
    args: &[String],
    cwd: Option<&Path>,
    env: Option<&BTreeMap<String, String>>,
) -> io::Result<(Option<PathBuf>, String)> {
    let resolved = resolve_program(program, cwd, env);
    let target_path = resolved.clone().unwrap_or_else(|| PathBuf::from(program));

    if is_batch_file(&target_path) {
        let cmd_exe = resolve_real_binary("cmd")
            .unwrap_or_else(|| PathBuf::from(r"C:\Windows\System32\cmd.exe"));
        let full = build_batch_command_line(&cmd_exe, &target_path, args)?;
        Ok((Some(cmd_exe), full))
    } else {
        let mut full = quote_win32_arg(&target_path.to_string_lossy());
        for a in args {
            full.push(' ');
            full.push_str(&quote_win32_arg(a));
        }
        Ok((resolved, full))
    }
}

/// Spawns a child process suspended with caller-supplied stdio handles and
/// `PROC_THREAD_ATTRIBUTE_HANDLE_LIST` (preventing cross-thread handle leaks),
/// assigns it to `job` (or a fresh `JobGuard` when `None`), and resumes execution.
///
/// The parent's copies of the supplied stdio handles are closed immediately after
/// `CreateProcessW` returns so downstream readers observe EOF and upstream writers
/// observe broken pipe without leaking handles in the parent.
#[allow(clippy::too_many_arguments)]
pub fn spawn_with_stdio_in_job(
    program: &str,
    args: &[String],
    cwd: Option<&Path>,
    env: Option<&BTreeMap<String, String>>,
    stdin: ChildStdio,
    stdout: ChildStdio,
    stderr: ChildStdio,
    job: Option<Arc<JobGuard>>,
) -> io::Result<SpawnedChild> {
    let (app_path, cmdline) = resolve_app_and_cmdline(program, args, cwd, env)?;
    spawn_with_stdio_cmdline_in_job(app_path, cmdline, cwd, env, stdin, stdout, stderr, job)
}

#[allow(clippy::too_many_arguments)]
fn spawn_with_stdio_cmdline_in_job(
    app_path: Option<PathBuf>,
    cmdline: String,
    cwd: Option<&Path>,
    env: Option<&BTreeMap<String, String>>,
    stdin: ChildStdio,
    stdout: ChildStdio,
    stderr: ChildStdio,
    job: Option<Arc<JobGuard>>,
) -> io::Result<SpawnedChild> {
    let job = match job {
        Some(existing) => existing,
        None => Arc::new(JobGuard::new()?),
    };

    let env_block = build_unicode_env_block(env);
    let mut wide_cmd = crate::to_wide_null(cmdline);
    let wide_app = app_path.as_ref().map(crate::to_wide_null);
    let wide_cwd = cwd.map(crate::to_wide_null);

    unsafe {
        let in_file = match stdin {
            ChildStdio::Handle(f) => f,
            ChildStdio::Null => open_inheritable_nul(false)?,
        };
        let out_file = match stdout {
            ChildStdio::Handle(f) => f,
            ChildStdio::Null => open_inheritable_nul(true)?,
        };
        let err_file = match stderr {
            ChildStdio::Handle(f) => f,
            ChildStdio::Null => open_inheritable_nul(true)?,
        };

        let in_read = in_file.as_raw_handle() as HANDLE;
        let out_write = out_file.as_raw_handle() as HANDLE;
        let err_write = err_file.as_raw_handle() as HANDLE;

        // Mark only the child's stdio handles as inheritable right before CreateProcessW.
        for h in [in_read, out_write, err_write] {
            if SetHandleInformation(h, HANDLE_FLAG_INHERIT, HANDLE_FLAG_INHERIT) == 0 {
                return Err(io::Error::last_os_error());
            }
        }

        // Restrict inherited handles exclusively to the child's stdio handles.
        // Deduplicate raw handles because PROC_THREAD_ATTRIBUTE_HANDLE_LIST rejects duplicates.
        let mut inherit_handles: Vec<HANDLE> = Vec::with_capacity(3);
        for h in [in_read, out_write, err_write] {
            if !inherit_handles.contains(&h) {
                inherit_handles.push(h);
            }
        }

        let mut attr_size: usize = 0;
        InitializeProcThreadAttributeList(ptr::null_mut(), 1, 0, &mut attr_size);
        let mut attr_buf = vec![0u8; attr_size];
        let attr_list = attr_buf.as_mut_ptr() as LPPROC_THREAD_ATTRIBUTE_LIST;
        if InitializeProcThreadAttributeList(attr_list, 1, 0, &mut attr_size) == 0 {
            return Err(io::Error::last_os_error());
        }

        if UpdateProcThreadAttribute(
            attr_list,
            0,
            PROC_THREAD_ATTRIBUTE_HANDLE_LIST as usize,
            inherit_handles.as_ptr() as *const _,
            inherit_handles.len() * std::mem::size_of::<HANDLE>(),
            ptr::null_mut(),
            ptr::null(),
        ) == 0
        {
            let err = io::Error::last_os_error();
            DeleteProcThreadAttributeList(attr_list);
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
        // Immediately close the parent's copies of the child stdio handles.
        drop(in_file);
        drop(out_file);
        drop(err_file);

        if ok == 0 {
            return Err(io::Error::last_os_error());
        }

        if let Err(err) = job.assign_raw_handle(pi.hProcess) {
            TerminateProcess(pi.hProcess, 1);
            CloseHandle(pi.hThread);
            CloseHandle(pi.hProcess);
            return Err(err);
        }

        ResumeThread(pi.hThread);
        CloseHandle(pi.hThread);

        Ok(SpawnedChild {
            process: ProcessHandle { raw: pi.hProcess },
            job,
        })
    }
}

/// Spawns a child process suspended with `PROC_THREAD_ATTRIBUTE_HANDLE_LIST` (preventing
/// cross-thread pipe handle leaks), assigns it to a fresh `JobGuard`, and resumes execution.
pub fn spawn_piped_in_job(
    program: &str,
    args: &[String],
    cwd: Option<&Path>,
    env: Option<&BTreeMap<String, String>>,
    pipe_stdin: bool,
    pipe_stderr: bool,
) -> io::Result<SpawnedProcess> {
    let (app_path, cmdline) = resolve_app_and_cmdline(program, args, cwd, env)?;
    spawn_piped_cmdline_in_job(app_path, cmdline, cwd, env, pipe_stdin, pipe_stderr)
}

/// Spawns a process with a verbatim command line and isolated standard handles.
pub fn spawn_verbatim_in_job(
    program: &Path,
    raw_cmdline: &str,
    cwd: Option<&Path>,
    env: Option<&BTreeMap<String, String>>,
    pipe_stdin: bool,
    pipe_stderr: bool,
) -> io::Result<SpawnedProcess> {
    spawn_piped_cmdline_in_job(
        Some(program.to_path_buf()),
        raw_cmdline.to_string(),
        cwd,
        env,
        pipe_stdin,
        pipe_stderr,
    )
}

fn spawn_piped_cmdline_in_job(
    app_path: Option<PathBuf>,
    cmdline: String,
    cwd: Option<&Path>,
    env: Option<&BTreeMap<String, String>>,
    pipe_stdin: bool,
    pipe_stderr: bool,
) -> io::Result<SpawnedProcess> {
    let (out_read, out_write) = os_pipe::pipe()?;
    let (err_read, err_stdio) = if pipe_stderr {
        let (r, w) = os_pipe::pipe()?;
        (Some(r), ChildStdio::Handle(w.into_file()))
    } else {
        (None, ChildStdio::Null)
    };
    let (in_write, in_stdio) = if pipe_stdin {
        let (r, w) = os_pipe::pipe()?;
        (Some(w), ChildStdio::Handle(r.into_file()))
    } else {
        (None, ChildStdio::Null)
    };

    let child = spawn_with_stdio_cmdline_in_job(
        app_path,
        cmdline,
        cwd,
        env,
        in_stdio,
        ChildStdio::Handle(out_write.into_file()),
        err_stdio,
        None,
    )?;

    Ok(SpawnedProcess {
        process: child.process,
        job: child.job,
        stdin: in_write.map(PipeWriter::into_file),
        stdout: out_read.into_file(),
        stderr: err_read.map(PipeReader::into_file),
        pty: None,
    })
}

/// Spawns a child process inside a native Windows ConPTY (`PROC_THREAD_ATTRIBUTE_PSEUDOCONSOLE`)
/// attached to a fresh `JobGuard`.
///
/// The child is created suspended without `CREATE_NO_WINDOW` and with null standard handles, assigned
/// to the `JobGuard` before resuming, and exposes merged output on `stdout` with `stderr = None`.
pub fn spawn_conpty_in_job(
    program: &str,
    args: &[String],
    cwd: Option<&Path>,
    env: Option<&BTreeMap<String, String>>,
    cols: u16,
    rows: u16,
) -> io::Result<SpawnedProcess> {
    let (app_path, cmdline) = resolve_app_and_cmdline(program, args, cwd, env)?;
    spawn_conpty_cmdline_in_job(app_path, cmdline, cwd, env, cols, rows)
}

/// Spawns a process with a verbatim command line inside a native Windows ConPTY attached to a
/// fresh `JobGuard`.
pub fn spawn_verbatim_conpty_in_job(
    program: &Path,
    raw_cmdline: &str,
    cwd: Option<&Path>,
    env: Option<&BTreeMap<String, String>>,
    cols: u16,
    rows: u16,
) -> io::Result<SpawnedProcess> {
    spawn_conpty_cmdline_in_job(
        Some(program.to_path_buf()),
        raw_cmdline.to_string(),
        cwd,
        env,
        cols,
        rows,
    )
}

fn spawn_conpty_cmdline_in_job(
    app_path: Option<PathBuf>,
    cmdline: String,
    cwd: Option<&Path>,
    env: Option<&BTreeMap<String, String>>,
    cols: u16,
    rows: u16,
) -> io::Result<SpawnedProcess> {
    let job = Arc::new(JobGuard::new()?);
    let (pty, pty_in_write, pty_out_read) = PseudoConsole::new(cols, rows)?;
    let hpc = pty.raw_handle()?;

    let env_block = build_unicode_env_block(env);
    let mut wide_cmd = crate::to_wide_null(cmdline);
    let wide_app = app_path.as_ref().map(crate::to_wide_null);
    let wide_cwd = cwd.map(crate::to_wide_null);

    unsafe {
        let mut attr_size: usize = 0;
        InitializeProcThreadAttributeList(ptr::null_mut(), 1, 0, &mut attr_size);
        let mut attr_buf = vec![0u8; attr_size];
        let attr_list = attr_buf.as_mut_ptr() as LPPROC_THREAD_ATTRIBUTE_LIST;
        if InitializeProcThreadAttributeList(attr_list, 1, 0, &mut attr_size) == 0 {
            let err = io::Error::last_os_error();
            drop(pty_in_write);
            drop(pty_out_read);
            pty.close();
            return Err(err);
        }

        // For PROC_THREAD_ATTRIBUTE_PSEUDOCONSOLE, lpValue is the HPCON handle value itself
        // (not a pointer to HPCON) and cbSize is size_of::<HPCON>().
        if UpdateProcThreadAttribute(
            attr_list,
            0,
            PROC_THREAD_ATTRIBUTE_PSEUDOCONSOLE as usize,
            hpc as *const std::ffi::c_void,
            std::mem::size_of::<HPCON>(),
            ptr::null_mut(),
            ptr::null(),
        ) == 0
        {
            let err = io::Error::last_os_error();
            DeleteProcThreadAttributeList(attr_list);
            drop(pty_in_write);
            drop(pty_out_read);
            pty.close();
            return Err(err);
        }

        let mut si_ex: STARTUPINFOEXW = std::mem::zeroed();
        si_ex.StartupInfo.cb = std::mem::size_of::<STARTUPINFOEXW>() as u32;
        si_ex.lpAttributeList = attr_list;
        // Null standard handles make the child use the pseudoconsole. Without this it takes over
        // redirected handles of the parent and has no terminal.
        si_ex.StartupInfo.dwFlags = STARTF_USESTDHANDLES;

        let mut pi: PROCESS_INFORMATION = std::mem::zeroed();
        let ok = CreateProcessW(
            wide_app.as_ref().map_or(ptr::null(), |v| v.as_ptr()),
            wide_cmd.as_mut_ptr(),
            ptr::null(),
            ptr::null(),
            0,
            EXTENDED_STARTUPINFO_PRESENT | CREATE_SUSPENDED | CREATE_UNICODE_ENVIRONMENT,
            env_block.as_ptr() as *const _,
            wide_cwd.as_ref().map_or(ptr::null(), |v| v.as_ptr()),
            &si_ex.StartupInfo,
            &mut pi,
        );

        DeleteProcThreadAttributeList(attr_list);

        if ok == 0 {
            let err = io::Error::last_os_error();
            drop(pty_in_write);
            drop(pty_out_read);
            pty.close();
            return Err(err);
        }

        if let Err(err) = job.assign_raw_handle(pi.hProcess) {
            TerminateProcess(pi.hProcess, 1);
            CloseHandle(pi.hThread);
            CloseHandle(pi.hProcess);
            drop(pty_in_write);
            drop(pty_out_read);
            pty.close();
            return Err(err);
        }

        ResumeThread(pi.hThread);
        CloseHandle(pi.hThread);

        Ok(SpawnedProcess {
            process: ProcessHandle { raw: pi.hProcess },
            job,
            stdin: Some(pty_in_write),
            stdout: pty_out_read,
            stderr: None,
            pty: Some(Arc::new(pty)),
        })
    }
}

pub fn run_command(
    program: &str,
    args: &[String],
    cwd: Option<&Path>,
    env: Option<&BTreeMap<String, String>>,
    stdin_data: Option<&[u8]>,
    timeout: Duration,
) -> io::Result<ExecResult> {
    run_command_with_cancel(program, args, cwd, env, stdin_data, timeout, None)
}

/// Like [`run_command`], but kills the process tree as soon as `cancel` becomes true.
pub fn run_command_with_cancel(
    program: &str,
    args: &[String],
    cwd: Option<&Path>,
    env: Option<&BTreeMap<String, String>>,
    stdin_data: Option<&[u8]>,
    timeout: Duration,
    cancel: Option<&AtomicBool>,
) -> io::Result<ExecResult> {
    let spawned = spawn_piped_in_job(program, args, cwd, env, stdin_data.is_some(), true)?;
    Ok(finish_process(spawned, stdin_data, timeout, cancel))
}

/// Runs a command with optional non-destructive yield on timeout, optional interactive stdin,
/// and optional native Windows ConPTY allocation (`tty_size = Some((cols, rows))`).
#[allow(clippy::too_many_arguments)]
pub fn run_command_or_yield(
    program: &str,
    args: &[String],
    cwd: Option<&Path>,
    env: Option<&BTreeMap<String, String>>,
    stdin_data: Option<&[u8]>,
    timeout: Duration,
    cancel: Option<&AtomicBool>,
    kill_on_timeout: bool,
    interactive: bool,
    tty_size: Option<(u16, u16)>,
) -> io::Result<ProcessOutcome> {
    let (spawned, keep_stdin) = if let Some((cols, rows)) = tty_size {
        let spawned = spawn_conpty_in_job(program, args, cwd, env, cols, rows)?;
        (spawned, stdin_data.is_none())
    } else {
        let keep_stdin = interactive && stdin_data.is_none();
        let pipe_stdin = stdin_data.is_some() || keep_stdin;
        let spawned = spawn_piped_in_job(program, args, cwd, env, pipe_stdin, true)?;
        (spawned, keep_stdin)
    };
    Ok(finish_process_or_yield(
        spawned,
        stdin_data,
        timeout,
        cancel,
        kill_on_timeout,
        keep_stdin,
    ))
}

/// Runs `command` directly through `cmd_exe /D /S /C "<command>"` with optional yield on timeout
/// and optional native Windows ConPTY allocation (`tty_size = Some((cols, rows))`).
#[allow(clippy::too_many_arguments)]
pub fn run_cmd_verbatim_or_yield(
    cmd_exe: &Path,
    command: &str,
    cwd: Option<&Path>,
    env: Option<&BTreeMap<String, String>>,
    timeout: Duration,
    cancel: Option<&AtomicBool>,
    kill_on_timeout: bool,
    interactive: bool,
    tty_size: Option<(u16, u16)>,
) -> io::Result<ProcessOutcome> {
    let cmdline = build_verbatim_cmd_command_line(cmd_exe, command)?;
    let (spawned, keep_stdin) = if let Some((cols, rows)) = tty_size {
        let spawned = spawn_verbatim_conpty_in_job(cmd_exe, &cmdline, cwd, env, cols, rows)?;
        (spawned, true)
    } else {
        let spawned = spawn_verbatim_in_job(cmd_exe, &cmdline, cwd, env, interactive, true)?;
        (spawned, interactive)
    };
    Ok(finish_process_or_yield(
        spawned,
        None,
        timeout,
        cancel,
        kill_on_timeout,
        keep_stdin,
    ))
}

/// Feeds stdin to a running process, drains stdout/stderr concurrently, and waits up to `timeout`.
/// When `kill_on_timeout` is false and the wait expires before exit or cancel, returns
/// [`ProcessOutcome::Yielded`] with the live process tree, optional writable stdin handle,
/// optional ConPTY handle, and live pipe reader threads ready for promotion to a background job.
pub fn finish_process_or_yield(
    spawned: SpawnedProcess,
    stdin_data: Option<&[u8]>,
    timeout: Duration,
    cancel: Option<&AtomicBool>,
    kill_on_timeout: bool,
    keep_stdin: bool,
) -> ProcessOutcome {
    finish_process_or_yield_with_stdin(
        spawned,
        ProcessStdin::from_slice(stdin_data),
        timeout,
        cancel,
        kill_on_timeout,
        keep_stdin,
    )
}

/// Like [`finish_process_or_yield`], but accepts a structured [`ProcessStdin`] so file-backed
/// stdin streams in fixed 64 KiB chunks without pre-buffering or copying into RAM.
pub fn finish_process_or_yield_with_stdin(
    mut spawned: SpawnedProcess,
    stdin: ProcessStdin<'_>,
    timeout: Duration,
    cancel: Option<&AtomicBool>,
    kill_on_timeout: bool,
    keep_stdin: bool,
) -> ProcessOutcome {
    if kill_on_timeout {
        return ProcessOutcome::Finished(finish_process_with_stdin(
            spawned, stdin, timeout, cancel,
        ));
    }

    let mut io_threads = Vec::new();
    let keep_stdin = keep_stdin || (spawned.pty.is_some() && matches!(stdin, ProcessStdin::None));
    let mut stdin_cancel: Option<StdinFeederCancel> = None;
    let stdin_for_yield = if keep_stdin {
        spawned.stdin.take()
    } else {
        if let Some(in_file) = spawned.stdin.take() {
            match stdin {
                ProcessStdin::None | ProcessStdin::Bytes([]) => {
                    drop(in_file);
                }
                ProcessStdin::Bytes(slice) => {
                    let owned = slice.to_vec();
                    let stop = Arc::new(AtomicBool::new(false));
                    let done = Arc::new(AtomicBool::new(false));
                    let shared_source = Arc::new(Mutex::new(None));
                    let cancel_handle = StdinFeederCancel::new(
                        Arc::clone(&stop),
                        Arc::clone(&done),
                        Arc::clone(&shared_source),
                    );
                    io_threads.push(thread::spawn(move || {
                        write_bytes_to_stdin(&owned, in_file, stop, done, shared_source);
                    }));
                    stdin_cancel = Some(cancel_handle);
                }
                ProcessStdin::File(src_file) => {
                    let src_arc = Arc::new(src_file);
                    let stop = Arc::new(AtomicBool::new(false));
                    let done = Arc::new(AtomicBool::new(false));
                    let shared_source = Arc::new(Mutex::new(Some(Arc::clone(&src_arc))));
                    let cancel_handle = StdinFeederCancel::new(
                        Arc::clone(&stop),
                        Arc::clone(&done),
                        Arc::clone(&shared_source),
                    );
                    io_threads.push(thread::spawn(move || {
                        stream_file_to_stdin(src_arc, in_file, stop, done, shared_source);
                    }));
                    stdin_cancel = Some(cancel_handle);
                }
            }
        }
        None
    };

    let capture = OutputCapture::new();
    io_threads.push(capture.spawn_reader(spawned.stdout, false));
    if let Some(err_file) = spawned.stderr.take() {
        io_threads.push(capture.spawn_reader(err_file, true));
    }

    match wait_or_yield(&spawned.process, &spawned.job, timeout, cancel, false) {
        WaitOutcome::Yielded => ProcessOutcome::Yielded(YieldedProcess {
            process: spawned.process,
            job: spawned.job,
            stdin: stdin_for_yield,
            pty: spawned.pty.take(),
            capture,
            stdin_cancel,
            io_threads,
        }),
        outcome => {
            let (exit_code, timed_out, cancelled) = match outcome {
                WaitOutcome::Exited(code) => (code, false, false),
                WaitOutcome::TimedOut => (124, true, false),
                WaitOutcome::Cancelled => (CANCELLED_EXIT_CODE, false, true),
                WaitOutcome::Yielded => unreachable!(),
            };
            drop(stdin_for_yield);
            drop(spawned.process);
            drop(spawned.job);
            // Close the ConPTY handle while `io_threads` are actively draining the output pipe
            // so ClosePseudoConsole flushes remaining bytes without deadlocking and signals EOF.
            if let Some(pty) = spawned.pty.take() {
                pty.close();
            }
            if let Some(mut feeder_cancel) = stdin_cancel {
                feeder_cancel.cancel();
            }
            for h in io_threads {
                let _ = h.join();
            }
            let (stdout, stderr) = capture.take_spill_buffers();
            ProcessOutcome::Finished(ExecResult {
                exit_code,
                stdout,
                stderr,
                timed_out,
                cancelled,
            })
        }
    }
}

/// Writes a request to a waiting one-shot worker's stdin pipe, calls `written` and waits for the `'S'` start
/// byte on its stdout pipe. Returning `false` guarantees the program did not start. A worker that
/// has not answered at `deadline`, or when `cancel` is set, is killed to end the blocking pipe I/O.
pub fn send_and_wait_start(
    process: &mut SpawnedProcess,
    request: &[u8],
    deadline: Instant,
    cancel: Option<&AtomicBool>,
    written: impl FnOnce() + Send,
) -> bool {
    let job = Arc::clone(&process.job);
    let (answered, waiting) = mpsc::channel::<()>();
    std::thread::scope(|s| {
        s.spawn(move || {
            while waiting.recv_timeout(Duration::from_millis(10))
                == Err(mpsc::RecvTimeoutError::Timeout)
            {
                if Instant::now() >= deadline || cancel.is_some_and(|c| c.load(Ordering::Relaxed)) {
                    let _ = job.terminate_tree(1);
                    break;
                }
            }
        });
        let started = write_request_and_read_start(process, request, written);
        drop(answered);
        started
    })
}

fn write_request_and_read_start(
    process: &mut SpawnedProcess,
    request: &[u8],
    written: impl FnOnce(),
) -> bool {
    let Some(in_file) = process.stdin.as_mut() else {
        return false;
    };
    if in_file.write_all(request).is_err() || in_file.flush().is_err() {
        return false;
    }
    written();
    let mut started = [0u8; 1];
    process.stdout.read_exact(&mut started).is_ok() && started == *b"S"
}

/// Feeds stdin to a running process, collects its output and waits for its exit. Kills the whole
/// process tree on timeout, on cancel and after the exit of the main process.
pub fn finish_process(
    spawned: SpawnedProcess,
    stdin_data: Option<&[u8]>,
    timeout: Duration,
    cancel: Option<&AtomicBool>,
) -> ExecResult {
    finish_process_with_stdin(
        spawned,
        ProcessStdin::from_slice(stdin_data),
        timeout,
        cancel,
    )
}

/// Like [`finish_process`], but accepts a structured [`ProcessStdin`] so file-backed stdin
/// streams in fixed 64 KiB chunks and borrowed bytes write directly without copying.
pub fn finish_process_with_stdin(
    mut spawned: SpawnedProcess,
    stdin: ProcessStdin<'_>,
    timeout: Duration,
    cancel: Option<&AtomicBool>,
) -> ExecResult {
    let is_conpty = spawned.pty.is_some();
    let (exit_code, timed_out, cancelled, stdout, stderr) = thread::scope(|s| {
        // For ConPTY with no initial stdin payload, keep the input pipe open until the child
        // exits or is killed so interactive programs do not observe an unexpected early EOF.
        let (pty_stdin, in_handle, stdin_cancel) =
            if is_conpty && matches!(stdin, ProcessStdin::None) {
                (spawned.stdin.take(), None, None)
            } else if let Some(in_file) = spawned.stdin.take() {
                match stdin {
                    ProcessStdin::None | ProcessStdin::Bytes([]) => {
                        drop(in_file);
                        (None, None, None)
                    }
                    ProcessStdin::Bytes(slice) => {
                        let stop = Arc::new(AtomicBool::new(false));
                        let done = Arc::new(AtomicBool::new(false));
                        let shared_source = Arc::new(Mutex::new(None));
                        let cancel_handle = StdinFeederCancel::new(
                            Arc::clone(&stop),
                            Arc::clone(&done),
                            Arc::clone(&shared_source),
                        );
                        let handle = s.spawn(move || {
                            write_bytes_to_stdin(slice, in_file, stop, done, shared_source);
                        });
                        (None, Some(handle), Some(cancel_handle))
                    }
                    ProcessStdin::File(src_file) => {
                        let src_arc = Arc::new(src_file);
                        let stop = Arc::new(AtomicBool::new(false));
                        let done = Arc::new(AtomicBool::new(false));
                        let shared_source = Arc::new(Mutex::new(Some(Arc::clone(&src_arc))));
                        let cancel_handle = StdinFeederCancel::new(
                            Arc::clone(&stop),
                            Arc::clone(&done),
                            Arc::clone(&shared_source),
                        );
                        let handle = s.spawn(move || {
                            stream_file_to_stdin(src_arc, in_file, stop, done, shared_source);
                        });
                        (None, Some(handle), Some(cancel_handle))
                    }
                }
            } else {
                (None, None, None)
            };

        let mut out_file = spawned.stdout;
        let out_handle = s.spawn(move || {
            let mut buf = SpillBuffer::new();
            let _ = buf.drain_reader(&mut out_file);
            buf
        });

        let err_handle = spawned.stderr.take().map(|mut err_file| {
            s.spawn(move || {
                let mut buf = SpillBuffer::new();
                let _ = buf.drain_reader(&mut err_file);
                buf
            })
        });

        let (exit_code, timed_out, cancelled) =
            match wait_or_kill(&spawned.process, &spawned.job, timeout, cancel) {
                WaitOutcome::Exited(code) => (code, false, false),
                WaitOutcome::TimedOut => (124, true, false),
                WaitOutcome::Cancelled => (CANCELLED_EXIT_CODE, false, true),
                WaitOutcome::Yielded => unreachable!("wait_or_kill always kills on timeout"),
            };

        drop(spawned.process);
        drop(spawned.job);
        drop(pty_stdin);
        // Close the ConPTY handle while `out_handle` is actively draining the output pipe so
        // ClosePseudoConsole flushes remaining bytes without deadlocking and signals EOF.
        if let Some(pty) = spawned.pty.take() {
            pty.close();
        }
        if let Some(mut feeder_cancel) = stdin_cancel {
            feeder_cancel.cancel();
        }

        if let Some(h) = in_handle {
            let _ = h.join();
        }
        let stdout = out_handle.join().unwrap_or_default();
        let stderr = err_handle.and_then(|h| h.join().ok()).unwrap_or_default();
        (exit_code, timed_out, cancelled, stdout, stderr)
    });

    ExecResult {
        exit_code,
        stdout,
        stderr,
        timed_out,
        cancelled,
    }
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
    fn quote_cmd_arg_hardens_metacharacters_quotes_and_percent() {
        // Simple arguments pass through unquoted.
        assert_eq!(quote_cmd_arg("hello").unwrap(), "hello");
        assert_eq!(quote_cmd_arg("--version").unwrap(), "--version");
        assert_eq!(quote_cmd_arg("").unwrap(), "\"\"");

        // Spaces, UTF-8, and cmd metacharacters stay inside quotes.
        assert_eq!(quote_cmd_arg("a & b").unwrap(), "\"a & b\"");
        assert_eq!(quote_cmd_arg("ação & espaço").unwrap(), "\"ação & espaço\"");
        assert_eq!(
            quote_cmd_arg("a^b|c<d>e(f)g!h").unwrap(),
            "\"a^b|c<d>e(f)g!h\""
        );
        assert_eq!(quote_cmd_arg("k=v;x,y").unwrap(), "\"k=v;x,y\"");

        // Embedded quotes use doubled `""` so cmd.exe never breaks out of quotes.
        assert_eq!(quote_cmd_arg("say \"hi\"").unwrap(), "\"say \"\"hi\"\"\"");
        assert_eq!(
            quote_cmd_arg("a\"&echo MARKER&\"").unwrap(),
            "\"a\"\"&echo MARKER&\"\"\""
        );
        assert_eq!(quote_cmd_arg("foo\\\"").unwrap(), "\"foo\\\\\"\"\"");
        assert_eq!(quote_cmd_arg("foo bar\\").unwrap(), "\"foo bar\\\\\"");

        // Percent signs are emitted outside quotes as `^%` to prevent %VAR% expansion.
        assert_eq!(quote_cmd_arg("100% ok").unwrap(), "\"100\"^%\" ok\"");
        assert_eq!(quote_cmd_arg("%COMSPEC%").unwrap(), "^%\"COMSPEC\"^%");
        assert_eq!(quote_cmd_arg("%PATH%").unwrap(), "^%\"PATH\"^%");
        assert_eq!(quote_cmd_arg("%%").unwrap(), "^%^%");
        assert_eq!(
            quote_cmd_arg("foo\\%COMSPEC%").unwrap(),
            "\"foo\\\\\"^%\"COMSPEC\"^%"
        );
        assert_eq!(
            quote_cmd_arg("\"%COMSPEC%&echo PWNED\"").unwrap(),
            "\"\"\"\"^%\"COMSPEC\"^%\"&echo PWNED\"\"\""
        );

        // CR, LF, and NUL are rejected with InvalidInput.
        for bad in ["a\rb", "a\nb", "a\r\nb", "a\0b", "\n"] {
            let err = quote_cmd_arg(bad).unwrap_err();
            assert_eq!(err.kind(), io::ErrorKind::InvalidInput, "input: {bad:?}");
        }
    }

    #[test]
    fn quote_cmd_arg_preserves_cmd_quote_and_percent_invariants() {
        let samples = [
            "",
            "plain",
            "a & b",
            "100% ok",
            "say \"hi\"",
            "a\"&echo MARKER&\"",
            "a\"&echo MARKER&",
            "\"%COMSPEC%&echo PWNED\"",
            "%PATH%",
            "%COMSPEC%",
            "a^b|c<d>e(f)g!h",
            "foo\\\"bar\\%BAZ%\\",
            "\"\"%",
            "%\"foo",
        ];

        for sample in samples {
            let quoted = quote_cmd_arg(sample).unwrap();
            let mut in_quotes = false;
            let bytes = quoted.as_bytes();
            let mut i = 0;
            while i < bytes.len() {
                match bytes[i] {
                    b'"' => {
                        in_quotes = !in_quotes;
                        i += 1;
                    }
                    b'^' if !in_quotes && i + 1 < bytes.len() && bytes[i + 1] == b'%' => {
                        // Escaped `%` outside quotes is the only permitted unquoted metacharacter.
                        i += 2;
                    }
                    b if !in_quotes
                        && matches!(
                            b,
                            b'&' | b'|' | b'<' | b'>' | b'(' | b')' | b'^' | b'%' | b'!'
                        ) =>
                    {
                        panic!(
                            "unquoted cmd metacharacter {:?} in {quoted:?} for input {sample:?}",
                            b as char
                        );
                    }
                    _ => i += 1,
                }
            }
            assert!(
                !in_quotes,
                "unbalanced quotes in {quoted:?} for input {sample:?}"
            );
        }
    }

    #[test]
    fn quote_cmd_target_and_build_batch_command_line_validate_inputs() {
        assert_eq!(
            quote_cmd_target(r"C:\tmp\ação & espaço\fake_npm.cmd").unwrap(),
            "\"C:\\tmp\\ação & espaço\\fake_npm.cmd\""
        );
        for bad_target in [
            "",
            "foo\"&calc&.cmd",
            "foo\ncalc.cmd",
            "foo\rcalc.cmd",
            "foo\0.cmd",
        ] {
            let err = quote_cmd_target(bad_target).unwrap_err();
            assert_eq!(
                err.kind(),
                io::ErrorKind::InvalidInput,
                "target: {bad_target:?}"
            );
        }

        let cmd_exe = Path::new(r"C:\Windows\System32\cmd.exe");
        let target = Path::new(r"C:\tmp\ação & espaço\fake_npm.cmd");
        let args = vec![
            "a & b".to_string(),
            "a\"&echo MARKER&\"".to_string(),
            "%COMSPEC%".to_string(),
        ];
        let full = build_batch_command_line(cmd_exe, target, &args).unwrap();
        assert_eq!(
            full,
            r#"C:\Windows\System32\cmd.exe /D /S /C ""C:\tmp\ação & espaço\fake_npm.cmd" "a & b" "a""&echo MARKER&""" ^%"COMSPEC"^%""#
        );

        let bad_args = vec!["ok".to_string(), "bad\necho PWNED".to_string()];
        let err = build_batch_command_line(cmd_exe, target, &bad_args).unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::InvalidInput);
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
            "@echo off\r\necho A1=%1\r\necho A2=%2\r\necho A3=%3\r\necho A4=%4\r\necho A5=%5\r\n",
        )
        .unwrap();

        let args = vec![
            "a & b".to_string(),
            "100% ok".to_string(),
            "say \"hi\"".to_string(),
            "a\"&echo INJECTED_MARKER&\"".to_string(),
            "%COMSPEC%".to_string(),
        ];
        let mut res = run_command(
            &script.to_string_lossy(),
            &args,
            Some(&dir),
            None,
            None,
            Duration::from_secs(5),
        )
        .expect("cmd script ran");

        assert_eq!(res.exit_code, 0);
        let out = res.stdout.to_string_lossy().replace("\r\n", "\n");
        assert!(out.contains("A1=\"a & b\""), "out: {out}");
        assert!(out.contains("A2=\"100\"%\" ok\""), "out: {out}");
        assert!(out.contains("A3=\"say \"\"hi\"\"\""), "out: {out}");
        assert!(
            out.contains("A4=\"a\"\"&echo INJECTED_MARKER&\"\"\""),
            "out: {out}"
        );
        assert!(
            !out.lines().any(|line| line.trim() == "INJECTED_MARKER"),
            "quote breakout executed injected command: {out}"
        );
        assert!(out.contains("A5=%\"COMSPEC\"%"), "out: {out}");
        assert!(
            !out.to_ascii_lowercase().contains("cmd.exe"),
            "%COMSPEC% was unexpectedly expanded: {out}"
        );

        // Newlines, carriage returns, and NUL bytes must be rejected before spawning cmd.exe.
        for bad in ["line1\nline2", "line1\rline2", "has\0nul"] {
            let err = run_command(
                &script.to_string_lossy(),
                &[bad.to_string()],
                Some(&dir),
                None,
                None,
                Duration::from_secs(5),
            )
            .unwrap_err();
            assert_eq!(err.kind(), io::ErrorKind::InvalidInput, "bad arg: {bad:?}");
        }

        // Unsafe batch target paths must also be rejected before spawning cmd.exe.
        let err = run_command(
            "bad\"&echo PWNED&.cmd",
            &[],
            Some(&dir),
            None,
            None,
            Duration::from_secs(5),
        )
        .unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::InvalidInput);

        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn evicts_deleted_cached_binary_and_resolves_fallback_or_none() {
        let base = std::env::temp_dir().join(format!("axish-cache-evict-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        let dir1 = base.join("dir1");
        let dir2 = base.join("dir2");
        std::fs::create_dir_all(&dir1).unwrap();
        std::fs::create_dir_all(&dir2).unwrap();

        let first = dir1.join("cachetool.exe");
        let fallback = dir2.join("cachetool.exe");
        std::fs::write(&first, b"primary-binary").unwrap();
        std::fs::write(&fallback, b"fallback-binary").unwrap();

        let joined = env::join_paths([&dir1, &dir2]).unwrap();

        let r1 = resolve_real_binary_with_path("cachetool", Some(&joined)).unwrap();
        assert!(r1
            .to_string_lossy()
            .eq_ignore_ascii_case(&first.to_string_lossy()));

        // Cached hit returns the same binary.
        let r2 = resolve_real_binary_with_path("cachetool", Some(&joined)).unwrap();
        assert!(r2
            .to_string_lossy()
            .eq_ignore_ascii_case(&first.to_string_lossy()));

        // Deleting the cached file invalidates the entry and resolves the fallback binary.
        std::fs::remove_file(&first).unwrap();
        let r3 = resolve_real_binary_with_path("cachetool", Some(&joined)).unwrap();
        assert!(r3
            .to_string_lossy()
            .eq_ignore_ascii_case(&fallback.to_string_lossy()));

        // Deleting the fallback binary invalidates again and returns None.
        std::fs::remove_file(&fallback).unwrap();
        let r4 = resolve_real_binary_with_path("cachetool", Some(&joined));
        assert!(r4.is_none());

        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn isolates_cache_entries_across_different_paths_and_pathext() {
        let base = std::env::temp_dir().join(format!("axish-cache-isolate-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        let dir_a = base.join("dir_a");
        let dir_b = base.join("dir_b");
        std::fs::create_dir_all(&dir_a).unwrap();
        std::fs::create_dir_all(&dir_b).unwrap();

        let tool_a_exe = dir_a.join("isotool.exe");
        let tool_a_cmd = dir_a.join("isotool.cmd");
        let tool_b_exe = dir_b.join("isotool.exe");
        std::fs::write(&tool_a_exe, b"a-exe").unwrap();
        std::fs::write(&tool_a_cmd, b"a-cmd").unwrap();
        std::fs::write(&tool_b_exe, b"b-exe").unwrap();

        let res_a = resolve_real_binary_with_path("isotool", Some(dir_a.as_os_str())).unwrap();
        assert!(res_a
            .to_string_lossy()
            .eq_ignore_ascii_case(&tool_a_exe.to_string_lossy()));

        let res_b = resolve_real_binary_with_path("isotool", Some(dir_b.as_os_str())).unwrap();
        assert!(res_b
            .to_string_lossy()
            .eq_ignore_ascii_case(&tool_b_exe.to_string_lossy()));

        // Confirm dir_a entry was not polluted by dir_b lookup.
        let res_a_again =
            resolve_real_binary_with_path("isotool", Some(dir_a.as_os_str())).unwrap();
        assert!(res_a_again
            .to_string_lossy()
            .eq_ignore_ascii_case(&tool_a_exe.to_string_lossy()));

        // Confirm PATHEXT isolation on the same PATH directory.
        let res_cmd =
            resolve_real_binary_with_path_and_ext("isotool", Some(dir_a.as_os_str()), ".CMD;.EXE")
                .unwrap();
        assert!(res_cmd
            .to_string_lossy()
            .eq_ignore_ascii_case(&tool_a_cmd.to_string_lossy()));

        let res_exe =
            resolve_real_binary_with_path_and_ext("isotool", Some(dir_a.as_os_str()), ".EXE;.CMD")
                .unwrap();
        assert!(res_exe
            .to_string_lossy()
            .eq_ignore_ascii_case(&tool_a_exe.to_string_lossy()));

        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn skips_shim_marker_self_dir_and_self_copy_on_miss_and_refresh() {
        let base = std::env::temp_dir().join(format!("axish-cache-filter-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        let marker_dir = base.join("marker");
        let self_copy_dir = base.join("self_copy");
        let real_dir1 = base.join("real1");
        let real_dir2 = base.join("real2");
        for d in [&marker_dir, &self_copy_dir, &real_dir1, &real_dir2] {
            std::fs::create_dir_all(d).unwrap();
        }

        // .axish-shim-dir marker directory
        std::fs::write(marker_dir.join(".axish-shim-dir"), b"").unwrap();
        std::fs::write(marker_dir.join("filtertool.exe"), b"shim-marker-binary").unwrap();

        // Copy of our own executable
        let self_exe = env::current_exe().unwrap();
        std::fs::copy(&self_exe, self_copy_dir.join("filtertool.exe")).unwrap();

        // Two real binaries so we can trigger a cache refresh
        let real1 = real_dir1.join("filtertool.exe");
        let real2 = real_dir2.join("filtertool.exe");
        std::fs::write(&real1, b"real-binary-1").unwrap();
        std::fs::write(&real2, b"real-binary-2").unwrap();

        let self_dir = self_exe.parent().unwrap().to_path_buf();
        let joined = env::join_paths([
            &marker_dir,
            &self_dir,
            &self_copy_dir,
            &real_dir1,
            &real_dir2,
        ])
        .unwrap();

        // Cache miss skips marker_dir, self_dir, and self_copy_dir.
        let r1 = resolve_real_binary_with_path("filtertool", Some(&joined)).unwrap();
        assert!(r1
            .to_string_lossy()
            .eq_ignore_ascii_case(&real1.to_string_lossy()));

        // Delete real1 to force cache eviction and refresh; filters must still hold.
        std::fs::remove_file(&real1).unwrap();
        let r2 = resolve_real_binary_with_path("filtertool", Some(&joined)).unwrap();
        assert!(r2
            .to_string_lossy()
            .eq_ignore_ascii_case(&real2.to_string_lossy()));

        // Explicitly test skipping self_dir when resolving our own executable's filename.
        // Use fresh directories so this sub-test does not rely on newly created files appearing
        // inside already-indexed directories before DIR_INDEX_CACHE_TTL expires.
        let self_real1 = base.join("self_real1");
        let self_real2 = base.join("self_real2");
        std::fs::create_dir_all(&self_real1).unwrap();
        std::fs::create_dir_all(&self_real2).unwrap();
        let self_file_name = self_exe.file_name().unwrap().to_string_lossy().to_string();
        let real_self_name1 = self_real1.join(&self_file_name);
        let real_self_name2 = self_real2.join(&self_file_name);
        std::fs::write(&real_self_name1, b"not-self-1").unwrap();
        std::fs::write(&real_self_name2, b"not-self-2").unwrap();

        let self_path = env::join_paths([&self_dir, &self_real1, &self_real2]).unwrap();
        let s1 = resolve_real_binary_with_path(&self_file_name, Some(&self_path)).unwrap();
        assert!(s1
            .to_string_lossy()
            .eq_ignore_ascii_case(&real_self_name1.to_string_lossy()));

        std::fs::remove_file(&real_self_name1).unwrap();
        let s2 = resolve_real_binary_with_path(&self_file_name, Some(&self_path)).unwrap();
        assert!(s2
            .to_string_lossy()
            .eq_ignore_ascii_case(&real_self_name2.to_string_lossy()));

        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn multi_component_path_bypasses_cache_and_detects_deletion() {
        let base = std::env::temp_dir().join(format!("axish-cache-direct-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        std::fs::create_dir_all(&base).unwrap();

        let bin = base.join("directtool.exe");
        std::fs::write(&bin, b"direct-binary").unwrap();
        let bin_str = bin.to_string_lossy().to_string();

        assert_eq!(
            resolve_real_binary_with_path(&bin_str, None),
            Some(bin.clone())
        );
        std::fs::remove_file(&bin).unwrap();
        assert_eq!(resolve_real_binary_with_path(&bin_str, None), None);

        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn cache_respects_ttl_and_max_capacity_bounds() {
        let mut cache = ResolveCache::new(2, Duration::from_secs(30), Duration::from_secs(1));
        let t0 = Instant::now();
        let k1 = ResolveCacheKey {
            name_lower: "a".to_string(),
            path_var: OsString::from("P1"),
            pathext_var: DEFAULT_PATHEXT.to_string(),
        };
        let k2 = ResolveCacheKey {
            name_lower: "b".to_string(),
            path_var: OsString::from("P1"),
            pathext_var: DEFAULT_PATHEXT.to_string(),
        };
        let k3 = ResolveCacheKey {
            name_lower: "c".to_string(),
            path_var: OsString::from("P1"),
            pathext_var: DEFAULT_PATHEXT.to_string(),
        };

        cache.insert(k1.clone(), Some(PathBuf::from("a.exe")), t0);
        cache.insert(k2.clone(), None, t0 + Duration::from_millis(10));

        // Negative entry expires after 1s while positive entry remains valid.
        assert_eq!(
            cache.get(&k1, t0 + Duration::from_secs(2)),
            Some(Some(PathBuf::from("a.exe")))
        );
        assert_eq!(cache.get(&k2, t0 + Duration::from_secs(2)), None);

        // Positive entry expires after 30s.
        assert_eq!(cache.get(&k1, t0 + Duration::from_secs(31)), None);

        // Capacity bound evicts oldest live entry when full.
        cache.insert(k1.clone(), Some(PathBuf::from("a.exe")), t0);
        cache.insert(
            k2.clone(),
            Some(PathBuf::from("b.exe")),
            t0 + Duration::from_millis(10),
        );
        cache.insert(
            k3.clone(),
            Some(PathBuf::from("c.exe")),
            t0 + Duration::from_millis(20),
        );
        assert_eq!(cache.entries.len(), 2);
        assert_eq!(cache.get(&k1, t0 + Duration::from_millis(20)), None);
        assert_eq!(
            cache.get(&k2, t0 + Duration::from_millis(20)),
            Some(Some(PathBuf::from("b.exe")))
        );
        assert_eq!(
            cache.get(&k3, t0 + Duration::from_millis(20)),
            Some(Some(PathBuf::from("c.exe")))
        );
    }

    #[test]
    fn cached_resolution_is_significantly_faster_than_uncached_scan() {
        let base = std::env::temp_dir().join(format!("axish-cache-bench-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        let mut dirs = Vec::new();
        for i in 0..40 {
            let d = base.join(format!("dir_{i:02}"));
            std::fs::create_dir_all(&d).unwrap();
            dirs.push(d);
        }
        let target = dirs.last().unwrap().join("benchtool.exe");
        std::fs::write(&target, b"bench-binary").unwrap();
        let joined = env::join_paths(&dirs).unwrap();

        let self_info = self_binary_info();
        let iterations = 200;

        let t_uncached = Instant::now();
        for _ in 0..iterations {
            let p = resolve_real_binary_uncached("benchtool", &joined, DEFAULT_PATHEXT, self_info)
                .unwrap();
            assert!(p
                .to_string_lossy()
                .eq_ignore_ascii_case(&target.to_string_lossy()));
        }
        let uncached_elapsed = t_uncached.elapsed();

        // Prime cache
        let primed = resolve_real_binary_with_path("benchtool", Some(&joined)).unwrap();
        assert!(primed
            .to_string_lossy()
            .eq_ignore_ascii_case(&target.to_string_lossy()));

        let t_cached = Instant::now();
        for _ in 0..iterations {
            let p = resolve_real_binary_with_path("benchtool", Some(&joined)).unwrap();
            assert!(p
                .to_string_lossy()
                .eq_ignore_ascii_case(&target.to_string_lossy()));
        }
        let cached_elapsed = t_cached.elapsed();

        let _ = std::fs::remove_dir_all(&base);
        assert!(
            cached_elapsed * 2 < uncached_elapsed,
            "expected cached ({cached_elapsed:?}) to be >2x faster than uncached ({uncached_elapsed:?})"
        );
    }

    fn dir_index_build_count(dir: &Path) -> usize {
        let guard = dir_index_cache().read().unwrap_or_else(|e| e.into_inner());
        guard.build_counts.get(dir).copied().unwrap_or(0)
    }

    #[test]
    fn dir_index_cache_respects_ttl_and_max_capacity_bounds() {
        let mut cache = DirIndexCache::new(2, Duration::from_secs(10));
        let t0 = Instant::now();
        let d1 = PathBuf::from(r"C:\dir1");
        let d2 = PathBuf::from(r"C:\dir2");
        let d3 = PathBuf::from(r"C:\dir3");

        cache.insert(d1.clone(), DirIndexState::Missing, t0);
        cache.insert(
            d2.clone(),
            DirIndexState::Skipped,
            t0 + Duration::from_millis(10),
        );

        assert!(matches!(
            cache.get(&d1, t0 + Duration::from_secs(9)),
            Some(DirIndexState::Missing)
        ));
        assert!(cache.get(&d1, t0 + Duration::from_secs(10)).is_none());

        // Capacity bound evicts oldest live entry when full.
        cache.insert(d1.clone(), DirIndexState::Missing, t0);
        cache.insert(
            d2.clone(),
            DirIndexState::Skipped,
            t0 + Duration::from_millis(10),
        );
        cache.insert(
            d3.clone(),
            DirIndexState::Files(Arc::new(HashSet::from(["tool.exe".to_string()]))),
            t0 + Duration::from_millis(20),
        );
        assert_eq!(cache.entries.len(), 2);
        assert!(cache.get(&d1, t0 + Duration::from_millis(20)).is_none());
        assert!(matches!(
            cache.get(&d2, t0 + Duration::from_millis(20)),
            Some(DirIndexState::Skipped)
        ));
        assert!(matches!(
            cache.get(&d3, t0 + Duration::from_millis(20)),
            Some(DirIndexState::Files(_))
        ));
    }

    #[test]
    fn reuses_dir_indexes_across_modified_path_prefixes_and_skips_missing_and_shims() {
        let base =
            std::env::temp_dir().join(format!("axish-dir-index-reuse-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        let prefix_a = base.join("prefix_a");
        let prefix_b = base.join("prefix_b");
        let missing_dir = base.join("does_not_exist");
        let shim_marker_dir = base.join("shim_marker");
        let shim_suffix_dir = base.join("axish").join("shims");
        let shared_dir1 = base.join("shared1");
        let shared_dir2 = base.join("shared2");
        for d in [
            &prefix_a,
            &prefix_b,
            &shim_marker_dir,
            &shim_suffix_dir,
            &shared_dir1,
            &shared_dir2,
        ] {
            std::fs::create_dir_all(d).unwrap();
        }

        std::fs::write(shim_marker_dir.join(".axish-shim-dir"), b"").unwrap();
        std::fs::write(shim_marker_dir.join("reusetool.exe"), b"marker-shim").unwrap();
        std::fs::write(shim_suffix_dir.join("reusetool.exe"), b"suffix-shim").unwrap();

        let real_bin = shared_dir2.join("reusetool.exe");
        std::fs::write(&real_bin, b"real-reuse-binary").unwrap();

        let path_a = env::join_paths([
            &prefix_a,
            &missing_dir,
            &shim_marker_dir,
            &shim_suffix_dir,
            &shared_dir1,
            &shared_dir2,
        ])
        .unwrap();
        let path_b = env::join_paths([
            &prefix_b,
            &missing_dir,
            &shim_marker_dir,
            &shim_suffix_dir,
            &shared_dir1,
            &shared_dir2,
        ])
        .unwrap();

        // First lookup with prefix_a builds indexes for all directories.
        let r1 = resolve_real_binary_with_path("reusetool", Some(&path_a)).unwrap();
        assert!(r1
            .to_string_lossy()
            .eq_ignore_ascii_case(&real_bin.to_string_lossy()));

        // Negative lookup with prefix_a reuses all directory indexes.
        assert!(resolve_real_binary_with_path("Get-MissingCmdlet", Some(&path_a)).is_none());

        // Modified PATH prefix (prefix_b) misses ResolveCache but must reuse unchanged directory indexes.
        let r2 = resolve_real_binary_with_path("reusetool", Some(&path_b)).unwrap();
        assert!(r2
            .to_string_lossy()
            .eq_ignore_ascii_case(&real_bin.to_string_lossy()));
        assert!(resolve_real_binary_with_path("python3_missing_test", Some(&path_b)).is_none());

        for dir in [
            &missing_dir,
            &shim_marker_dir,
            &shim_suffix_dir,
            &shared_dir1,
            &shared_dir2,
        ] {
            assert_eq!(
                dir_index_build_count(dir),
                1,
                "expected unchanged directory {dir:?} to be indexed exactly once across modified PATH prefixes"
            );
        }

        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn dir_index_cache_handles_symlinks_and_evicts_deleted_files() {
        let base =
            std::env::temp_dir().join(format!("axish-dir-index-symlink-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        let dir1 = base.join("dir1");
        let dir2 = base.join("dir2");
        let target_dir = base.join("targets");
        for d in [&dir1, &dir2, &target_dir] {
            std::fs::create_dir_all(d).unwrap();
        }

        let target = target_dir.join("real_target.exe");
        let fallback = dir2.join("symtool.exe");
        std::fs::write(&target, b"symlink-target").unwrap();
        std::fs::write(&fallback, b"fallback-target").unwrap();

        let link = dir1.join("symtool.exe");
        let symlink_created = std::os::windows::fs::symlink_file(&target, &link).is_ok();
        let primary = if symlink_created {
            link.clone()
        } else {
            let file = dir1.join("symtool.exe");
            std::fs::write(&file, b"primary-file").unwrap();
            file
        };

        let joined = env::join_paths([&dir1, &dir2]).unwrap();
        let r1 = resolve_real_binary_with_path("symtool", Some(&joined)).unwrap();
        assert!(r1
            .to_string_lossy()
            .eq_ignore_ascii_case(&primary.to_string_lossy()));

        // Deleting primary must evict dir1's directory index and resolve fallback in dir2.
        std::fs::remove_file(&primary).unwrap();
        let r2 = resolve_real_binary_with_path("symtool", Some(&joined)).unwrap();
        assert!(r2
            .to_string_lossy()
            .eq_ignore_ascii_case(&fallback.to_string_lossy()));
        assert_eq!(dir_index_build_count(&dir2), 1);

        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn negative_cache_ttl_covers_repeated_cmdlet_interval() {
        assert!(
            NEGATIVE_CACHE_TTL >= Duration::from_secs(10),
            "NEGATIVE_CACHE_TTL should be at least 10s, got {NEGATIVE_CACHE_TTL:?}"
        );
        assert_eq!(POSITIVE_CACHE_TTL, Duration::from_secs(30));
    }

    #[test]
    fn benchmark_dir_index_cache_40_dirs_negative_and_modified_path() {
        let base =
            std::env::temp_dir().join(format!("axish-dir-index-bench-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);

        let mut shared_dirs = Vec::with_capacity(40);
        for i in 0..30 {
            let d = base.join(format!("existing_{i:02}"));
            std::fs::create_dir_all(&d).unwrap();
            std::fs::write(d.join(format!("bin_{i:02}.exe")), b"bin").unwrap();
            shared_dirs.push(d);
        }
        for i in 0..10 {
            shared_dirs.push(base.join(format!("missing_{i:02}")));
        }

        let pathext = ".COM;.EXE;.BAT;.CMD;.VBS;.VBE;.JS;.JSE;.WSF;.WSH";
        let self_info = self_binary_info();
        let base_path = env::join_paths(&shared_dirs).unwrap();

        // Cold first pass indexes all 40 directories once.
        let t_cold = Instant::now();
        assert!(resolve_real_binary_uncached(
            "Get-NonexistentCmdlet",
            &base_path,
            pathext,
            self_info
        )
        .is_none());
        let cold_us = t_cold.elapsed().as_micros();

        // Repeated negative lookups with modified PATH prefixes (50 iterations).
        let iterations = 50usize;
        let mut warm_samples_us = Vec::with_capacity(iterations);
        for i in 0..iterations {
            let prefix = base.join(format!("venv_{i:02}"));
            std::fs::create_dir_all(&prefix).unwrap();
            let mut dirs = Vec::with_capacity(41);
            dirs.push(prefix);
            dirs.extend(shared_dirs.iter().cloned());
            let modified_path = env::join_paths(&dirs).unwrap();

            let t = Instant::now();
            assert!(resolve_real_binary_with_path_and_ext(
                "Get-NonexistentCmdlet",
                Some(&modified_path),
                pathext,
            )
            .is_none());
            warm_samples_us.push(t.elapsed().as_micros());
        }
        warm_samples_us.sort_unstable();
        let median_modified_us = warm_samples_us[warm_samples_us.len() / 2];

        // Repeated negative lookups with unchanged PATH (hits ResolveCache directly).
        let mut neg_cache_samples_us = Vec::with_capacity(iterations);
        for _ in 0..iterations {
            let t = Instant::now();
            assert!(resolve_real_binary_with_path_and_ext(
                "Get-NonexistentCmdlet",
                Some(&base_path),
                pathext,
            )
            .is_none());
            neg_cache_samples_us.push(t.elapsed().as_micros());
        }
        neg_cache_samples_us.sort_unstable();
        let median_neg_cache_us = neg_cache_samples_us[neg_cache_samples_us.len() / 2];

        eprintln!(
            "dir_index_bench (40 dirs [10 missing], 10 PATHEXT): cold={cold_us}us, \
             modified_path_median={median_modified_us}us, neg_cache_median={median_neg_cache_us}us"
        );

        for d in &shared_dirs {
            assert_eq!(
                dir_index_build_count(d),
                1,
                "shared dir {d:?} should only be indexed once"
            );
        }

        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn build_verbatim_cmd_command_line_preserves_batch_operators_and_quotes() {
        let cmd_exe = Path::new(r"C:\Windows\System32\cmd.exe");
        let chain = r#"call "C:\Program Files\vcvars64.bat" && set VAR=1 && echo %VAR%"#;
        let built = build_verbatim_cmd_command_line(cmd_exe, chain).unwrap();
        assert_eq!(
            built,
            format!(r#"C:\Windows\System32\cmd.exe /D /S /C "{chain}""#)
        );

        let spaced_exe = Path::new(r"C:\My Tools\cmd.exe");
        let built_spaced = build_verbatim_cmd_command_line(spaced_exe, "echo \"hi\"").unwrap();
        assert_eq!(
            built_spaced,
            r#""C:\My Tools\cmd.exe" /D /S /C "echo "hi"""#
        );

        let err = build_verbatim_cmd_command_line(cmd_exe, "echo a\0b").unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::InvalidInput);
    }

    #[test]
    fn spawn_with_stdio_in_job_chains_two_processes_over_os_pipe() {
        use std::io::Read;
        use std::sync::Arc;

        let job = Arc::new(JobGuard::new().unwrap());
        let (mid_r, mid_w) = crate::os_pipe::pipe().unwrap();
        let (out_r, out_w) = crate::os_pipe::pipe().unwrap();

        let p1 = spawn_with_stdio_in_job(
            "cmd.exe",
            &["/D".into(), "/C".into(), "echo hello-pipe".into()],
            None,
            None,
            ChildStdio::Null,
            ChildStdio::Handle(mid_w.into_file()),
            ChildStdio::Null,
            Some(job.clone()),
        )
        .unwrap();

        let p2 = spawn_with_stdio_in_job(
            "findstr.exe",
            &["hello".into()],
            None,
            None,
            ChildStdio::Handle(mid_r.into_file()),
            ChildStdio::Handle(out_w.into_file()),
            ChildStdio::Null,
            Some(job.clone()),
        )
        .unwrap();

        let mut reader = out_r.into_file();
        let mut out = Vec::new();
        reader.read_to_end(&mut out).unwrap();

        assert!(matches!(
            wait_or_kill(&p1.process, &p1.job, Duration::from_secs(10), None),
            WaitOutcome::Exited(0)
        ));
        assert!(matches!(
            wait_or_kill(&p2.process, &p2.job, Duration::from_secs(10), None),
            WaitOutcome::Exited(0)
        ));
        assert_eq!(String::from_utf8_lossy(&out).trim(), "hello-pipe");
    }

    #[test]
    fn spawn_conpty_in_job_runs_child_with_tty_and_closes_without_deadlock() {
        let mut spawned = spawn_conpty_in_job(
            "python",
            &[
                "-c".into(),
                "import os, sys; sz = os.get_terminal_size(); print(f'TTY={sys.stdout.isatty()} SIZE={sz.columns}x{sz.lines}')".into(),
            ],
            None,
            None,
            100,
            40,
        )
        .expect("spawn ConPTY child");

        let mut out_file = spawned.stdout;
        let reader = thread::spawn(move || {
            let mut buf = Vec::new();
            let _ = out_file.read_to_end(&mut buf);
            buf
        });

        assert!(
            spawned.process.wait_ms(10_000),
            "ConPTY python child timed out"
        );
        assert_eq!(spawned.process.exit_code(), 0);
        drop(spawned.stdin.take());
        let _ = spawned.job.terminate_tree(1);
        if let Some(pty) = spawned.pty.take() {
            pty.close();
        }
        let raw = reader.join().unwrap();
        let text = String::from_utf8_lossy(&raw);
        assert!(text.contains("TTY=True"), "expected TTY=True in: {text:?}");
        assert!(
            text.contains("SIZE=100x40"),
            "expected SIZE=100x40 in: {text:?}"
        );
    }

    #[test]
    fn wait_or_yield_keeps_process_alive_on_timeout_and_kills_on_cancel() {
        let spawned = spawn_piped_in_job(
            "ping",
            &["-n".into(), "10".into(), "127.0.0.1".into()],
            None,
            None,
            false,
            true,
        )
        .expect("ping spawned");
        let outcome = wait_or_yield(
            &spawned.process,
            &spawned.job,
            Duration::from_millis(150),
            None,
            false,
        );
        assert_eq!(outcome, WaitOutcome::Yielded);
        // Process must still be alive after a non-destructive yield.
        assert!(!spawned.process.wait_ms(0));

        // Explicit cancel must still kill the process tree immediately even with kill_on_timeout=false.
        let cancel = AtomicBool::new(true);
        let cancelled = wait_or_yield(
            &spawned.process,
            &spawned.job,
            Duration::from_secs(10),
            Some(&cancel),
            false,
        );
        assert_eq!(cancelled, WaitOutcome::Cancelled);
        assert!(spawned.process.wait_ms(1000));
    }

    #[test]
    fn spawn_piped_in_job_respects_stdin_and_stderr_pipe_toggles() {
        let mut unpiped = spawn_piped_in_job(
            "cmd.exe",
            &[
                "/D".into(),
                "/C".into(),
                "echo out-only& echo err-dropped 1>&2".into(),
            ],
            None,
            None,
            false,
            false,
        )
        .expect("spawn unpiped child");
        assert!(unpiped.stdin.is_none());
        assert!(unpiped.stderr.is_none());
        assert!(unpiped.pty.is_none());

        let mut out = Vec::new();
        unpiped.stdout.read_to_end(&mut out).unwrap();
        assert_eq!(
            wait_or_kill(
                &unpiped.process,
                &unpiped.job,
                Duration::from_secs(10),
                None
            ),
            WaitOutcome::Exited(0)
        );
        assert_eq!(String::from_utf8_lossy(&out).trim(), "out-only");

        let mut piped = spawn_piped_in_job(
            "cmd.exe",
            &[
                "/D".into(),
                "/C".into(),
                "findstr hello & echo piped-err 1>&2".into(),
            ],
            None,
            None,
            true,
            true,
        )
        .expect("spawn piped child");
        assert!(piped.pty.is_none());

        let mut stdin = piped.stdin.take().expect("piped stdin");
        stdin.write_all(b"hello-piped\r\n").unwrap();
        drop(stdin);

        let mut stderr = piped.stderr.take().expect("piped stderr");
        let err_reader = thread::spawn(move || {
            let mut buf = Vec::new();
            stderr.read_to_end(&mut buf).unwrap();
            buf
        });

        let mut out = Vec::new();
        piped.stdout.read_to_end(&mut out).unwrap();
        let err = err_reader.join().unwrap();

        assert_eq!(
            wait_or_kill(&piped.process, &piped.job, Duration::from_secs(10), None),
            WaitOutcome::Exited(0)
        );
        assert_eq!(String::from_utf8_lossy(&out).trim(), "hello-piped");
        assert_eq!(String::from_utf8_lossy(&err).trim(), "piped-err");
    }

    #[test]
    fn spawn_verbatim_in_job_respects_stdin_and_stderr_pipe_toggles() {
        let cmd_exe = resolve_real_binary("cmd").expect("cmd.exe found");

        let unpiped_cmdline =
            build_verbatim_cmd_command_line(&cmd_exe, "echo verbatim-out& echo verbatim-err 1>&2")
                .unwrap();
        let mut unpiped =
            spawn_verbatim_in_job(&cmd_exe, &unpiped_cmdline, None, None, false, false)
                .expect("spawn unpiped verbatim child");
        assert!(unpiped.stdin.is_none());
        assert!(unpiped.stderr.is_none());
        assert!(unpiped.pty.is_none());

        let mut out = Vec::new();
        unpiped.stdout.read_to_end(&mut out).unwrap();
        assert_eq!(
            wait_or_kill(
                &unpiped.process,
                &unpiped.job,
                Duration::from_secs(10),
                None
            ),
            WaitOutcome::Exited(0)
        );
        assert_eq!(String::from_utf8_lossy(&out).trim(), "verbatim-out");

        let piped_cmdline =
            build_verbatim_cmd_command_line(&cmd_exe, "findstr hello & echo verbatim-err 1>&2")
                .unwrap();
        let mut piped = spawn_verbatim_in_job(&cmd_exe, &piped_cmdline, None, None, true, true)
            .expect("spawn piped verbatim child");
        assert!(piped.pty.is_none());

        let mut stdin = piped.stdin.take().expect("piped stdin");
        stdin.write_all(b"hello-verbatim\r\n").unwrap();
        drop(stdin);

        let mut stderr = piped.stderr.take().expect("piped stderr");
        let err_reader = thread::spawn(move || {
            let mut buf = Vec::new();
            stderr.read_to_end(&mut buf).unwrap();
            buf
        });

        let mut out = Vec::new();
        piped.stdout.read_to_end(&mut out).unwrap();
        let err = err_reader.join().unwrap();

        assert_eq!(
            wait_or_kill(&piped.process, &piped.job, Duration::from_secs(10), None),
            WaitOutcome::Exited(0)
        );
        assert_eq!(String::from_utf8_lossy(&out).trim(), "hello-verbatim");
        assert_eq!(String::from_utf8_lossy(&err).trim(), "verbatim-err");
    }

    #[test]
    fn output_capture_flushes_buffered_bytes_and_streams_new_bytes_in_order() {
        let dir = std::env::temp_dir().join(format!("axish-capture-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let log_path = dir.join("j1.log");

        let capture = OutputCapture::new();
        capture.push(false, b"Sline1\n");
        capture.push(true, b"err1\n");
        capture.push(false, b"line2\n");
        assert!(capture.strip_leading_stdout_byte(b'S'));

        let log = Arc::new(Mutex::new(File::create(&log_path).unwrap()));
        let written = capture.switch_to_log(log, 0, 1024).unwrap();
        assert_eq!(written, b"line1\nerr1\nline2\n".len() as u64);

        capture.push(false, b"line3\n");
        capture.push(true, b"err2\n");

        let content = std::fs::read_to_string(&log_path).unwrap();
        assert_eq!(content, "line1\nerr1\nline2\nline3\nerr2\n");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn output_capture_spills_chronologically_and_strips_leading_byte_on_switch_to_log() {
        let dir = std::env::temp_dir().join(format!("axish-capture-spill-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let log_path = dir.join("j_spill.log");

        // Low RAM threshold (32 bytes) to force spilling across interleaved stdout/stderr chunks.
        let capture = OutputCapture::with_limits(32, 64 * 1024);
        capture.push(true, b"err0\n");
        capture.push(false, b"S");
        capture.push(false, b"stdout-chunk-1-0123456789abcdef\n");
        capture.push(true, b"stderr-chunk-2-0123456789abcdef\n");
        capture.push(false, b"stdout-chunk-3\n");

        // Strip PythonPool 'S' start marker after capture has already spilled to disk.
        assert!(capture.strip_leading_stdout_byte(b'S'));
        assert!(!capture.strip_leading_stdout_byte(b'S'));

        let log = Arc::new(Mutex::new(File::create(&log_path).unwrap()));
        let written = capture.switch_to_log(log, 0, 64 * 1024).unwrap();

        capture.push(false, b"live-after-yield\n");
        capture.push(true, b"live-err\n");

        let expected = "err0\nstdout-chunk-1-0123456789abcdef\nstderr-chunk-2-0123456789abcdef\nstdout-chunk-3\nlive-after-yield\nlive-err\n";
        assert_eq!(
            written,
            "err0\nstdout-chunk-1-0123456789abcdef\nstderr-chunk-2-0123456789abcdef\nstdout-chunk-3\n"
                .len() as u64
        );
        assert_eq!(std::fs::read_to_string(&log_path).unwrap(), expected);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn output_capture_take_spill_buffers_separates_spilled_streams_and_strips_marker() {
        let capture = OutputCapture::with_limits(16, 64 * 1024);
        capture.push(false, b"Shello-stdout-");
        capture.push(true, b"err-part-1-");
        capture.push(false, b"world-stdout-0123456789");
        capture.push(true, b"err-part-2");

        assert!(capture.strip_leading_stdout_byte(b'S'));
        let (mut stdout, mut stderr) = capture.take_spill_buffers();
        assert_eq!(
            stdout.to_string_lossy(),
            "hello-stdout-world-stdout-0123456789"
        );
        assert_eq!(stderr.to_string_lossy(), "err-part-1-err-part-2");
    }

    #[test]
    fn output_capture_disk_failure_recovery_preserves_flushed_and_unflushed_records() {
        let capture = OutputCapture::with_limits(16, u64::MAX);
        capture.push(false, b"Sflushed-stdout-0123456789");
        capture.push(true, b"flushed-stderr");

        let path = {
            let mut guard = capture.state.lock().unwrap();
            let CaptureState::Buffering(buf) = &mut *guard else {
                panic!("expected buffering state");
            };
            let CaptureBacking::Spilled(tmp) = &mut buf.backing else {
                panic!("expected spilled capture");
            };
            tmp.flush().unwrap();
            let path = tmp.path().to_path_buf();
            tmp.set_writer_for_test(io::BufWriter::with_capacity(64, File::open(&path).unwrap()));
            path
        };

        // These two records (5+11=16 and 5+11=16 => 32 bytes) sit unflushed inside the 64-byte BufWriter.
        capture.push(false, b"unflushed-1");
        capture.push(true, b"unflushed-2");

        // Next record writes its 5-byte header into the buffer (37 bytes), then the 40-byte payload
        // overflows the 64-byte buffer and triggers a flush to the read-only File, failing mid-record.
        let overflow_payload = vec![b'x'; 40];
        capture.push(false, &overflow_payload);
        capture.push(true, b"-after-recovery");

        assert!(capture.strip_leading_stdout_byte(b'S'));
        let (mut stdout, mut stderr) = capture.take_spill_buffers();

        let mut expected_stdout = b"flushed-stdout-0123456789unflushed-1".to_vec();
        expected_stdout.extend_from_slice(&overflow_payload);
        assert_eq!(stdout.to_vec(), expected_stdout);
        assert_eq!(
            stderr.to_string_lossy(),
            "flushed-stderrunflushed-2-after-recovery"
        );
        assert!(!path.exists());
    }

    #[test]
    fn output_capture_50mib_8kib_chunks_roundtrip() {
        let start = Instant::now();
        let capture = OutputCapture::new();
        let out_chunk = [b'O'; 8192];
        let err_chunk = [b'E'; 8192];
        let pairs = (50 * 1024 * 1024) / (2 * 8192);
        for _ in 0..pairs {
            capture.push(false, &out_chunk);
            capture.push(true, &err_chunk);
        }
        let push_elapsed = start.elapsed();

        let (mut stdout, mut stderr) = capture.take_spill_buffers();
        let expected_each = (pairs * 8192) as u64;
        assert_eq!(stdout.len(), expected_each);
        assert_eq!(stderr.len(), expected_each);
        assert_eq!(stdout.dropped_bytes(), 0);
        assert_eq!(stderr.dropped_bytes(), 0);
        assert!(stdout.is_spilled());
        assert!(stderr.is_spilled());

        let mut out_reader = stdout.reader().unwrap();
        let mut buf = [0u8; 8192];
        let mut total_out = 0u64;
        loop {
            let n = out_reader.read(&mut buf).unwrap();
            if n == 0 {
                break;
            }
            assert!(buf[..n].iter().all(|&b| b == b'O'));
            total_out += n as u64;
        }
        assert_eq!(total_out, expected_each);

        let mut err_reader = stderr.reader().unwrap();
        let mut total_err = 0u64;
        loop {
            let n = err_reader.read(&mut buf).unwrap();
            if n == 0 {
                break;
            }
            assert!(buf[..n].iter().all(|&b| b == b'E'));
            total_err += n as u64;
        }
        assert_eq!(total_err, expected_each);
        let _ = push_elapsed;
    }

    #[test]
    fn run_command_or_yield_conpty_completes_yields_and_kills_without_deadlock() {
        let outcome = run_command_or_yield(
            "cmd",
            &["/D".into(), "/C".into(), "echo conpty-fast".into()],
            None,
            None,
            None,
            Duration::from_secs(10),
            None,
            true,
            false,
            Some((100, 30)),
        )
        .expect("conpty fast command ran");
        match outcome {
            ProcessOutcome::Finished(mut res) => {
                assert_eq!(res.exit_code, 0);
                assert!(!res.timed_out);
                assert!(
                    res.stdout.to_string_lossy().contains("conpty-fast"),
                    "{}",
                    res.stdout.to_string_lossy()
                );
            }
            ProcessOutcome::Yielded(_) => panic!("kill_on_timeout=true must not yield"),
        }

        let t0 = Instant::now();
        let outcome = run_command_or_yield(
            "ping",
            &["-n".into(), "30".into(), "127.0.0.1".into()],
            None,
            None,
            None,
            Duration::from_millis(300),
            None,
            true,
            false,
            Some((100, 30)),
        )
        .expect("conpty timeout ran");
        match outcome {
            ProcessOutcome::Finished(res) => {
                assert!(res.timed_out);
                assert_eq!(res.exit_code, 124);
                assert!(t0.elapsed() < Duration::from_secs(4), "{:?}", t0.elapsed());
            }
            ProcessOutcome::Yielded(_) => panic!("kill_on_timeout=true must not yield"),
        }

        let outcome = run_command_or_yield(
            "ping",
            &["-n".into(), "30".into(), "127.0.0.1".into()],
            None,
            None,
            None,
            Duration::from_millis(250),
            None,
            false,
            false,
            Some((100, 32)),
        )
        .expect("conpty yield ran");
        match outcome {
            ProcessOutcome::Yielded(mut yielded) => {
                assert!(
                    yielded.pty.is_some(),
                    "yielded ConPTY must carry pty handle"
                );
                assert!(
                    yielded.stdin.is_some(),
                    "yielded ConPTY must carry writable stdin handle"
                );
                let pty = yielded.pty.take().unwrap();
                pty.resize(110, 40).expect("resize yielded ConPTY");
                let _ = yielded.job.terminate_tree(1);
                let _ = yielded.process.wait_ms(2000);
                drop(yielded.stdin);
                drop(yielded.process);
                drop(yielded.job);
                pty.close();
                for h in yielded.io_threads {
                    let _ = h.join();
                }
            }
            ProcessOutcome::Finished(res) => {
                panic!("expected yielded ConPTY process, got finished: {res:?}");
            }
        }
    }

    #[test]
    fn finish_process_with_stdin_file_cancels_stalled_pipe_on_timeout_and_yield() {
        // 1. Synchronous timeout on a stalled upstream pipe must not deadlock the feeder thread.
        let (pipe_r, _pipe_w) = os_pipe::pipe().expect("pipe");
        let spawned = spawn_piped_in_job(
            "cmd",
            &["/D".into(), "/C".into(), "findstr .*".into()],
            None,
            None,
            true,
            true,
        )
        .expect("spawn cmd");
        let started = Instant::now();
        let res = finish_process_with_stdin(
            spawned,
            ProcessStdin::File(pipe_r.into_file()),
            Duration::from_millis(200),
            None,
        );
        assert!(res.timed_out);
        assert_eq!(res.exit_code, 124);
        assert!(
            started.elapsed() < Duration::from_secs(3),
            "stalled pipe feeder deadlocked on timeout: {:?}",
            started.elapsed()
        );

        // 2. Yielded process with a stalled upstream pipe must stop cleanly via stop_stdin_feeder.
        let (pipe_r, _pipe_w) = os_pipe::pipe().expect("pipe");
        let spawned = spawn_piped_in_job(
            "cmd",
            &["/D".into(), "/C".into(), "findstr .*".into()],
            None,
            None,
            true,
            true,
        )
        .expect("spawn cmd for yield");
        let outcome = finish_process_or_yield_with_stdin(
            spawned,
            ProcessStdin::File(pipe_r.into_file()),
            Duration::from_millis(150),
            None,
            false,
            false,
        );
        match outcome {
            ProcessOutcome::Yielded(mut yielded) => {
                let stop_started = Instant::now();
                let _ = yielded.job.terminate_tree(1);
                let _ = yielded.process.wait_ms(2000);
                drop(yielded.process);
                drop(yielded.job);
                if let Some(mut cancel) = yielded.stdin_cancel.take() {
                    cancel.cancel();
                }
                for h in yielded.io_threads {
                    let _ = h.join();
                }
                assert!(
                    stop_started.elapsed() < Duration::from_secs(3),
                    "yielded stalled pipe feeder deadlocked on stop: {:?}",
                    stop_started.elapsed()
                );
            }
            ProcessOutcome::Finished(res) => {
                panic!("expected yielded process on stalled pipe, got finished: {res:?}");
            }
        }
    }
}
