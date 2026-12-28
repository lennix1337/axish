use std::io;
use std::mem::size_of;
use std::path::Path;
use std::ptr;
use std::sync::Arc;
use std::time::Duration;

use windows_sys::Win32::Foundation::{
    CloseHandle, GetLastError, ERROR_IO_PENDING, ERROR_OPERATION_ABORTED, HANDLE,
    INVALID_HANDLE_VALUE, WAIT_OBJECT_0, WAIT_TIMEOUT,
};
use windows_sys::Win32::Storage::FileSystem::{
    CreateFileW, GetDriveTypeW, GetFileAttributesW, GetFileInformationByHandle,
    GetVolumeInformationW, ReadDirectoryChangesW, BY_HANDLE_FILE_INFORMATION,
    FILE_ATTRIBUTE_REPARSE_POINT, FILE_FLAG_BACKUP_SEMANTICS, FILE_FLAG_OVERLAPPED,
    FILE_LIST_DIRECTORY, FILE_NOTIFY_CHANGE_ATTRIBUTES, FILE_NOTIFY_CHANGE_CREATION,
    FILE_NOTIFY_CHANGE_DIR_NAME, FILE_NOTIFY_CHANGE_FILE_NAME, FILE_NOTIFY_CHANGE_LAST_WRITE,
    FILE_NOTIFY_CHANGE_SECURITY, FILE_NOTIFY_CHANGE_SIZE, FILE_SHARE_DELETE, FILE_SHARE_READ,
    FILE_SHARE_WRITE, INVALID_FILE_ATTRIBUTES, OPEN_EXISTING,
};
use windows_sys::Win32::System::Threading::{
    CreateEventW, ResetEvent, SetEvent, WaitForMultipleObjects, INFINITE,
};
use windows_sys::Win32::System::IO::{CancelIoEx, GetOverlappedResult, OVERLAPPED};

/// 16 KiB buffer of `u32` (4-byte aligned, as required by `FILE_NOTIFY_INFORMATION`).
const NOTIFY_BUF_WORDS: usize = 4096;

/// Filter flags matching job file creation/rename, size updates, and write updates.
const WATCH_NOTIFY_FILTER: u32 =
    FILE_NOTIFY_CHANGE_FILE_NAME | FILE_NOTIFY_CHANGE_SIZE | FILE_NOTIFY_CHANGE_LAST_WRITE;

/// Events produced by [`DirWatcher::wait_changes`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DirWatchEvent {
    /// One or more files in the watched directory changed (filenames relative to the directory).
    Changed(Vec<String>),
    /// The OS directory change buffer overflowed; callers should treat all tracked files as changed.
    Overflow,
    /// The caller-supplied timeout elapsed with no directory changes or stop signal.
    Timeout,
    /// The associated [`DirWatchStop`] handle signaled shutdown.
    Stopped,
}

struct EventHandle {
    handle: HANDLE,
}

// SAFETY: Win32 event handles can be signaled (`SetEvent`) and closed from any thread.
unsafe impl Send for EventHandle {}
unsafe impl Sync for EventHandle {}

impl EventHandle {
    fn new_manual_reset() -> io::Result<Self> {
        // SAFETY: Creating an unnamed manual-reset, initially non-signaled Win32 event.
        let handle = unsafe { CreateEventW(ptr::null(), 1, 0, ptr::null()) };
        if handle.is_null() {
            return Err(io::Error::last_os_error());
        }
        Ok(Self { handle })
    }

    fn set(&self) {
        // SAFETY: `self.handle` is a valid event handle owned by `self`.
        unsafe {
            let _ = SetEvent(self.handle);
        }
    }

    fn reset(&self) -> io::Result<()> {
        // SAFETY: `self.handle` is a valid event handle owned by `self`.
        if unsafe { ResetEvent(self.handle) } == 0 {
            Err(io::Error::last_os_error())
        } else {
            Ok(())
        }
    }
}

impl Drop for EventHandle {
    fn drop(&mut self) {
        // SAFETY: `self.handle` is exclusively owned by this `EventHandle` instance.
        unsafe {
            CloseHandle(self.handle);
        }
    }
}

struct DirHandle {
    handle: HANDLE,
}

