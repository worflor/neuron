// SPDX-FileCopyrightText: 2026 Woflo Labs
// SPDX-License-Identifier: GPL-3.0-or-later
// Additional permission: Neuron-Woflo exception; see repository-root LICENSE.md.

//! Windows HID transport via the Win32 API (windows-sys). Mirrors the proven approach:
//! open the control collection with dwDesiredAccess = 0 (Windows blocks `GENERIC_R/W` on a
//! mouse, but `HidD_Get/SetFeature` use `FILE_ANY_ACCESS` IOCTLs, so access=0 works).

use super::{wire_lock_for, DevicePath, HidDeviceInfo, Transport, WireLock};
use anyhow::{bail, Result};
use std::collections::BTreeMap;
use std::ffi::c_void;
use std::ptr;
use std::sync::{Arc, Mutex};
use windows_sys::core::GUID;
use windows_sys::Win32::Security::{
    AddAccessAllowedAce, CreateWellKnownSid, GetLengthSid, GetTokenInformation, InitializeAcl,
    InitializeSecurityDescriptor, IsValidSid, SetSecurityDescriptorDacl, TokenUser,
    WinBuiltinAdministratorsSid, WinLocalSystemSid, ACCESS_ALLOWED_ACE, ACL, ACL_REVISION,
    SECURITY_ATTRIBUTES, SECURITY_DESCRIPTOR, SECURITY_MAX_SID_SIZE, TOKEN_QUERY, TOKEN_USER,
};
use windows_sys::Win32::System::Threading::{
    CreateEventW, CreateMutexW, GetCurrentProcess, OpenProcessToken, ReleaseMutex, ResetEvent,
    MUTEX_ALL_ACCESS,
};
use windows_sys::Win32::Devices::DeviceAndDriverInstallation::{
    SetupDiDestroyDeviceInfoList, SetupDiEnumDeviceInterfaces, SetupDiGetClassDevsW,
    SetupDiGetDeviceInterfaceDetailW, DIGCF_DEVICEINTERFACE, DIGCF_PRESENT, HDEVINFO,
    SP_DEVICE_INTERFACE_DATA, SP_DEVICE_INTERFACE_DETAIL_DATA_W, SP_DEVINFO_DATA,
};
use windows_sys::Win32::Devices::HumanInterfaceDevice::{
    HidD_FreePreparsedData, HidD_GetAttributes, HidD_GetFeature, HidD_GetHidGuid,
    HidD_GetPreparsedData, HidD_GetProductString, HidD_GetSerialNumberString, HidD_SetFeature,
    HidP_Feature, HidP_GetButtonCaps, HidP_GetCaps, HidP_GetValueCaps, HidP_Input, HidP_Output,
    HIDD_ATTRIBUTES, HIDP_BUTTON_CAPS, HIDP_CAPS, HIDP_VALUE_CAPS,
};
use windows_sys::Win32::Devices::Properties::{
    DEVPKEY_Device_ContainerId, DEVPKEY_Device_InstanceId, DEVPROP_TYPE_GUID,
};
use windows_sys::Win32::Foundation::{CloseHandle, HANDLE, INVALID_HANDLE_VALUE};
use windows_sys::Win32::Storage::FileSystem::{
    CreateFileW, FILE_SHARE_READ, FILE_SHARE_WRITE, OPEN_EXISTING,
};

const HIDP_OK: i32 = 0x0011_0000; // HIDP_STATUS_SUCCESS
const GENERIC_READ_FLAG: u32 = 0x8000_0000; // GENERIC_READ — declared locally to dodge windows-sys path churn
const GENERIC_WRITE_FLAG: u32 = 0x4000_0000; // GENERIC_WRITE — output reports need it (WriteFile)
const FILE_FLAG_OVERLAPPED: u32 = 0x4000_0000; // async I/O flag (dwFlagsAndAttributes slot, not access)
const ERROR_IO_PENDING: u32 = 997; // ReadFile returned 0 but the overlapped op is in flight
const WAIT_OBJECT_0: u32 = 0; // WaitForSingleObject: the event signaled (read completed)
const WAIT_ABANDONED_0: u32 = 0x80; // WaitForSingleObject: mutex holder DIED — ownership transferred to us
const SECURITY_DESCRIPTOR_REVISION: u32 = 1; // the only revision Win32 has ever defined
/// Bounded wait for the cross-process wire mutex: a conversation legitimately holds ≤~600ms
/// worst-case (the ACK'd 60×10ms poll against a non-answering device), so 2s of waiting means the
/// foreign holder is wedged — proceed with only the process-local lock rather than deadlock a
/// user's command behind a hung process (see `super::WireLock`'s degradation rules).
const WIRE_OS_WAIT_MS: u32 = 2000;

// The Win32 OVERLAPPED control block for an async ReadFile. `Win32_System_IO` is NOT in this
// crate's windows-sys feature set (see Cargo.toml — frozen manifest), so the struct AND its
// helpers (CancelIo/GetOverlappedResult) are hand-declared here, exactly as `ReadFile` already is.
// Layout matches the Win32 `OVERLAPPED` (the Offset/OffsetHigh union arm — we never use Pointer).
#[repr(C)]
struct Overlapped {
    internal: usize,
    internal_high: usize,
    offset: u32,
    offset_high: u32,
    h_event: HANDLE,
}

// These aren't exported under this windows-sys feature set; declare them directly. They live in
// kernel32, which this crate already links (CreateFileW et al.), so the symbols resolve. (Same
// escape hatch the pre-existing `ReadFile` declaration uses.)
#[link(name = "kernel32")]
extern "system" {
    fn ReadFile(
        handle: HANDLE,
        buf: *mut c_void,
        len: u32,
        read: *mut u32,
        overlapped: *mut c_void,
    ) -> i32;
    fn WriteFile(
        handle: HANDLE,
        buf: *const c_void,
        len: u32,
        written: *mut u32,
        overlapped: *mut c_void,
    ) -> i32;
    fn WaitForSingleObject(handle: HANDLE, ms: u32) -> u32;
    fn CancelIo(handle: HANDLE) -> i32;
    fn GetOverlappedResult(
        handle: HANDLE,
        overlapped: *mut c_void,
        transferred: *mut u32,
        wait: i32,
    ) -> i32;
    fn GetLastError() -> u32;
}

/// One overlapped `ReadFile` against `handle`, bounded by `timeout_ms`. Shared by every read path
/// in this file (`WinHid::read_input`'s request/reply probe AND `WinHidReader::read`'s listener
/// loop) so the cancellation/lifetime contract is written and audited in exactly one place.
///
/// Returns `Ok(Some(n))` on a completed read, `Ok(None)` on timeout (nothing arrived in the
/// window — NOT an error), `Err` on a real I/O failure.
///
/// SAFETY / lifetime contract: `buf` and the stack-local `Overlapped` (`ov`) are both handed to
/// the kernel by pointer for the duration of the I/O, so NEITHER may be dropped, moved, or reused
/// while a read is in flight — that would be a use-after-free the kernel writes into after this
/// function has already returned. Every exit path below upholds this:
///   - `ReadFile` completes synchronously (`started != 0`): no I/O is pending — safe to return.
///   - `ReadFile` fails outright (`started == 0` and the error isn't `ERROR_IO_PENDING`): nothing
///     was queued — safe to return.
///   - The wait succeeds (`WAIT_OBJECT_0`): the event only signals when the kernel has finished
///     writing into `buf`/`ov` — the subsequent `GetOverlappedResult(..., wait=0)` is a
///     non-blocking formality to fetch the byte count, not a second wait.
///   - The wait TIMES OUT: this is the dangerous path — the kernel may still be about to write
///     into `buf`/`ov` at any instant. We call `CancelIo` (cancels I/O the CALLING THREAD issued
///     on this handle; both callers here issue and await from the same thread, so `CancelIo`
///     fully covers it — unlike `CancelIoEx`'s cross-thread cancel, unneeded here) and then
///     `GetOverlappedResult(..., wait=TRUE)`, which BLOCKS until the kernel confirms the I/O has
///     actually stopped (cancellation is asynchronous — `CancelIo` returning is not proof the op
///     is done). Only once that call returns do we close the event and return `Ok(None)`; only
///     then are `buf`/`ov` safe for the caller to drop or reuse. This holds even if the cancel
///     "fails" (e.g. the read had already completed the instant before `CancelIo` ran) —
///     `GetOverlappedResult(wait=TRUE)` still blocks until the kernel is done with the buffer
///     either way, so there is no path out of this function with I/O still pending.
///
/// A panic between `ReadFile` and this function's return would unwind through the same code path
/// (Rust doesn't skip drops/cleanup here — there IS no separate cleanup to skip, since this
/// function contains no early-return before the cancel-and-reap sequence completes; the only heap
/// object involved, `ev`, is a plain `HANDLE` closed on every exit, including the timeout path).
unsafe fn overlapped_read_timed(
    handle: HANDLE,
    ev: HANDLE,
    buf: &mut [u8],
    timeout_ms: u32,
) -> Result<Option<usize>> {
    if ResetEvent(ev) == 0 {
        let err = GetLastError();
        bail!("ResetEvent for overlapped read failed: {err}");
    }
    let mut ov: Overlapped = std::mem::zeroed();
    ov.h_event = ev;
    let mut got: u32 = 0;
    let ov_ptr = (&raw mut ov).cast::<c_void>();
    let started = ReadFile(
        handle,
        buf.as_mut_ptr().cast::<c_void>(),
        buf.len() as u32,
        &raw mut got,
        ov_ptr,
    );
    if started == 0 {
        let err = GetLastError();
        if err != ERROR_IO_PENDING {
            bail!("ReadFile (overlapped) failed: {err}");
        }
        // In flight: wait the caller's bounded patience.
        const WAIT_TIMEOUT: u32 = 0x0000_0102;
        let wait_rc = WaitForSingleObject(ev, timeout_ms);
        if wait_rc != WAIT_OBJECT_0 {
            let wait_err = if wait_rc != WAIT_TIMEOUT {
                Some(GetLastError())
            } else {
                None
            };
            // Cancel and REAP the op (so `buf`/`ov` are safe to drop) before returning —
            // a dangling overlapped read into this buffer is a use-after-free. `GetOverlappedResult`
            // with `wait=TRUE` blocks until the kernel confirms the cancellation actually landed.
            CancelIo(handle);
            let _ = GetOverlappedResult(handle, ov_ptr, &raw mut got, 1 /* bWait */);
            if let Some(code) = wait_err {
                bail!("WaitForSingleObject (overlapped read) failed: rc={wait_rc:#x}, err={code}");
            }
            return Ok(None);
        }
        if GetOverlappedResult(handle, ov_ptr, &raw mut got, 0) == 0 {
            let err = GetLastError();
            bail!("GetOverlappedResult (overlapped read) failed: {err}");
        }
    }
    Ok(Some(got as usize))
}

