//! Native Windows ConPTY (Pseudo Console) wrapper using dynamic `kernel32.dll` symbol lookup.
//!
//! Dynamically resolving `CreatePseudoConsole`, `ResizePseudoConsole`, and `ClosePseudoConsole`
//! avoids load-time crashes on pre-1809 Windows builds while returning a clear, actionable
//! `ErrorKind::Unsupported` error if a caller explicitly requests `tty=true` on such a host.

use std::fs::File;
use std::io;
use std::os::windows::io::AsRawHandle;
use std::sync::{Mutex, OnceLock};

use windows_sys::core::HRESULT;
use windows_sys::Win32::Foundation::HANDLE;
use windows_sys::Win32::System::Console::{COORD, HPCON};
use windows_sys::Win32::System::LibraryLoader::{GetModuleHandleW, GetProcAddress};

use crate::os_pipe;

/// Default ConPTY terminal width in columns.
pub const DEFAULT_CONPTY_COLS: u16 = 120;
/// Default ConPTY terminal height in rows.
pub const DEFAULT_CONPTY_ROWS: u16 = 30;

type CreatePseudoConsoleFn = unsafe extern "system" fn(
    size: COORD,
    hinput: HANDLE,
    houtput: HANDLE,
    dwflags: u32,
    phpc: *mut HPCON,
) -> HRESULT;
type ResizePseudoConsoleFn = unsafe extern "system" fn(hpc: HPCON, size: COORD) -> HRESULT;
type ClosePseudoConsoleFn = unsafe extern "system" fn(hpc: HPCON);

#[derive(Clone, Copy)]
struct ConPtyApi {
    create: CreatePseudoConsoleFn,
    resize: ResizePseudoConsoleFn,
    close: ClosePseudoConsoleFn,
}

fn load_api() -> Result<&'static ConPtyApi, io::Error> {
    static API: OnceLock<Result<ConPtyApi, String>> = OnceLock::new();
    let res =
        API.get_or_init(|| unsafe {
            let wide = crate::to_wide_null("kernel32.dll");
            let module = GetModuleHandleW(wide.as_ptr());
            if module.is_null() {
                return Err(
                    "failed to load kernel32.dll while resolving Windows ConPTY APIs".to_string(),
                );
            }

            let create_ptr = GetProcAddress(module, c"CreatePseudoConsole".as_ptr().cast());
            let resize_ptr = GetProcAddress(module, c"ResizePseudoConsole".as_ptr().cast());
            let close_ptr = GetProcAddress(module, c"ClosePseudoConsole".as_ptr().cast());

            let (Some(create), Some(resize), Some(close)) = (create_ptr, resize_ptr, close_ptr)
            else {
                return Err(
                    "Windows ConPTY (CreatePseudoConsole) is not available on this Windows build; \
                 requires Windows 10 1809 (build 17763) or later"
                        .to_string(),
                );
            };

            Ok(ConPtyApi {
                create: std::mem::transmute::<
                    unsafe extern "system" fn() -> isize,
                    CreatePseudoConsoleFn,
                >(create),
                resize: std::mem::transmute::<
                    unsafe extern "system" fn() -> isize,
                    ResizePseudoConsoleFn,
                >(resize),
                close: std::mem::transmute::<
                    unsafe extern "system" fn() -> isize,
                    ClosePseudoConsoleFn,
                >(close),
            })
        });

    match res {
        Ok(api) => Ok(api),
        Err(msg) => Err(io::Error::new(io::ErrorKind::Unsupported, msg.clone())),
    }
}

/// Checks whether the host Windows build exports the ConPTY APIs (`CreatePseudoConsole`,
/// `ResizePseudoConsole`, `ClosePseudoConsole`).
pub fn check_available() -> io::Result<()> {
    load_api().map(|_| ())
}

/// Validates ConPTY dimensions and converts them to a Win32 `COORD`.
pub fn validate_size(cols: u16, rows: u16) -> io::Result<COORD> {
    if cols == 0 || rows == 0 || cols > i16::MAX as u16 || rows > i16::MAX as u16 {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            format!(
                "invalid terminal size {cols}x{rows}: cols and rows must be between 1 and {}",
                i16::MAX
            ),
        ));
    }
    Ok(COORD {
        X: cols as i16,
        Y: rows as i16,
    })
}

/// Owned Windows ConPTY (`HPCON`) handle with thread-safe resize and idempotent close.
///
/// # Deadlock safety
/// On Windows, `ClosePseudoConsole` can block if the output pipe buffer is full and nobody is
/// draining the parent's output read handle. Always keep the output reader draining (or drop the
/// output read handle) before calling [`PseudoConsole::close`] or dropping the last reference.
pub struct PseudoConsole {
    api: &'static ConPtyApi,
    handle: Mutex<Option<HPCON>>,
}