// SAFETY: Directory handle is only moved to the single watcher thread that owns `DirWatcher`.
unsafe impl Send for DirHandle {}

impl DirHandle {
    fn open(dir: &Path, access: u32, flags: u32) -> Option<Self> {
        let wide = crate::to_wide_null(dir);
        // SAFETY: `wide` is NUL-terminated UTF-16.
        let handle = unsafe {
            CreateFileW(
                wide.as_ptr(),
                access,
                FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE,
                ptr::null(),
                OPEN_EXISTING,
                FILE_FLAG_BACKUP_SEMANTICS | flags,
                ptr::null_mut(),
            )
        };
        (handle != INVALID_HANDLE_VALUE && !handle.is_null()).then_some(Self { handle })
    }

    fn open_for_watch(dir: &Path) -> io::Result<Self> {
        let wide = crate::to_wide_null(dir);
        // SAFETY: `wide` is NUL-terminated UTF-16. `FILE_SHARE_DELETE` ensures callers/tests can
        // remove the directory without sharing violations while the watcher handle is open.
        let handle = unsafe {
            CreateFileW(
                wide.as_ptr(),
                FILE_LIST_DIRECTORY,
                FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE,
                ptr::null(),
                OPEN_EXISTING,
                FILE_FLAG_BACKUP_SEMANTICS | FILE_FLAG_OVERLAPPED,
                ptr::null_mut(),
            )
        };
        if handle == INVALID_HANDLE_VALUE || handle.is_null() {
            return Err(io::Error::last_os_error());
        }
        Ok(Self { handle })
    }
}

impl Drop for DirHandle {
    fn drop(&mut self) {
        // SAFETY: `self.handle` is a valid directory handle owned by `self`.
        unsafe {
            CloseHandle(self.handle);
        }
    }
}

/// Thread-safe handle used to wake and stop a [`DirWatcher`] waiting in [`DirWatcher::wait_changes`].
#[derive(Clone)]
pub struct DirWatchStop {
    stop_event: Arc<EventHandle>,
}

impl DirWatchStop {
    /// Signals the associated [`DirWatcher`] to cancel any pending wait and return
    /// [`DirWatchEvent::Stopped`]. Safe to call multiple times from any thread.
    pub fn stop(&self) {
        self.stop_event.set();
    }
}

/// Safe Win32 directory-change watcher backed by overlapped `ReadDirectoryChangesW` and a
/// cancelable `WaitForMultipleObjects` loop.
pub struct DirWatcher {
    dir: DirHandle,
    io_event: EventHandle,
    stop_event: Arc<EventHandle>,
    buf: Vec<u32>,
}

impl DirWatcher {
    /// Opens `dir` for non-recursive change notifications (filename, size, and last-write changes)
    /// and returns `(watcher, stop_handle)`.
    pub fn new(dir: &Path) -> io::Result<(Self, DirWatchStop)> {
        let dir_handle = DirHandle::open_for_watch(dir)?;
        let io_event = EventHandle::new_manual_reset()?;
        let stop_event = Arc::new(EventHandle::new_manual_reset()?);
        let stop = DirWatchStop {
            stop_event: Arc::clone(&stop_event),
        };
        Ok((
            Self {
                dir: dir_handle,
                io_event,
                stop_event,
                buf: vec![0u32; NOTIFY_BUF_WORDS],
            },
            stop,
        ))
    }

