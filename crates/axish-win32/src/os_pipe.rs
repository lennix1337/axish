//! Portable anonymous OS pipe abstraction for streaming shell pipelines.
//!
//! - On Windows, pipes are created via Win32 `CreatePipe` with `bInheritHandle = FALSE`
//!   so concurrent spawns never accidentally inherit unrelated pipe handles, and with a
//!   bounded 64 KiB kernel buffer.
//! - On Unix, pipes are created via `std::io::pipe` (which sets `O_CLOEXEC`) and wrapped
//!   as `std::fs::File`.

use std::fs::File;
use std::io::{self, Read, Write};

/// Bounded kernel pipe buffer size (64 KiB) used on Windows `CreatePipe`.
#[cfg(windows)]
const PIPE_BUFFER_SIZE: u32 = 64 * 1024;

/// Read end of an anonymous OS pipe.
pub struct PipeReader(File);

/// Write end of an anonymous OS pipe.
pub struct PipeWriter(File);

impl PipeReader {
    pub fn from_file(file: File) -> Self {
        Self(file)
    }

    pub fn into_file(self) -> File {
        self.0
    }

    pub fn try_clone(&self) -> io::Result<Self> {
        self.0.try_clone().map(Self)
    }
}

impl Read for PipeReader {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        self.0.read(buf)
    }
}

impl PipeWriter {
    pub fn from_file(file: File) -> Self {
        Self(file)
    }

    pub fn into_file(self) -> File {
        self.0
    }

    pub fn try_clone(&self) -> io::Result<Self> {
        self.0.try_clone().map(Self)
    }
}

impl Write for PipeWriter {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        self.0.write(buf)
    }

    fn flush(&mut self) -> io::Result<()> {
        self.0.flush()
    }
}

/// Returns `true` when an I/O error indicates the downstream pipe reader has closed.
///
/// On Windows, writing to a closed anonymous pipe can surface either `ERROR_BROKEN_PIPE` (109)
/// or `ERROR_NO_DATA` (232, "The pipe is being closed").
pub fn is_broken_pipe(err: &io::Error) -> bool {
    err.kind() == io::ErrorKind::BrokenPipe
        || err.raw_os_error() == Some(109)
        || err.raw_os_error() == Some(232)
}

/// Creates a connected pair of non-inheritable anonymous OS pipe ends `(reader, writer)`.
#[cfg(windows)]
pub fn pipe() -> io::Result<(PipeReader, PipeWriter)> {
    use std::os::windows::io::FromRawHandle;
    use std::ptr;

    use windows_sys::Win32::Foundation::HANDLE;
    use windows_sys::Win32::Security::SECURITY_ATTRIBUTES;
    use windows_sys::Win32::System::Pipes::CreatePipe;

    unsafe {
        let mut read_h: HANDLE = ptr::null_mut();
        let mut write_h: HANDLE = ptr::null_mut();
        let sa = SECURITY_ATTRIBUTES {
            nLength: std::mem::size_of::<SECURITY_ATTRIBUTES>() as u32,
            lpSecurityDescriptor: ptr::null_mut(),
            bInheritHandle: 0,
        };
        if CreatePipe(&mut read_h, &mut write_h, &sa, PIPE_BUFFER_SIZE) == 0 {
            return Err(io::Error::last_os_error());
        }
        Ok((
            PipeReader(File::from_raw_handle(read_h as _)),
            PipeWriter(File::from_raw_handle(write_h as _)),
        ))
    }
}

/// Creates a connected pair of non-inheritable anonymous OS pipe ends `(reader, writer)`.
#[cfg(unix)]
pub fn pipe() -> io::Result<(PipeReader, PipeWriter)> {
    use std::os::fd::OwnedFd;

    let (reader, writer) = std::io::pipe()?;
    Ok((
        PipeReader(File::from(OwnedFd::from(reader))),
        PipeWriter(File::from(OwnedFd::from(writer))),
    ))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::thread;

    #[test]
    fn pipe_streams_and_signals_eof_on_writer_drop() {
        let (mut reader, mut writer) = pipe().expect("create pipe");
        let t = thread::spawn(move || {
            writer.write_all(b"hello streaming pipe\n").unwrap();
        });
        let mut out = Vec::new();
        reader.read_to_end(&mut out).unwrap();
        t.join().unwrap();
        assert_eq!(out, b"hello streaming pipe\n");
    }

    #[test]
    fn pipe_reports_broken_pipe_when_reader_drops_early() {
        let (mut reader, mut writer) = pipe().expect("create pipe");
        let mut first = [0u8; 4];
        let t = thread::spawn(move || {
            writer.write_all(b"abcd").unwrap();
            let chunk = vec![b'x'; 16 * 1024];
            loop {
                match writer.write(&chunk) {
                    Ok(0) => break true,
                    Ok(_) => continue,
                    Err(e) if is_broken_pipe(&e) => break true,
                    Err(e) => panic!("unexpected write error: {e}"),
                }
            }
        });
        reader.read_exact(&mut first).unwrap();
        assert_eq!(&first, b"abcd");
        drop(reader);
        assert!(t.join().unwrap());
    }
}
