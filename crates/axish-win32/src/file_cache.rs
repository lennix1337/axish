//! File contents kept in memory, each one guarded by a Windows oplock.
//!
//! The kernel breaks a read+handle oplock before a write, a truncation or a writable mapping
//! through any handle changes the file, and before the file or a folder above it is renamed or
//! deleted. An entry lives exactly as long as its oplock, so it is never older than the disk.
//! Directory notifications and file times cannot give that: NTFS reports them late or not at all
//! while a writer holds the file open. An oplock is refused while a writable mapping exists, and
//! such a file is not kept.
//!
//! One change breaks no oplock: a rename with POSIX semantics *over* a file (`mv` of Git Bash, Rust's
//! `fs::rename`). The held file then has another name. Such a rename is a change of names, which the
//! kernel reports at once, so after one an entry is used only when the name of its handle is the one
//! that it had.
//!
//! A rename or a delete waits until the holder closes its handle, so one thread does nothing but
//! serve the breaks and never does I/O that can block.

use std::borrow::Cow;
use std::collections::{HashMap, HashSet, VecDeque};
use std::ffi::OsString;
use std::fs::{File, OpenOptions};
use std::io::{self, Read};
use std::os::windows::fs::{MetadataExt, OpenOptionsExt};
use std::os::windows::io::{AsRawHandle, OwnedHandle};
use std::path::{Path, PathBuf};
use std::ptr;
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::sync::mpsc::{self, Receiver, Sender, SyncSender};
use std::sync::{Arc, Condvar, Mutex, OnceLock, RwLock};
use std::thread;
use std::time::{Duration, Instant};

use windows_sys::Win32::Foundation::{GetLastError, ERROR_IO_PENDING, HANDLE};
use windows_sys::Win32::Storage::FileSystem::{
    FileNameInfo, GetFileInformationByHandle, GetFileInformationByHandleEx,
    BY_HANDLE_FILE_INFORMATION, FILE_ATTRIBUTE_DIRECTORY, FILE_ATTRIBUTE_REPARSE_POINT,
    FILE_FLAG_OPEN_REPARSE_POINT, FILE_FLAG_OVERLAPPED,
};
use windows_sys::Win32::System::Ioctl::{
    FSCTL_REQUEST_OPLOCK, OPLOCK_LEVEL_CACHE_HANDLE, OPLOCK_LEVEL_CACHE_READ,
    REQUEST_OPLOCK_CURRENT_VERSION, REQUEST_OPLOCK_INPUT_BUFFER, REQUEST_OPLOCK_INPUT_FLAG_REQUEST,
    REQUEST_OPLOCK_OUTPUT_BUFFER,
};
use windows_sys::Win32::System::IO::{
    CreateIoCompletionPort, DeviceIoControl, GetQueuedCompletionStatus, PostQueuedCompletionStatus,
    OVERLAPPED,
};

/// Unused contents are dropped, so an idle daemon holds neither memory nor handles.
const IDLE: Duration = Duration::from_secs(600);
/// NTFS breaks the oplocks below a renamed folder one by one, and each step costs more than the one
/// before (2 s for 3 700 files). So many renames or deletes within this time mean a bulk operation:
/// every handle is closed at once, and nothing is read for a while.
const BURST: Duration = Duration::from_millis(200);
const BURST_BREAKS: u32 = 8;
const AFTER_BURST: Duration = Duration::from_secs(1);
/// Completion key of a message; every other key is the id of an oplock.
const MESSAGE: usize = 0;

/// Commands that are being answered. The loader reads nothing for later while one is, since the
/// same disk and processors serve both.
static ANSWERING: AtomicUsize = AtomicUsize::new(0);
/// A long command does not stop the loader for longer than this.
const YIELD_LIMIT: Duration = Duration::from_millis(500);

/// Held while a command is answered.
pub struct Answering(());

impl Answering {
    pub fn start() -> Self {
        ANSWERING.fetch_add(1, Ordering::SeqCst);
        Self(())
    }
}

impl Drop for Answering {
    fn drop(&mut self) {
        ANSWERING.fetch_sub(1, Ordering::SeqCst);
    }
}

/// The bytes of one file.
pub struct Cached {
    pub bytes: Vec<u8>,
    pub has_nul: bool,
    /// The bytes with `\n` line ends, made by the first search that reads text files.
    pub lf: OnceLock<Vec<u8>>,
    pub has_cr: bool,
}

impl Cached {
    fn new(bytes: Vec<u8>) -> Self {
        Self {
            has_nul: bytes.contains(&0),
            has_cr: bytes.contains(&b'\r'),
            lf: OnceLock::new(),
            bytes,
        }
    }

    /// Memory that the entry can come to hold.
    fn cost(&self) -> usize {
        self.bytes.len() * (1 + usize::from(self.has_cr))
    }
}

#[derive(Clone, Copy)]
pub struct Limits {
    pub files: usize,
    pub bytes: usize,
    pub file_bytes: u64,
}

impl Default for Limits {
    fn default() -> Self {
        Self {
            files: 50_000,
            bytes: 128 * 1024 * 1024,
            file_bytes: 32 * 1024 * 1024,
        }
    }
}

struct Entry {
    id: usize,
    /// Number of the top folder of the drive when the file was asked for.
    drive: (u32, u64),
    /// The handle that holds the oplock; kept open while referenced by the guardian or an
    /// in-flight name verification.
    handle: Arc<OwnedHandle>,
    name: FileName,
    /// The state of the names in which the name was last compared.
    named: AtomicU64,
    data: OnceLock<Arc<Cached>>,
}

