// SPDX-FileCopyrightText: 2026 Woflo Labs
// SPDX-License-Identifier: GPL-3.0-or-later
// Additional permission: Neuron-Woflo exception; see repository-root LICENSE.md.

//! Read-only host USB xHCI, Bluetooth, and filter-driver diagnostics (`neuron universal doctor`).
//!
//! Surfaces silent OS-level hazards that hide or reject peripherals before HID enumeration ever
//! sees them:
//! - Physical USB xHCI root-hub ports reporting an active connection with `VID=0000 / PID=0000`
//!   and `DeviceAddress=0` (failed descriptor enumeration, broken `D-` wire, or deep-suspended
//!   USB 3.0 device without an active driver key).
//! - Conflicting USB class filter drivers (`USBPcap` + `VBoxUSBMon` / `usbipd-win`) and virtual
//!   controller / cloaking drivers (`HidHide`, `ViGEmBus`).
//! - Local Bluetooth radio presence and stale remembered-but-unauthenticated ghost records
//!   (a primary cause of Windows `BTHUSB Event 16` / `ERROR_NOT_AUTHENTICATED` on Nintendo pads).
//! - Installed vendor services that can contend for HID pipes (Armoury Crate, Razer Synapse).
//!
//! Strictly read-only: never writes to hardware, never mutates registry keys, and never spawns
//! external shells.

use serde::Serialize;

/// Diagnostic severity level for a detected host-stack hazard.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum HazardSeverity {
    Info,
    Warning,
    Error,
}

/// One actionable host-stack diagnostic finding.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct HostStackHazard {
    pub severity: HazardSeverity,
    pub area: &'static str,
    pub code: &'static str,
    pub summary: String,
    pub remediation: String,
}

/// Physical USB root-hub port reporting a connection without valid VID/PID/Address descriptors.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct UsbGhostPort {
    pub hub_path: String,
    pub port: u32,
    pub connection_status: u32,
    pub status_label: &'static str,
    pub has_driver_key: bool,
}

/// Local Bluetooth adapter discovered via OS APIs (read-only).
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct BtRadioDiag {
    pub name: String,
    pub mac: String,
    pub manufacturer: u16,
    pub lmp_subversion: u16,
}

/// Remembered Bluetooth record that is not authenticated (stale pairing ghost).
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct BtGhostDevice {
    pub name: String,
    pub mac: String,
    pub remembered: bool,
    pub authenticated: bool,
    pub connected: bool,
}

/// Full read-only host bus & driver diagnostic snapshot.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize)]
pub struct HostBusDiagnostics {
    pub os: &'static str,
    pub usb_hubs_scanned: usize,
    pub usb_active_ports: usize,
    pub usb_ghost_ports: Vec<UsbGhostPort>,
    pub usb_class_lower_filters: Vec<String>,
    pub usb_class_upper_filters: Vec<String>,
    pub bt_radios: Vec<BtRadioDiag>,
    pub bt_ghost_devices: Vec<BtGhostDevice>,
    pub installed_services: Vec<String>,
    pub hazards: Vec<HostStackHazard>,
}

/// Map Win32 `USB_CONNECTION_STATUS` enum integers to human-readable labels.
#[must_use]
pub const fn usb_connection_status_label(status: u32) -> &'static str {
    match status {
        0 => "NoDeviceConnected",
        1 => "DeviceConnected",
        2 => "DeviceFailedEnumeration",
        3 => "DeviceGeneralFailure",
        4 => "DeviceCausedOvercurrent",
        5 => "DeviceNotEnoughPower",
        6 => "DeviceNotEnoughBandwidth",
        7 => "DeviceHubNestedTooDeeply",
        8 => "DeviceInLegacyHub",
        9 => "DeviceEnumerating",
        10 => "DeviceReset",
        _ => "Unknown",
    }
}

