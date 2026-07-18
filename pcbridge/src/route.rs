//! Hand-written COM bindings for the `--route` feature: switch the Windows
//! default render (output) endpoint to the device pcbridge is capturing
//! from, remembering the previous default so it can be restored later.
//!
//! Two COM interfaces are involved, both accessed as raw `*mut c_void`
//! object pointers with a manually-defined vtable layout (same
//! extern-binding philosophy as mmcss.rs/priority.rs, just applied to COM
//! instead of plain DLL exports):
//!
//! - `IMMDeviceEnumerator` (documented public API, mmdeviceapi.h): used to
//!   enumerate active render endpoints (id + friendly name) and to look up
//!   the current default endpoint before we change it.
//! - `IPolicyConfig` (undocumented but stable, used by every third-party
//!   default-device-switcher tool - NirCmd, EarTrumpet, AudioDeviceCmdlets,
//!   etc.): the only public-ish way to actually *set* the default render
//!   endpoint. CLSID/IID and the `SetDefaultEndpoint` vtable slot (index 13,
//!   i.e. the 11th interface method after the 3 IUnknown methods) were
//!   cross-checked against two independent reference sources before writing
//!   this: the widely-mirrored `PolicyConfig.h` (e.g.
//!   github.com/tartakynov/audioswitch) and the `com-policy-config` Rust
//!   crate (github.com/sidit77/com-policy-config), which exists specifically
//!   to bind this interface. Both agree on the method order used below.
//!
//! Vtable structs below only declare fields up through the last method we
//! actually call; earlier unused methods are kept as placeholders purely to
//! preserve the correct byte offset of the methods we do call (dead_code
//! warnings on those placeholder fields are expected and suppressed).

use std::ffi::c_void;
use std::sync::Mutex;

#[repr(C)]
#[derive(Clone, Copy)]
struct Guid {
    data1: u32,
    data2: u16,
    data3: u16,
    data4: [u8; 8],
}

const fn guid(data1: u32, data2: u16, data3: u16, data4: [u8; 8]) -> Guid {
    Guid { data1, data2, data3, data4 }
}

const CLSID_MM_DEVICE_ENUMERATOR: Guid =
    guid(0xBCDE0395, 0xE52F, 0x467C, [0x8E, 0x3D, 0xC4, 0x57, 0x92, 0x91, 0x69, 0x2E]);
const IID_IMM_DEVICE_ENUMERATOR: Guid =
    guid(0xA95664D2, 0x9614, 0x4F35, [0xA7, 0x46, 0xDE, 0x8D, 0xB6, 0x36, 0x17, 0xE6]);
// Note: IPropertyStore is obtained directly from IMMDevice::OpenPropertyStore
// (which returns it without a riid parameter), so its IID
// ({886D8EEB-8CF2-4446-8D02-CDBA1DBDCF99}) is never actually needed here.
const PKEY_DEVICE_FRIENDLY_NAME_FMTID: Guid =
    guid(0xA45C254E, 0xDF1C, 0x4EFD, [0x80, 0x20, 0x67, 0xD1, 0x46, 0xA8, 0x50, 0xE0]);
const PKEY_DEVICE_FRIENDLY_NAME_PID: u32 = 14;

const CLSID_POLICY_CONFIG: Guid =
    guid(0x870AF99C, 0x171D, 0x4F9E, [0xAF, 0x0D, 0xE6, 0x3D, 0xF4, 0x0C, 0x2B, 0xC9]);
const IID_IPOLICY_CONFIG: Guid =
    guid(0xF8679F50, 0x850A, 0x41CF, [0x9C, 0x72, 0x43, 0x0F, 0x29, 0x02, 0x90, 0xC8]);

const CLSCTX_INPROC_SERVER: u32 = 0x1;
const COINIT_APARTMENTTHREADED: u32 = 0x2;
const STGM_READ: u32 = 0x0;
const DEVICE_STATE_ACTIVE: u32 = 0x1;
const EDATAFLOW_ERENDER: i32 = 0;
const EROLE_ECONSOLE: i32 = 0;
const EROLE_EMULTIMEDIA: i32 = 1;
const VT_LPWSTR: u16 = 31;

#[repr(C)]
struct PropertyKey {
    fmtid: Guid,
    pid: u32,
}

/// Layout-compatible stand-in for PROPVARIANT: 8-byte header (vt + 3
/// reserved WORDs) + 16 bytes for the union (matches the real struct's
/// size, largest union member is DECIMAL at 16 bytes). We only ever
/// populate/read the VT_LPWSTR case (a pointer in the first 8 union bytes).
#[repr(C)]
struct PropVariant {
    vt: u16,
    reserved1: u16,
    reserved2: u16,
    reserved3: u16,
    ptr_val: usize,
    _pad: [u8; 8],
}