unsafe fn wide_from_ptr(p: *const u16, max_units: usize) -> Vec<u16> {
    let mut v = Vec::new();
    for i in 0..max_units {
        let c = *p.add(i);
        v.push(c);
        if c == 0 {
            return v;
        }
    }
    v.push(0);
    v
}

type ReportIdMaps = (BTreeMap<u8, u16>, BTreeMap<u8, u16>, BTreeMap<u8, u16>);

unsafe fn collect_report_ids(pp: isize, caps: &HIDP_CAPS) -> ReportIdMaps {
    let mut input_reports = BTreeMap::new();
    let mut output_reports = BTreeMap::new();
    let mut feature_reports = BTreeMap::new();
    for (report_type, button_count, value_count, byte_len, dest) in [
        (HidP_Input, caps.NumberInputButtonCaps, caps.NumberInputValueCaps, caps.InputReportByteLength, &mut input_reports),
        (HidP_Output, caps.NumberOutputButtonCaps, caps.NumberOutputValueCaps, caps.OutputReportByteLength, &mut output_reports),
        (HidP_Feature, caps.NumberFeatureButtonCaps, caps.NumberFeatureValueCaps, caps.FeatureReportByteLength, &mut feature_reports),
    ] {
        if byte_len == 0 {
            continue;
        }
        let mut n = button_count;
        if n > 0 {
            let mut buttons: Vec<HIDP_BUTTON_CAPS> = vec![std::mem::zeroed(); usize::from(n)];
            if HidP_GetButtonCaps(report_type, buttons.as_mut_ptr(), &raw mut n, pp) == HIDP_OK
                && usize::from(n) <= buttons.len()
            {
                for b in &buttons[..usize::from(n)] {
                    dest.entry(b.ReportID).or_insert(byte_len);
                }
            }
        }
        let mut n = value_count;
        if n > 0 {
            let mut values: Vec<HIDP_VALUE_CAPS> = vec![std::mem::zeroed(); usize::from(n)];
            if HidP_GetValueCaps(report_type, values.as_mut_ptr(), &raw mut n, pp) == HIDP_OK
                && usize::from(n) <= values.len()
            {
                for v in &values[..usize::from(n)] {
                    dest.entry(v.ReportID).or_insert(byte_len);
                }
            }
        }
    }
    (input_reports, output_reports, feature_reports)
}

struct QueriedHidDevice {
    info: HidDeviceInfo,
    serial: Option<String>,
    hid_meta: Option<super::research::Metadata>,
    report_map: Option<super::hid_schema::CompiledReportMap>,
}

unsafe fn query(path: &[u16]) -> Option<HidDeviceInfo> {
    query_with_serial_meta_and_map(path, false).map(|q| q.info)
}

unsafe fn query_with_serial_meta_and_map(
    path: &[u16],
    want_extras: bool,
) -> Option<QueriedHidDevice> {
    let h = CreateFileW(
        path.as_ptr(),
        0, // query only — works on protected mouse/keyboard collections
        FILE_SHARE_READ | FILE_SHARE_WRITE,
        ptr::null(),
        OPEN_EXISTING,
        0,
        ptr::null_mut(),
    );
    if h == INVALID_HANDLE_VALUE {
        return None;
    }
    let mut info = None;
    let mut attr: HIDD_ATTRIBUTES = std::mem::zeroed();
    attr.Size = std::mem::size_of::<HIDD_ATTRIBUTES>() as u32;
    if HidD_GetAttributes(h, &raw mut attr) != 0 {
        let mut pp: isize = 0; // PHIDP_PREPARSED_DATA is an opaque isize in windows-sys
        if HidD_GetPreparsedData(h, &raw mut pp) != 0 {
            let mut caps: HIDP_CAPS = std::mem::zeroed();
            if HidP_GetCaps(pp, &raw mut caps) == HIDP_OK {
                // Product string (IOCTL_HID_GET_PRODUCT_STRING is FILE_ANY_ACCESS, so it works
                // on this access-0 handle like Get/SetFeature). Best-effort: empty on failure.
                let mut prod = [0u16; 256];
                let product = if HidD_GetProductString(
                    h,
                    prod.as_mut_ptr().cast::<c_void>(),
                    (prod.len() * 2) as u32,
                ) != 0
                {
                    let end = prod.iter().position(|&c| c == 0).unwrap_or(prod.len());
                    String::from_utf16_lossy(&prod[..end]).trim().to_string()
                } else {
                    String::new()
                };
                let (input_reports, output_reports, feature_reports) = collect_report_ids(pp, &caps);
                let serial = query_serial(h);
                let (hid_meta, report_map) = if want_extras {
                    // Read kernel-cached preparsed HID caps/usages/collections (zero device I/O).
                    let mut meta = super::research::Metadata::unavailable();
                    let _ = super::research::windows::describe_preparsed(pp, &mut meta);
                    let m = (meta.source == super::research::DescriptorSource::WindowsHidParser)
                        .then_some(meta);
                    let rm = probe_report_map(pp, &caps);
                    (m, rm)
                } else {
                    (None, None)
                };
                info = Some(QueriedHidDevice {
                    info: HidDeviceInfo {
                        vid: attr.VendorID,
                        pid: attr.ProductID,
                        usage_page: caps.UsagePage,
                        usage: caps.Usage,
                        feature_len: caps.FeatureReportByteLength,
                        // The second wire surface's shape, from the SAME HIDP_CAPS the feature len comes
                        // from — a HID++ family recognizes its 7/20-byte output/input reports by these.
                        input_len: caps.InputReportByteLength,
                        output_len: caps.OutputReportByteLength,
                        input_reports,
                        output_reports,
                        feature_reports,
                        // `path` is the NUL-terminated wide buffer from `wide_from_ptr`; store it as the
                        // opaque key (NUL stripped) — `WinHid::open` re-adds it via `to_wide_nul`.
                        path: DevicePath::from_wide(path),
                        product,
                    },
                    serial,
                    hid_meta,
                    report_map,
                });
            }
            HidD_FreePreparsedData(pp);
        }
    }
    CloseHandle(h);
    info
}

pub fn enumerate() -> Result<Vec<HidDeviceInfo>> {
    let mut out = Vec::new();
    // SAFETY: All Win32 structs are zero-initialized with cbSize set before calls, buffers are
    // sized and aligned to SetupAPI requirements, and handles/HDEVINFO are released on all paths.
    unsafe {
        let mut guid: GUID = std::mem::zeroed();
        HidD_GetHidGuid(&raw mut guid);
        let set_raw = SetupDiGetClassDevsW(
            &raw const guid,
            ptr::null(),
            ptr::null_mut(),
            DIGCF_PRESENT | DIGCF_DEVICEINTERFACE,
        );
        if set_raw == -1 {
            // HDEVINFO is an isize here; failure is INVALID_HANDLE_VALUE (-1).
            bail!("SetupDiGetClassDevs failed");
        }
        let set_guard = DevInfoSet(set_raw);
        let set = set_guard.0;
        let mut idx = 0u32;
        loop {
            let mut ifa: SP_DEVICE_INTERFACE_DATA = std::mem::zeroed();
            ifa.cbSize = std::mem::size_of::<SP_DEVICE_INTERFACE_DATA>() as u32;
            if SetupDiEnumDeviceInterfaces(set, ptr::null_mut(), &raw const guid, idx, &raw mut ifa) == 0 {
                break;
            }
            idx += 1;

            let mut req = 0u32;
            SetupDiGetDeviceInterfaceDetailW(
                set,
                &raw const ifa,
                ptr::null_mut(),
                0,
                &raw mut req,
                ptr::null_mut(),
            );
            if (req as usize) < std::mem::size_of::<SP_DEVICE_INTERFACE_DETAIL_DATA_W>() {
                continue;
            }
            let mut buf = vec![0u32; (req as usize).div_ceil(std::mem::size_of::<u32>())];
            let detail = buf.as_mut_ptr().cast::<SP_DEVICE_INTERFACE_DETAIL_DATA_W>();
            // cbSize is the size of the fixed header: 8 on 64-bit, 6 on 32-bit.
            (*detail).cbSize = if cfg!(target_pointer_width = "64") {
                8
            } else {
                6
            };
            if SetupDiGetDeviceInterfaceDetailW(set, &raw const ifa, detail, req, &raw mut req, ptr::null_mut())
                == 0
            {
                continue;
            }
            let path_ptr = ptr::addr_of!((*detail).DevicePath).cast::<u16>();
            let header_bytes = (path_ptr as usize).saturating_sub(detail as usize);
            let max_units = (req as usize).saturating_sub(header_bytes) / std::mem::size_of::<u16>();
            let path = wide_from_ptr(path_ptr, max_units);
            if let Some(info) = query(&path) {
                out.push(info);
            }
        }
        drop(set_guard);
    }
    Ok(out)
}

