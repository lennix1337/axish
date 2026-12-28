use std::ffi::OsStr;
use std::os::windows::ffi::OsStrExt;

pub mod conpty;
pub mod dir_watch;
pub mod file_cache;
pub mod job;
pub mod lock;
pub mod memory;
pub mod os_pipe;
pub mod pipe;
pub mod runner;
pub mod spill;
pub mod thread;
pub mod time;

pub use spill::{SpillBuffer, SpillReader, DEFAULT_SPILL_MAX_BYTES, DEFAULT_SPILL_RAM_THRESHOLD};

pub fn close_file(file: std::fs::File) -> std::io::Result<()> {
    use std::os::windows::io::IntoRawHandle;
    use windows_sys::Win32::Foundation::CloseHandle;

    let handle = file.into_raw_handle();
    // SAFETY: into_raw_handle transfers ownership of this valid file handle.
    if unsafe { CloseHandle(handle) } == 0 {
        Err(std::io::Error::last_os_error())
    } else {
        Ok(())
    }
}

pub(crate) fn to_wide_null(s: impl AsRef<OsStr>) -> Vec<u16> {
    s.as_ref().encode_wide().chain(std::iter::once(0)).collect()
}

#[cfg(test)]
mod tests {
    use super::to_wide_null;
    use std::ffi::{OsStr, OsString};
    use std::os::windows::ffi::OsStringExt;
    use std::path::Path;

    #[test]
    fn to_wide_null_encodes_empty_string() {
        assert_eq!(to_wide_null(""), vec![0u16]);
    }

    #[test]
    fn to_wide_null_encodes_ascii_string() {
        assert_eq!(
            to_wide_null("NUL"),
            vec![b'N' as u16, b'U' as u16, b'L' as u16, 0]
        );
    }

    #[test]
    fn to_wide_null_encodes_non_ascii_and_surrogate_pairs() {
        // 'é' = U+00E9, '🦀' = U+1F980 -> UTF-16 surrogate pair 0xD83E, 0xDD80
        assert_eq!(
            to_wide_null("café🦀"),
            vec![
                b'c' as u16,
                b'a' as u16,
                b'f' as u16,
                0x00E9,
                0xD83E,
                0xDD80,
                0,
            ]
        );
    }

    #[test]
    fn to_wide_null_accepts_str_os_str_and_path() {
        let expected: Vec<u16> = r"C:\tmp\axish.txt"
            .encode_utf16()
            .chain(std::iter::once(0))
            .collect();
        let s: &str = r"C:\tmp\axish.txt";
        let os: &OsStr = OsStr::new(s);
        let path: &Path = Path::new(s);

        assert_eq!(to_wide_null(s), expected);
        assert_eq!(to_wide_null(os), expected);
        assert_eq!(to_wide_null(path), expected);
    }

    #[test]
    fn to_wide_null_preserves_arbitrary_utf16_code_units() {
        let raw = [0xD800u16, b'a' as u16, 0xDC00u16];
        let os = OsString::from_wide(&raw);
        assert_eq!(to_wide_null(os), vec![0xD800, b'a' as u16, 0xDC00, 0]);
    }
}