#[repr(C)]
struct IUnknownVtbl {
    query_interface: unsafe extern "system" fn(*mut c_void, *const Guid, *mut *mut c_void) -> i32,
    add_ref: unsafe extern "system" fn(*mut c_void) -> u32,
    release: unsafe extern "system" fn(*mut c_void) -> u32,
}

#[allow(dead_code)]
#[repr(C)]
struct ImmDeviceEnumeratorVtbl {
    query_interface: unsafe extern "system" fn(*mut c_void, *const Guid, *mut *mut c_void) -> i32,
    add_ref: unsafe extern "system" fn(*mut c_void) -> u32,
    release: unsafe extern "system" fn(*mut c_void) -> u32,
    enum_audio_endpoints:
        unsafe extern "system" fn(*mut c_void, i32, u32, *mut *mut c_void) -> i32,
    get_default_audio_endpoint:
        unsafe extern "system" fn(*mut c_void, i32, i32, *mut *mut c_void) -> i32,
}

#[repr(C)]
struct ImmDeviceCollectionVtbl {
    query_interface: unsafe extern "system" fn(*mut c_void, *const Guid, *mut *mut c_void) -> i32,
    add_ref: unsafe extern "system" fn(*mut c_void) -> u32,
    release: unsafe extern "system" fn(*mut c_void) -> u32,
    get_count: unsafe extern "system" fn(*mut c_void, *mut u32) -> i32,
    item: unsafe extern "system" fn(*mut c_void, u32, *mut *mut c_void) -> i32,
}

#[allow(dead_code)]
#[repr(C)]
struct ImmDeviceVtbl {
    query_interface: unsafe extern "system" fn(*mut c_void, *const Guid, *mut *mut c_void) -> i32,
    add_ref: unsafe extern "system" fn(*mut c_void) -> u32,
    release: unsafe extern "system" fn(*mut c_void) -> u32,
    // Unused placeholder, kept only to preserve the vtable slot offset of
    // the methods below it.
    activate: unsafe extern "system" fn(*mut c_void, *const Guid, u32, *mut c_void, *mut *mut c_void) -> i32,
    open_property_store: unsafe extern "system" fn(*mut c_void, u32, *mut *mut c_void) -> i32,
    get_id: unsafe extern "system" fn(*mut c_void, *mut *mut u16) -> i32,
}

#[allow(dead_code)]
#[repr(C)]
struct IPropertyStoreVtbl {
    query_interface: unsafe extern "system" fn(*mut c_void, *const Guid, *mut *mut c_void) -> i32,
    add_ref: unsafe extern "system" fn(*mut c_void) -> u32,
    release: unsafe extern "system" fn(*mut c_void) -> u32,
    // Unused placeholders, kept only to preserve the vtable slot offset of
    // GetValue below.
    get_count: unsafe extern "system" fn(*mut c_void, *mut u32) -> i32,
    get_at: unsafe extern "system" fn(*mut c_void, u32, *mut PropertyKey) -> i32,
    get_value: unsafe extern "system" fn(*mut c_void, *const PropertyKey, *mut PropVariant) -> i32,
}

/// Verified against `PolicyConfig.h` (github.com/tartakynov/audioswitch) and
/// the `com-policy-config` Rust crate (github.com/sidit77/com-policy-config):
/// `SetDefaultEndpoint` is vtable slot 13 (11th interface method, after the
/// 3 IUnknown methods and 10 other IPolicyConfig methods). The 10 methods
/// before it are unused placeholders here purely to hold that offset.
#[allow(dead_code)]
#[repr(C)]
struct IPolicyConfigVtbl {
    query_interface: unsafe extern "system" fn(*mut c_void, *const Guid, *mut *mut c_void) -> i32,
    add_ref: unsafe extern "system" fn(*mut c_void) -> u32,
    release: unsafe extern "system" fn(*mut c_void) -> u32,
    get_mix_format: unsafe extern "system" fn(*mut c_void, *const u16, *mut *mut c_void) -> i32,
    get_device_format: unsafe extern "system" fn(*mut c_void, *const u16, i32, *mut *mut c_void) -> i32,
    reset_device_format: unsafe extern "system" fn(*mut c_void, *const u16) -> i32,
    set_device_format: unsafe extern "system" fn(*mut c_void, *const u16, *mut c_void, *mut c_void) -> i32,
    get_processing_period: unsafe extern "system" fn(*mut c_void, *const u16, i32, *mut i64, *mut i64) -> i32,
    set_processing_period: unsafe extern "system" fn(*mut c_void, *const u16, *mut i64) -> i32,
    get_share_mode: unsafe extern "system" fn(*mut c_void, *const u16, *mut c_void) -> i32,
    set_share_mode: unsafe extern "system" fn(*mut c_void, *const u16, *mut c_void) -> i32,
    get_property_value: unsafe extern "system" fn(*mut c_void, *const u16, *const PropertyKey, *mut PropVariant) -> i32,
    set_property_value: unsafe extern "system" fn(*mut c_void, *const u16, *const PropertyKey, *const PropVariant) -> i32,
    set_default_endpoint: unsafe extern "system" fn(*mut c_void, *const u16, i32) -> i32,
}