/// Evaluate structured diagnostic hazards from a collected [`HostBusDiagnostics`] snapshot.
///
/// Pure and cross-platform so every detection rule is unit-tested independently of live OS state.
pub fn evaluate_hazards(diag: &mut HostBusDiagnostics) {
    diag.hazards.clear();

    for port in &diag.usb_ghost_ports {
        let hard_fail = port.connection_status >= 2;
        let severity = if hard_fail {
            HazardSeverity::Error
        } else {
            HazardSeverity::Warning
        };
        let summary = if hard_fail {
            format!(
                "USB port {:02} reports {} (VID=0000, Addr=0) with no enumerated PnP device",
                port.port, port.status_label
            )
        } else {
            format!(
                "USB port {:02} reports {} with VID=0000 / Addr=0 and no driver key (failed descriptor read or deep-suspended USB 3.0 device)",
                port.port, port.status_label
            )
        };
        diag.hazards.push(HostStackHazard {
            severity,
            area: "usb",
            code: if hard_fail {
                "usb_port_failed_enumeration"
            } else {
                "usb_port_ghost_or_suspended"
            },
            summary,
            remediation: "Unplug one suspect cable/controller at a time and re-run `neuron universal doctor` to isolate a damaged D+/D- data line, charge-only cable, or filter conflict.".into(),
        });
    }

    let has_usbpcap = diag
        .usb_class_lower_filters
        .iter()
        .chain(diag.usb_class_upper_filters.iter())
        .any(|f| f.eq_ignore_ascii_case("USBPcap"));
    let has_vbox_usb = diag
        .installed_services
        .iter()
        .any(|s| s.eq_ignore_ascii_case("VBoxUSBMon"));
    if has_usbpcap && has_vbox_usb {
        diag.hazards.push(HostStackHazard {
            severity: HazardSeverity::Warning,
            area: "usb",
            code: "usbpcap_vboxusbmon_conflict",
            summary: "Both USBPcap (USB class filter) and VBoxUSBMon (usbipd-win) are installed; this combination is known to disrupt Windows 11 USB enumeration.".into(),
            remediation: "Uninstall USBPcap if you are not actively capturing USB packets, then reboot so the USB class filter stack reloads cleanly.".into(),
        });
    } else if has_usbpcap {
        diag.hazards.push(HostStackHazard {
            severity: HazardSeverity::Warning,
            area: "usb",
            code: "usbpcap_filter_installed",
            summary: "USBPcap is registered as a USB class filter driver; older USBPcap builds can break USB descriptor enumeration on Windows 11.".into(),
            remediation: "Update or uninstall USBPcap if USB controllers fail to enumerate or drop packets.".into(),
        });
    }

    if diag.installed_services.iter().any(|s| s.eq_ignore_ascii_case("HidHide")) {
        diag.hazards.push(HostStackHazard {
            severity: HazardSeverity::Warning,
            area: "hid",
            code: "hidhide_installed",
            summary: "HidHide driver service is installed and may cloak physical gamepads from Neuron.".into(),
            remediation: "Open HidHide Configuration Client and allow-list `neuron.exe` / `neuron-app.exe` (or disable cloaking) if a connected controller is invisible.".into(),
        });
    }

    let vendor_daemons: Vec<&str> = diag
        .installed_services
        .iter()
        .filter(|s| {
            matches!(
                s.to_ascii_lowercase().as_str(),
                "armourycratecontrolinterface"
                    | "asusoptimization"
                    | "razer synapse service"
                    | "rzactionsvc"
            )
        })
        .map(String::as_str)
        .collect();
    if !vendor_daemons.is_empty() {
        diag.hazards.push(HostStackHazard {
            severity: HazardSeverity::Info,
            area: "hid",
            code: "vendor_service_present",
            summary: format!(
                "Vendor control service(s) configured on this host: {}",
                vendor_daemons.join(", ")
            ),
            remediation: "If lighting or settings flicker or read back unexpectedly, pause or quit the vendor suite so only one process owns the HID pipe.".into(),
        });
    }

    if diag.bt_radios.is_empty() {
        diag.hazards.push(HostStackHazard {
            severity: HazardSeverity::Info,
            area: "bluetooth",
            code: "no_bt_radio",
            summary: "No active local Bluetooth radio was enumerated.".into(),
            remediation: "Enable Bluetooth in OS settings or verify the Bluetooth USB adapter is seated if pairing wireless controllers.".into(),
        });
    }

    for ghost in &diag.bt_ghost_devices {
        let is_nintendo = ghost.name.contains("Pro Controller")
            || ghost.name.contains("Joy-Con")
            || crate::nintendo::is_nintendo_legacy_bt_name(&ghost.name);
        diag.hazards.push(HostStackHazard {
            severity: HazardSeverity::Warning,
            area: "bluetooth",
            code: "bt_unauthenticated_ghost",
            summary: format!(
                "Stale unauthenticated Bluetooth record '{}' ({}) is remembered without completed link authentication.",
                ghost.name, ghost.mac
            ),
            remediation: if is_nintendo {
                "Remove this cached entry before re-pairing (`neuron universal pair-wiimote` purges Wii/Wii U ghosts automatically). On desktop PCs, verify external rear 2.4 GHz antennas and update the Bluetooth radio driver if `BTHUSB Event 16` repeats.".into()
            } else {
                "Remove the stale Bluetooth pairing entry and re-pair the device cleanly.".into()
            },
        });
    }
}