pub struct WinHid {
    handle: HANDLE,
    /// Whether `handle` was opened with `GENERIC_WRITE`. The feature-report path (Get/SetFeature) is
    /// `FILE_ANY_ACCESS` and works at access 0 either way; only `write_output` (a real `WriteFile`)
    /// needs write access, so this lets it error HONESTLY when we only got the access-0 fallback.
    can_write: bool,
    /// Collection `OutputReportByteLength` from `HidP_GetCaps` (`0` if unknown). Short output reports
    /// are zero-padded up to this length before `WriteFile`, as Windows requires on padded collections.
    output_len: usize,
    input_len: usize,
    feature_len: usize,
    input_reports: BTreeMap<u8, u16>,
    output_reports: BTreeMap<u8, u16>,
    /// Kept so `read_input` can lazily open its OWN overlapped read handle on first use (the trait
    /// method takes `&self`). The proven feature-report handle can't do a timed read.
    path: DevicePath,
    /// Lazily-opened `GENERIC_READ` + `FILE_FLAG_OVERLAPPED` handle for `read_input`. `Mutex` gives the
    /// interior mutability the `&self` trait method needs; `WinHid` is single-threaded per `Device`
    /// so the lock is uncontended. `None` until the first `read_input`.
    read_handle: Mutex<Option<(HANDLE, HANDLE)>>,
    /// Set once `write_output` has tried to pre-open `read_handle`, so a collection that refuses
    /// read access costs one failed open, not one per output report.
    read_preopened: std::sync::atomic::AtomicBool,
    /// The pipe's shared WIRE LOCK, resolved via [`wire_lock_for`] on `path` — every `WinHid`
    /// opened on the same `DevicePath` (a separate handle from a separate in-process actor) gets
    /// the IDENTICAL `Arc`, so a `Dialect`'s conversation-holding guard serializes them; the
    /// lock's kernel half ([`OsWireMutex`]) extends the same guarantee across PROCESSES (see
    /// `Transport::wire_lock`).
    wire: Arc<WireLock>,
}

impl WinHid {
    pub fn open(path: &DevicePath) -> Result<Self> {
        // Re-add the NUL terminator `CreateFileW` requires (centralized in `to_wide_nul`). This
        // reproduces the exact wide buffer the enumeration path passed to `CreateFileW`.
        let wide = path.to_wide_nul();
        unsafe {
            // Prefer GENERIC_READ|GENERIC_WRITE: output reports (`write_output`) need write access.
            // Windows denies R/W on a protected mouse/keyboard control collection, so FALL BACK to
            // access 0 — the razer feature-report IOCTLs are FILE_ANY_ACCESS and are unaffected
            // either way. `can_write` records which handle we ended up with.
            let mut can_write = true;
            let mut h = CreateFileW(
                wide.as_ptr(),
                GENERIC_READ_FLAG | GENERIC_WRITE_FLAG,
                FILE_SHARE_READ | FILE_SHARE_WRITE,
                ptr::null(),
                OPEN_EXISTING,
                0,
                ptr::null_mut(),
            );
            if h == INVALID_HANDLE_VALUE {
                can_write = false;
                h = CreateFileW(
                    wide.as_ptr(),
                    0,
                    FILE_SHARE_READ | FILE_SHARE_WRITE,
                    ptr::null(),
                    OPEN_EXISTING,
                    0,
                    ptr::null_mut(),
                );
            }
            if h == INVALID_HANDLE_VALUE {
                let err = std::io::Error::last_os_error();
                bail!("CreateFileW on control interface failed: {err}");
            }
            let wp = crate::ambient_workplace::active_workplace_policy_arc();
            if matches!(wp.vid_policy, crate::ambient_workplace::VidPolicy::AllowList(_)) {
                let mut attr: HIDD_ATTRIBUTES = std::mem::zeroed();
                attr.Size = std::mem::size_of::<HIDD_ATTRIBUTES>() as u32;
                if HidD_GetAttributes(h, &raw mut attr) == 0 {
                    CloseHandle(h);
                    bail!("workplace policy denied usb-vid: HidD_GetAttributes failed");
                }
                if let Err(denial) = wp.enforce_vid(attr.VendorID) {
                    CloseHandle(h);
                    return Err(denial.into());
                }
            }
            let mut output_len = 0usize;
            let mut input_len = 0usize;
            let mut feature_len = 0usize;
            let mut input_reports = BTreeMap::new();
            let mut output_reports = BTreeMap::new();
            let mut pp = 0isize;
            if HidD_GetPreparsedData(h, &raw mut pp) != 0 {
                let mut caps: HIDP_CAPS = std::mem::zeroed();
                if HidP_GetCaps(pp, &raw mut caps) == HIDP_OK {
                    output_len = usize::from(caps.OutputReportByteLength);
                    input_len = usize::from(caps.InputReportByteLength);
                    feature_len = usize::from(caps.FeatureReportByteLength);
                    (input_reports, output_reports, _) = collect_report_ids(pp, &caps);
                }
                HidD_FreePreparsedData(pp);
            }
            Ok(WinHid {
                handle: h,
                can_write,
                output_len,
                input_len,
                feature_len,
                input_reports,
                output_reports,
                path: path.clone(),
                read_handle: Mutex::new(None),
                read_preopened: std::sync::atomic::AtomicBool::new(false),
                wire: wire_lock_for(path),
            })
        }
    }
}

impl WinHid {
    /// The overlapped read handle `read_input` waits on, opened on first use and cached.
    fn ensure_read_handle(&self) -> Result<(HANDLE, HANDLE)> {
        let mut slot = self.read_handle.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        if let Some(pair) = *slot {
            return Ok(pair);
        }
        let wide = self.path.to_wide_nul();
        // SAFETY: `wide` is a NUL-terminated UTF-16 path that outlives the call; the returned
        // handles are owned by `self.read_handle` and closed in `Drop`.
        let rh = unsafe {
            CreateFileW(
                wide.as_ptr(),
                GENERIC_READ_FLAG,
                FILE_SHARE_READ | FILE_SHARE_WRITE,
                ptr::null(),
                OPEN_EXISTING,
                FILE_FLAG_OVERLAPPED,
                ptr::null_mut(),
            )
        };
        if rh == INVALID_HANDLE_VALUE {
            bail!("CreateFile (overlapped input read) failed — collection is OS-protected or busy");
        }
        let ev = unsafe { CreateEventW(ptr::null(), 1, 0, ptr::null()) };
        if ev.is_null() {
            unsafe { CloseHandle(rh) };
            bail!("CreateEventW (overlapped input read) failed");
        }
        *slot = Some((rh, ev));
        Ok((rh, ev))
    }
}

impl Drop for WinHid {
    fn drop(&mut self) {
        unsafe {
            CloseHandle(self.handle);
            // Close the lazily-opened overlapped read handle and reusable event too.
            if let Some((rh, ev)) = *self.read_handle.lock().unwrap_or_else(std::sync::PoisonError::into_inner) {
                CloseHandle(ev);
                CloseHandle(rh);
            }
        }
    }
}

/// A read handle for one collection's device-initiated input reports. Opened with `GENERIC_READ`
/// (which `ReadFile` needs) — so it FAILS on the OS-protected mouse/keyboard collections and only
/// succeeds on the vendor collections where Razer's event reports (DPI/stage changes) ride.
///
/// Opened `FILE_FLAG_OVERLAPPED` so `read` can enforce [`READER_POLL_TIMEOUT_MS`]: a synchronous
/// read on this handle would block a listener thread FOREVER if the device stalls mid-session
/// (wireless dropout, sleep transition, driver hiccup) — unplug happens to complete the pending
/// IO, but nothing else does. The bounded overlapped read means the thread always wakes up on its
/// own schedule to re-issue the read (see `overlapped_read_timed`'s cancellation contract).
pub struct WinHidReader {
    handle: HANDLE,
    event: HANDLE,
}

// The handle is a raw OS pointer; we own it solely here and close it on drop, so it's safe to move
// to the listener thread that owns this reader.
unsafe impl Send for WinHidReader {}

/// How long one `WinHidReader::read` waits for a report before returning `Ok(None)` and letting
/// the caller loop back around (check a stop flag, re-issue). Short enough that a listener thread
/// stays responsive to shutdown/re-arm; long enough that idle devices don't spin the thread.
const READER_POLL_TIMEOUT_MS: u32 = 400;