/// `FILE_NAME_INFO` of a handle: the length in bytes and the path below the drive.
#[derive(PartialEq, Eq)]
struct FileName {
    words: [u32; 256],
}

#[cfg(test)]
thread_local! {
    static FILE_NAME_CALLS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
    static ON_FILE_NAME: std::cell::RefCell<Option<Box<dyn Fn()>>> =
        const { std::cell::RefCell::new(None) };
}

/// `None` for a name that does not fit, and then the file is not kept.
fn file_name(handle: &OwnedHandle) -> Option<FileName> {
    #[cfg(test)]
    {
        FILE_NAME_CALLS.with(|count| count.set(count.get() + 1));
        ON_FILE_NAME.with(|hook| {
            if let Some(f) = hook.borrow().as_ref() {
                f();
            }
        });
    }
    let mut name = FileName { words: [0; 256] };
    // SAFETY: `handle` is open for the duration of this call; the buffer is writable and its size
    // is passed with it.
    let ok = unsafe {
        GetFileInformationByHandleEx(
            handle.as_raw_handle() as HANDLE,
            FileNameInfo,
            name.words.as_mut_ptr().cast(),
            size_of_val(&name.words) as u32,
        )
    };
    (ok != 0).then_some(name)
}

#[derive(Default)]
struct Shared {
    /// Keyed by the text of the path: hashing the components of a `Path` costs more than the
    /// search of a small file.
    entries: RwLock<HashMap<OsString, Arc<Entry>>>,
    bytes: AtomicUsize,
    /// Paths that the loader has yet to read.
    wanted: Mutex<HashSet<PathBuf>>,
    /// Notified whenever the loader removes a path from `wanted`.
    wanted_done: Condvar,
    /// The loader reads nothing before this time.
    paused: Mutex<Option<Instant>>,
    /// Counts the entries that were removed or replaced: while it stands still, every content
    /// that was handed out is still what the disk holds.
    removed: AtomicU64,
    /// Counts the contents that arrived.
    filled: AtomicU64,
}

enum Message {
    /// Take the oplock of this handle. The answer is the id of the entry, if it was granted.
    Guard(PathBuf, (u32, u64), OwnedHandle, SyncSender<Option<usize>>),
    Fill(PathBuf, usize, Arc<Cached>),
    /// The entry can never be used: its file was replaced, or could not be read.
    Discard(PathBuf, usize),
    /// Answered after every break that happened before the message was sent.
    Sync(SyncSender<()>),
    /// Drop every content and close every handle.
    Release,
}

struct Port(HANDLE);

// SAFETY: a completion port is made to be used from several threads.
unsafe impl Send for Port {}
unsafe impl Sync for Port {}

struct Mailbox {
    port: Port,
    sender: Sender<Message>,
}

impl Mailbox {
    fn send(&self, message: Message) -> bool {
        // SAFETY: the port is never closed; the packet carries no pointer.
        self.sender.send(message).is_ok()
            && unsafe { PostQueuedCompletionStatus(self.port.0, 0, MESSAGE, ptr::null()) } != 0
    }
}

/// An oplock that was requested. The kernel writes into it until its completion arrives.
struct Oplock {
    overlapped: OVERLAPPED,
    input: REQUEST_OPLOCK_INPUT_BUFFER,
    output: REQUEST_OPLOCK_OUTPUT_BUFFER,
    handle: Option<Arc<OwnedHandle>>,
    path: PathBuf,
}

struct Guardian {
    port: Port,
    shared: Arc<Shared>,
    messages: Receiver<Message>,
    oplocks: HashMap<usize, Box<Oplock>>,
    next_id: usize,
    used: Instant,
    /// Start of the current burst of renames and deletes, and how many it has.
    moves: (Instant, u32),
}

impl Guardian {
    fn run(mut self) {
        loop {
            self.step(30_000);
            if self.used.elapsed() > IDLE {
                self.drop_all();
            }
        }
    }

    /// Handles one packet. False when none arrived in time.
    fn step(&mut self, timeout_ms: u32) -> bool {
        let (mut transferred, mut key) = (0u32, 0usize);
        let mut overlapped: *mut OVERLAPPED = ptr::null_mut();
        // SAFETY: the port is open and the pointers are writable.
        let ok = unsafe {
            GetQueuedCompletionStatus(
                self.port.0,
                &mut transferred,
                &mut key,
                &mut overlapped,
                timeout_ms,
            )
        };
        if key == MESSAGE {
            if ok == 0 {
                return false;
            }
            match self.messages.try_recv() {
                Ok(Message::Guard(path, drive, handle, answer)) => {
                    let _ = answer.send(self.guard(path, drive, handle));
                }
                Ok(Message::Fill(path, id, data)) => self.fill(&path, id, data),
                Ok(Message::Discard(path, id)) => {
                    self.forget(&path, id);
                    // Closing the handle cancels the request; its completion frees the rest.
                    if let Some(oplock) = self.oplocks.get_mut(&id) {
                        oplock.handle = None;
                    }
                }
                Ok(Message::Sync(answer)) => {
                    // A break that finished before this message is delivered to this thread
                    // before it runs again, so its packet is in the port by now.
                    while self.step(0) {}
                    self.used = Instant::now();
                    let _ = answer.send(());
                }
                Ok(Message::Release) => self.drop_contents(),
                Err(_) => {}
            }
        } else {
            // Broken, or cancelled: the entry goes first, then the handle, which lets the
            // waiting rename or delete go on.
            if let Some(oplock) = self.oplocks.remove(&key) {
                self.forget(&oplock.path, key);
                // Reading stays allowed only for a rename, a delete or an exclusive open.
                let moved = oplock.output.NewOplockLevel & OPLOCK_LEVEL_CACHE_READ != 0;
                drop(oplock);
                if moved {
                    self.count_move();
                }
            }
        }
        true
    }