    /// Waits for the next batch of directory changes, an optional `timeout`, or a stop signal.
    pub fn wait_changes(&mut self, timeout: Option<Duration>) -> io::Result<DirWatchEvent> {
        self.io_event.reset()?;

        let mut overlapped: OVERLAPPED = unsafe { std::mem::zeroed() };
        overlapped.hEvent = self.io_event.handle;

        let buf_bytes = (self.buf.len() * size_of::<u32>()) as u32;
        // SAFETY: `self.dir.handle` was opened with `FILE_FLAG_OVERLAPPED`, `self.buf` is 4-byte
        // aligned and lives for the duration of the overlapped call, and `overlapped` is kept
        // alive until `GetOverlappedResult(..., TRUE)` completes on every exit path.
        let ok = unsafe {
            ReadDirectoryChangesW(
                self.dir.handle,
                self.buf.as_mut_ptr().cast(),
                buf_bytes,
                0,
                WATCH_NOTIFY_FILTER,
                ptr::null_mut(),
                &mut overlapped,
                None,
            )
        };
        if ok == 0 {
            let err = unsafe { GetLastError() };
            if err != ERROR_IO_PENDING {
                return Err(io::Error::from_raw_os_error(err as i32));
            }
        }

        // Put `stop_event` at index 0 so shutdown takes priority if both handles are signaled.
        let handles = [self.stop_event.handle, self.io_event.handle];
        let timeout_ms = match timeout {
            None => INFINITE,
            Some(d) => d.as_millis().min((INFINITE - 1) as u128) as u32,
        };

        let wait = unsafe { WaitForMultipleObjects(2, handles.as_ptr(), 0, timeout_ms) };
        if wait == WAIT_OBJECT_0 {
            self.cancel_and_drain(&mut overlapped);
            return Ok(DirWatchEvent::Stopped);
        }
        if wait == WAIT_OBJECT_0 + 1 {
            let mut transferred: u32 = 0;
            // SAFETY: `io_event` is signaled, so the overlapped operation has completed.
            let res =
                unsafe { GetOverlappedResult(self.dir.handle, &overlapped, &mut transferred, 0) };
            if res == 0 {
                let err = unsafe { GetLastError() };
                if err == ERROR_OPERATION_ABORTED {
                    return Ok(DirWatchEvent::Stopped);
                }
                return Err(io::Error::from_raw_os_error(err as i32));
            }
            if transferred == 0 {
                return Ok(DirWatchEvent::Overflow);
            }
            let len = (transferred as usize).min(self.buf.len() * size_of::<u32>());
            // SAFETY: `self.buf` is initialized `u32` storage of at least `len` bytes.
            let raw = unsafe { std::slice::from_raw_parts(self.buf.as_ptr().cast::<u8>(), len) };
            return Ok(DirWatchEvent::Changed(parse_notify_buffer(raw)));
        }
        if wait == WAIT_TIMEOUT {
            self.cancel_and_drain(&mut overlapped);
            return Ok(DirWatchEvent::Timeout);
        }

        let err = io::Error::last_os_error();
        self.cancel_and_drain(&mut overlapped);
        Err(err)
    }

    fn cancel_and_drain(&self, overlapped: &mut OVERLAPPED) {
        let mut transferred: u32 = 0;
        // SAFETY: Cancels the specific pending `ReadDirectoryChangesW` request and blocks until
        // the kernel finishes using `overlapped` and `self.buf`.
        unsafe {
            let _ = CancelIoEx(self.dir.handle, overlapped);
            let _ = GetOverlappedResult(self.dir.handle, overlapped, &mut transferred, 1);
        }
    }
}

/// `GetDriveTypeW`: a disk that cannot be removed or shared.
const DRIVE_FIXED: u32 = 3;

/// Which changes a [`TreeWatch`] reports.
#[derive(Debug, Clone, Copy)]
pub enum TreeChanges {
    /// Files and folders created, removed or renamed, and attribute or permission changes.
    Names,
    /// Content writes.
    Writes,
}

/// Recursive watch that is read on demand. The kernel keeps the changes of the folder tree in a
/// buffer of the handle, so no thread waits for them: [`TreeWatch::drain`] returns every change
/// made before the call.
///
/// NTFS does not report a write through a handle that stays open until that handle is closed or
/// the file is queried. Do not use this watch to trust file contents.
pub struct TreeWatch {
    dir: DirHandle,
    io_event: EventHandle,
    filter: u32,
    buf: Vec<u32>,
}

/// Changes were lost, or the folder cannot be watched any more: nothing read before is reliable.
#[derive(Debug)]
pub struct WatchLost;