#[link(name = "ole32")]
extern "system" {
    fn CoInitializeEx(reserved: *mut c_void, co_init: u32) -> i32;
    fn CoUninitialize();
    fn CoCreateInstance(
        rclsid: *const Guid,
        unk_outer: *mut c_void,
        cls_context: u32,
        riid: *const Guid,
        ppv: *mut *mut c_void,
    ) -> i32;
    fn CoTaskMemFree(pv: *mut c_void);
    fn PropVariantClear(pvar: *mut PropVariant) -> i32;
}

#[link(name = "kernel32")]
extern "system" {
    fn SetConsoleCtrlHandler(handler: Option<unsafe extern "system" fn(u32) -> i32>, add: i32) -> i32;
}

/// RAII COM apartment guard. Every public entry point in this module opens
/// one of these first, since callers may run on threads we don't control
/// (the console-ctrl-handler callback runs on an OS-created thread that has
/// never touched COM). Balances CoInitializeEx/CoUninitialize correctly
/// even when COM was already initialized on this thread (S_FALSE case).
struct ComGuard {
    should_uninit: bool,
}

impl ComGuard {
    fn new() -> Self {
        let hr = unsafe { CoInitializeEx(std::ptr::null_mut(), COINIT_APARTMENTTHREADED) };
        ComGuard { should_uninit: hr >= 0 }
    }
}

impl Drop for ComGuard {
    fn drop(&mut self) {
        if self.should_uninit {
            unsafe { CoUninitialize() };
        }
    }
}

/// Zero-sized guard: restores the previous default output (if `--route`
/// changed it) when dropped. Belt-and-braces alongside the explicit
/// `restore_route()` call in `main()` - covers early `?` returns inside
/// `run_stream_mode`/`run_dump_mode`, which run normal Rust unwinding
/// (unlike `std::process::exit`, which skips destructors entirely).
pub struct RouteGuard;

impl Drop for RouteGuard {
    fn drop(&mut self) {
        restore_route();
    }
}

static PREVIOUS_DEFAULT_ENDPOINT_ID: Mutex<Option<String>> = Mutex::new(None);

unsafe fn vtbl<T>(obj: *mut c_void) -> *const T {
    *(obj as *const *const T)
}

unsafe fn com_release(obj: *mut c_void) {
    if obj.is_null() {
        return;
    }
    let vt = vtbl::<IUnknownVtbl>(obj);
    ((*vt).release)(obj);
}

unsafe fn com_create_instance(clsid: &Guid, iid: &Guid) -> Result<*mut c_void, String> {
    let mut out: *mut c_void = std::ptr::null_mut();
    let hr = CoCreateInstance(clsid, std::ptr::null_mut(), CLSCTX_INPROC_SERVER, iid, &mut out);
    if hr < 0 || out.is_null() {
        return Err(format!("CoCreateInstance failed (hr=0x{hr:08X})"));
    }
    Ok(out)
}

unsafe fn wstr_to_string(ptr: *const u16) -> String {
    if ptr.is_null() {
        return String::new();
    }
    let mut len = 0usize;
    while *ptr.add(len) != 0 {
        len += 1;
    }
    let slice = std::slice::from_raw_parts(ptr, len);
    String::from_utf16_lossy(slice)
}