/// Collect live read-only host USB, Bluetooth, and driver diagnostics for this machine.
#[must_use]
pub fn collect_live() -> HostBusDiagnostics {
    #[cfg(windows)]
    let mut diag = win_collect::collect();
    #[cfg(target_os = "linux")]
    let mut diag = linux_collect::collect();
    #[cfg(not(any(windows, target_os = "linux")))]
    let mut diag = HostBusDiagnostics {
        os: std::env::consts::OS,
        ..Default::default()
    };
    evaluate_hazards(&mut diag);
    diag
}

#[cfg(windows)]
mod win_collect {
    use std::ffi::c_void;
    use std::mem::{size_of, zeroed};
    use std::ptr::{null, null_mut};

    use windows_sys::core::GUID;
    use windows_sys::Win32::Devices::DeviceAndDriverInstallation::{
        SetupDiDestroyDeviceInfoList, SetupDiEnumDeviceInterfaces, SetupDiGetClassDevsW,
        SetupDiGetDeviceInterfaceDetailW, DIGCF_DEVICEINTERFACE, DIGCF_PRESENT,
        SP_DEVICE_INTERFACE_DATA, SP_DEVICE_INTERFACE_DETAIL_DATA_W,
    };
    use windows_sys::Win32::Foundation::{
        CloseHandle, FreeLibrary, BOOL, ERROR_SUCCESS, GENERIC_READ, GENERIC_WRITE, HANDLE,
        HMODULE, INVALID_HANDLE_VALUE, SYSTEMTIME,
    };
    use windows_sys::Win32::Storage::FileSystem::{
        CreateFileW, FILE_SHARE_READ, FILE_SHARE_WRITE, OPEN_EXISTING,
    };
    use windows_sys::Win32::System::LibraryLoader::{GetProcAddress, LoadLibraryW};
    use windows_sys::Win32::System::Registry::{
        RegCloseKey, RegOpenKeyExW, RegQueryValueExW, HKEY, HKEY_LOCAL_MACHINE, KEY_READ,
        REG_DWORD, REG_MULTI_SZ,
    };

    use super::{
        usb_connection_status_label, BtGhostDevice, BtRadioDiag, HostBusDiagnostics, UsbGhostPort,
    };

    const IOCTL_USB_GET_NODE_INFORMATION: u32 = 0x0022_0408;
    const IOCTL_USB_GET_NODE_CONNECTION_INFORMATION_EX: u32 = 0x0022_0448;
    const IOCTL_USB_GET_NODE_CONNECTION_DRIVERKEY_NAME: u32 = 0x0022_0420;

    /// `GUID_DEVINTERFACE_USB_HUB = {F18A0E88-C30C-11D0-8815-00A0C906BED8}`.
    const GUID_DEVINTERFACE_USB_HUB: GUID = GUID {
        data1: 0xF18A_0E88,
        data2: 0xC30C,
        data3: 0x11D0,
        data4: [0x88, 0x15, 0x00, 0xA0, 0xC9, 0x06, 0xBE, 0xD8],
    };

    type FnDeviceIoControl = unsafe extern "system" fn(
        HANDLE,
        u32,
        *const c_void,
        u32,
        *mut c_void,
        u32,
        *mut u32,
        *mut c_void,
    ) -> BOOL;

    struct LibGuard(HMODULE);
    impl Drop for LibGuard {
        fn drop(&mut self) {
            if !self.0.is_null() {
                unsafe { FreeLibrary(self.0) };
            }
        }
    }

    struct HandleGuard(HANDLE);
    impl Drop for HandleGuard {
        fn drop(&mut self) {
            if !self.0.is_null() && self.0 != INVALID_HANDLE_VALUE {
                unsafe { CloseHandle(self.0) };
            }
        }
    }

    fn utf16_z(s: &str) -> Vec<u16> {
        s.encode_utf16().chain(std::iter::once(0)).collect()
    }

    fn decode_wide_slice(buf: &[u16]) -> String {
        let len = buf.iter().position(|&c| c == 0).unwrap_or(buf.len());
        String::from_utf16_lossy(&buf[..len])
    }