    fn count_move(&mut self) {
        if self.moves.0.elapsed() > BURST {
            self.moves = (Instant::now(), 0);
        }
        self.moves.1 += 1;
        if self.moves.1 >= BURST_BREAKS {
            if let Ok(mut paused) = self.shared.paused.lock() {
                *paused = Some(Instant::now() + AFTER_BURST);
            }
            self.drop_all();
        }
    }

    fn guard(&mut self, path: PathBuf, drive: (u32, u64), handle: OwnedHandle) -> Option<usize> {
        self.next_id += 1;
        let id = self.next_id;
        let handle = Arc::new(handle);
        let raw = handle.as_raw_handle() as HANDLE;
        // SAFETY: both handles are open.
        if unsafe { CreateIoCompletionPort(raw, self.port.0, id, 0) }.is_null() {
            return None;
        }
        let mut oplock = Box::new(Oplock {
            // SAFETY: zero is a valid value of these plain C structures.
            overlapped: unsafe { std::mem::zeroed() },
            input: REQUEST_OPLOCK_INPUT_BUFFER {
                StructureVersion: REQUEST_OPLOCK_CURRENT_VERSION as u16,
                StructureLength: size_of::<REQUEST_OPLOCK_INPUT_BUFFER>() as u16,
                RequestedOplockLevel: OPLOCK_LEVEL_CACHE_READ | OPLOCK_LEVEL_CACHE_HANDLE,
                Flags: REQUEST_OPLOCK_INPUT_FLAG_REQUEST,
            },
            output: unsafe { std::mem::zeroed() },
            handle: Some(Arc::clone(&handle)),
            path: path.clone(),
        });
        let block = &mut *oplock;
        // SAFETY: the buffers are in a box that lives until the completion of this request.
        let done = unsafe {
            DeviceIoControl(
                raw,
                FSCTL_REQUEST_OPLOCK,
                (&raw const block.input).cast(),
                size_of::<REQUEST_OPLOCK_INPUT_BUFFER>() as u32,
                (&raw mut block.output).cast(),
                size_of::<REQUEST_OPLOCK_OUTPUT_BUFFER>() as u32,
                ptr::null_mut(),
                &mut block.overlapped,
            )
        };
        // Granted is "pending". Any other answer is a refusal, and no completion follows an error.
        if done != 0 || unsafe { GetLastError() } != ERROR_IO_PENDING {
            return None;
        }
        self.oplocks.insert(id, oplock);
        let Some(name) = file_name(&handle) else {
            if let Some(oplock) = self.oplocks.get_mut(&id) {
                oplock.handle = None;
            }
            return None;
        };
        let old = {
            let Ok(mut entries) = self.shared.entries.write() else {
                if let Some(oplock) = self.oplocks.get_mut(&id) {
                    oplock.handle = None;
                }
                return None;
            };
            entries.insert(
                path.into_os_string(),
                Arc::new(Entry {
                    id,
                    drive,
                    handle,
                    name,
                    named: AtomicU64::new(0),
                    data: OnceLock::new(),
                }),
            )
        };
        if let Some(replaced) = old.as_ref().and_then(|old| self.oplocks.get_mut(&old.id)) {
            replaced.handle = None;
        }
        if old.is_some() {
            self.shared.removed.fetch_add(1, Ordering::SeqCst);
        }
        self.release(old);
        Some(id)
    }

    fn fill(&mut self, path: &Path, id: usize, data: Arc<Cached>) {
        let Ok(entries) = self.shared.entries.read() else {
            return;
        };
        // Absent or another id: the oplock broke while the file was read.
        if let Some(entry) = entries.get(path.as_os_str()).filter(|entry| entry.id == id) {
            let cost = data.cost();
            if entry.data.set(data).is_ok() {
                self.shared.bytes.fetch_add(cost, Ordering::Relaxed);
                self.shared.filled.fetch_add(1, Ordering::SeqCst);
            }
        }
    }

    fn release(&self, entry: Option<Arc<Entry>>) {
        if let Some(data) = entry.as_ref().and_then(|entry| entry.data.get()) {
            self.shared.bytes.fetch_sub(data.cost(), Ordering::Relaxed);
        }
    }

    fn forget(&self, path: &Path, id: usize) {
        let Ok(mut entries) = self.shared.entries.write() else {
            return;
        };
        if entries
            .get(path.as_os_str())
            .is_some_and(|entry| entry.id == id)
        {
            let old = entries.remove(path.as_os_str());
            drop(entries);
            self.shared.removed.fetch_add(1, Ordering::SeqCst);
            self.release(old);
        }
    }

    /// Drops the contents of all but the ignore files, which are small and which the kept file
    /// lists stand on.
    fn drop_contents(&mut self) {
        // Dropped after the lock: each one closes a handle and frees a content.
        let mut dropped = Vec::new();
        if let Ok(mut entries) = self.shared.entries.write() {
            // A new map: an emptied one keeps its memory.
            for (path, entry) in std::mem::take(&mut *entries) {
                if is_ignore_file(Path::new(&path)) {
                    entries.insert(path, entry);
                } else {
                    dropped.push(entry);
                }
            }
        }
        self.shared.removed.fetch_add(1, Ordering::SeqCst);
        for entry in dropped {
            if let Some(oplock) = self.oplocks.get_mut(&entry.id) {
                oplock.handle = None;
            }
            self.release(Some(entry));
        }
    }