/// Read the endpoint id (`IMMDevice::GetId`) and friendly name
/// (`PKEY_Device_FriendlyName` via `IMMDevice::OpenPropertyStore`) of an
/// `IMMDevice`. Does not release `device` - caller owns that.
unsafe fn device_id_and_name(device: *mut c_void) -> Result<(String, String), String> {
    let dvt = vtbl::<ImmDeviceVtbl>(device);

    let mut id_ptr: *mut u16 = std::ptr::null_mut();
    let hr = ((*dvt).get_id)(device, &mut id_ptr);
    if hr < 0 || id_ptr.is_null() {
        return Err(format!("IMMDevice::GetId failed (hr=0x{hr:08X})"));
    }
    let id = wstr_to_string(id_ptr);
    CoTaskMemFree(id_ptr as *mut c_void);

    let mut store: *mut c_void = std::ptr::null_mut();
    let hr = ((*dvt).open_property_store)(device, STGM_READ, &mut store);
    let name = if hr >= 0 && !store.is_null() {
        let svt = vtbl::<IPropertyStoreVtbl>(store);
        let key = PropertyKey {
            fmtid: PKEY_DEVICE_FRIENDLY_NAME_FMTID,
            pid: PKEY_DEVICE_FRIENDLY_NAME_PID,
        };
        let mut pv: PropVariant = std::mem::zeroed();
        let hr = ((*svt).get_value)(store, &key, &mut pv);
        let name = if hr >= 0 && pv.vt == VT_LPWSTR {
            wstr_to_string(pv.ptr_val as *const u16)
        } else {
            "<unknown>".to_string()
        };
        PropVariantClear(&mut pv);
        com_release(store);
        name
    } else {
        "<unknown>".to_string()
    };

    Ok((id, name))
}

unsafe fn get_device_enumerator() -> Result<*mut c_void, String> {
    com_create_instance(&CLSID_MM_DEVICE_ENUMERATOR, &IID_IMM_DEVICE_ENUMERATOR)
        .map_err(|e| format!("failed to create IMMDeviceEnumerator: {e}"))
}

/// Enumerate active render (output) endpoints as (endpoint id, friendly
/// name) pairs.
unsafe fn enum_active_render_endpoints(enumerator: *mut c_void) -> Result<Vec<(String, String)>, String> {
    let evt = vtbl::<ImmDeviceEnumeratorVtbl>(enumerator);
    let mut collection: *mut c_void = std::ptr::null_mut();
    let hr = ((*evt).enum_audio_endpoints)(enumerator, EDATAFLOW_ERENDER, DEVICE_STATE_ACTIVE, &mut collection);
    if hr < 0 || collection.is_null() {
        return Err(format!("IMMDeviceEnumerator::EnumAudioEndpoints failed (hr=0x{hr:08X})"));
    }

    let cvt = vtbl::<ImmDeviceCollectionVtbl>(collection);
    let mut count: u32 = 0;
    ((*cvt).get_count)(collection, &mut count);

    let mut result = Vec::with_capacity(count as usize);
    for i in 0..count {
        let mut device: *mut c_void = std::ptr::null_mut();
        let hr = ((*cvt).item)(collection, i, &mut device);
        if hr < 0 || device.is_null() {
            continue;
        }
        if let Ok(pair) = device_id_and_name(device) {
            result.push(pair);
        }
        com_release(device);
    }

    com_release(collection);
    Ok(result)
}

/// The current default render endpoint for `role` as (endpoint id, friendly
/// name).
unsafe fn get_default_render_endpoint(enumerator: *mut c_void, role: i32) -> Result<(String, String), String> {
    let evt = vtbl::<ImmDeviceEnumeratorVtbl>(enumerator);
    let mut device: *mut c_void = std::ptr::null_mut();
    let hr = ((*evt).get_default_audio_endpoint)(enumerator, EDATAFLOW_ERENDER, role, &mut device);
    if hr < 0 || device.is_null() {
        return Err(format!("IMMDeviceEnumerator::GetDefaultAudioEndpoint failed (hr=0x{hr:08X})"));
    }
    let pair = device_id_and_name(device);
    com_release(device);
    pair
}

unsafe fn set_default_endpoint_both_roles(policy: *mut c_void, endpoint_id: &str) -> Result<(), String> {
    let pvt = vtbl::<IPolicyConfigVtbl>(policy);
    let wide: Vec<u16> = endpoint_id.encode_utf16().chain(std::iter::once(0)).collect();
    let hr_console = ((*pvt).set_default_endpoint)(policy, wide.as_ptr(), EROLE_ECONSOLE);
    let hr_multimedia = ((*pvt).set_default_endpoint)(policy, wide.as_ptr(), EROLE_EMULTIMEDIA);
    if hr_console < 0 || hr_multimedia < 0 {
        return Err(format!(
            "IPolicyConfig::SetDefaultEndpoint failed (console hr=0x{hr_console:08X}, multimedia hr=0x{hr_multimedia:08X})"
        ));
    }
    Ok(())
}

