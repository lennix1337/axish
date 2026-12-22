use std::fs::Metadata;
use std::os::windows::fs::MetadataExt;
use std::ptr;

use windows_sys::Win32::Foundation::{FILETIME, SYSTEMTIME};
use windows_sys::Win32::System::Time::{FileTimeToSystemTime, SystemTimeToTzSpecificLocalTime};

/// When the file changed, in the time zone of the user: `2026-12-19 15:27`.
pub fn modified(meta: &Metadata) -> String {
    let ticks = meta.last_write_time();
    let time = FILETIME {
        dwLowDateTime: ticks as u32,
        dwHighDateTime: (ticks >> 32) as u32,
    };
    // SAFETY: both calls only read and write the structures given here.
    let local = unsafe {
        let mut utc: SYSTEMTIME = std::mem::zeroed();
        let mut local: SYSTEMTIME = std::mem::zeroed();
        FileTimeToSystemTime(&time, &mut utc);
        SystemTimeToTzSpecificLocalTime(ptr::null(), &utc, &mut local);
        local
    };
    format!(
        "{:04}-{:02}-{:02} {:02}:{:02}",
        local.wYear, local.wMonth, local.wDay, local.wHour, local.wMinute
    )
}
