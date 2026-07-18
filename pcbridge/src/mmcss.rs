//! Minimal hand-written binding to `AvSetMmThreadCharacteristicsW` (avrt.dll)
//! so the capture callback thread and the network sender thread can ask the
//! Windows Multimedia Class Scheduler Service for "Pro Audio" priority.
//! This reduces the odds of the scheduler starving either thread long enough
//! to build up latency. Best-effort: on failure we log and continue exactly
//! as before (no MMCSS boost), since correctness never depends on this.

use std::ffi::c_void;

#[link(name = "avrt")]
extern "system" {
    // HANDLE AvSetMmThreadCharacteristicsW(LPCWSTR TaskName, LPDWORD TaskIndex);
    // Returns NULL on failure (query with GetLastError via io::Error::last_os_error).
    fn AvSetMmThreadCharacteristicsW(task_name: *const u16, task_index: *mut u32) -> *mut c_void;
}

/// Register the *calling* thread with MMCSS under the "Pro Audio" task.
/// `thread_label` is only used for logging (e.g. "capture", "network sender").
/// Logs success/failure exactly once (call it exactly once per thread, on
/// first use). Never panics; a failure just means the thread keeps running
/// at its default priority.
pub fn register_pro_audio(thread_label: &str) {
    // UTF-16, NUL-terminated, as required by the *W API.
    let wide: Vec<u16> = "Pro Audio\0".encode_utf16().collect();
    let mut task_index: u32 = 0;

    let handle = unsafe { AvSetMmThreadCharacteristicsW(wide.as_ptr(), &mut task_index) };

    if handle.is_null() {
        let err = std::io::Error::last_os_error();
        eprintln!(
            "MMCSS: '{thread_label}' thread failed to register as Pro Audio ({err}); \
             continuing without MMCSS boost"
        );
    } else {
        eprintln!(
            "MMCSS: '{thread_label}' thread registered as Pro Audio (task index {task_index})"
        );
    }
    // Intentionally not calling AvRevertMmThreadCharacteristics: both threads
    // live for the process lifetime (same pattern as the rest of M0/M1 - no
    // graceful shutdown path yet), so the OS reclaims this on process exit.
}