impl WinHidReader {
    pub fn open(path: &DevicePath) -> Result<Self> {
        let wide = path.to_wide_nul();
        unsafe {
            let h = CreateFileW(
                wide.as_ptr(),
                GENERIC_READ_FLAG,
                FILE_SHARE_READ | FILE_SHARE_WRITE,
                ptr::null(),
                OPEN_EXISTING,
                FILE_FLAG_OVERLAPPED,
                ptr::null_mut(),
            );
            if h == INVALID_HANDLE_VALUE {
                bail!("CreateFile (read) failed — collection is OS-protected or busy");
            }
            let wp = crate::ambient_workplace::active_workplace_policy_arc();
            if matches!(wp.vid_policy, crate::ambient_workplace::VidPolicy::AllowList(_)) {
                let mut attr: HIDD_ATTRIBUTES = std::mem::zeroed();
                attr.Size = std::mem::size_of::<HIDD_ATTRIBUTES>() as u32;
                if HidD_GetAttributes(h, &raw mut attr) == 0 {
                    CloseHandle(h);
                    bail!("workplace policy denied usb-vid: HidD_GetAttributes failed");
                }
                if let Err(denial) = wp.enforce_vid(attr.VendorID) {
                    CloseHandle(h);
                    return Err(denial.into());
                }
            }
            let ev = CreateEventW(ptr::null(), 1, 0, ptr::null());
            if ev.is_null() {
                CloseHandle(h);
                bail!("CreateEventW (reader) failed");
            }
            Ok(WinHidReader { handle: h, event: ev })
        }
    }
}

impl super::InputReader for WinHidReader {
    fn read(&self, buf: &mut [u8]) -> Result<Option<usize>> {
        // One bounded overlapped read; see `overlapped_read_timed` for the cancellation/lifetime
        // contract. `Ok(None)` (timeout) is NOT an error — the caller's loop is expected to spin
        // back around and call `read` again, which is exactly what re-issues the ReadFile.
        unsafe { overlapped_read_timed(self.handle, self.event, buf, READER_POLL_TIMEOUT_MS) }
    }
}

impl Drop for WinHidReader {
    fn drop(&mut self) {
        // No overlapped read is ever left pending across calls (each `read` cancels-and-reaps its
        // own timeout before returning — see `overlapped_read_timed`), so there is nothing to
        // cancel here; a plain close is safe.
        unsafe {
            CloseHandle(self.event);
            CloseHandle(self.handle);
        }
    }
}

/// The KERNEL half of a [`WireLock`]: a named Win32 mutex shared by every process on this login
/// session that opens the same control pipe — the app's host writer and a `neuron-cli` command
/// resolve the identical kernel object by name, so their request/reply conversations serialize
/// exactly like two in-process handles do, closing the cross-process race.
pub(super) struct OsWireMutex {
    handle: HANDLE,
}

// SAFETY: the HANDLE is a kernel-object reference; WaitForSingleObject/ReleaseMutex are
// thread-safe entry points. The Win32 rule that a mutex must be RELEASED by the thread that
// acquired it is enforced structurally: `WireGuard` holds a `MutexGuard` and is therefore !Send,
// so acquire and release can never land on different threads.
unsafe impl Send for OsWireMutex {}
unsafe impl Sync for OsWireMutex {}

impl OsWireMutex {
    /// The named mutex for a device pipe. The name must be STABLE ACROSS PROCESSES, so it's an
    /// FNV-1a hash of the path's UTF-16 units — NOT `DefaultHasher`, whose `SipHash` keys are
    /// randomized per process (two processes would derive two different names and never meet).
    /// `Local\` namespace = this login session, the only place two neuron processes coexist
    /// (and it needs no privilege, unlike `Global\`).
    pub(super) fn for_path(path: &DevicePath) -> Option<OsWireMutex> {
        let mut h: u64 = 0xcbf2_9ce4_8422_2325;
        let canonical = path.as_os_str().to_string_lossy().to_ascii_lowercase();
        for unit in canonical.encode_utf16().chain(std::iter::once(0)) {
            for b in unit.to_le_bytes() {
                h = (h ^ u64::from(b)).wrapping_mul(0x0000_0100_0000_01b3);
            }
        }
        Self::open_named(&format!("Local\\neuron-wire-{h:016x}"))
    }

    /// Create or open the named mutex with an explicit DACL granting `MUTEX_ALL_ACCESS` only to
    /// the current token's user SID, Built-in Administrators, and Local SYSTEM — allowing standard
    /// and elevated Neuron processes for the same user to share the lock while blocking other users
    /// from squatting on the mutex.
    pub(super) fn open_named(name: &str) -> Option<OsWireMutex> {
        unsafe {
            let mut token: HANDLE = ptr::null_mut();
            if OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &raw mut token) == 0 || token.is_null() {
                return None;
            }
            let mut needed: u32 = 0;
            let _ = GetTokenInformation(token, TokenUser, ptr::null_mut(), 0, &raw mut needed);
            if (needed as usize) < std::mem::size_of::<TOKEN_USER>() || needed > 4096 {
                CloseHandle(token);
                return None;
            }
            let mut token_buf = vec![0u64; (needed as usize).div_ceil(8)];
            let ok = GetTokenInformation(
                token,
                TokenUser,
                token_buf.as_mut_ptr().cast::<c_void>(),
                (token_buf.len() * 8) as u32,
                &raw mut needed,
            );
            CloseHandle(token);
            if ok == 0 {
                return None;
            }
            let user_sid = (*token_buf.as_ptr().cast::<TOKEN_USER>()).User.Sid;
            if user_sid.is_null() || IsValidSid(user_sid) == 0 {
                return None;
            }

            let mut admin_sid_buf = [0u32; (SECURITY_MAX_SID_SIZE as usize).div_ceil(4)];
            let mut admin_len = (admin_sid_buf.len() * 4) as u32;
            let admin_sid = admin_sid_buf.as_mut_ptr().cast::<c_void>();
            if CreateWellKnownSid(
                WinBuiltinAdministratorsSid,
                ptr::null_mut(),
                admin_sid,
                &raw mut admin_len,
            ) == 0
            {
                return None;
            }

            let mut sys_sid_buf = [0u32; (SECURITY_MAX_SID_SIZE as usize).div_ceil(4)];
            let mut sys_len = (sys_sid_buf.len() * 4) as u32;
            let sys_sid = sys_sid_buf.as_mut_ptr().cast::<c_void>();
            if CreateWellKnownSid(
                WinLocalSystemSid,
                ptr::null_mut(),
                sys_sid,
                &raw mut sys_len,
            ) == 0
            {
                return None;
            }

            let sids = [user_sid, admin_sid, sys_sid];
            let ace_hdr = std::mem::size_of::<ACCESS_ALLOWED_ACE>() - std::mem::size_of::<u32>();
            let acl_bytes = std::mem::size_of::<ACL>()
                + sids.len() * ace_hdr
                + sids.iter().map(|&s| GetLengthSid(s) as usize).sum::<usize>();
            let mut acl_buf = vec![0u32; acl_bytes.div_ceil(4)];
            let pacl = acl_buf.as_mut_ptr().cast::<ACL>();
            if InitializeAcl(pacl, (acl_buf.len() * 4) as u32, ACL_REVISION) == 0 {
                return None;
            }
            for &sid in &sids {
                if AddAccessAllowedAce(pacl, ACL_REVISION, MUTEX_ALL_ACCESS, sid) == 0 {
                    return None;
                }
            }

            let mut sd: SECURITY_DESCRIPTOR = std::mem::zeroed();
            let psd = (&raw mut sd).cast::<c_void>();
            if InitializeSecurityDescriptor(psd, SECURITY_DESCRIPTOR_REVISION) == 0 {
                return None;
            }
            if SetSecurityDescriptorDacl(psd, 1, pacl, 0) == 0 {
                return None;
            }
            let sa = SECURITY_ATTRIBUTES {
                nLength: std::mem::size_of::<SECURITY_ATTRIBUTES>() as u32,
                lpSecurityDescriptor: psd,
                bInheritHandle: 0,
            };
            let wide: Vec<u16> = name.encode_utf16().chain(std::iter::once(0)).collect();
            // bInitialOwner = FALSE: creating must not implicitly acquire — acquisition is
            // exclusively WireLock::acquire's job, or the create-path would deadlock itself.
            let handle = CreateMutexW(&raw const sa, 0, wide.as_ptr());
            if handle.is_null() {
                None
            } else {
                Some(OsWireMutex { handle })
            }
        }
    }

    /// Bounded acquire; `true` = held. `WAIT_ABANDONED` counts as held: the previous holder DIED
    /// mid-conversation, ownership transferred to us, and the reply-echo filter already tolerates
    /// whatever half-conversation the corpse left on the pipe (the same story as a same-process
    /// crash before this layer existed). Timeout/failure = `false` → the caller proceeds with only
    /// the process-local lock (see `WIRE_OS_WAIT_MS` for why that's the right failure).
    pub(super) fn acquire(&self) -> bool {
        self.acquire_for(WIRE_OS_WAIT_MS)
    }

    /// [`acquire`](Self::acquire) with an explicit wait budget — the production path always uses
    /// `WIRE_OS_WAIT_MS`; tests use short budgets to PROVE blocking (a must-time-out probe while
    /// another process holds the mutex) without stalling the suite.
    pub(super) fn acquire_for(&self, ms: u32) -> bool {
        unsafe {
            matches!(
                WaitForSingleObject(self.handle, ms),
                WAIT_OBJECT_0 | WAIT_ABANDONED_0
            )
        }
    }

    pub(super) fn release(&self) {
        unsafe {
            ReleaseMutex(self.handle);
        }
    }
}

impl Drop for OsWireMutex {
    fn drop(&mut self) {
        unsafe {
            CloseHandle(self.handle);
        }
    }
}

impl Transport for WinHid {
    fn padded_input_reports(&self) -> bool { true }

    fn input_report_max_len(&self) -> usize { self.input_len }

    fn input_report_len(&self, report_id: u8) -> Option<usize> {
        self.input_reports.get(&report_id).copied().map(usize::from)
    }

    fn output_report_len(&self, report_id: u8) -> Option<usize> {
        self.output_reports.get(&report_id).copied().map(usize::from)
    }