    /// Closes every handle. The boxes stay until their cancelled requests complete.
    fn drop_all(&mut self) {
        let dropped = if let Ok(mut entries) = self.shared.entries.write() {
            self.shared.bytes.store(0, Ordering::Relaxed);
            std::mem::take(&mut *entries)
        } else {
            HashMap::new()
        };
        self.shared.removed.fetch_add(1, Ordering::SeqCst);
        drop(dropped);
        for oplock in self.oplocks.values_mut() {
            oplock.handle = None;
        }
    }
}

/// The same file reached by `rg x`, `rg x .` and `rg x dir` is kept once: the walks spell its path
/// with `/` or `\` and with or without `.` folders.
fn one_spelling(path: &Path) -> Cow<'_, Path> {
    let Some(text) = path.to_str() else {
        return Cow::Borrowed(path);
    };
    if text.starts_with(r"\\?\") || !(text.contains('/') || text.contains(r"\.")) {
        return Cow::Borrowed(path);
    }
    let parts: Vec<&str> = text
        .split(['\\', '/'])
        .enumerate()
        .filter(|&(at, part)| at == 0 || part != ".")
        .map(|(_, part)| part)
        .collect();
    Cow::Owned(PathBuf::from(parts.join("\\")))
}

fn is_ignore_file(path: &Path) -> bool {
    path.file_name().is_some_and(|name| {
        [".gitignore", ".ignore", ".rgignore", ".fdignore", "exclude"]
            .iter()
            .any(|ignore| name.eq_ignore_ascii_case(ignore))
    })
}

/// Reads the files that searches asked for, away from the searches and from the breaks.
struct Loader {
    shared: Arc<Shared>,
    mailbox: Arc<Mailbox>,
    limits: Limits,
}

impl Loader {
    fn run(self, paths: Receiver<(PathBuf, (u32, u64))>) {
        let mut busy_since = None;
        let mut queue = VecDeque::new();
        loop {
            if queue.is_empty() {
                let Ok(next) = paths.recv() else {
                    return;
                };
                queue.push_back(next);
            }
            // Ignore files go first: a file list waits for their contents before it can be kept.
            for next in paths.try_iter() {
                if is_ignore_file(&next.0) {
                    queue.push_front(next);
                } else {
                    queue.push_back(next);
                }
            }
            let Some((path, drive)) = queue.pop_front() else {
                continue;
            };
            while ANSWERING.load(Ordering::SeqCst) > 0
                && busy_since.get_or_insert_with(Instant::now).elapsed() < YIELD_LIMIT
            {
                thread::sleep(Duration::from_millis(1));
            }
            if ANSWERING.load(Ordering::SeqCst) == 0 {
                busy_since = None;
            }
            if let Err(_refused) = self.load(&path, drive) {
                // Gone, locked or not a plain file: the next search reads the disk again.
            }
            if let Ok(mut wanted) = self.shared.wanted.lock() {
                wanted.remove(&path);
                self.shared.wanted_done.notify_all();
            }
        }
    }

    fn load(&self, path: &Path, drive: (u32, u64)) -> io::Result<()> {
        let full = self.shared.entries.read().is_ok_and(|entries| {
            entries.contains_key(path.as_os_str()) || entries.len() >= self.limits.files
        });
        let paused = self
            .shared
            .paused
            .lock()
            .is_ok_and(|until| until.is_some_and(|until| Instant::now() < until));
        if full || paused || self.shared.bytes.load(Ordering::Relaxed) >= self.limits.bytes {
            return Ok(());
        }
        let guard = OpenOptions::new()
            .read(true)
            .custom_flags(FILE_FLAG_OVERLAPPED | FILE_FLAG_OPEN_REPARSE_POINT)
            .open(path)?;
        let Some(identity) = self.plain_file(&guard)? else {
            return Ok(());
        };
        let (answer, granted) = mpsc::sync_channel(1);
        self.mailbox.send(Message::Guard(
            path.to_path_buf(),
            drive,
            guard.into(),
            answer,
        ));
        let Ok(Some(id)) = granted.recv() else {
            return Ok(());
        };
        let message = match self.read(path, identity) {
            Ok(Some(data)) => Message::Fill(path.to_path_buf(), id, Arc::new(data)),
            _ => Message::Discard(path.to_path_buf(), id),
        };
        self.mailbox.send(message);
        Ok(())
    }

    /// The path is opened again, now that the oplock is held: a file that was renamed over it before
    /// that has another number. From here on a rename breaks the oplock or changes the name.
    fn read(&self, path: &Path, identity: (u32, u32, u32)) -> io::Result<Option<Cached>> {
        let mut file = File::open(path)?;
        if self.plain_file(&file)? != Some(identity) {
            return Ok(None);
        }
        let mut bytes = Vec::with_capacity(file.metadata()?.file_size() as usize);
        file.by_ref()
            .take(self.limits.file_bytes + 1)
            .read_to_end(&mut bytes)?;
        Ok((bytes.len() as u64 <= self.limits.file_bytes).then(|| Cached::new(bytes)))
    }