/// Switch the Windows default render endpoint (Console + Multimedia roles)
/// to the first active output device whose friendly name contains
/// `name_substring` (case-insensitive). Remembers the previous eConsole
/// default so `restore_route()` can put it back later. Safe to call more
/// than once (e.g. after a capture-stream rebuild) - only the *first*
/// successful call records the previous default, so a later call can't
/// clobber the original pre-pcbridge default with pcbridge's own routed
/// device.
pub fn apply_route(name_substring: &str) -> Result<(), String> {
    unsafe {
        let _com = ComGuard::new();
        let enumerator = get_device_enumerator()?;

        let endpoints = match enum_active_render_endpoints(enumerator) {
            Ok(e) => e,
            Err(e) => {
                com_release(enumerator);
                return Err(e);
            }
        };

        let needle = name_substring.to_lowercase();
        let target = endpoints
            .iter()
            .find(|(_, name)| name.to_lowercase().contains(&needle))
            .cloned();

        let (target_id, target_name) = match target {
            Some(pair) => pair,
            None => {
                com_release(enumerator);
                return Err(format!(
                    "--route: no active render endpoint matching '{name_substring}' found"
                ));
            }
        };

        let previous = get_default_render_endpoint(enumerator, EROLE_ECONSOLE).ok();
        com_release(enumerator);

        let policy = com_create_instance(&CLSID_POLICY_CONFIG, &IID_IPOLICY_CONFIG)
            .map_err(|e| format!("failed to create IPolicyConfig: {e}"))?;
        let set_result = set_default_endpoint_both_roles(policy, &target_id);
        com_release(policy);
        set_result?;

        {
            let mut guard = PREVIOUS_DEFAULT_ENDPOINT_ID.lock().unwrap();
            if guard.is_none() {
                if let Some((prev_id, prev_name)) = &previous {
                    eprintln!(
                        "--route: switched Windows default output (Console+Multimedia) from \"{prev_name}\" to \"{target_name}\"; will restore on exit"
                    );
                    *guard = Some(prev_id.clone());
                } else {
                    eprintln!(
                        "--route: switched Windows default output (Console+Multimedia) to \"{target_name}\"; could not determine the previous default, so it will not be restored on exit"
                    );
                }
            } else {
                eprintln!(
                    "--route: switched Windows default output (Console+Multimedia) to \"{target_name}\""
                );
            }
        }

        Ok(())
    }
}

/// Restore the previous default render endpoint remembered by `apply_route`,
/// if any. Idempotent (safe to call multiple times, from multiple exit
/// paths, and even if `apply_route` never succeeded - it's just a no-op
/// then). This is the function the Ctrl+C handler, the `RouteGuard` drop
/// path, and `main()`'s fatal-error path all call.
pub fn restore_route() {
    let previous_id = PREVIOUS_DEFAULT_ENDPOINT_ID.lock().unwrap().take();
    let Some(previous_id) = previous_id else {
        return;
    };

    unsafe {
        let _com = ComGuard::new();
        let policy = match com_create_instance(&CLSID_POLICY_CONFIG, &IID_IPOLICY_CONFIG) {
            Ok(p) => p,
            Err(e) => {
                eprintln!("--route: failed to restore previous default output: {e}");
                return;
            }
        };
        let result = set_default_endpoint_both_roles(policy, &previous_id);
        com_release(policy);
        match result {
            Ok(()) => eprintln!("--route: restored previous default output"),
            Err(e) => eprintln!("--route: failed to restore previous default output: {e}"),
        }
    }
}

unsafe extern "system" fn console_ctrl_handler(ctrl_type: u32) -> i32 {
    eprintln!(
        "--route: received console control event {ctrl_type}; restoring previous default output before exit"
    );
    restore_route();
    0 // FALSE: don't claim we fully handled it, let normal termination proceed.
}

/// Install the Ctrl+C / console-close handler so `--route` restores the
/// previous default output on a signaled shutdown. A hard kill (Task
/// Manager "End task", `taskkill /F`, power loss) never delivers any
/// console control event and bypasses this entirely - the routed device
/// stays the Windows default until changed by hand. Documented in --help.
pub fn install_ctrl_handler() {
    let ok = unsafe { SetConsoleCtrlHandler(Some(console_ctrl_handler), 1) };
    if ok == 0 {
        let err = std::io::Error::last_os_error();
        eprintln!(
            "--route: failed to install console ctrl handler ({err}); Ctrl+C will not restore the previous default output"
        );
    }
}