    fn feature_layout(&self) -> Result<super::FeatureLayout> {
        // SAFETY: `self.handle` is this transport's open HID handle for its whole life; the
        // preparsed block is freed before returning. No device I/O happens.
        unsafe {
            let mut pp = 0isize;
            if HidD_GetPreparsedData(self.handle, &raw mut pp) == 0 {
                bail!("HidD_GetPreparsedData failed");
            }
            let layout = place_feature_fields(pp);
            HidD_FreePreparsedData(pp);
            layout
        }
    }

    fn wire_lock(&self) -> Option<Arc<WireLock>> {
        Some(self.wire.clone())
    }

    fn set_feature(&self, buf: &[u8]) -> Result<()> {
        if buf.is_empty() {
            bail!("HidD_SetFeature called with empty buffer");
        }
        let target_len = if self.feature_len > buf.len() {
            self.feature_len
        } else {
            buf.len()
        };
        let mut scratch = [0u8; 256];
        let (ptr, len): (*const u8, usize) = if target_len == buf.len() {
            (buf.as_ptr(), buf.len())
        } else if target_len <= scratch.len() {
            scratch[..buf.len()].copy_from_slice(buf);
            (scratch.as_ptr(), target_len)
        } else {
            let mut heap = vec![0u8; target_len];
            heap[..buf.len()].copy_from_slice(buf);
            unsafe {
                if HidD_SetFeature(self.handle, heap.as_ptr().cast::<c_void>(), heap.len() as u32) == 0 {
                    let err = std::io::Error::last_os_error();
                    bail!("HidD_SetFeature failed: {err}");
                }
            }
            return Ok(());
        };
        unsafe {
            if HidD_SetFeature(self.handle, ptr.cast::<c_void>(), len as u32) == 0 {
                let err = std::io::Error::last_os_error();
                bail!("HidD_SetFeature failed: {err}");
            }
        }
        Ok(())
    }
    fn get_feature(&self, buf: &mut [u8]) -> Result<usize> {
        if buf.is_empty() {
            bail!("HidD_GetFeature called with empty buffer");
        }
        if self.feature_len > buf.len() {
            let mut stack_tmp = [0u8; 256];
            let mut heap_tmp = Vec::new();
            let tmp: &mut [u8] = if self.feature_len <= stack_tmp.len() {
                &mut stack_tmp[..self.feature_len]
            } else {
                heap_tmp.resize(self.feature_len, 0);
                &mut heap_tmp
            };
            tmp[0] = buf[0];
            unsafe {
                if HidD_GetFeature(self.handle, tmp.as_mut_ptr().cast::<c_void>(), tmp.len() as u32) == 0 {
                    let err = std::io::Error::last_os_error();
                    bail!("HidD_GetFeature failed: {err}");
                }
            }
            buf.copy_from_slice(&tmp[..buf.len()]);
            return Ok(buf.len());
        }
        unsafe {
            if HidD_GetFeature(
                self.handle,
                buf.as_mut_ptr().cast::<c_void>(),
                buf.len() as u32,
            ) == 0
            {
                let err = std::io::Error::last_os_error();
                bail!("HidD_GetFeature failed: {err}");
            }
        }
        Ok(buf.len())
    }

    fn write_output(&self, buf: &[u8]) -> Result<()> {
        // Output reports are a real WriteFile, which needs the GENERIC_WRITE handle. If `open` only
        // got the access-0 fallback (protected collection), say so instead of silently no-op'ing —
        // the razer feature-report path is unaffected, but HID++ cannot ride this collection.
        if !self.can_write {
            bail!("output report needs a GENERIC_WRITE handle; this collection opened access-0 only");
        }
        // Windows queues input reports per open handle, from the moment it opens. Open the reply
        // handle before the request goes out, or a fast reply lands before it exists and is lost.
        // Without it a request has no reply path, so a failure is returned before anything is written.
        if self.input_len > 0 && !self.read_preopened.swap(true, std::sync::atomic::Ordering::Relaxed) {
            if let Err(e) = self.ensure_read_handle() {
                self.read_preopened.store(false, std::sync::atomic::Ordering::Relaxed);
                return Err(e);
            }
        }
        let mut stack_scratch = [0u8; 256];
        let mut heap_scratch = Vec::new();
        let wire: &[u8] = if self.output_len > 0
            && buf.len() < self.output_len
            && self.output_len <= stack_scratch.len()
        {
            if buf.is_empty() {
                bail!("output report cannot be empty");
            }
            stack_scratch[..buf.len()].copy_from_slice(buf);
            &stack_scratch[..self.output_len]
        } else {
            pad_output_report(buf, self.output_len, &mut heap_scratch)?
        };
        unsafe {
            let mut written: u32 = 0;
            if WriteFile(
                self.handle,
                wire.as_ptr().cast::<c_void>(),
                wire.len() as u32,
                &raw mut written,
                ptr::null_mut(),
            ) == 0
            {
                let err = GetLastError();
                bail!("WriteFile (output report) failed: error {err}");
            }
            if written as usize != wire.len() {
                bail!("WriteFile (output report) short write: sent {written} of {} bytes", wire.len());
            }
        }
        Ok(())
    }

    fn read_input(&self, buf: &mut [u8], timeout_ms: u32) -> Result<usize> {
        // A timed input-report read. The control handle is synchronous (a blocking ReadFile could
        // hang a probe thread forever if the reply never comes), so we use a SEPARATE handle opened
        // GENERIC_READ + FILE_FLAG_OVERLAPPED and enforce the timeout with WaitForSingleObject +
        // CancelIo. Opened lazily on first use (many devices never speak the output/input surface)
        // and cached in `read_handle`. Contained here — the proven feature-report path never sees it.
        let _ = self.ensure_read_handle()?;
        let guard = self.read_handle.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        let Some((rh, ev)) = *guard else {
            bail!("overlapped read handle unavailable");
        };
        // `read_input`'s contract (unlike `InputReader::read`) is request/reply: "did the reply
        // arrive in the window" — a timeout here IS the caller's answer, not a spurious wakeup to
        // loop past. So the shared helper's `Ok(None)` is turned back into an honest error.
        match unsafe { overlapped_read_timed(rh, ev, buf, timeout_ms) }? {
            Some(n) => Ok(n),
            None => bail!("read_input timed out after {timeout_ms} ms"),
        }
    }
}

fn pad_output_report<'a>(buf: &'a [u8], output_len: usize, scratch: &'a mut Vec<u8>) -> Result<&'a [u8]> {
    if buf.is_empty() {
        bail!("output report cannot be empty");
    }
    if output_len == 0 {
        bail!("collection advertises no output report (output_len = 0)");
    }
    if buf.len() > output_len {
        bail!("output report length {} exceeds collection output_len {output_len}", buf.len());
    }
    if output_len == buf.len() {
        return Ok(buf);
    }
    scratch.clear();
    scratch.resize(output_len, 0);
    scratch[..buf.len()].copy_from_slice(buf);
    Ok(scratch.as_slice())
}