    /// Volume and file number, unless it is a folder, a link or too large.
    fn plain_file(&self, file: &File) -> io::Result<Option<(u32, u32, u32)>> {
        // SAFETY: zero is a valid value of this plain C structure.
        let mut info: BY_HANDLE_FILE_INFORMATION = unsafe { std::mem::zeroed() };
        // SAFETY: the handle is open and `info` is writable.
        if unsafe { GetFileInformationByHandle(file.as_raw_handle() as HANDLE, &mut info) } == 0 {
            return Err(io::Error::last_os_error());
        }
        let size = (u64::from(info.nFileSizeHigh) << 32) | u64::from(info.nFileSizeLow);
        let plain =
            info.dwFileAttributes & (FILE_ATTRIBUTE_DIRECTORY | FILE_ATTRIBUTE_REPARSE_POINT) == 0;
        Ok((plain && size <= self.limits.file_bytes).then_some((
            info.dwVolumeSerialNumber,
            info.nFileIndexHigh,
            info.nFileIndexLow,
        )))
    }
}

enum CacheLookup {
    Hit(Arc<Cached>),
    /// Present in `entries` (loading in progress, drive mismatch, or discarded stale name).
    SkipEnqueue,
    /// Not present in `entries`.
    Miss,
}

/// Contents of files on a local NTFS or ReFS drive, reached without links.
pub struct FileCache {
    shared: Arc<Shared>,
    mailbox: Arc<Mailbox>,
    loads: Sender<(PathBuf, (u32, u64))>,
}

impl FileCache {
    /// Starts the two threads, which live as long as the process.
    pub fn start(limits: Limits) -> io::Result<Self> {
        // SAFETY: creates a new port that is not bound to a file.
        let port = unsafe {
            CreateIoCompletionPort(
                windows_sys::Win32::Foundation::INVALID_HANDLE_VALUE,
                ptr::null_mut(),
                0,
                1,
            )
        };
        if port.is_null() {
            return Err(io::Error::last_os_error());
        }
        let shared = Arc::new(Shared::default());
        let (sender, messages) = mpsc::channel();
        let mailbox = Arc::new(Mailbox {
            port: Port(port),
            sender,
        });
        let (loads, paths) = mpsc::channel();
        let guardian_shared = Arc::clone(&shared);
        let guardian_port = Port(port);
        thread::Builder::new()
            .name("file-cache-oplocks".into())
            .spawn(move || {
                Guardian {
                    port: guardian_port,
                    shared: guardian_shared,
                    messages,
                    oplocks: HashMap::new(),
                    next_id: MESSAGE,
                    used: Instant::now(),
                    moves: (Instant::now(), 0),
                }
                .run();
            })?;
        let loader = Loader {
            shared: Arc::clone(&shared),
            mailbox: Arc::clone(&mailbox),
            limits,
        };
        thread::Builder::new()
            .name("file-cache-loader".into())
            .spawn(move || loader.run(paths))?;
        Ok(Self {
            shared,
            mailbox,
            loads,
        })
    }

    /// Call once before a search: afterwards [`FileCache::get`] has nothing that was changed before
    /// this call. False when the cache cannot be used.
    pub fn sync(&self) -> bool {
        let (answer, done) = mpsc::sync_channel(1);
        self.mailbox.send(Message::Sync(answer))
            && done.recv_timeout(Duration::from_secs(1)).is_ok()
    }

    /// The contents of `path`, or `None`, and then they are read for the next time. `drive` is the
    /// volume and file number of the top folder of the drive of `path`.
    ///
    /// `names` is a number that changes with every change of names around `path`, or zero when
    /// nothing reports them.
    pub fn get(&self, path: &Path, drive: (u32, u64), names: u64) -> Option<Arc<Cached>> {
        let path = &*one_spelling(path);
        match self.lookup_entry(path, drive, names) {
            CacheLookup::Hit(data) => return Some(data),
            CacheLookup::SkipEnqueue => return None,
            CacheLookup::Miss => {}
        }
        let inserted = self.shared.wanted.lock().ok()?.insert(path.to_path_buf());
        if inserted && self.loads.send((path.to_path_buf(), drive)).is_err() {
            // Fails only when the loader is gone, and then nothing is cached.
            if let Ok(mut wanted) = self.shared.wanted.lock() {
                wanted.remove(path);
                self.shared.wanted_done.notify_all();
            }
            return None;
        }
        None
    }

    /// Like [`get`](Self::get), but returns `None` without enqueuing `path` on a cache miss.
    pub fn get_if_cached(&self, path: &Path, drive: (u32, u64), names: u64) -> Option<Arc<Cached>> {
        let path = &*one_spelling(path);
        match self.lookup_entry(path, drive, names) {
            CacheLookup::Hit(data) => Some(data),
            CacheLookup::SkipEnqueue | CacheLookup::Miss => None,
        }
    }

    fn lookup_entry(&self, path: &Path, drive: (u32, u64), names: u64) -> CacheLookup {
        let Ok(entries) = self.shared.entries.read() else {
            return CacheLookup::SkipEnqueue;
        };
        let entry = entries.get(path.as_os_str()).map(Arc::clone);
        drop(entries);
        let Some(entry) = entry else {
            return CacheLookup::Miss;
        };
        let Some(data) = entry.data.get().filter(|_| entry.drive == drive) else {
            return CacheLookup::SkipEnqueue;
        };
        if names != 0 && entry.named.load(Ordering::Relaxed) == names {
            return CacheLookup::Hit(Arc::clone(data));
        }
        if file_name(&entry.handle).as_ref() == Some(&entry.name) {
            entry.named.store(names, Ordering::Relaxed);
            return CacheLookup::Hit(Arc::clone(data));
        }
        self.mailbox
            .send(Message::Discard(path.to_path_buf(), entry.id));
        CacheLookup::SkipEnqueue
    }

