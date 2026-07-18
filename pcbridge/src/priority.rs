//! Hand-written kernel32 bindings for anti-starvation priority armor.
//!
//! When a fullscreen game has input focus, Windows' scheduler starves
//! normal-priority background processes, which manifests as audible
//! crackling in the captured/forwarded audio. Manually bumping pcbridge.exe
//! and adb.exe to HIGH_PRIORITY_CLASS fixes it; this module bakes that fix
//! into the process itself so it survives restarts instead of needing to be
//! reapplied by hand every time. Same philosophy as mmcss.rs: best-effort,
//! log once, never fail the caller.

use std::ffi::c_void;
use std::sync::Mutex;

const HIGH_PRIORITY_CLASS: u32 = 0x0000_0080;
const TH32CS_SNAPPROCESS: u32 = 0x0000_0002;
const PROCESS_SET_INFORMATION: u32 = 0x0200;
const INVALID_HANDLE_VALUE: isize = -1;
const MAX_PATH: usize = 260;

#[repr(C)]
struct ProcessEntry32W {
    dw_size: u32,
    cnt_usage: u32,
    th32_process_id: u32,
    th32_default_heap_id: usize,
    th32_module_id: u32,
    cnt_threads: u32,
    th32_parent_process_id: u32,
    pc_pri_class_base: i32,
    dw_flags: u32,
    sz_exe_file: [u16; MAX_PATH],
}

#[link(name = "kernel32")]
extern "system" {
    fn GetCurrentProcess() -> *mut c_void;
    fn SetPriorityClass(h_process: *mut c_void, dw_priority_class: u32) -> i32;
    fn CreateToolhelp32Snapshot(dw_flags: u32, th32_process_id: u32) -> *mut c_void;
    fn Process32FirstW(h_snapshot: *mut c_void, lppe: *mut ProcessEntry32W) -> i32;
    fn Process32NextW(h_snapshot: *mut c_void, lppe: *mut ProcessEntry32W) -> i32;
    fn CloseHandle(h_object: *mut c_void) -> i32;
    fn OpenProcess(dw_desired_access: u32, b_inherit_handle: i32, dw_process_id: u32) -> *mut c_void;
}

/// Raise the calling (pcbridge) process itself to High priority. Call once
/// at startup, before the capture/network threads get going. Best-effort: a
/// failure is logged and otherwise non-fatal, exactly like MMCSS
/// registration - pcbridge keeps running at default priority either way.
pub fn raise_own_priority() {
    let ok = unsafe { SetPriorityClass(GetCurrentProcess(), HIGH_PRIORITY_CLASS) };
    if ok == 0 {
        let err = std::io::Error::last_os_error();
        eprintln!(
            "priority: failed to raise own process to High ({err}); \
             continuing at default priority"
        );
    } else {
        eprintln!("priority: own process raised to High");
    }
}

// Remembers which adb.exe PIDs we've already raised. `raise_adb_priority`
// is called after every `run_adb_forward` invocation, which includes the 1s
// reconnect-retry loop while disconnected - without this, a stalled
// reconnect would otherwise log "raised N adb process(es)" once per second
// forever. Only log when the raised set actually changes (new adb.exe
// spawned, old one gone, etc.).
static RAISED_ADB_PIDS: Mutex<Vec<u32>> = Mutex::new(Vec::new());

/// Find every running `adb.exe` process (case-insensitive match on the exe
/// name) and raise it to High priority. Returns the count successfully
/// raised in this call. Individual failures (e.g. access denied opening a
/// process we don't own) are ignored silently - this is best-effort, not a
/// correctness requirement.
pub fn raise_adb_priority() -> usize {
    let pids = find_adb_pids();
    let mut raised_now = Vec::with_capacity(pids.len());

    for pid in pids {
        let handle = unsafe { OpenProcess(PROCESS_SET_INFORMATION, 0, pid) };
        if handle.is_null() {
            continue;
        }
        let ok = unsafe { SetPriorityClass(handle, HIGH_PRIORITY_CLASS) };
        unsafe { CloseHandle(handle) };
        if ok != 0 {
            raised_now.push(pid);
        }
    }

    let count = raised_now.len();

    if count > 0 {
        let mut prev = RAISED_ADB_PIDS.lock().unwrap();
        let mut sorted_prev = prev.clone();
        let mut sorted_now = raised_now.clone();
        sorted_prev.sort_unstable();
        sorted_now.sort_unstable();
        if sorted_prev != sorted_now {
            eprintln!("priority: raised {count} adb process(es) to High");
            *prev = raised_now;
        }
    }

    count
}

fn find_adb_pids() -> Vec<u32> {
    let mut pids = Vec::new();

    let snapshot = unsafe { CreateToolhelp32Snapshot(TH32CS_SNAPPROCESS, 0) };
    if snapshot.is_null() || snapshot as isize == INVALID_HANDLE_VALUE {
        return pids;
    }

    let mut entry: ProcessEntry32W = unsafe { std::mem::zeroed() };
    entry.dw_size = std::mem::size_of::<ProcessEntry32W>() as u32;

    let mut has_entry = unsafe { Process32FirstW(snapshot, &mut entry) };
    while has_entry != 0 {
        if exe_name_is(&entry.sz_exe_file, "adb.exe") {
            pids.push(entry.th32_process_id);
        }
        has_entry = unsafe { Process32NextW(snapshot, &mut entry) };
    }

    unsafe { CloseHandle(snapshot) };
    pids
}

/// Case-insensitive compare of a NUL-terminated wide exe-name buffer against
/// an ASCII target like "adb.exe".
fn exe_name_is(wide: &[u16], target: &str) -> bool {
    let len = wide.iter().position(|&c| c == 0).unwrap_or(wide.len());
    let name = String::from_utf16_lossy(&wide[..len]);
    name.eq_ignore_ascii_case(target)
}