/// Where Windows' HID parser puts each feature value field. Windows hands out no descriptor bytes,
/// so each field is written through the parser twice, all zeros then all ones, into a report
/// initialised for its id; the bits that differ are the field. Constant padding has no caps and
/// so never shows up, but it can't move a field the parser placed. Every transfer is sized to the
/// collection's longest feature report, as `HidD_SetFeature` expects.
///
/// # Safety
/// `pp` must be a live preparsed-data block from `HidD_GetPreparsedData`.
unsafe fn place_feature_fields(pp: isize) -> Result<super::FeatureLayout> {
    use windows_sys::Win32::Devices::HumanInterfaceDevice::{
        HidP_Feature, HidP_GetValueCaps, HidP_InitializeReportForID, HidP_SetData, HidP_SetUsageValueArray,
        HIDP_DATA, HIDP_VALUE_CAPS,
    };
    let mut caps: HIDP_CAPS = std::mem::zeroed();
    if HidP_GetCaps(pp, &raw mut caps) != HIDP_OK {
        bail!("HidP_GetCaps failed");
    }
    let len = usize::from(caps.FeatureReportByteLength);
    let mut n = caps.NumberFeatureValueCaps;
    if len == 0 {
        return Ok(super::FeatureLayout::default());
    }
    let mut values: Vec<HIDP_VALUE_CAPS> = vec![std::mem::zeroed(); usize::from(n)];
    if n > 0 && (HidP_GetValueCaps(HidP_Feature, values.as_mut_ptr(), &raw mut n, pp) != HIDP_OK || n as usize > values.len()) {
        bail!("HidP_GetValueCaps failed");
    }
    values.truncate(usize::from(n));
    // The report with the field written once as zeros and once as ones; `write` returns false
    // when the parser refuses.
    let span = |id: u8, write: &dyn Fn(&mut [u8], bool) -> bool| -> Option<(u32, u32)> {
        let mut pair = [vec![0u8; len], vec![0u8; len]];
        for (buf, ones) in pair.iter_mut().zip([false, true]) {
            // Windows answers REPORT_DOES_NOT_EXIST for some reports its own caps name (a Razer
            // 056a vendor report, 2026-12-03); a zeroed report carrying the id is all the diff needs.
            if HidP_InitializeReportForID(HidP_Feature, id, pp, buf.as_mut_ptr(), len as u32) != HIDP_OK {
                buf.fill(0);
                buf[0] = id;
            }
            if !write(buf, ones) {
                return None;
            }
        }
        let differs = |bit: usize| (pair[0][1 + bit / 8] ^ pair[1][1 + bit / 8]) & (1 << (bit % 8)) != 0;
        let bits = (len.saturating_sub(1)) * 8;
        let first = (0..bits).find(|&b| differs(b))?;
        let last = (0..bits).rev().find(|&b| differs(b))?;
        Some((first as u32, (last - first + 1) as u32))
    };
    let mut layout = super::FeatureLayout::default();
    for v in values.iter().filter(|v| v.IsAlias == 0) {
        let id = v.ReportID;
        let size = u32::from(v.BitSize);
        anyhow::ensure!((1..=32).contains(&size), "a feature field of {size} bits");
        let mask = if size == 32 { u32::MAX } else { (1u32 << size) - 1 };
        let link = (v.LinkUsagePage, v.LinkUsage);
        let place = |data_index: u16| {
            span(id, &|buf, ones| {
                let mut d = HIDP_DATA { DataIndex: data_index, Reserved: 0, Anonymous: std::mem::zeroed() };
                d.Anonymous.RawValue = if ones { mask } else { 0 };
                let mut count = 1u32;
                HidP_SetData(HidP_Feature, &raw mut d, &raw mut count, pp, buf.as_mut_ptr().cast_const(), len as u32) == HIDP_OK && count == 1
            })
        };
        if v.IsRange != 0 {
            let r = v.Anonymous.Range;
            for k in 0..=r.DataIndexMax.saturating_sub(r.DataIndexMin) {
                let (bit, bits) = place(r.DataIndexMin.saturating_add(k)).ok_or_else(|| anyhow::anyhow!("Windows would not place a field of report {id}"))?;
                anyhow::ensure!(bits == size, "report {id}: a {size}-bit field spans {bits} bits");
                let usage = r.UsageMin.saturating_add(k).min(r.UsageMax);
                layout.fields.push(super::FeatureField { report_id: id, link, usage: (v.UsagePage, usage), bit, bits: size as u16 });
            }
        } else if v.ReportCount <= 1 {
            let u = v.Anonymous.NotRange;
            let (bit, bits) = place(u.DataIndex).ok_or_else(|| anyhow::anyhow!("Windows would not place a field of report {id}"))?;
            anyhow::ensure!(bits == size, "report {id}: a {size}-bit field spans {bits} bits");
            layout.fields.push(super::FeatureField { report_id: id, link, usage: (v.UsagePage, u.Usage), bit, bits: size as u16 });
        } else {
            let u = v.Anonymous.NotRange;
            let count = u32::from(v.ReportCount);
            let bytes = (size * count).div_ceil(8) as usize;
            let bytes_u16 = u16::try_from(bytes)
                .map_err(|_| anyhow::anyhow!("report {id}: array byte length {bytes} exceeds u16"))?;
            let (bit, bits) = span(id, &|buf, ones| {
                let value = vec![if ones { 0xFF } else { 0 }; bytes];
                HidP_SetUsageValueArray(HidP_Feature, v.UsagePage, v.LinkCollection, u.Usage, value.as_ptr(), bytes_u16, pp, buf.as_mut_ptr(), len as u32) == HIDP_OK
            })
            .ok_or_else(|| anyhow::anyhow!("Windows would not place an array of report {id}"))?;
            anyhow::ensure!(bits == size * count, "report {id}: a {count}x{size}-bit array spans {bits} bits");
            for k in 0..count {
                layout.fields.push(super::FeatureField { report_id: id, link, usage: (v.UsagePage, u.Usage), bit: bit + k * size, bits: size as u16 });
            }
        }
        layout.report_len.insert(id, len);
    }
    layout.fields.sort_by_key(|f| (f.report_id, f.bit));
    Ok(layout)
}

/// Synthesize a full [`super::hid_schema::CompiledReportMap`] from a live Windows
/// `PHIDP_PREPARSED_DATA` block across `HidP_Input`, `HidP_Output`, and `HidP_Feature`
/// (value caps, variable button caps, and link collection nodes).
///
/// # Safety
/// `pp` must be a live preparsed-data block from `HidD_GetPreparsedData`.
unsafe fn probe_report_map(
    pp: isize,
    caps: &HIDP_CAPS,
) -> Option<super::hid_schema::CompiledReportMap> {
    use super::hid_schema::{
        decode_unit_exponent, CompiledReportMap, PreparsedField, PreparsedLinkNode, ReportKind,
    };
    use windows_sys::Win32::Devices::HumanInterfaceDevice::{
        HidP_Feature, HidP_GetLinkCollectionNodes, HidP_InitializeReportForID, HidP_SetData,
        HidP_SetUsageValueArray, HIDP_DATA, HIDP_LINK_COLLECTION_NODE,
    };

    const MAX_SLOTS_PER_CAP: u16 = 256;

    let mut link_nodes = Vec::new();
    let mut link_count = u32::from(caps.NumberLinkCollectionNodes);
    if link_count > 0 && link_count <= 512 {
        let mut raw_links: Vec<HIDP_LINK_COLLECTION_NODE> =
            vec![std::mem::zeroed(); link_count as usize];
        if HidP_GetLinkCollectionNodes(raw_links.as_mut_ptr(), &raw mut link_count, pp) == HIDP_OK
            && (link_count as usize) <= raw_links.len()
        {
            raw_links.truncate(link_count as usize);
            for node in raw_links {
                let usage_page = node.LinkUsagePage;
                let usage = node.LinkUsage;
                let parent = node.Parent;
                let bf = node._bitfield;
                link_nodes.push(PreparsedLinkNode {
                    usage_page,
                    usage,
                    parent,
                    collection_type: (bf & 0xFF) as u8,
                    is_alias: (bf & 0x100) != 0,
                });
            }
        }
    }

    let mut fields: Vec<PreparsedField> = Vec::new();
    let specs = [
        (
            HidP_Input,
            ReportKind::Input,
            usize::from(caps.InputReportByteLength),
            caps.NumberInputButtonCaps,
            caps.NumberInputValueCaps,
        ),
        (
            HidP_Output,
            ReportKind::Output,
            usize::from(caps.OutputReportByteLength),
            caps.NumberOutputButtonCaps,
            caps.NumberOutputValueCaps,
        ),
        (
            HidP_Feature,
            ReportKind::Feature,
            usize::from(caps.FeatureReportByteLength),
            caps.NumberFeatureButtonCaps,
            caps.NumberFeatureValueCaps,
        ),
    ];

    for (report_type, kind, byte_len, num_buttons, num_values) in specs {
        if byte_len <= 1 || byte_len > 4096 {
            continue;
        }
        let span = |id: u8, write: &dyn Fn(&mut [u8], bool) -> bool| -> Option<(u32, u32)> {
            let mut pair = [vec![0u8; byte_len], vec![0u8; byte_len]];
            for (buf, ones) in pair.iter_mut().zip([false, true]) {
                if HidP_InitializeReportForID(
                    report_type,
                    id,
                    pp,
                    buf.as_mut_ptr(),
                    byte_len as u32,
                ) != HIDP_OK
                {
                    buf.fill(0);
                    buf[0] = id;
                }
                if !write(buf, ones) {
                    return None;
                }
            }
            let differs = |bit: usize| {
                (pair[0][1 + bit / 8] ^ pair[1][1 + bit / 8]) & (1 << (bit % 8)) != 0
            };
            let bits = (byte_len - 1) * 8;
            let first = (0..bits).find(|&b| differs(b))?;
            let last = (0..bits).rev().find(|&b| differs(b))?;
            Some((first as u32, (last - first + 1) as u32))
        };

        if num_buttons > 0 {
            let mut n = num_buttons;
            let mut bcs: Vec<HIDP_BUTTON_CAPS> = vec![std::mem::zeroed(); usize::from(n)];
            if HidP_GetButtonCaps(report_type, bcs.as_mut_ptr(), &raw mut n, pp) == HIDP_OK
                && usize::from(n) <= bcs.len()
            {
                bcs.truncate(usize::from(n));
                for b in bcs.iter().filter(|b| b.IsAlias == 0 && (b.BitField & 0x02) != 0) {
                    let id = b.ReportID;
                    let place_btn = |data_index: u16| -> Option<u32> {
                        let (bit, width) = span(id, &|buf, ones| {
                            // Windows HidP_SetData rejects On = 0 with HIDP_STATUS_BUTTON_NOT_PRESSED
                            // (0xC011000F); keep the initialized baseline buffer for the released pass.
                            if !ones {
                                return true;
                            }
                            let mut d = HIDP_DATA {
                                DataIndex: data_index,
                                Reserved: 0,
                                Anonymous: std::mem::zeroed(),
                            };
                            d.Anonymous.On = 1;
                            let mut count = 1u32;
                            HidP_SetData(
                                report_type,
                                &raw mut d,
                                &raw mut count,
                                pp,
                                buf.as_mut_ptr().cast_const(),
                                byte_len as u32,
                            ) == HIDP_OK
                                && count == 1
                        })?;
                        (width == 1).then_some(bit)
                    };
                    if b.IsRange != 0 {
                        let r = b.Anonymous.Range;
                        let span_n = r
                            .DataIndexMax
                            .saturating_sub(r.DataIndexMin)
                            .min(MAX_SLOTS_PER_CAP);
                        for k in 0..=span_n {
                            if let Some(bit_offset) = place_btn(r.DataIndexMin.saturating_add(k)) {
                                let usage = r.UsageMin.saturating_add(k).min(r.UsageMax);
                                fields.push(PreparsedField {
                                    kind,
                                    report_id: id,
                                    usage_page: b.UsagePage,
                                    usage,
                                    bit_offset,
                                    bit_size: 1,
                                    logical_min: 0,
                                    logical_max: 1,
                                    physical_min: 0,
                                    physical_max: 0,
                                    unit_exponent: 0,
                                    unit: 0,
                                    bit_field: b.BitField,
                                    link_collection: b.LinkCollection,
                                });
                            }
                        }
                    } else {
                        let u = b.Anonymous.NotRange;
                        if let Some(bit_offset) = place_btn(u.DataIndex) {
                            fields.push(PreparsedField {
                                kind,
                                report_id: id,
                                usage_page: b.UsagePage,
                                usage: u.Usage,
                                bit_offset,
                                bit_size: 1,
                                logical_min: 0,
                                logical_max: 1,
                                physical_min: 0,
                                physical_max: 0,
                                unit_exponent: 0,
                                unit: 0,
                                bit_field: b.BitField,
                                link_collection: b.LinkCollection,
                            });
                        }
                    }
                }
            }
        }

        if num_values > 0 {
            let mut n = num_values;
            let mut vcs: Vec<HIDP_VALUE_CAPS> = vec![std::mem::zeroed(); usize::from(n)];
            if HidP_GetValueCaps(report_type, vcs.as_mut_ptr(), &raw mut n, pp) == HIDP_OK
                && usize::from(n) <= vcs.len()
            {
                vcs.truncate(usize::from(n));
                for v in vcs.iter().filter(|v| v.IsAlias == 0) {
                    let size = u32::from(v.BitSize);
                    if !(1..=32).contains(&size) {
                        continue;
                    }
                    let id = v.ReportID;
                    let mask = if size == 32 { u32::MAX } else { (1u32 << size) - 1 };
                    let unit_exponent = decode_unit_exponent(v.UnitsExp);
                    let logical_min = i64::from(v.LogicalMin);
                    let logical_max = if v.LogicalMin >= 0 && v.LogicalMax < 0 {
                        i64::from(v.LogicalMax as u32)
                    } else {
                        i64::from(v.LogicalMax)
                    };
                    let physical_min = i64::from(v.PhysicalMin);
                    let physical_max = if v.PhysicalMin >= 0 && v.PhysicalMax < 0 {
                        i64::from(v.PhysicalMax as u32)
                    } else {
                        i64::from(v.PhysicalMax)
                    };
                    let place_val = |data_index: u16| -> Option<u32> {
                        let (bit, width) = span(id, &|buf, ones| {
                            let mut d = HIDP_DATA {
                                DataIndex: data_index,
                                Reserved: 0,
                                Anonymous: std::mem::zeroed(),
                            };
                            d.Anonymous.RawValue = if ones { mask } else { 0 };
                            let mut count = 1u32;
                            HidP_SetData(
                                report_type,
                                &raw mut d,
                                &raw mut count,
                                pp,
                                buf.as_mut_ptr().cast_const(),
                                byte_len as u32,
                            ) == HIDP_OK
                                && count == 1
                        })?;
                        (width == size).then_some(bit)
                    };

                    if v.IsRange != 0 {
                        let r = v.Anonymous.Range;
                        let span_n = r
                            .DataIndexMax
                            .saturating_sub(r.DataIndexMin)
                            .min(MAX_SLOTS_PER_CAP);
                        for k in 0..=span_n {
                            if let Some(bit_offset) = place_val(r.DataIndexMin.saturating_add(k)) {
                                let usage = r.UsageMin.saturating_add(k).min(r.UsageMax);
                                fields.push(PreparsedField {
                                    kind,
                                    report_id: id,
                                    usage_page: v.UsagePage,
                                    usage,
                                    bit_offset,
                                    bit_size: size as u8,
                                    logical_min,
                                    logical_max,
                                    physical_min,
                                    physical_max,
                                    unit_exponent,
                                    unit: v.Units,
                                    bit_field: v.BitField,
                                    link_collection: v.LinkCollection,
                                });
                            }
                        }
                    } else if v.ReportCount <= 1 {
                        let u = v.Anonymous.NotRange;
                        if let Some(bit_offset) = place_val(u.DataIndex) {
                            fields.push(PreparsedField {
                                kind,
                                report_id: id,
                                usage_page: v.UsagePage,
                                usage: u.Usage,
                                bit_offset,
                                bit_size: size as u8,
                                logical_min,
                                logical_max,
                                physical_min,
                                physical_max,
                                unit_exponent,
                                unit: v.Units,
                                bit_field: v.BitField,
                                link_collection: v.LinkCollection,
                            });
                        }
                    } else {
                        let u = v.Anonymous.NotRange;
                        let count = u32::from(v.ReportCount.min(MAX_SLOTS_PER_CAP));
                        let bytes = (size * count).div_ceil(8) as usize;
                        let Ok(bytes_u16) = u16::try_from(bytes) else {
                            continue;
                        };
                        if let Some((bit, width)) = span(id, &|buf, ones| {
                            let value = vec![if ones { 0xFF } else { 0 }; bytes];
                            HidP_SetUsageValueArray(
                                report_type,
                                v.UsagePage,
                                v.LinkCollection,
                                u.Usage,
                                value.as_ptr(),
                                bytes_u16,
                                pp,
                                buf.as_mut_ptr(),
                                byte_len as u32,
                            ) == HIDP_OK
                        }) {
                            if width == size * count {
                                for k in 0..count {
                                    fields.push(PreparsedField {
                                        kind,
                                        report_id: id,
                                        usage_page: v.UsagePage,
                                        usage: u.Usage,
                                        bit_offset: bit + k * size,
                                        bit_size: size as u8,
                                        logical_min,
                                        logical_max,
                                        physical_min,
                                        physical_max,
                                        unit_exponent,
                                        unit: v.Units,
                                        bit_field: v.BitField,
                                        link_collection: v.LinkCollection,
                                    });
                                }
                            }
                        }
                    }
                }
            }
        }
    }

    if fields.is_empty() {
        None
    } else {
        Some(CompiledReportMap::from_preparsed_records(&link_nodes, &fields))
    }
}