    /// Waits until the loader has finished attempting every path in `paths` and the guardian has
    /// applied all resulting updates, or until `timeout` expires.
    pub fn wait_loaded(&self, paths: &[PathBuf], timeout: Duration) -> bool {
        if paths.is_empty() {
            return true;
        }
        let normalized: Vec<Cow<'_, Path>> = paths.iter().map(|p| one_spelling(p)).collect();
        let deadline = Instant::now() + timeout;
        let Ok(mut wanted) = self.shared.wanted.lock() else {
            return false;
        };
        while normalized.iter().any(|p| wanted.contains(p.as_ref())) {
            let Some(remaining) = deadline.checked_duration_since(Instant::now()) else {
                return false;
            };
            if remaining.is_zero() {
                return false;
            }
            let Ok((guard, wait_res)) = self.shared.wanted_done.wait_timeout(wanted, remaining)
            else {
                return false;
            };
            wanted = guard;
            if wait_res.timed_out() && normalized.iter().any(|p| wanted.contains(p.as_ref())) {
                return false;
            }
        }
        drop(wanted);
        self.sync()
    }

    /// Drops the contents, so that an idle process keeps neither their memory nor their handles.
    pub fn release(&self) {
        if let Ok(mut wanted) = self.shared.wanted.lock() {
            wanted.shrink_to_fit();
        }
        self.mailbox.send(Message::Release);
    }

    /// How many contents were dropped and how many arrived, up to the last [`sync`](Self::sync).
    pub fn version(&self) -> (u64, u64) {
        (
            self.shared.removed.load(Ordering::SeqCst),
            self.shared.filled.load(Ordering::SeqCst),
        )
    }