    fn read_reg_multi_sz(subkey: &str, value_name: &str) -> Vec<String> {
        let mut hkey: HKEY = null_mut();
        let sub_w = utf16_z(subkey);
        let rc = unsafe { RegOpenKeyExW(HKEY_LOCAL_MACHINE, sub_w.as_ptr(), 0, KEY_READ, &mut hkey) };
        if rc != ERROR_SUCCESS || hkey.is_null() {
            return Vec::new();
        }
        let val_w = utf16_z(value_name);
        let mut ty: u32 = 0;
        let mut bytes: u32 = 0;
        let rc = unsafe {
            RegQueryValueExW(hkey, val_w.as_ptr(), null(), &mut ty, null_mut(), &mut bytes)
        };
        if rc != ERROR_SUCCESS || ty != REG_MULTI_SZ || !(2..=65536).contains(&bytes) {
            unsafe { RegCloseKey(hkey) };
            return Vec::new();
        }
        let mut raw = vec![0u16; (bytes as usize).div_ceil(2)];
        let rc = unsafe {
            RegQueryValueExW(
                hkey,
                val_w.as_ptr(),
                null(),
                &mut ty,
                raw.as_mut_ptr().cast::<u8>(),
                &mut bytes,
            )
        };
        unsafe { RegCloseKey(hkey) };
        if rc != ERROR_SUCCESS {
            return Vec::new();
        }
        let mut out = Vec::new();
        for chunk in raw.split(|&c| c == 0) {
            if !chunk.is_empty() {
                out.push(String::from_utf16_lossy(chunk));
            }
        }
        out
    }

    fn service_is_enabled(name: &str) -> bool {
        let subkey = format!(r"SYSTEM\CurrentControlSet\Services\{name}");
        let mut hkey: HKEY = null_mut();
        let sub_w = utf16_z(&subkey);
        let rc = unsafe { RegOpenKeyExW(HKEY_LOCAL_MACHINE, sub_w.as_ptr(), 0, KEY_READ, &mut hkey) };
        if rc != ERROR_SUCCESS || hkey.is_null() {
            return false;
        }
        let val_w = utf16_z("Start");
        let mut ty: u32 = 0;
        let mut data: u32 = 4;
        let mut bytes: u32 = size_of::<u32>() as u32;
        let rc = unsafe {
            RegQueryValueExW(
                hkey,
                val_w.as_ptr(),
                null(),
                &mut ty,
                (&raw mut data).cast::<u8>(),
                &mut bytes,
            )
        };
        unsafe { RegCloseKey(hkey) };
        rc == ERROR_SUCCESS && ty == REG_DWORD && data <= 3
    }