struct DevInfoSet(HDEVINFO);
impl Drop for DevInfoSet {
    fn drop(&mut self) {
        if self.0 != -1 {
            // SAFETY: self.0 is a valid HDEVINFO returned by SetupDiGetClassDevsW and owned uniquely by DevInfoSet.
            unsafe {
                SetupDiDestroyDeviceInfoList(self.0);
            }
        }
    }
}

/// # Safety
/// `h` must be a valid open HID device `HANDLE`.
unsafe fn query_serial(h: HANDLE) -> Option<String> {
    let mut buf = [0u16; 127];
    // HidD_GetSerialNumberString takes byte length, not u16 element count.
    if HidD_GetSerialNumberString(
        h,
        buf.as_mut_ptr().cast::<c_void>(),
        (buf.len() * std::mem::size_of::<u16>()) as u32,
    ) == 0
    {
        return None;
    }
    let end = buf.iter().position(|&c| c == 0).unwrap_or(buf.len());
    let s = String::from_utf16_lossy(&buf[..end]).trim().to_string();
    (!s.is_empty()).then_some(s)
}

/// Enumerate live Windows HID interfaces enriched with `HidD_GetSerialNumberString`,
/// `DEVPKEY_Device_ContainerId` (filtering `NULL_GUID`), Bluetooth HOGP/Classic classification
/// (`BTHLEDEVICE` / `BTHENUM` / HIDS UUID `00001812-...`), `HIDP_CAPS` report lengths, and
/// synthesized `CompiledReportMap` + `HidP_*` metadata for direct consumption by
/// [`crate::router::UniversalDeviceRouter`].
pub fn enumerate_candidates() -> Result<Vec<crate::router::CandidateEndpoint>> {
    use crate::ble_hid::{extract_windows_bt_mac, is_windows_bluetooth_hid_path, TransportLink, TransportLinkKind};
    use crate::router::CandidateEndpoint;

    let mut out = Vec::new();
    unsafe {
        let mut guid: GUID = std::mem::zeroed();
        HidD_GetHidGuid(&raw mut guid);
        let raw_set = SetupDiGetClassDevsW(
            &raw const guid,
            ptr::null(),
            ptr::null_mut(),
            DIGCF_PRESENT | DIGCF_DEVICEINTERFACE,
        );
        if raw_set == -1 {
            bail!("SetupDiGetClassDevs failed");
        }
        let set = DevInfoSet(raw_set);

        let mut idx = 0u32;
        loop {
            let mut ifa: SP_DEVICE_INTERFACE_DATA = std::mem::zeroed();
            ifa.cbSize = std::mem::size_of::<SP_DEVICE_INTERFACE_DATA>() as u32;
            if SetupDiEnumDeviceInterfaces(set.0, ptr::null_mut(), &raw const guid, idx, &raw mut ifa)
                == 0
            {
                break;
            }
            idx += 1;

            let mut node: SP_DEVINFO_DATA = std::mem::zeroed();
            node.cbSize = std::mem::size_of::<SP_DEVINFO_DATA>() as u32;
            let mut req = 0u32;
            SetupDiGetDeviceInterfaceDetailW(
                set.0,
                &raw const ifa,
                ptr::null_mut(),
                0,
                &raw mut req,
                &raw mut node,
            );
            if (req as usize) < std::mem::size_of::<SP_DEVICE_INTERFACE_DETAIL_DATA_W>() {
                continue;
            }
            let mut buf = vec![0u32; (req as usize).div_ceil(std::mem::size_of::<u32>())];
            let detail = buf.as_mut_ptr().cast::<SP_DEVICE_INTERFACE_DETAIL_DATA_W>();
            // SAFETY: `buf` is u32-aligned (>= align_of::<SP_DEVICE_INTERFACE_DETAIL_DATA_W>())
            // and at least `size_of::<SP_DEVICE_INTERFACE_DETAIL_DATA_W>()` bytes long.
            (*detail).cbSize = if cfg!(target_pointer_width = "64") { 8 } else { 6 };
            if SetupDiGetDeviceInterfaceDetailW(
                set.0,
                &raw const ifa,
                detail,
                req,
                &raw mut req,
                &raw mut node,
            ) == 0
            {
                continue;
            }

            let path_ptr = ptr::addr_of!((*detail).DevicePath).cast::<u16>();
            let header_bytes = (path_ptr as usize).saturating_sub(detail as usize);
            let max_units = (req as usize).saturating_sub(header_bytes) / std::mem::size_of::<u16>();
            let path = wide_from_ptr(path_ptr, max_units);
            let Some(QueriedHidDevice {
                info,
                serial,
                hid_meta,
                report_map,
            }) = query_with_serial_meta_and_map(&path, true)
            else {
                continue;
            };

            let path_str = info.path.as_os_str().to_string_lossy().into_owned();
            let instance_id = (node.DevInst != 0)
                .then(|| super::research::windows::string_property(set.0, &node, &DEVPKEY_Device_InstanceId))
                .flatten();
            let container_id = (node.DevInst != 0)
                .then(|| {
                    super::research::windows::property(
                        set.0,
                        &node,
                        &DEVPKEY_Device_ContainerId,
                        DEVPROP_TYPE_GUID,
                    )
                    .and_then(|bytes| super::research::windows::format_non_null_guid(&bytes))
                })
                .flatten();

            let is_bt = is_windows_bluetooth_hid_path(&path_str)
                || instance_id
                    .as_deref()
                    .is_some_and(is_windows_bluetooth_hid_path);
            let kind = match crate::registry::builtin_link_mode(info.vid, info.pid) {
                Some("bluetooth") => TransportLinkKind::Bluetooth,
                Some("dongle") => TransportLinkKind::ProprietaryDongle,
                Some("wired") => TransportLinkKind::WiredUsb,
                _ if is_bt => TransportLinkKind::Bluetooth,
                _ if crate::ble_hid::is_known_wireless_dongle(info.vid, info.pid) => {
                    TransportLinkKind::ProprietaryDongle
                }
                _ => TransportLinkKind::WiredUsb,
            };
            let bt_mac = if is_bt {
                instance_id
                    .as_deref()
                    .and_then(extract_windows_bt_mac)
                    .or_else(|| extract_windows_bt_mac(&path_str))
            } else {
                None
            };
            let os_unit_key = container_id
                .map(|id| format!("win-container:{id}"))
                .unwrap_or(path_str);

            out.push(CandidateEndpoint {
                link: TransportLink {
                    kind,
                    os_unit_key,
                    vid: info.vid,
                    pid: info.pid,
                    serial,
                    bt_mac,
                    pnp_id: None,
                    os_battery: None,
                },
                name: (!info.product.is_empty()).then_some(info.product),
                usage_page: info.usage_page,
                usage: info.usage,
                input_len: info.input_len,
                output_len: info.output_len,
                feature_len: info.feature_len,
                extra: crate::router::CandidateEndpointMeta {
                    device_path: Some(info.path),
                    report_map: report_map.map(std::sync::Arc::new),
                    hid_meta: hid_meta.map(std::sync::Arc::new),
                    feature_reports: info.feature_reports,
                    output_reports: info.output_reports,
                }
                .into_opt_arc(),
            });
        }
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use crate::transport::parity::{Capture, Collection};

    #[test]
    fn pad_output_report_pads_short_buffers_and_rejects_invalid_sizes() {
        let mut scratch = Vec::new();
        let short = [0x11, 0xFF, 0x00, 0x0A];
        let padded = super::pad_output_report(&short, 64, &mut scratch).unwrap();
        assert_eq!(padded.len(), 64);
        assert_eq!(&padded[..4], &short);
        assert!(padded[4..].iter().all(|&b| b == 0));

        assert!(super::pad_output_report(&short, 0, &mut scratch).is_err());
        assert!(super::pad_output_report(&[], 64, &mut scratch).is_err());
        assert!(super::pad_output_report(&short, 3, &mut scratch).is_err());
        let exact = super::pad_output_report(&short, 4, &mut scratch).unwrap();
        assert_eq!(exact, &short);
    }

    /// Place the feature fields of every attached collection that has feature reports through
    /// Windows' parser, and check the placement against itself and the OS metadata: each field
    /// inside its report, no two overlapping, and as many as the value caps declare. Read-only: it
    /// opens collections and reads their preparsed data; nothing is sent to any device.
    ///
    /// `cargo test -p neuron --lib transport::windows_hid::tests::feature_layouts_of_attached_devices -- --ignored --nocapture`
    #[test]
    #[ignore = "reads the report layouts of the HID devices attached to this machine"]
    fn feature_layouts_of_attached_devices() {
        use crate::transport::research::ReportKind;
        let _wire = crate::transport::allow_real_hardware();
        let mut placed = 0;
        for d in crate::transport::enumerate().expect("enumerate").into_iter().filter(|d| d.feature_len > 1) {
            let name = format!("{:04x}:{:04x} {:#06x}/{:#06x}", d.vid, d.pid, d.usage_page, d.usage);
            let Ok(t) = crate::transport::open_path(&d.path) else {
                println!("{name}: not opened");
                continue;
            };
            let layout = match t.feature_layout() {
                Ok(l) => l,
                Err(e) => panic!("{name}: {e:#}"),
            };
            let meta = crate::transport::research_metadata(&d.path).expect("metadata");
            let declared: u32 = meta
                .fields
                .iter()
                .filter(|f| f.kind == ReportKind::Feature && !f.button && !f.alias)
                .map(|f| if f.is_range { u32::from(f.data_index_max - f.data_index_min) + 1 } else { u32::from(f.report_count.max(1)) })
                .sum();
            assert_eq!(layout.fields.len() as u32, declared, "{name}: one field per declared value");
            let mut ids: Vec<u8> = layout.fields.iter().map(|f| f.report_id).collect();
            ids.dedup();
            for id in ids {
                let len = layout.report_len[&id];
                assert_eq!(len, usize::from(d.feature_len), "{name}: Windows sizes every feature transfer alike");
                let mut fields: Vec<_> = layout.fields.iter().filter(|f| f.report_id == id).collect();
                fields.sort_by_key(|f| f.bit);
                for w in fields.windows(2) {
                    assert!(w[0].bit + u32::from(w[0].bits) <= w[1].bit, "{name}: report {id} fields overlap: {w:?}");
                }
                let end = fields.last().map_or(0, |f| f.bit + u32::from(f.bits));
                assert!(end as usize <= (len - 1) * 8, "{name}: report {id} runs past its {len} bytes");
                let shapes: Vec<String> = meta
                    .fields
                    .iter()
                    .filter(|f| f.kind == ReportKind::Feature && !f.button && f.report_id == id)
                    .map(|f| format!("{}x{}{}", f.report_count, f.bit_size.unwrap_or(0), if f.is_range { "r" } else { "" }))
                    .collect();
                println!("{name}: report {id}, {} fields, {end} of {} bits, caps {}", fields.len(), (len - 1) * 8, shapes.join(" "));
            }
            placed += 1;
        }
        assert!(placed > 0, "no collection with feature reports was placed");
    }

    /// Capture the Windows half of a HID parity fixture for every Razer device attached to this
    /// machine: the report lengths `HidP_GetCaps` derives from each device's own descriptor.
    /// Read-only — it enumerates and reads caps, and writes nothing to any device.
    ///
    /// `cargo test -p neuron --lib transport::windows_hid::tests::capture_parity_fixture -- --ignored --nocapture`
    #[test]
    #[ignore = "captures a fixture from the HID devices attached to this machine"]
    fn capture_parity_fixture() {
        const RAZER: u16 = 0x1532;
        let _wire = crate::transport::allow_real_hardware();
        let found = crate::transport::enumerate().expect("enumerate");

        let mut by_pid: std::collections::BTreeMap<u16, Capture> = std::collections::BTreeMap::new();
        for d in found.into_iter().filter(|d| d.vid == RAZER) {
            let entry = by_pid.entry(d.pid).or_insert_with(|| Capture {
                source: "windows-hidp-getcaps".into(),
                vid: d.vid,
                pid: d.pid,
                product: d.product.clone(),
                report_descriptor_hex: None,
                collections: Vec::new(),
                provenance: None,
            });
            if entry.product.is_empty() {
                entry.product = d.product.clone();
            }
            let col = Collection {
                usage_page: d.usage_page,
                usage: d.usage,
                feature_len: d.feature_len,
                input_len: d.input_len,
                output_len: d.output_len,
            };
            println!(
                "  {:#06x}/{:#06x} f={:<4} i={:<4} o={:<4} {}",
                d.usage_page,
                d.usage,
                d.feature_len,
                d.input_len,
                d.output_len,
                d.path.as_os_str().to_string_lossy()
            );
            // One HID interface per top-level collection on Windows, so a repeated usage pair is
            // the same collection seen twice, not a second one.
            if !entry.collections.contains(&col) {
                entry.collections.push(col);
            }
        }

        assert!(!by_pid.is_empty(), "no Razer devices attached — nothing to capture");
        for (pid, cap) in &by_pid {
            let path = cap.write("windows").expect("write fixture");
            println!(
                "{pid:04x} {:<28} {} collection(s) -> {}",
                cap.product,
                cap.collections.len(),
                path.display()
            );
            for c in &cap.collections {
                println!(
                    "    {:#06x}/{:#06x}  feature={:<4} input={:<4} output={}",
                    c.usage_page, c.usage, c.feature_len, c.input_len, c.output_len
                );
            }
        }
    }
}