impl TreeWatch {
    pub fn new(dir: &Path, changes: TreeChanges) -> io::Result<Self> {
        let filter = match changes {
            TreeChanges::Names => {
                FILE_NOTIFY_CHANGE_FILE_NAME
                    | FILE_NOTIFY_CHANGE_DIR_NAME
                    | FILE_NOTIFY_CHANGE_ATTRIBUTES
                    | FILE_NOTIFY_CHANGE_SECURITY
            }
            TreeChanges::Writes => {
                FILE_NOTIFY_CHANGE_SIZE
                    | FILE_NOTIFY_CHANGE_LAST_WRITE
                    | FILE_NOTIFY_CHANGE_CREATION
            }
        };
        let mut watch = Self {
            dir: DirHandle::open_for_watch(dir)?,
            io_event: EventHandle::new_manual_reset()?,
            filter,
            // 64 KiB: the largest buffer that every file system accepts.
            buf: vec![0u32; 16 * 1024],
        };
        // The kernel starts to keep changes at the first request.
        watch
            .drain(&mut |_| {})
            .map_err(|_| io::Error::other("folder cannot be watched"))?;
        Ok(watch)
    }

    /// Calls `changed` with the path, relative to the watched folder, of every pending change.
    pub fn drain(&mut self, changed: &mut dyn FnMut(&str)) -> Result<(), WatchLost> {
        // A folder under constant change would never run dry.
        for _ in 0..64 {
            self.io_event.reset().map_err(|_| WatchLost)?;
            let mut overlapped: OVERLAPPED = unsafe { std::mem::zeroed() };
            overlapped.hEvent = self.io_event.handle;
            let buf_bytes = (self.buf.len() * size_of::<u32>()) as u32;
            // SAFETY: the handle is overlapped, and `buf` and `overlapped` outlive the request:
            // `GetOverlappedResult` below waits for its end on every path.
            let ok = unsafe {
                ReadDirectoryChangesW(
                    self.dir.handle,
                    self.buf.as_mut_ptr().cast(),
                    buf_bytes,
                    1,
                    self.filter,
                    ptr::null_mut(),
                    &mut overlapped,
                    None,
                )
            };
            if ok == 0 && unsafe { GetLastError() } != ERROR_IO_PENDING {
                return Err(WatchLost);
            }
            // A request with kept changes is complete already; an empty one is cancelled.
            let mut transferred = 0u32;
            let done = unsafe {
                let _ = CancelIoEx(self.dir.handle, &overlapped);
                GetOverlappedResult(self.dir.handle, &overlapped, &mut transferred, 1)
            };
            if done == 0 {
                return match unsafe { GetLastError() } {
                    ERROR_OPERATION_ABORTED => Ok(()),
                    _ => Err(WatchLost),
                };
            }
            if transferred == 0 {
                return Err(WatchLost);
            }
            let len = (transferred as usize).min(self.buf.len() * size_of::<u32>());
            // SAFETY: `buf` is initialized `u32` storage of at least `len` bytes.
            let raw = unsafe { std::slice::from_raw_parts(self.buf.as_ptr().cast::<u8>(), len) };
            for name in parse_notify_buffer(raw) {
                changed(&name);
            }
        }
        Err(WatchLost)
    }
}

/// Result of probing a path's Win32 attributes with a single `GetFileAttributesW` call.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PathKind {
    Missing,
    Present,
    Link,
}

/// Probes whether `path` is missing, a reparse-point link, or a present non-link path in a single
/// `GetFileAttributesW` call without opening a handle.
pub fn probe_path(path: &Path) -> PathKind {
    let wide = crate::to_wide_null(path);
    // SAFETY: `wide` is NUL-terminated UTF-16.
    let attributes = unsafe { GetFileAttributesW(wide.as_ptr()) };
    if attributes == INVALID_FILE_ATTRIBUTES {
        PathKind::Missing
    } else if attributes & FILE_ATTRIBUTE_REPARSE_POINT != 0 {
        PathKind::Link
    } else {
        PathKind::Present
    }
}

/// True when `path` exists and is a link. It opens no handle, so thousands of calls stay cheap.
pub fn is_link(path: &Path) -> bool {
    probe_path(path) == PathKind::Link
}

/// Volume and file number of a folder: another folder at the same path has other numbers.
pub fn folder_identity(dir: &Path) -> Option<(u32, u64)> {
    let handle = DirHandle::open(dir, 0, 0)?;
    let mut info: BY_HANDLE_FILE_INFORMATION = unsafe { std::mem::zeroed() };
    // SAFETY: `handle` is open and `info` is writable.
    let ok = unsafe { GetFileInformationByHandle(handle.handle, &mut info) };
    (ok != 0).then(|| {
        let index = (u64::from(info.nFileIndexHigh) << 32) | u64::from(info.nFileIndexLow);
        (info.dwVolumeSerialNumber, index)
    })
}