    fn scan_usb_hubs(diag: &mut HostBusDiagnostics) {
        let k32 = LibGuard(unsafe { LoadLibraryW(utf16_z("kernel32.dll").as_ptr()) });
        if k32.0.is_null() {
            return;
        }
        let Some(dev_io_sym) = (unsafe { GetProcAddress(k32.0, c"DeviceIoControl".as_ptr().cast::<u8>()) }) else {
            return;
        };
        let device_io_control: FnDeviceIoControl = unsafe {
            std::mem::transmute::<unsafe extern "system" fn() -> isize, FnDeviceIoControl>(dev_io_sym)
        };

        let set = unsafe {
            SetupDiGetClassDevsW(
                &GUID_DEVINTERFACE_USB_HUB,
                null(),
                null_mut(),
                DIGCF_PRESENT | DIGCF_DEVICEINTERFACE,
            )
        };
        if set == -1 {
            return;
        }

        let mut idx = 0u32;
        loop {
            let mut ifd: SP_DEVICE_INTERFACE_DATA = unsafe { zeroed() };
            ifd.cbSize = size_of::<SP_DEVICE_INTERFACE_DATA>() as u32;
            if unsafe {
                SetupDiEnumDeviceInterfaces(set, null_mut(), &GUID_DEVINTERFACE_USB_HUB, idx, &mut ifd)
            } == 0
            {
                break;
            }
            idx += 1;

            let mut req = 0u32;
            unsafe {
                SetupDiGetDeviceInterfaceDetailW(set, &ifd, null_mut(), 0, &mut req, null_mut());
            }
            if (req as usize) < size_of::<SP_DEVICE_INTERFACE_DETAIL_DATA_W>() || req > 16384 {
                continue;
            }
            let mut buf = vec![0u32; (req as usize).div_ceil(4)];
            let detail = buf.as_mut_ptr().cast::<SP_DEVICE_INTERFACE_DETAIL_DATA_W>();
            unsafe {
                (*detail).cbSize = if cfg!(target_pointer_width = "64") { 8 } else { 6 };
                if SetupDiGetDeviceInterfaceDetailW(set, &ifd, detail, req, &mut req, null_mut()) == 0 {
                    continue;
                }
            }
            let path_ptr = unsafe { std::ptr::addr_of!((*detail).DevicePath).cast::<u16>() };
            let header_bytes = (path_ptr as usize).saturating_sub(detail as usize);
            let max_units = (req as usize).saturating_sub(header_bytes) / 2;
            let wide_slice = unsafe { std::slice::from_raw_parts(path_ptr, max_units) };
            let hub_path = decode_wide_slice(wide_slice);
            let wide_z = utf16_z(&hub_path);

            let mut h = unsafe {
                CreateFileW(
                    wide_z.as_ptr(),
                    GENERIC_READ | GENERIC_WRITE,
                    FILE_SHARE_READ | FILE_SHARE_WRITE,
                    null(),
                    OPEN_EXISTING,
                    0,
                    null_mut(),
                )
            };
            if h == INVALID_HANDLE_VALUE {
                h = unsafe {
                    CreateFileW(
                        wide_z.as_ptr(),
                        GENERIC_WRITE,
                        FILE_SHARE_READ | FILE_SHARE_WRITE,
                        null(),
                        OPEN_EXISTING,
                        0,
                        null_mut(),
                    )
                };
            }
            if h == INVALID_HANDLE_VALUE {
                continue;
            }
            let _hg = HandleGuard(h);
            diag.usb_hubs_scanned += 1;

            let mut node_info = [0u8; 128];
            let mut ret = 0u32;
            let ok = unsafe {
                device_io_control(
                    h,
                    IOCTL_USB_GET_NODE_INFORMATION,
                    node_info.as_ptr().cast::<c_void>(),
                    node_info.len() as u32,
                    node_info.as_mut_ptr().cast::<c_void>(),
                    node_info.len() as u32,
                    &mut ret,
                    null_mut(),
                )
            };
            if ok == 0 || ret < 7 {
                continue;
            }
            let num_ports = u32::from(node_info[6]);
            for port in 1..=num_ports {
                let mut ex = [0u8; 256];
                ex[..4].copy_from_slice(&port.to_le_bytes());
                let mut ex_ret = 0u32;
                let ex_ok = unsafe {
                    device_io_control(
                        h,
                        IOCTL_USB_GET_NODE_CONNECTION_INFORMATION_EX,
                        ex.as_ptr().cast::<c_void>(),
                        ex.len() as u32,
                        ex.as_mut_ptr().cast::<c_void>(),
                        ex.len() as u32,
                        &mut ex_ret,
                        null_mut(),
                    )
                };
                if ex_ok == 0 || ex_ret < 35 {
                    continue;
                }
                // `USB_NODE_CONNECTION_INFORMATION_EX` uses `#include <pshpack1.h>` (1-byte packed):
                // [0..4] ConnectionIndex, [4..22] DeviceDescriptor (VID@12, PID@14), [25..27] DeviceAddress, [31..35] ConnectionStatus.
                let conn_status = u32::from_le_bytes([ex[31], ex[32], ex[33], ex[34]]);
                if conn_status == 0 {
                    continue;
                }
                diag.usb_active_ports += 1;
                let vid = u16::from_le_bytes([ex[12], ex[13]]);
                let pid = u16::from_le_bytes([ex[14], ex[15]]);
                let addr = u16::from_le_bytes([ex[25], ex[26]]);
                if vid == 0 && pid == 0 && addr == 0 {
                    let mut drv = [0u8; 512];
                    drv[..4].copy_from_slice(&port.to_le_bytes());
                    let mut drv_ret = 0u32;
                    let drv_ok = unsafe {
                        device_io_control(
                            h,
                            IOCTL_USB_GET_NODE_CONNECTION_DRIVERKEY_NAME,
                            drv.as_ptr().cast::<c_void>(),
                            drv.len() as u32,
                            drv.as_mut_ptr().cast::<c_void>(),
                            drv.len() as u32,
                            &mut drv_ret,
                            null_mut(),
                        )
                    };
                    let has_driver_key = drv_ok != 0
                        && drv_ret >= 10
                        && u32::from_le_bytes([drv[4], drv[5], drv[6], drv[7]]) > 8;
                    diag.usb_ghost_ports.push(UsbGhostPort {
                        hub_path: hub_path.clone(),
                        port,
                        connection_status: conn_status,
                        status_label: usb_connection_status_label(conn_status),
                        has_driver_key,
                    });
                }
            }
        }
        unsafe { SetupDiDestroyDeviceInfoList(set) };
    }