    /// True when no file is waiting to be read.
    pub fn idle(&self) -> bool {
        self.shared
            .wanted
            .lock()
            .is_ok_and(|wanted| wanted.is_empty())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use std::io::{Seek, SeekFrom, Write};
    use windows_sys::Win32::Foundation::CloseHandle;
    use windows_sys::Win32::Storage::FileSystem::{FileRenameInfoEx, SetFileInformationByHandle};
    use windows_sys::Win32::System::Memory::{
        CreateFileMappingW, MapViewOfFile, UnmapViewOfFile, FILE_MAP_WRITE,
        MEMORY_MAPPED_VIEW_ADDRESS, PAGE_READWRITE,
    };

    const DRIVE: (u32, u64) = (1, 1);
    const OLD: &[u8] = b"old!\nold!\n";

    /// Asks until the loader has read the file, or for long enough to know that it never will.
    fn load(cache: &FileCache, path: &Path) -> Option<Arc<Cached>> {
        for _ in 0..3 {
            assert!(cache.sync());
            if let Some(data) = cache.get(path, DRIVE, 0) {
                return Some(data);
            }
            while !cache.idle() {
                thread::yield_now();
            }
        }
        None
    }

    fn open(path: &Path) -> File {
        OpenOptions::new()
            .read(true)
            .write(true)
            .open(path)
            .unwrap()
    }

    fn view(file: &File) -> (HANDLE, MEMORY_MAPPED_VIEW_ADDRESS) {
        // SAFETY: the handle is open for reading and writing, and the file is not empty.
        unsafe {
            let mapping = CreateFileMappingW(
                file.as_raw_handle() as HANDLE,
                ptr::null(),
                PAGE_READWRITE,
                0,
                0,
                ptr::null(),
            );
            assert!(!mapping.is_null());
            let view = MapViewOfFile(mapping, FILE_MAP_WRITE, 0, 0, 0);
            assert!(!view.Value.is_null());
            (mapping, view)
        }
    }

    fn unmap((mapping, view): (HANDLE, MEMORY_MAPPED_VIEW_ADDRESS)) {
        // SAFETY: both come from `view` and are released once.
        unsafe {
            UnmapViewOfFile(view);
            CloseHandle(mapping);
        }
    }

    /// `mv` of Git Bash and `fs::rename`: the target is replaced while it is open.
    fn posix_rename(from: &Path, to: &Path) {
        const DELETE: u32 = 0x0001_0000;
        const REPLACE_IF_EXISTS_POSIX: u32 = 3;
        let file = OpenOptions::new().access_mode(DELETE).open(from).unwrap();
        let name: Vec<u16> = to.to_str().unwrap().encode_utf16().collect();
        // FILE_RENAME_INFO: flags, a root handle, the length in bytes and the name.
        let mut info = vec![0u64; 3 + name.len() / 4 + 1];
        let bytes = info.len() * 8;
        let base = info.as_mut_ptr().cast::<u8>();
        // SAFETY: the buffer holds the header of 20 bytes and the name after it.
        let ok = unsafe {
            base.cast::<u32>().write(REPLACE_IF_EXISTS_POSIX);
            base.add(16).cast::<u32>().write(name.len() as u32 * 2);
            ptr::copy_nonoverlapping(name.as_ptr(), base.add(20).cast(), name.len());
            SetFileInformationByHandle(
                file.as_raw_handle() as HANDLE,
                FileRenameInfoEx,
                base.cast(),
                bytes as u32,
            )
        };
        assert_ne!(ok, 0, "{}", io::Error::last_os_error());
    }

    /// Every way to change what a path reads, without any pause before the next search. Volumes
    /// differ in what breaks an oplock (a POSIX rename over a file does on some NTFS volumes and not
    /// on others), so both the temporary folder and the volume of the sources are tried.
    #[test]
    fn contents_are_never_older_than_the_disk() {
        let name = format!("axish-file-cache-{}", std::process::id());
        never_older_below(&std::env::temp_dir().join(&name));
        never_older_below(
            &Path::new(env!("CARGO_MANIFEST_DIR"))
                .join("..\\..\\target")
                .join(&name),
        );
    }

    fn never_older_below(base: &Path) {
        // `FILE_RENAME_INFO` takes a full path without `..`.
        fs::create_dir_all(base).unwrap();
        let base = std::path::absolute(base).unwrap();
        let _ = fs::remove_dir_all(&base);
        let cache = FileCache::start(Limits::default()).unwrap();
        let fresh = |case: &str| {
            let folder = base.join(case).join("sub");
            fs::create_dir_all(&folder).unwrap();
            let path = folder.join("f.txt");
            fs::write(&path, OLD).unwrap();
            path
        };
        // A number for the names, as a watch would give: it moves when a case changes a name.
        let check = |case: &str, path: &Path, change: &mut dyn FnMut()| {
            assert!(load(&cache, path).is_some(), "not cached: {case}");
            assert!(cache.get(path, DRIVE, 1).is_some(), "{case}");
            change();
            assert!(cache.sync());
            let kept = cache.get(path, DRIVE, 2).map(|data| data.bytes.clone());
            assert!(
                kept.is_none() || kept == fs::read(path).ok(),
                "stale after: {case}"
            );
        };

        // Writers that opened the file before the cache read it, and keep it open.
        let path = fresh("append");
        let mut writer = open(&path);
        check("append, handle held", &path, &mut || {
            writer.seek(SeekFrom::End(0)).unwrap();
            writer.write_all(b"new\n").unwrap();
        });
        let path = fresh("same-size");
        let mut writer = open(&path);
        check("same size overwrite, handle held", &path, &mut || {
            writer.write_all(b"NEW!").unwrap();
        });
        check("a second write through the same handle", &path, &mut || {
            writer.seek(SeekFrom::Start(0)).unwrap();
            writer.write_all(b"2nd!").unwrap();
        });
        let path = fresh("truncate");
        let writer = open(&path);
        check("truncate", &path, &mut || writer.set_len(3).unwrap());

        // A mapping made after the cache read the file, through an older handle.
        let path = fresh("mmap-after");
        let writer = open(&path);
        let mut mapped = None;
        check("mapped write", &path, &mut || {
            let map = view(&writer);
            // SAFETY: the view covers the whole file, which has more than four bytes.
            unsafe { ptr::copy_nonoverlapping(b"MMAP".as_ptr(), map.1.Value.cast(), 4) };
            mapped = Some(map);
        });
        if let Some(map) = mapped.take() {
            unmap(map);
        }

        // A mapping that exists already: the file is never kept.
        let path = fresh("mmap-before");
        let writer = open(&path);
        let map = view(&writer);
        drop(writer);
        assert!(
            load(&cache, &path).is_none(),
            "kept under a writable mapping"
        );
        unmap(map);

        let path = fresh("rename-over");
        check("atomic save by POSIX rename", &path, &mut || {
            fs::write(path.with_extension("tmp"), "new\n").unwrap();
            posix_rename(&path.with_extension("tmp"), &path);
        });
        let path = fresh("hardlink");
        check(
            "POSIX rename over a file with a second link",
            &path,
            &mut || {
                fs::hard_link(&path, path.with_extension("ln")).unwrap();
                fs::write(path.with_extension("tmp"), "new\n").unwrap();
                posix_rename(&path.with_extension("tmp"), &path);
            },
        );
        let path = fresh("delete");
        check("delete and create", &path, &mut || {
            fs::remove_file(&path).unwrap();
            fs::write(&path, "new\n").unwrap();
        });

        // The held handles must not stand in the way of others.
        let path = fresh("parent");
        check("rename of a parent folder", &path, &mut || {
            fs::rename(base.join("parent"), base.join("moved")).unwrap();
        });
        let path = fresh("exclusive");
        check("open that shares nothing", &path, &mut || {
            let mut alone = OpenOptions::new()
                .write(true)
                .share_mode(0)
                .open(&path)
                .unwrap();
            alone.write_all(b"ONE!").unwrap();
        });
        let _ = fs::remove_dir_all(&base);
    }

    #[test]
    fn get_releases_entries_read_lock_before_file_name_and_uses_fast_path() {
        let base =
            std::env::temp_dir().join(format!("axish-file-cache-lock-{}", std::process::id()));
        let _ = fs::remove_dir_all(&base);
        fs::create_dir_all(&base).unwrap();
        let path = base.join("a.txt");
        fs::write(&path, OLD).unwrap();

        let cache = FileCache::start(Limits::default()).unwrap();
        assert!(load(&cache, &path).is_some());

        let shared = Arc::clone(&cache.shared);
        let saw_unlocked = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let saw_unlocked_hook = Arc::clone(&saw_unlocked);
        ON_FILE_NAME.with(|hook| {
            *hook.borrow_mut() = Some(Box::new(move || {
                // Guardian must be able to acquire `entries.write()` while `file_name` runs.
                assert!(
                    shared.entries.try_write().is_ok(),
                    "entries.read() was still held during file_name"
                );
                saw_unlocked_hook.store(true, Ordering::Relaxed);
            }));
        });

        FILE_NAME_CALLS.with(|c| c.set(0));
        assert!(cache.get(&path, DRIVE, 42).is_some());
        assert!(saw_unlocked.load(Ordering::Relaxed));
        assert_eq!(FILE_NAME_CALLS.with(|c| c.get()), 1);

        // Same non-zero `names` token must take the zero-syscall fast path.
        assert!(cache.get(&path, DRIVE, 42).is_some());
        assert_eq!(FILE_NAME_CALLS.with(|c| c.get()), 1);

        // Zero `names` token always re-verifies with `file_name` (still outside `entries.read()`).
        saw_unlocked.store(false, Ordering::Relaxed);
        assert!(cache.get(&path, DRIVE, 0).is_some());
        assert!(saw_unlocked.load(Ordering::Relaxed));
        assert_eq!(FILE_NAME_CALLS.with(|c| c.get()), 2);

        ON_FILE_NAME.with(|hook| *hook.borrow_mut() = None);
        let _ = fs::remove_dir_all(&base);
    }

    #[test]
    fn concurrent_get_with_zero_names_does_not_stall_oplock_break() {
        use std::sync::atomic::AtomicBool;

        let base =
            std::env::temp_dir().join(format!("axish-file-cache-conc-{}", std::process::id()));
        let _ = fs::remove_dir_all(&base);
        fs::create_dir_all(&base).unwrap();

        let cache = Arc::new(FileCache::start(Limits::default()).unwrap());
        let mut scanned = Vec::new();
        for i in 0..16 {
            let p = base.join(format!("scan-{i}.txt"));
            fs::write(&p, OLD).unwrap();
            assert!(load(&cache, &p).is_some());
            scanned.push(p);
        }
        let target_rename = base.join("rename-me.txt");
        let target_delete = base.join("delete-me.txt");
        fs::write(&target_rename, OLD).unwrap();
        fs::write(&target_delete, OLD).unwrap();
        assert!(load(&cache, &target_rename).is_some());
        assert!(load(&cache, &target_delete).is_some());

        let stop = Arc::new(AtomicBool::new(false));
        let scanned = Arc::new(scanned);
        let mut workers = Vec::new();
        for worker_id in 0..8 {
            let cache = Arc::clone(&cache);
            let scanned = Arc::clone(&scanned);
            let stop = Arc::clone(&stop);
            workers.push(thread::spawn(move || {
                let mut i = worker_id;
                while !stop.load(Ordering::Relaxed) {
                    let path = &scanned[i % scanned.len()];
                    let _ = cache.get(path, DRIVE, 0);
                    i = i.wrapping_add(1);
                }
            }));
        }

        // Let the 8 workers hammer `FileCache::get(..., 0)` before triggering oplock breaks.
        thread::sleep(Duration::from_millis(20));

        let started = Instant::now();
        let moved = base.join("renamed.txt");
        fs::rename(&target_rename, &moved).unwrap();
        fs::remove_file(&target_delete).unwrap();
        let elapsed = started.elapsed();

        stop.store(true, Ordering::Relaxed);
        for w in workers {
            w.join().unwrap();
        }

        assert!(
            elapsed < Duration::from_secs(2),
            "rename/delete stalled for {elapsed:?} under parallel FileCache::get"
        );
        assert!(cache.sync());
        assert!(cache.get(&target_rename, DRIVE, 0).is_none());
        assert!(cache.get(&target_delete, DRIVE, 0).is_none());
        let _ = fs::remove_dir_all(&base);
    }

    #[test]
    fn wait_loaded_wakes_promptly_on_cacheable_and_uncacheable_files() {
        let base =
            std::env::temp_dir().join(format!("axish-file-cache-wait-{}", std::process::id()));
        let _ = fs::remove_dir_all(&base);
        fs::create_dir_all(&base).unwrap();

        let limits = Limits {
            file_bytes: 64,
            ..Limits::default()
        };
        let cache = FileCache::start(limits).unwrap();

        let ok_file = base.join(".gitignore");
        let big_file = base.join(".ignore");
        let locked_file = base.join(".rgignore");
        fs::write(&ok_file, b"target/\n").unwrap();
        fs::write(&big_file, vec![b'x'; 128]).unwrap();
        fs::write(&locked_file, b"*.tmp\n").unwrap();

        // Hold an exclusive lock on `locked_file` so `Loader` cannot open it.
        let _lock = OpenOptions::new()
            .write(true)
            .share_mode(0)
            .open(&locked_file)
            .unwrap();

        assert!(cache.get(&ok_file, DRIVE, 0).is_none());
        assert!(cache.get(&big_file, DRIVE, 0).is_none());
        assert!(cache.get(&locked_file, DRIVE, 0).is_none());

        let started = Instant::now();
        let finished = cache.wait_loaded(
            &[ok_file.clone(), big_file.clone(), locked_file.clone()],
            Duration::from_secs(1),
        );
        let elapsed = started.elapsed();

        assert!(
            finished,
            "wait_loaded should finish once Loader attempts all files"
        );
        assert!(
            elapsed < Duration::from_millis(500),
            "wait_loaded stalled for {elapsed:?}"
        );
        assert_eq!(
            cache
                .get_if_cached(&ok_file, DRIVE, 0)
                .map(|c| c.bytes.clone()),
            Some(b"target/\n".to_vec())
        );
        assert!(cache.get_if_cached(&big_file, DRIVE, 0).is_none());
        assert!(cache.get_if_cached(&locked_file, DRIVE, 0).is_none());

        drop(_lock);
        let _ = fs::remove_dir_all(&base);
    }
}