/// True when `path` is there, without opening it.
pub fn exists(path: &Path) -> bool {
    let wide = crate::to_wide_null(path);
    // SAFETY: `wide` is NUL-terminated UTF-16.
    unsafe { GetFileAttributesW(wide.as_ptr()) != INVALID_FILE_ATTRIBUTES }
}

/// True when change notifications of `dir` can be trusted: a local NTFS or ReFS drive, and no
/// junction or symbolic link on the way to it.
pub fn can_watch_reliably(dir: &Path) -> bool {
    use std::path::{Component, Prefix};
    let Some(Component::Prefix(prefix)) = dir.components().next() else {
        return false;
    };
    let (Prefix::Disk(letter) | Prefix::VerbatimDisk(letter)) = prefix.kind() else {
        return false;
    };
    let root: Vec<u16> = format!("{}:\\\0", letter as char).encode_utf16().collect();
    let mut file_system = [0u16; 16];
    // SAFETY: `root` is NUL-terminated and the buffer length is passed with the buffer.
    let fixed = unsafe {
        GetDriveTypeW(root.as_ptr()) == DRIVE_FIXED
            && GetVolumeInformationW(
                root.as_ptr(),
                ptr::null_mut(),
                0,
                ptr::null_mut(),
                ptr::null_mut(),
                ptr::null_mut(),
                file_system.as_mut_ptr(),
                file_system.len() as u32,
            ) != 0
    };
    let name = String::from_utf16_lossy(&file_system);
    fixed
        && matches!(name.trim_end_matches('\0'), "NTFS" | "ReFS")
        && dir
            .ancestors()
            .filter(|folder| folder.parent().is_some())
            // Attributes alone, as `symlink_metadata` would give them without opening the folder.
            .all(|folder| {
                let wide = crate::to_wide_null(folder);
                // SAFETY: `wide` is NUL-terminated UTF-16.
                let attributes = unsafe { GetFileAttributesW(wide.as_ptr()) };
                attributes != INVALID_FILE_ATTRIBUTES
                    && attributes & FILE_ATTRIBUTE_REPARSE_POINT == 0
            })
}