    #[repr(C)]
    #[derive(Clone, Copy)]
    union BtAddrInner {
        ull_long: u64,
        rg_bytes: [u8; 6],
    }

    #[repr(C)]
    #[derive(Clone, Copy)]
    struct BtAddr {
        inner: BtAddrInner,
    }

    #[repr(C)]
    #[derive(Clone, Copy)]
    struct BtFindRadioParams {
        dw_size: u32,
    }

    #[repr(C)]
    #[derive(Clone, Copy)]
    struct BtRadioInfo {
        dw_size: u32,
        address: BtAddr,
        sz_name: [u16; 248],
        ul_class_of_device: u32,
        lmp_subversion: u16,
        manufacturer: u16,
    }

    #[repr(C)]
    #[derive(Clone, Copy)]
    struct BtDevSearchParams {
        dw_size: u32,
        f_return_authenticated: BOOL,
        f_return_remembered: BOOL,
        f_return_unknown: BOOL,
        f_return_connected: BOOL,
        f_issue_inquiry: BOOL,
        c_timeout_multiplier: u8,
        h_radio: HANDLE,
    }

    #[repr(C)]
    #[derive(Clone, Copy)]
    struct BtDevInfo {
        dw_size: u32,
        address: BtAddr,
        ul_class_of_device: u32,
        f_connected: BOOL,
        f_remembered: BOOL,
        f_authenticated: BOOL,
        st_last_seen: SYSTEMTIME,
        st_last_used: SYSTEMTIME,
        sz_name: [u16; 248],
    }

    type FnFindFirstRadio = unsafe extern "system" fn(*const BtFindRadioParams, *mut HANDLE) -> isize;
    type FnFindNextRadio = unsafe extern "system" fn(isize, *mut HANDLE) -> BOOL;
    type FnFindRadioClose = unsafe extern "system" fn(isize) -> BOOL;
    type FnGetRadioInfo = unsafe extern "system" fn(HANDLE, *mut BtRadioInfo) -> u32;
    type FnFindFirstDevice = unsafe extern "system" fn(*const BtDevSearchParams, *mut BtDevInfo) -> isize;
    type FnFindNextDevice = unsafe extern "system" fn(isize, *mut BtDevInfo) -> BOOL;
    type FnFindDeviceClose = unsafe extern "system" fn(isize) -> BOOL;

    fn fmt_rg_mac(rg: [u8; 6]) -> String {
        format!(
            "{:02X}:{:02X}:{:02X}:{:02X}:{:02X}:{:02X}",
            rg[5], rg[4], rg[3], rg[2], rg[1], rg[0]
        )
    }