unsafe impl Send for PseudoConsole {}
unsafe impl Sync for PseudoConsole {}

impl PseudoConsole {
    /// Creates a new ConPTY of size `cols x rows` and returns `(pty, input_writer, output_reader)`.
    ///
    /// The ConPTY-side pipe ends are closed immediately after `CreatePseudoConsole` succeeds so
    /// the parent only retains `input_writer` and `output_reader`, ensuring `output_reader` sees
    /// EOF when [`PseudoConsole::close`] is called.
    pub fn new(cols: u16, rows: u16) -> io::Result<(Self, File, File)> {
        let api = load_api()?;
        let size = validate_size(cols, rows)?;

        let (pty_in_read, pty_in_write) = os_pipe::pipe()?;
        let (pty_out_read, pty_out_write) = os_pipe::pipe()?;

        let in_file = pty_in_read.into_file();
        let out_file = pty_out_write.into_file();

        let mut hpc: HPCON = 0;
        let hr = unsafe {
            (api.create)(
                size,
                in_file.as_raw_handle() as HANDLE,
                out_file.as_raw_handle() as HANDLE,
                0,
                &mut hpc,
            )
        };

        // Close the ConPTY-side pipe ends immediately; conhost holds its own references.
        drop(in_file);
        drop(out_file);

        if hr < 0 || hpc == 0 {
            return Err(hresult_to_io_error("CreatePseudoConsole", hr));
        }

        Ok((
            Self {
                api,
                handle: Mutex::new(Some(hpc)),
            },
            pty_in_write.into_file(),
            pty_out_read.into_file(),
        ))
    }

    /// Returns the raw `HPCON` handle for `PROC_THREAD_ATTRIBUTE_PSEUDOCONSOLE`, if still open.
    pub(crate) fn raw_handle(&self) -> io::Result<HPCON> {
        self.handle
            .lock()
            .unwrap()
            .ok_or_else(|| io::Error::new(io::ErrorKind::BrokenPipe, "pseudoconsole is closed"))
    }

    /// Resizes the pseudoconsole to `cols x rows` via `ResizePseudoConsole`.
    pub fn resize(&self, cols: u16, rows: u16) -> io::Result<()> {
        let size = validate_size(cols, rows)?;
        let guard = self.handle.lock().unwrap();
        let Some(hpc) = *guard else {
            return Err(io::Error::new(
                io::ErrorKind::BrokenPipe,
                "pseudoconsole is closed",
            ));
        };
        let hr = unsafe { (self.api.resize)(hpc, size) };
        if hr < 0 {
            return Err(hresult_to_io_error("ResizePseudoConsole", hr));
        }
        Ok(())
    }

    /// Closes the pseudoconsole handle if still open. Safe to call multiple times.
    pub fn close(&self) {
        let hpc = self.handle.lock().unwrap().take();
        if let Some(hpc) = hpc {
            unsafe {
                (self.api.close)(hpc);
            }
        }
    }
}

impl Drop for PseudoConsole {
    fn drop(&mut self) {
        self.close();
    }
}

fn hresult_to_io_error(op: &str, hr: HRESULT) -> io::Error {
    let os_err = io::Error::from_raw_os_error(hr);
    io::Error::new(
        os_err.kind(),
        format!("{op} failed (HRESULT 0x{:08X}): {os_err}", hr as u32),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn validate_size_accepts_bounds_and_rejects_invalid() {
        let ok = validate_size(120, 30).unwrap();
        assert_eq!(ok.X, 120);
        assert_eq!(ok.Y, 30);

        let min = validate_size(1, 1).unwrap();
        assert_eq!(min.X, 1);
        assert_eq!(min.Y, 1);

        let max = validate_size(i16::MAX as u16, i16::MAX as u16).unwrap();
        assert_eq!(max.X, i16::MAX);
        assert_eq!(max.Y, i16::MAX);

        for (c, r) in [(0, 30), (120, 0), (0, 0), (32768, 30), (120, 40000)] {
            match validate_size(c, r) {
                Err(err) => assert_eq!(err.kind(), io::ErrorKind::InvalidInput, "{c}x{r}"),
                Ok(_) => panic!("expected invalid size error for {c}x{r}"),
            }
        }
    }

    #[test]
    fn pseudoconsole_creates_resizes_and_closes_cleanly() {
        check_available().expect("Windows 10 1809+ should expose ConPTY");
        let (pty, input, output) = PseudoConsole::new(100, 30).expect("create ConPTY");
        pty.resize(132, 42).expect("resize ConPTY");
        assert!(pty.resize(0, 42).is_err());
        drop(input);
        drop(output);
        pty.close();
        // Closing again is a safe no-op; resizing after close returns BrokenPipe.
        pty.close();
        let err = pty.resize(80, 24).unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::BrokenPipe);
    }
}