/// Parses a raw `FILE_NOTIFY_INFORMATION` byte buffer returned by `ReadDirectoryChangesW` into
/// UTF-8 relative filenames.
fn parse_notify_buffer(bytes: &[u8]) -> Vec<String> {
    // Layout of `FILE_NOTIFY_INFORMATION`:
    //   0..4:  NextEntryOffset (u32 LE)
    //   4..8:  Action (u32 LE)
    //   8..12: FileNameLength (u32 LE, byte length)
    //   12..:  FileName ([u16; FileNameLength / 2], UTF-16LE)
    const HEADER_BYTES: usize = 12;

    let mut names = Vec::new();
    let mut offset = 0usize;
    while offset.saturating_add(HEADER_BYTES) <= bytes.len() {
        let next_offset =
            u32::from_le_bytes(bytes[offset..offset + 4].try_into().unwrap()) as usize;
        let name_len =
            u32::from_le_bytes(bytes[offset + 8..offset + 12].try_into().unwrap()) as usize;
        let name_start = offset + HEADER_BYTES;
        let Some(name_end) = name_start.checked_add(name_len) else {
            break;
        };
        if name_end > bytes.len() || !name_len.is_multiple_of(2) {
            break;
        }
        let units: Vec<u16> = bytes[name_start..name_end]
            .as_chunks::<2>()
            .0
            .iter()
            .map(|&c| u16::from_le_bytes(c))
            .collect();
        names.push(String::from_utf16_lossy(&units));
        if next_offset == 0 {
            break;
        }
        let Some(next) = offset.checked_add(next_offset) else {
            break;
        };
        offset = next;
    }
    names
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use std::thread;
    use std::time::Instant;

    fn encode_notify_entry(name: &str, next_offset: u32) -> Vec<u8> {
        let utf16: Vec<u16> = name.encode_utf16().collect();
        let name_bytes_len = (utf16.len() * 2) as u32;
        let mut out = Vec::new();
        out.extend_from_slice(&next_offset.to_le_bytes());
        out.extend_from_slice(&3u32.to_le_bytes()); // FILE_ACTION_MODIFIED
        out.extend_from_slice(&name_bytes_len.to_le_bytes());
        for u in utf16 {
            out.extend_from_slice(&u.to_le_bytes());
        }
        if next_offset > 0 {
            out.resize(next_offset as usize, 0);
        }
        out
    }

    #[test]
    fn parse_notify_buffer_decodes_single_and_chained_entries() {
        let mut buf = Vec::new();
        buf.extend_from_slice(&encode_notify_entry("j1.log", 28));
        buf.extend_from_slice(&encode_notify_entry("j1.json", 32));
        buf.extend_from_slice(&encode_notify_entry("café.lock", 0));

        assert_eq!(
            parse_notify_buffer(&buf),
            vec![
                "j1.log".to_string(),
                "j1.json".to_string(),
                "café.lock".to_string()
            ]
        );
        assert!(parse_notify_buffer(&[]).is_empty());
        assert!(parse_notify_buffer(&[0u8; 8]).is_empty());
    }

    #[test]
    fn dir_watcher_reports_file_changes_and_stops_cleanly() {
        let dir = std::env::temp_dir().join(format!("axish-dirwatch-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();

        let (mut watcher, stop) = DirWatcher::new(&dir).unwrap();

        let dir_w = dir.clone();
        let writer = thread::spawn(move || {
            thread::sleep(Duration::from_millis(50));
            fs::write(dir_w.join("j1.log"), b"ready\n").unwrap();
        });

        let ev = watcher
            .wait_changes(Some(Duration::from_secs(5)))
            .expect("wait_changes should succeed");
        writer.join().unwrap();
        match ev {
            DirWatchEvent::Changed(names) => {
                assert!(
                    names.iter().any(|n| n.eq_ignore_ascii_case("j1.log")),
                    "expected j1.log in {names:?}"
                );
            }
            DirWatchEvent::Overflow => {}
            other => panic!("unexpected event: {other:?}"),
        }

        let stop_bg = stop.clone();
        let stopper = thread::spawn(move || {
            thread::sleep(Duration::from_millis(40));
            stop_bg.stop();
        });
        let t0 = Instant::now();
        // One write raises several notifications; the kernel buffers those of the gap between calls.
        let stopped = loop {
            match watcher
                .wait_changes(None)
                .expect("wait_changes should return Stopped cleanly")
            {
                DirWatchEvent::Changed(_) | DirWatchEvent::Overflow => continue,
                other => break other,
            }
        };
        stopper.join().unwrap();
        assert_eq!(stopped, DirWatchEvent::Stopped);
        assert!(
            t0.elapsed() < Duration::from_secs(2),
            "stop took too long: {:?}",
            t0.elapsed()
        );

        drop(watcher);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn probe_path_distinguishes_missing_present_and_link() {
        use std::process::Command;

        let dir = std::env::temp_dir().join(format!("axish-probe-path-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();

        let missing = dir.join("missing.txt");
        let file = dir.join("present.txt");
        let target_dir = dir.join("target");
        let junction = dir.join("junction");
        fs::write(&file, b"ok").unwrap();
        fs::create_dir_all(&target_dir).unwrap();

        assert_eq!(probe_path(&missing), PathKind::Missing);
        assert!(!is_link(&missing));

        assert_eq!(probe_path(&file), PathKind::Present);
        assert!(!is_link(&file));

        assert_eq!(probe_path(&target_dir), PathKind::Present);
        assert!(!is_link(&target_dir));

        let status = Command::new("cmd")
            .args([
                "/C",
                "mklink",
                "/J",
                junction.to_str().unwrap(),
                target_dir.to_str().unwrap(),
            ])
            .status()
            .expect("cmd mklink /J should run");
        assert!(status.success(), "mklink /J failed: {status}");

        assert_eq!(probe_path(&junction), PathKind::Link);
        assert!(is_link(&junction));

        let _ = fs::remove_dir(&junction);
        let _ = fs::remove_dir_all(&dir);
    }
}