    fn scan_bluetooth(diag: &mut HostBusDiagnostics) {
        let bt = LibGuard(unsafe { LoadLibraryW(utf16_z("BluetoothAPIs.dll").as_ptr()) });
        if bt.0.is_null() {
            return;
        }
        macro_rules! load_opt {
            ($name:literal, $ty:ty) => {{
                match unsafe { GetProcAddress(bt.0, $name.as_ptr().cast::<u8>()) } {
                    Some(p) => unsafe { std::mem::transmute::<unsafe extern "system" fn() -> isize, $ty>(p) },
                    None => return,
                }
            }};
        }
        let find_first_radio: FnFindFirstRadio = load_opt!(c"BluetoothFindFirstRadio", FnFindFirstRadio);
        let find_next_radio: FnFindNextRadio = load_opt!(c"BluetoothFindNextRadio", FnFindNextRadio);
        let find_radio_close: FnFindRadioClose = load_opt!(c"BluetoothFindRadioClose", FnFindRadioClose);
        let get_radio_info: FnGetRadioInfo = load_opt!(c"BluetoothGetRadioInfo", FnGetRadioInfo);
        let find_first_dev: FnFindFirstDevice = load_opt!(c"BluetoothFindFirstDevice", FnFindFirstDevice);
        let find_next_dev: FnFindNextDevice = load_opt!(c"BluetoothFindNextDevice", FnFindNextDevice);
        let find_dev_close: FnFindDeviceClose = load_opt!(c"BluetoothFindDeviceClose", FnFindDeviceClose);

        let params = BtFindRadioParams {
            dw_size: size_of::<BtFindRadioParams>() as u32,
        };
        let mut h_radio: HANDLE = null_mut();
        let h_find = unsafe { find_first_radio(&params, &mut h_radio) };
        if h_find == 0 || h_radio.is_null() {
            if h_find != 0 {
                unsafe { find_radio_close(h_find) };
            }
            if !h_radio.is_null() {
                unsafe { CloseHandle(h_radio) };
            }
            return;
        }

        let mut radios = vec![HandleGuard(h_radio)];
        loop {
            let mut next: HANDLE = null_mut();
            if unsafe { find_next_radio(h_find, &mut next) } == 0 {
                break;
            }
            if !next.is_null() {
                radios.push(HandleGuard(next));
            }
        }
        unsafe { find_radio_close(h_find) };

        let mut seen_ghost_macs = Vec::new();
        for r in &radios {
            let mut info: BtRadioInfo = unsafe { zeroed() };
            info.dw_size = size_of::<BtRadioInfo>() as u32;
            if unsafe { get_radio_info(r.0, &mut info) } == ERROR_SUCCESS {
                let rg = unsafe { info.address.inner.rg_bytes };
                diag.bt_radios.push(BtRadioDiag {
                    name: decode_wide_slice(&info.sz_name),
                    mac: fmt_rg_mac(rg),
                    manufacturer: info.manufacturer,
                    lmp_subversion: info.lmp_subversion,
                });
            }

            // Cached-only query (f_issue_inquiry = 0) so diagnostics finish in milliseconds.
            let search = BtDevSearchParams {
                dw_size: size_of::<BtDevSearchParams>() as u32,
                f_return_authenticated: 1,
                f_return_remembered: 1,
                f_return_unknown: 0,
                f_return_connected: 1,
                f_issue_inquiry: 0,
                c_timeout_multiplier: 1,
                h_radio: r.0,
            };
            let mut dev: BtDevInfo = unsafe { zeroed() };
            dev.dw_size = size_of::<BtDevInfo>() as u32;
            let h_dev = unsafe { find_first_dev(&search, &mut dev) };
            if h_dev == 0 {
                continue;
            }
            loop {
                if dev.f_remembered != 0 && dev.f_authenticated == 0 {
                    let rg = unsafe { dev.address.inner.rg_bytes };
                    let mac = fmt_rg_mac(rg);
                    if !seen_ghost_macs.contains(&mac) {
                        seen_ghost_macs.push(mac.clone());
                        diag.bt_ghost_devices.push(BtGhostDevice {
                            name: decode_wide_slice(&dev.sz_name),
                            mac,
                            remembered: true,
                            authenticated: false,
                            connected: dev.f_connected != 0,
                        });
                    }
                }
                dev = unsafe { zeroed() };
                dev.dw_size = size_of::<BtDevInfo>() as u32;
                if unsafe { find_next_dev(h_dev, &mut dev) } == 0 {
                    break;
                }
            }
            unsafe { find_dev_close(h_dev) };
        }
    }

    pub fn collect() -> HostBusDiagnostics {
        let mut diag = HostBusDiagnostics {
            os: std::env::consts::OS,
            ..Default::default()
        };
        const USB_CLASS_KEY: &str =
            r"SYSTEM\CurrentControlSet\Control\Class\{36fc9e60-c465-11cf-8056-444553540000}";
        diag.usb_class_lower_filters = read_reg_multi_sz(USB_CLASS_KEY, "LowerFilters");
        diag.usb_class_upper_filters = read_reg_multi_sz(USB_CLASS_KEY, "UpperFilters");

        const WATCHED_SERVICES: &[&str] = &[
            "USBPcap",
            "VBoxUSBMon",
            "HidHide",
            "ViGEmBus",
            "Oculus_ViGEmBus",
            "GameInputSvc",
            "ArmouryCrateControlInterface",
            "ASUSOptimization",
            "Razer Synapse Service",
            "RzActionSvc",
        ];
        for svc in WATCHED_SERVICES {
            if service_is_enabled(svc) {
                diag.installed_services.push((*svc).to_string());
            }
        }

        scan_usb_hubs(&mut diag);
        scan_bluetooth(&mut diag);
        diag
    }
}

