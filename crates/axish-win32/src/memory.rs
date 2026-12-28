//! Gives memory that was freed back to the system.

use windows_sys::Win32::System::Memory::{
    GetProcessHeap, HeapCompact, HeapOptimizeResources, HeapSetInformation,
    SetProcessWorkingSetSizeEx,
};
use windows_sys::Win32::System::Threading::GetCurrentProcess;

/// `HEAP_OPTIMIZE_RESOURCES_INFORMATION` of `winnt.h`.
#[repr(C)]
struct OptimizeResources {
    version: u32,
    flags: u32,
}

/// For a process that goes idle: the heaps decommit what they cache, and the pages leave the
/// working set until they are touched again.
pub fn release_unused() {
    let information = OptimizeResources {
        version: 1,
        flags: 0,
    };
    // SAFETY: a null heap asks for all heaps, and the size is that of the structure passed. The
    // process heap and the current process are always valid; -1 for both sizes only trims.
    unsafe {
        HeapSetInformation(
            std::ptr::null_mut(),
            HeapOptimizeResources,
            (&raw const information).cast(),
            size_of_val(&information),
        );
        HeapCompact(GetProcessHeap(), 0);
        SetProcessWorkingSetSizeEx(GetCurrentProcess(), usize::MAX, usize::MAX, 0);
    }
}