#[cfg(target_os = "linux")]
mod linux_collect {
    use super::{BtRadioDiag, HostBusDiagnostics};

    pub fn collect() -> HostBusDiagnostics {
        let mut diag = HostBusDiagnostics {
            os: std::env::consts::OS,
            ..Default::default()
        };
        if let Ok(entries) = std::fs::read_dir("/sys/bus/usb/devices") {
            for e in entries.flatten() {
                let name = e.file_name().to_string_lossy().into_owned();
                if name.starts_with("usb") {
                    diag.usb_hubs_scanned += 1;
                } else if !name.contains(':') && e.path().join("idVendor").exists() {
                    diag.usb_active_ports += 1;
                }
            }
        }
        if let Ok(entries) = std::fs::read_dir("/sys/class/bluetooth") {
            for e in entries.flatten() {
                let name = e.file_name().to_string_lossy().into_owned();
                if !name.starts_with("hci") || name.contains(':') {
                    continue;
                }
                let mac = std::fs::read_to_string(e.path().join("address"))
                    .map(|s| s.trim().to_ascii_uppercase())
                    .unwrap_or_default();
                diag.bt_radios.push(BtRadioDiag {
                    name,
                    mac,
                    manufacturer: 0,
                    lmp_subversion: 0,
                });
            }
        }
        diag
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn evaluate_hazards_flags_usb_ghosts_filter_conflicts_and_bt_ghosts() {
        let mut diag = HostBusDiagnostics {
            os: "windows",
            usb_hubs_scanned: 1,
            usb_active_ports: 8,
            usb_ghost_ports: vec![
                UsbGhostPort {
                    hub_path: r"\\?\usb#root_hub30".into(),
                    port: 3,
                    connection_status: 1,
                    status_label: usb_connection_status_label(1),
                    has_driver_key: false,
                },
                UsbGhostPort {
                    hub_path: r"\\?\usb#root_hub30".into(),
                    port: 4,
                    connection_status: 2,
                    status_label: usb_connection_status_label(2),
                    has_driver_key: false,
                },
            ],
            usb_class_lower_filters: vec!["USBPcap".into()],
            usb_class_upper_filters: Vec::new(),
            bt_radios: vec![BtRadioDiag {
                name: "DESKTOP".into(),
                mac: "F4:7B:09:39:1E:FC".into(),
                manufacturer: 2,
                lmp_subversion: 256,
            }],
            bt_ghost_devices: vec![BtGhostDevice {
                name: "Pro Controller".into(),
                mac: "DC:68:EB:F3:1A:8A".into(),
                remembered: true,
                authenticated: false,
                connected: false,
            }],
            installed_services: vec![
                "VBoxUSBMon".into(),
                "HidHide".into(),
                "ArmouryCrateControlInterface".into(),
            ],
            hazards: Vec::new(),
        };

        evaluate_hazards(&mut diag);
        let codes: Vec<&str> = diag.hazards.iter().map(|h| h.code).collect();
        assert!(codes.contains(&"usb_port_ghost_or_suspended"));
        assert!(codes.contains(&"usb_port_failed_enumeration"));
        assert!(codes.contains(&"usbpcap_vboxusbmon_conflict"));
        assert!(codes.contains(&"hidhide_installed"));
        assert!(codes.contains(&"vendor_service_present"));
        assert!(codes.contains(&"bt_unauthenticated_ghost"));
        assert!(!codes.contains(&"no_bt_radio"));

        let err_count = diag
            .hazards
            .iter()
            .filter(|h| h.severity == HazardSeverity::Error)
            .count();
        assert_eq!(err_count, 1);
    }

    #[test]
    fn clean_host_emits_only_no_bt_radio_when_absent_and_zero_when_healthy() {
        let mut clean = HostBusDiagnostics {
            os: "windows",
            usb_hubs_scanned: 1,
            usb_active_ports: 5,
            bt_radios: vec![BtRadioDiag {
                name: "PC".into(),
                mac: "AA:BB:CC:DD:EE:FF".into(),
                manufacturer: 2,
                lmp_subversion: 1,
            }],
            ..Default::default()
        };
        evaluate_hazards(&mut clean);
        assert!(clean.hazards.is_empty());

        clean.bt_radios.clear();
        evaluate_hazards(&mut clean);
        assert_eq!(clean.hazards.len(), 1);
        assert_eq!(clean.hazards[0].code, "no_bt_radio");
    }
}
