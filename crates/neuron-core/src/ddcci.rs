// SPDX-FileCopyrightText: 2026 Woflo Labs
// SPDX-License-Identifier: GPL-3.0-or-later
// Additional permission: Neuron-Woflo exception; see repository-root LICENSE.md.

//! Universal VESA DDC/CI & MCCS Monitor Control (`I2C 0x37`, host `0x51`).
//!
//! Controls monitor backlight brightness (`0x10`), contrast (`0x12`), input source / KVM switching
//! (`0x60`), audio speaker volume (`0x62`), and power mode (`0xD6`) directly over DisplayPort,
//! HDMI, or USB-C without vendor monitor bloatware.

use anyhow::{ensure, Result};

use crate::facet::{CapabilityBackend, HardwareDescriptor};

/// 7-bit I2C slave address for DDC/CI monitors (8-bit write `0x6E`, read `0x6F`).
pub const DDCCI_I2C_ADDR: u8 = 0x37;
/// Implicit 8-bit write address seeded into outbound DDC/CI XOR checksums.
pub const DDCCI_WRITE_ADDR: u8 = 0x6E;
/// Host source address byte (first payload byte written to `i2c-dev`).
pub const DDCCI_HOST_ADDR: u8 = 0x51;
/// LG private DDC/CI host source address used for vendor-specific input switching (`VCP 0xF4`).
pub const DDCCI_LG_HOST_ADDR: u8 = 0x50;
/// Implicit destination address verified on inbound DDC/CI XOR checksums.
pub const DDCCI_REPLY_XOR_TARGET: u8 = 0x50;

/// DDC/CI VCP Opcodes.
pub const OP_GET_VCP: u8 = 0x01;
pub const OP_GET_VCP_REPLY: u8 = 0x02;
pub const OP_SET_VCP: u8 = 0x03;
pub const OP_SAVE_SETTINGS: u8 = 0x0C;
pub const OP_CAPABILITIES_REPLY: u8 = 0xE3;
pub const OP_CAPABILITIES_REQUEST: u8 = 0xF3;

/// Standard VESA MCCS VCP Feature Codes.
pub const VCP_LUMINANCE: u8 = 0x10;
pub const VCP_CONTRAST: u8 = 0x12;
pub const VCP_INPUT_SOURCE: u8 = 0x60;
pub const VCP_AUDIO_VOLUME: u8 = 0x62;
pub const VCP_AUDIO_MUTE: u8 = 0x8D;
pub const VCP_POWER_MODE: u8 = 0xD6;
pub const VCP_MCCS_VERSION: u8 = 0xDF;
/// LG private input-source VCP code (used with `DDCCI_LG_HOST_ADDR = 0x50` on LG UltraGear/UltraFine panels).
pub const VCP_LG_INPUT_SOURCE: u8 = 0xF4;

/// Standard MCCS `0x60` Input Source values.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MonitorInputSource {
    Vga1,
    Dvi1,
    Dvi2,
    DisplayPort1,
    DisplayPort2,
    Hdmi1,
    Hdmi2,
    /// Common non-standard USB-C code (`0x1B` on many panels).
    UsbC,
    /// Vendor-specific or uncommon MCCS input code.
    Custom(u16),
}

impl MonitorInputSource {
    #[must_use]
    pub const fn to_vcp_value(self) -> u16 {
        match self {
            Self::Vga1 => 0x01,
            Self::Dvi1 => 0x03,
            Self::Dvi2 => 0x04,
            Self::DisplayPort1 => 0x0F,
            Self::DisplayPort2 => 0x10,
            Self::Hdmi1 => 0x11,
            Self::Hdmi2 => 0x12,
            Self::UsbC => 0x1B,
            Self::Custom(v) => v,
        }
    }

    #[must_use]
    pub const fn from_vcp_value(v: u16) -> Self {
        match v & 0xFF {
            0x01 => Self::Vga1,
            0x03 => Self::Dvi1,
            0x04 => Self::Dvi2,
            0x0F => Self::DisplayPort1,
            0x10 => Self::DisplayPort2,
            0x11 => Self::Hdmi1,
            0x12 => Self::Hdmi2,
            0x1B => Self::UsbC,
            _ => Self::Custom(v),
        }
    }
}

/// Standard MCCS `0xD6` Display Power Mode values.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MonitorPowerMode {
    On = 0x01,
    Standby = 0x04,
    Off = 0x05,
}

/// Decoded `Get VCP Feature Reply` (`0x02`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct VcpReply {
    pub vcp: u8,
    /// `0x00` = set parameter (continuous/non-continuous), `0x01` = momentary.
    pub vcp_type: u8,
    pub max: u16,
    pub current: u16,
}

/// Compute DDC/CI outbound XOR checksum seeded with the implicit 8-bit write address `0x6E`.
#[must_use]
pub const fn ddcci_write_checksum(bytes: &[u8]) -> u8 {
    let mut acc = DDCCI_WRITE_ADDR;
    let mut i = 0;
    while i < bytes.len() {
        acc ^= bytes[i];
        i += 1;
    }
    acc
}

/// Build a 5-byte `Get VCP Feature` (`0x01`) frame ready for `i2c-dev` `write()`.
#[must_use]
pub const fn build_get_vcp(vcp: u8) -> [u8; 5] {
    let body = [DDCCI_HOST_ADDR, 0x82, OP_GET_VCP, vcp];
    [body[0], body[1], body[2], body[3], ddcci_write_checksum(&body)]
}

/// Build a 7-byte `Set VCP Feature` (`0x03`) frame with an explicit host source address.
#[must_use]
pub const fn build_set_vcp_with_host(host_addr: u8, vcp: u8, value: u16) -> [u8; 7] {
    let [hi, lo] = value.to_be_bytes();
    let body = [host_addr, 0x84, OP_SET_VCP, vcp, hi, lo];
    [
        body[0],
        body[1],
        body[2],
        body[3],
        body[4],
        body[5],
        ddcci_write_checksum(&body),
    ]
}

/// Build a 7-byte `Set VCP Feature` (`0x03`) frame ready for `i2c-dev` `write()`.
#[must_use]
pub const fn build_set_vcp(vcp: u8, value: u16) -> [u8; 7] {
    build_set_vcp_with_host(DDCCI_HOST_ADDR, vcp, value)
}

/// Build an LG private input-switch frame (`host 0x50`, `VCP 0xF4`, checksum seeded with `0x6E`).
#[must_use]
pub const fn build_lg_set_input(value: u16) -> [u8; 7] {
    build_set_vcp_with_host(DDCCI_LG_HOST_ADDR, VCP_LG_INPUT_SOURCE, value)
}

/// Named monitor input entry for one-hotkey software-KVM switching.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct MonitorInputSlot {
    pub label: String,
    pub vcp_code: u8,
    pub value: u16,
    /// When true, uses `DDCCI_LG_HOST_ADDR` (`0x50`) on raw I2C transports (required by many LG panels).
    pub use_lg_private_host: bool,
}

impl MonitorInputSlot {
    /// Standard MCCS `0x60` input slot.
    #[must_use]
    pub fn standard(label: impl Into<String>, source: MonitorInputSource) -> Self {
        Self {
            label: label.into(),
            vcp_code: VCP_INPUT_SOURCE,
            value: source.to_vcp_value(),
            use_lg_private_host: false,
        }
    }

    /// LG private `0xF4` (host `0x50`) input slot.
    #[must_use]
    pub fn lg_private(label: impl Into<String>, value: u16) -> Self {
        Self {
            label: label.into(),
            vcp_code: VCP_LG_INPUT_SOURCE,
            value,
            use_lg_private_host: true,
        }
    }
}

/// Ordered list of named monitor inputs for cyclic 1-hotkey software-KVM switching.
#[derive(Debug, Clone, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct MonitorInputProfile {
    pub slots: Vec<MonitorInputSlot>,
}

impl MonitorInputProfile {
    #[must_use]
    pub fn new(slots: Vec<MonitorInputSlot>) -> Self {
        Self { slots }
    }

    /// Case-insensitive lookup by user-assigned label (e.g. `"Work Mac"`, `"Gaming PC"`).
    #[must_use]
    pub fn find_by_label(&self, label: &str) -> Option<&MonitorInputSlot> {
        self.slots.iter().find(|s| s.label.eq_ignore_ascii_case(label))
    }

    /// Return the next input slot after `(current_vcp, current_value)` (wrapping around).
    /// If the current input is not in the profile, returns the first slot.
    #[must_use]
    pub fn next_after(&self, current_vcp: u8, current_value: u16) -> Option<&MonitorInputSlot> {
        if self.slots.is_empty() {
            return None;
        }
        let idx = self
            .slots
            .iter()
            .position(|s| s.vcp_code == current_vcp && (s.value & 0xFF) == (current_value & 0xFF));
        let next_idx = match idx {
            Some(i) => (i + 1) % self.slots.len(),
            None => 0,
        };
        self.slots.get(next_idx)
    }
}

/// Build a 4-byte `Save Current Settings` (`0x0C`) frame.
#[must_use]
pub const fn build_save_settings() -> [u8; 4] {
    let body = [DDCCI_HOST_ADDR, 0x81, OP_SAVE_SETTINGS];
    [body[0], body[1], body[2], ddcci_write_checksum(&body)]
}

/// Build a 6-byte `Capabilities Request` (`0xF3`) frame at `offset`.
#[must_use]
pub const fn build_capabilities_request(offset: u16) -> [u8; 6] {
    let [hi, lo] = offset.to_be_bytes();
    let body = [DDCCI_HOST_ADDR, 0x83, OP_CAPABILITIES_REQUEST, hi, lo];
    [
        body[0],
        body[1],
        body[2],
        body[3],
        body[4],
        ddcci_write_checksum(&body),
    ]
}

/// Parse an 11-byte (or 12-byte) `Get VCP Feature Reply` (`0x02`) read from I2C `0x37`.
/// Validates header `0x6E`, length `0x88`, opcode `0x02`, result code `0x00`, and XOR checksum
/// `== 0x50`.
#[must_use]
pub fn parse_vcp_reply(buf: &[u8]) -> Option<VcpReply> {
    if buf.len() < 11 {
        return None;
    }
    let frame = &buf[..11];
    if frame[0] != DDCCI_WRITE_ADDR || frame[1] != 0x88 || frame[2] != OP_GET_VCP_REPLY {
        return None;
    }
    let xor = frame.iter().fold(0u8, |acc, &b| acc ^ b);
    if xor != DDCCI_REPLY_XOR_TARGET {
        return None;
    }
    // frame[3] == 0x00 means supported / no error (0x01 = unsupported VCP).
    if frame[3] != 0x00 {
        return None;
    }
    Some(VcpReply {
        vcp: frame[4],
        vcp_type: frame[5],
        max: u16::from_be_bytes([frame[6], frame[7]]),
        current: u16::from_be_bytes([frame[8], frame[9]]),
    })
}

/// Parse the `vcp(...)` section of an MCCS capabilities string into supported VCP feature codes.
/// Example: `"(prot(monitor)type(LCD)vcp(02 04 10 12 60(0F 11 12 1B) 62 8D D6(01 04 05)))"`
#[must_use]
pub fn parse_capabilities_vcp_codes(caps: &str) -> Vec<u8> {
    let raw = caps.as_bytes();
    let mut start_idx = None;
    for i in 0..raw.len().saturating_sub(3) {
        let boundary_ok = i == 0 || matches!(raw[i - 1], b'(' | b')' | b' ' | b'\t' | b'\r' | b'\n');
        if boundary_ok && raw[i..i + 4].eq_ignore_ascii_case(b"vcp(") {
            start_idx = Some(i + 4);
            break;
        }
    }
    let Some(start) = start_idx else {
        return Vec::new();
    };
    let bytes = &raw[start..];
    let mut depth = 1usize;
    let mut codes = Vec::new();
    let mut seen = [false; 256];
    let mut tok = [0u8; 2];
    let mut tok_len = 0usize;
    let mut tok_overflow = false;
    let flush_tok = |tok: &[u8; 2], tok_len: &mut usize, tok_overflow: &mut bool, seen: &mut [bool; 256], codes: &mut Vec<u8>| {
        if *tok_len > 0 {
            if !*tok_overflow && tok[..*tok_len].iter().all(u8::is_ascii_hexdigit) {
                if let Ok(s) = std::str::from_utf8(&tok[..*tok_len]) {
                    if let Ok(code) = u8::from_str_radix(s, 16) {
                        if !seen[usize::from(code)] {
                            seen[usize::from(code)] = true;
                            codes.push(code);
                        }
                    }
                }
            }
            *tok_len = 0;
            *tok_overflow = false;
        }
    };
    for &b in bytes {
        match b {
            b'(' => {
                if depth == 1 {
                    flush_tok(&tok, &mut tok_len, &mut tok_overflow, &mut seen, &mut codes);
                }
                depth += 1;
            }
            b')' => {
                if depth == 1 {
                    flush_tok(&tok, &mut tok_len, &mut tok_overflow, &mut seen, &mut codes);
                }
                depth = depth.saturating_sub(1);
                if depth == 0 {
                    break;
                }
            }
            c if c.is_ascii_whitespace() => {
                if depth == 1 {
                    flush_tok(&tok, &mut tok_len, &mut tok_overflow, &mut seen, &mut codes);
                }
            }
            c => {
                if depth == 1 {
                    if tok_len < 2 {
                        tok[tok_len] = c;
                        tok_len += 1;
                    } else {
                        tok_overflow = true;
                    }
                }
            }
        }
    }
    codes
}

/// Windows native DXVA2 (`dxva2.dll`) DDC/CI transport with serialized access and RAII
/// `DestroyPhysicalMonitor` ownership. Zero kernel drivers required.
#[cfg(target_os = "windows")]
pub struct WindowsDxva2DdcTransport {
    // Serializes concurrent I2C/AUX transactions on the same physical monitor handle.
    handle: std::sync::Mutex<usize>,
    owned: bool,
}

#[cfg(target_os = "windows")]
#[repr(C)]
struct PhysicalMonitorW {
    h_physical_monitor: *mut core::ffi::c_void,
    sz_physical_monitor_description: [u16; 128],
}

#[cfg(all(target_os = "windows", target_pointer_width = "64"))]
const _: () = assert!(
    core::mem::size_of::<PhysicalMonitorW>() == 264
        && core::mem::align_of::<PhysicalMonitorW>() == 8
);
#[cfg(all(target_os = "windows", target_pointer_width = "32"))]
const _: () = assert!(
    core::mem::size_of::<PhysicalMonitorW>() == 260
        && core::mem::align_of::<PhysicalMonitorW>() == 4
);

#[cfg(target_os = "windows")]
const _: () = assert!(
    core::mem::size_of::<PhysicalMonitorW>()
        == core::mem::size_of::<*mut core::ffi::c_void>() + 256
);

#[cfg(target_os = "windows")]
#[link(name = "dxva2")]
extern "system" {
    fn GetNumberOfPhysicalMonitorsFromHMONITOR(
        h_monitor: *mut core::ffi::c_void,
        pdw_number_of_physical_monitors: *mut u32,
    ) -> i32;
    fn GetPhysicalMonitorsFromHMONITOR(
        h_monitor: *mut core::ffi::c_void,
        dw_physical_monitor_array_size: u32,
        p_physical_monitor_array: *mut PhysicalMonitorW,
    ) -> i32;
    fn DestroyPhysicalMonitor(h_monitor: *mut core::ffi::c_void) -> i32;
    fn GetVCPFeatureAndVCPFeatureReply(
        h_monitor: *mut core::ffi::c_void,
        b_vcp_code: u8,
        pvct: *mut u32,
        pdw_current_value: *mut u32,
        pdw_maximum_value: *mut u32,
    ) -> i32;
    fn SetVCPFeature(
        h_monitor: *mut core::ffi::c_void,
        b_vcp_code: u8,
        dw_new_value: u32,
    ) -> i32;
    fn GetCapabilitiesStringLength(
        h_monitor: *mut core::ffi::c_void,
        pdw_capabilities_string_length_in_characters: *mut u32,
    ) -> i32;
    fn CapabilitiesRequestAndCapabilitiesReply(
        h_monitor: *mut core::ffi::c_void,
        psz_ascii_capabilities_string: *mut u8,
        dw_capabilities_string_length_in_characters: u32,
    ) -> i32;
}

#[cfg(target_os = "windows")]
#[link(name = "user32")]
extern "system" {
    fn EnumDisplayMonitors(
        hdc: *mut core::ffi::c_void,
        lprc_clip: *const core::ffi::c_void,
        lpfn_enum: unsafe extern "system" fn(
            *mut core::ffi::c_void,
            *mut core::ffi::c_void,
            *mut core::ffi::c_void,
            isize,
        ) -> i32,
        dw_data: isize,
    ) -> i32;
}

#[cfg(target_os = "windows")]
impl WindowsDxva2DdcTransport {
    /// Wrap a non-null Windows physical monitor `HANDLE`. When `owned` is true, `Drop` calls
    /// `DestroyPhysicalMonitor` automatically.
    ///
    /// # Safety
    /// Caller must ensure `hmonitor` is a valid physical monitor handle returned by DXVA2.
    pub unsafe fn from_raw_handle(hmonitor: *mut core::ffi::c_void, owned: bool) -> Result<Self> {
        ensure!(!hmonitor.is_null(), "DXVA2 physical monitor handle is null");
        Ok(Self {
            handle: std::sync::Mutex::new(hmonitor as usize),
            owned,
        })
    }

    /// Enumerate all attached Windows physical monitors via `EnumDisplayMonitors` +
    /// `GetPhysicalMonitorsFromHMONITOR`, returning owned `(description, DdcMonitorBackend)` pairs.
    #[must_use]
    pub fn enumerate_backends() -> Vec<DdcMonitorBackend> {
        unsafe extern "system" fn enum_cb(
            hmon: *mut core::ffi::c_void,
            _hdc: *mut core::ffi::c_void,
            _rect: *mut core::ffi::c_void,
            lparam: isize,
        ) -> i32 {
            std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                // SAFETY: `lparam` points to the stack-owned `Vec<*mut c_void>` in `enumerate_backends`.
                let list = unsafe { &mut *(lparam as *mut Vec<*mut core::ffi::c_void>) };
                if !hmon.is_null() {
                    list.push(hmon);
                }
                1
            }))
            .unwrap_or(0)
        }
        let mut hmons: Vec<*mut core::ffi::c_void> = Vec::new();
        // SAFETY: `enum_cb` only pushes non-null `HMONITOR` values into `hmons` synchronously.
        let _ = unsafe {
            EnumDisplayMonitors(
                core::ptr::null_mut(),
                core::ptr::null(),
                enum_cb,
                (&mut hmons as *mut Vec<*mut core::ffi::c_void>) as isize,
            )
        };
        let mut out = Vec::new();
        for hmon in hmons {
            let mut count: u32 = 0;
            // SAFETY: `hmon` came from `EnumDisplayMonitors` and `count` is a valid local.
            if unsafe { GetNumberOfPhysicalMonitorsFromHMONITOR(hmon, &mut count) } == 0 || count == 0 || count > 64 {
                continue;
            }
            let mut arr: Vec<PhysicalMonitorW> = (0..count)
                .map(|_| PhysicalMonitorW {
                    h_physical_monitor: core::ptr::null_mut(),
                    sz_physical_monitor_description: [0u16; 128],
                })
                .collect();
            // SAFETY: `arr` has length `arr.len() as u32` matching the requested count.
            if unsafe { GetPhysicalMonitorsFromHMONITOR(hmon, arr.len() as u32, arr.as_mut_ptr()) } == 0 {
                continue;
            }
            for pm in arr {
                let end = pm
                    .sz_physical_monitor_description
                    .iter()
                    .position(|&c| c == 0)
                    .unwrap_or(pm.sz_physical_monitor_description.len());
                let desc = String::from_utf16_lossy(&pm.sz_physical_monitor_description[..end]);
                // SAFETY: `pm.h_physical_monitor` was just allocated by `GetPhysicalMonitorsFromHMONITOR`.
                if let Ok(t) = unsafe { Self::from_raw_handle(pm.h_physical_monitor, true) } {
                    let name = if desc.trim().is_empty() {
                        "Windows Physical Monitor".to_string()
                    } else {
                        desc
                    };
                    out.push(DdcMonitorBackend::new(name, Box::new(t)));
                }
            }
        }
        out
    }
}

#[cfg(target_os = "windows")]
impl Drop for WindowsDxva2DdcTransport {
    fn drop(&mut self) {
        if self.owned {
            let h = *self.handle.get_mut().unwrap_or_else(std::sync::PoisonError::into_inner);
            if h != 0 {
                // SAFETY: `h` is an owned DXVA2 physical monitor handle being destroyed exactly once.
                let _ = unsafe { DestroyPhysicalMonitor(h as *mut core::ffi::c_void) };
            }
        }
    }
}

#[cfg(target_os = "windows")]
fn is_permanent_dxva2_error(err: &std::io::Error) -> bool {
    const ERROR_INVALID_HANDLE: i32 = 6;
    const ERROR_GRAPHICS_INVALID_DISPLAY_ADAPTER: i32 = 0xC026_2582_u32 as i32;
    matches!(
        err.raw_os_error(),
        Some(ERROR_INVALID_HANDLE | ERROR_GRAPHICS_INVALID_DISPLAY_ADAPTER)
    )
}

#[cfg(target_os = "windows")]
impl WindowsDxva2DdcTransport {
    /// Query the monitor's MCCS capabilities string via DXVA2 (bounded to 16 KiB).
    pub fn get_capabilities_string(&self) -> Result<String> {
        let _guard = self.handle.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        let h = *_guard;
        let mut last_err = None;
        for attempt in 0..3 {
            let mut len: u32 = 0;
            // SAFETY: `h` is a serialized, non-null DXVA2 physical monitor handle.
            if unsafe { GetCapabilitiesStringLength(h as *mut core::ffi::c_void, &mut len) } == 0 {
                let err = std::io::Error::last_os_error();
                if is_permanent_dxva2_error(&err) {
                    return Err(err.into());
                }
                last_err = Some(err);
                if attempt < 2 {
                    std::thread::sleep(std::time::Duration::from_millis(50));
                }
                continue;
            }
            if len == 0 || len > 16_384 {
                anyhow::bail!("DXVA2 capabilities string length {len} out of bounds");
            }
            let mut buf = vec![0u8; len as usize];
            if unsafe {
                CapabilitiesRequestAndCapabilitiesReply(
                    h as *mut core::ffi::c_void,
                    buf.as_mut_ptr(),
                    len,
                )
            } != 0
            {
                let end = buf.iter().position(|&b| b == 0).unwrap_or(buf.len());
                return Ok(String::from_utf8_lossy(&buf[..end]).into_owned());
            }
            let err = std::io::Error::last_os_error();
            if is_permanent_dxva2_error(&err) {
                return Err(err.into());
            }
            last_err = Some(err);
            if attempt < 2 {
                std::thread::sleep(std::time::Duration::from_millis(50));
            }
        }
        Err(last_err.map_or_else(|| anyhow::anyhow!("DXVA2 GetCapabilities failed"), Into::into))
    }
}

#[cfg(target_os = "windows")]
impl DdcTransport for WindowsDxva2DdcTransport {
    fn set_vcp_with_host(&self, host_addr: u8, vcp: u8, value: u16) -> Result<()> {
        if host_addr != DDCCI_HOST_ADDR {
            anyhow::bail!(
                "Windows DXVA2 DDC/CI does not support custom host address 0x{host_addr:02X} (only standard 0x51)"
            );
        }
        self.set_vcp(vcp, value)
    }

    fn get_vcp(&self, vcp: u8) -> Result<VcpReply> {
        let _guard = self.handle.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        let h = *_guard;
        let mut vct: u32 = 0;
        let mut cur: u32 = 0;
        let mut max: u32 = 0;
        let mut last_err = None;
        for attempt in 0..3 {
            // SAFETY: `h` is a serialized, non-null DXVA2 physical monitor handle and outputs are locals.
            let ok = unsafe {
                GetVCPFeatureAndVCPFeatureReply(
                    h as *mut core::ffi::c_void,
                    vcp,
                    &mut vct,
                    &mut cur,
                    &mut max,
                )
            };
            if ok != 0 {
                return Ok(VcpReply {
                    vcp,
                    vcp_type: (vct & 0xFF) as u8,
                    max: max.min(u32::from(u16::MAX)) as u16,
                    current: cur.min(u32::from(u16::MAX)) as u16,
                });
            }
            let err = std::io::Error::last_os_error();
            if is_permanent_dxva2_error(&err) {
                return Err(err.into());
            }
            last_err = Some(err);
            if attempt < 2 {
                std::thread::sleep(std::time::Duration::from_millis(50));
            }
        }
        Err(last_err.map_or_else(|| anyhow::anyhow!("DXVA2 GetVCPFeature failed"), Into::into))
    }

    fn set_vcp(&self, vcp: u8, value: u16) -> Result<()> {
        let _guard = self.handle.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        let h = *_guard;
        let mut last_err = None;
        for attempt in 0..3 {
            // SAFETY: `h` is a serialized, non-null DXVA2 physical monitor handle.
            let ok = unsafe {
                SetVCPFeature(
                    h as *mut core::ffi::c_void,
                    vcp,
                    u32::from(value),
                )
            };
            if ok != 0 {
                return Ok(());
            }
            let err = std::io::Error::last_os_error();
            if is_permanent_dxva2_error(&err) {
                return Err(err.into());
            }
            last_err = Some(err);
            if attempt < 2 {
                std::thread::sleep(std::time::Duration::from_millis(50));
            }
        }
        Err(last_err.map_or_else(|| anyhow::anyhow!("DXVA2 SetVCPFeature failed"), Into::into))
    }
}

/// Platform-agnostic DDC/CI I2C / DXVA2 transport seam.
pub trait DdcTransport: Send + Sync {
    fn get_vcp(&self, vcp: u8) -> Result<VcpReply>;
    fn set_vcp(&self, vcp: u8, value: u16) -> Result<()>;
    /// Write a VCP feature using an explicit DDC/CI host source address (e.g. `0x50` for LG `0xF4`).
    /// Transports without raw host-address control (such as Windows DXVA2) default to `set_vcp`.
    fn set_vcp_with_host(&self, _host_addr: u8, vcp: u8, value: u16) -> Result<()> {
        self.set_vcp(vcp, value)
    }
}

/// Linux `/dev/i2c-*` DDC/CI transport (`I2C_SLAVE = 0x0703`, addr `0x37`, 50 ms settle wait).
#[cfg(target_os = "linux")]
struct LinuxI2cState {
    file: std::fs::File,
    last_io: Option<std::time::Instant>,
}

#[cfg(target_os = "linux")]
impl LinuxI2cState {
    /// Enforce the VESA DDC/CI 50 ms inter-command settle interval before starting a new command.
    fn wait_settle(&self) {
        if let Some(last) = self.last_io {
            let settle = std::time::Duration::from_millis(50);
            let elapsed = last.elapsed();
            if elapsed < settle {
                std::thread::sleep(settle.saturating_sub(elapsed));
            }
        }
    }
}

#[cfg(target_os = "linux")]
pub struct LinuxI2cDdcTransport {
    state: std::sync::Mutex<LinuxI2cState>,
}

#[cfg(target_os = "linux")]
impl LinuxI2cDdcTransport {
    /// Open `/dev/i2c-<bus>` (verifying `O_NOFOLLOW | O_CLOEXEC` and `S_ISCHR`) and bind slave `0x37`.
    pub fn open(path: &std::path::Path) -> Result<Self> {
        use std::os::fd::AsRawFd as _;
        use std::os::unix::fs::{FileTypeExt as _, OpenOptionsExt as _};
        const I2C_SLAVE: libc::c_ulong = 0x0703;
        let file = std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC)
            .open(path)?;
        if !file.metadata()?.file_type().is_char_device() {
            anyhow::bail!("DDC/CI path '{}' is not a character device", path.display());
        }
        const I2C_RETRIES: libc::c_ulong = 0x0701;
        const I2C_TIMEOUT: libc::c_ulong = 0x0702;
        let _ = unsafe { libc::ioctl(file.as_raw_fd(), I2C_TIMEOUT as _, 20 as libc::c_ulong) }; // 200 ms kernel timeout
        let _ = unsafe { libc::ioctl(file.as_raw_fd(), I2C_RETRIES as _, 2 as libc::c_ulong) };
        loop {
            // SAFETY: `file` is a valid open `/dev/i2c-*` char fd and `I2C_SLAVE` takes a 7-bit address.
            let rc = unsafe {
                libc::ioctl(
                    file.as_raw_fd(),
                    I2C_SLAVE as _,
                    libc::c_ulong::from(DDCCI_I2C_ADDR),
                )
            };
            if rc >= 0 {
                break;
            }
            let err = std::io::Error::last_os_error();
            if err.raw_os_error() != Some(libc::EINTR) {
                return Err(err.into());
            }
        }
        Ok(Self {
            state: std::sync::Mutex::new(LinuxI2cState {
                file,
                last_io: None,
            }),
        })
    }

    /// Enumerate `/dev/i2c-*` character devices that respond to VCP luminance (`0x10`).
    #[must_use]
    pub fn enumerate_backends() -> Vec<DdcMonitorBackend> {
        let mut out = Vec::new();
        let Ok(entries) = std::fs::read_dir("/dev") else {
            return out;
        };
        let mut bus_paths: Vec<(u32, std::path::PathBuf)> = Vec::new();
        for entry in entries.flatten() {
            let name = entry.file_name();
            let Some(s) = name.to_str() else { continue };
            let Some(num_str) = s.strip_prefix("i2c-") else { continue };
            if !num_str.is_empty() && num_str.bytes().all(|b| b.is_ascii_digit()) {
                if let Ok(bus) = num_str.parse::<u32>() {
                    bus_paths.push((bus, entry.path()));
                }
            }
        }
        bus_paths.sort_by_key(|(bus, _)| *bus);
        for (bus, path) in bus_paths {
            if !is_display_i2c_bus(bus) {
                continue;
            }
            let Ok(tx) = Self::open(&path) else { continue };
            if tx.get_vcp(VCP_LUMINANCE).is_ok() {
                out.push(DdcMonitorBackend::new(
                    format!("DDC/CI Monitor (i2c-{bus})"),
                    Box::new(tx),
                ));
            }
        }
        out
    }
}

/// Check sysfs to ensure `/dev/i2c-{bus}` is a genuine GPU/display DDC bus and never a
/// motherboard SMBus, SPD EEPROM, or embedded controller bus.
#[cfg(target_os = "linux")]
fn is_display_i2c_bus(bus: u32) -> bool {
    use std::io::Read as _;
    let base = std::path::PathBuf::from(format!("/sys/class/i2c-dev/i2c-{bus}"));
    if base.join("device/drm").exists() {
        return true;
    }
    let mut name = String::new();
    if let Ok(f) = std::fs::File::open(base.join("name")) {
        let _ = f.take(256).read_to_string(&mut name);
    }
    let lower = name.to_ascii_lowercase();
    if ["smbus", "piix4", "i801", "ish", "spd", "ich", "nforce"]
        .iter()
        .any(|deny| lower.contains(deny))
    {
        return false;
    }
    [
        "i915", "amdgpu", "nouveau", "nvidia", "dpddc", "aux", "hdmi", "dvi", "vga", "ddc",
        "radeon", "msm", "vc4", "drm",
    ]
    .iter()
    .any(|allow| lower.contains(allow))
}

#[cfg(target_os = "linux")]
impl DdcTransport for LinuxI2cDdcTransport {
    fn get_vcp(&self, vcp: u8) -> Result<VcpReply> {
        use std::io::{Read as _, Write as _};
        let mut st = self
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let req = build_get_vcp(vcp);
        let mut reply = [0u8; 11];
        let mut last_err: Option<std::io::Error> = None;
        for _ in 0..3 {
            st.wait_settle();
            if let Err(e) = st.file.write_all(&req) {
                st.last_io = Some(std::time::Instant::now());
                if matches!(
                    e.raw_os_error(),
                    Some(libc::ENODEV | libc::ENXIO | libc::EACCES | libc::EPERM | libc::EBADF)
                ) {
                    anyhow::bail!("DDC/CI Get VCP {vcp:#04x} fatal I2C error: {e}");
                }
                last_err = Some(e);
                continue;
            }
            std::thread::sleep(std::time::Duration::from_millis(50));
            match st.file.read_exact(&mut reply) {
                Ok(()) => {
                    st.last_io = Some(std::time::Instant::now());
                    if let Some(parsed) = parse_vcp_reply(&reply) {
                        if parsed.vcp == vcp {
                            return Ok(parsed);
                        }
                    }
                }
                Err(e) => {
                    st.last_io = Some(std::time::Instant::now());
                    if matches!(
                        e.raw_os_error(),
                        Some(libc::ENODEV | libc::ENXIO | libc::EACCES | libc::EPERM | libc::EBADF)
                    ) {
                        anyhow::bail!("DDC/CI Get VCP {vcp:#04x} fatal I2C read error: {e}");
                    }
                    last_err = Some(e);
                }
            }
        }
        match last_err {
            Some(e) => anyhow::bail!("DDC/CI Get VCP {vcp:#04x} failed: {e}"),
            None => anyhow::bail!("DDC/CI Get VCP {vcp:#04x} did not return a valid reply"),
        }
    }

    fn set_vcp(&self, vcp: u8, value: u16) -> Result<()> {
        self.set_vcp_with_host(DDCCI_HOST_ADDR, vcp, value)
    }

    fn set_vcp_with_host(&self, host_addr: u8, vcp: u8, value: u16) -> Result<()> {
        use std::io::Write as _;
        let mut st = self
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let req = build_set_vcp_with_host(host_addr, vcp, value);
        let mut last_err = None;
        for _ in 0..3 {
            st.wait_settle();
            match st.file.write_all(&req) {
                Ok(()) => {
                    st.last_io = Some(std::time::Instant::now());
                    return Ok(());
                }
                Err(e) => {
                    st.last_io = Some(std::time::Instant::now());
                    if matches!(
                        e.raw_os_error(),
                        Some(libc::ENODEV | libc::ENXIO | libc::EACCES | libc::EPERM | libc::EBADF)
                    ) {
                        return Err(e.into());
                    }
                    last_err = Some(e);
                }
            }
        }
        Err(last_err.map_or_else(|| anyhow::anyhow!("DDC/CI Set VCP {vcp:#04x} failed"), Into::into))
    }
}

/// Platform-dispatched DDC/CI monitor enumeration:
/// - **Windows**: DXVA2 `EnumDisplayMonitors` + `GetPhysicalMonitorsFromHMONITOR`
/// - **Linux**: `/dev/i2c-*` character device probe on slave `0x37`
/// - **macOS**: seam reserved for Apple Silicon (`IOAVService`) / Intel (`IOI2CInterface`)
#[must_use]
pub fn enumerate_backends() -> Vec<DdcMonitorBackend> {
    #[cfg(target_os = "windows")]
    {
        WindowsDxva2DdcTransport::enumerate_backends()
    }
    #[cfg(target_os = "linux")]
    {
        LinuxI2cDdcTransport::enumerate_backends()
    }
    #[cfg(not(any(target_os = "windows", target_os = "linux")))]
    {
        Vec::new()
    }
}

/// Universal monitor controller implementing Neuron's [`CapabilityBackend`] (`brightness`) plus
/// KVM input switching (`0x60`), audio volume (`0x62`), and power mode (`0xD6`).
pub struct DdcMonitorBackend {
    pub name: String,
    transport: Box<dyn DdcTransport>,
    cached_max_luminance: std::sync::atomic::AtomicU16,
    cached_max_contrast: std::sync::atomic::AtomicU16,
    cached_max_volume: std::sync::atomic::AtomicU16,
}

impl DdcMonitorBackend {
    #[must_use]
    pub fn new(name: impl Into<String>, transport: Box<dyn DdcTransport>) -> Self {
        Self {
            name: name.into(),
            transport,
            cached_max_luminance: std::sync::atomic::AtomicU16::new(0),
            cached_max_contrast: std::sync::atomic::AtomicU16::new(0),
            cached_max_volume: std::sync::atomic::AtomicU16::new(0),
        }
    }

    fn resolve_max(&self, vcp: u8, slot: &std::sync::atomic::AtomicU16) -> Result<u16> {
        let cached = slot.load(std::sync::atomic::Ordering::Relaxed);
        if cached > 0 {
            return Ok(cached);
        }
        let cur = self.transport.get_vcp(vcp)?;
        ensure!(cur.max > 0, "monitor reported max VCP {vcp:#04x} value 0");
        slot.store(cur.max, std::sync::atomic::Ordering::Relaxed);
        Ok(cur.max)
    }

    pub fn read_vcp(&self, vcp: u8) -> Result<VcpReply> {
        self.transport.get_vcp(vcp)
    }

    fn send_vcp(&self, vcp: u8, value: u16, class: crate::safety::WriteClass) -> Result<()> {
        crate::safety::gate_write(class, None)?;
        self.transport.set_vcp(vcp, value)
    }

    pub fn write_vcp(&self, vcp: u8, value: u16) -> Result<()> {
        let class = if vcp == VCP_LUMINANCE {
            crate::safety::WriteClass::Lighting
        } else {
            crate::safety::WriteClass::HardwareConfig
        };
        self.send_vcp(vcp, value, class)
    }

    /// Switch monitor active input source (VCP `0x60`, e.g. HDMI-1 / DP-1 / USB-C).
    pub fn set_input_source(&self, input: MonitorInputSource) -> Result<()> {
        self.send_vcp(
            VCP_INPUT_SOURCE,
            input.to_vcp_value(),
            crate::safety::WriteClass::HardwareConfig,
        )
    }

    /// Switch input on LG monitors requiring private VCP `0xF4` with host source address `0x50`.
    pub fn set_lg_private_input(&self, value: u16) -> Result<()> {
        crate::safety::gate_write(crate::safety::WriteClass::HardwareConfig, None)?;
        self.transport
            .set_vcp_with_host(DDCCI_LG_HOST_ADDR, VCP_LG_INPUT_SOURCE, value)
    }

    /// Switch to a named [`MonitorInputSlot`] (standard `0x60` or LG private `0xF4`).
    pub fn set_input_slot(&self, slot: &MonitorInputSlot) -> Result<()> {
        crate::safety::gate_write(crate::safety::WriteClass::HardwareConfig, None)?;
        if slot.use_lg_private_host {
            self.transport
                .set_vcp_with_host(DDCCI_LG_HOST_ADDR, slot.vcp_code, slot.value)
        } else {
            self.transport.set_vcp(slot.vcp_code, slot.value)
        }
    }

    /// Cycle to the next input in `profile` based on the monitor's currently reported input VCP.
    /// Returns the newly selected slot's label, or `None` if `profile` is empty.
    pub fn cycle_input(&self, profile: &MonitorInputProfile) -> Result<Option<String>> {
        let Some(first) = profile.slots.first() else {
            return Ok(None);
        };
        let mut matched_next = None;
        let mut probed_vcps = [0u8; 8];
        let mut probed_count = 0usize;
        for slot in &profile.slots {
            if probed_vcps[..probed_count].contains(&slot.vcp_code) {
                continue;
            }
            if probed_count < probed_vcps.len() {
                probed_vcps[probed_count] = slot.vcp_code;
                probed_count += 1;
            }
            if let Ok(reply) = self.transport.get_vcp(slot.vcp_code) {
                let exact = profile.slots.iter().any(|s| {
                    s.vcp_code == slot.vcp_code && (s.value & 0xFF) == (reply.current & 0xFF)
                });
                if exact {
                    matched_next = profile.next_after(slot.vcp_code, reply.current);
                    break;
                }
            }
        }
        let next = matched_next.or(Some(first));
        let Some(slot) = next else {
            return Ok(None);
        };
        self.set_input_slot(slot)?;
        Ok(Some(slot.label.clone()))
    }

    /// Set monitor speaker volume (`0..=100%`), scaled cleanly against the panel's reported `max`.
    pub fn set_volume_percent(&self, percent: u8) -> Result<u8> {
        let p = percent.min(100);
        let max = self.resolve_max(VCP_AUDIO_VOLUME, &self.cached_max_volume)?;
        let raw = ((u32::from(p) * u32::from(max) + 50) / 100) as u16;
        self.send_vcp(VCP_AUDIO_VOLUME, raw, crate::safety::WriteClass::HardwareConfig)?;
        Ok(p)
    }

    /// Set monitor contrast (`0..=100%`, VCP `0x12`), scaled against the panel's reported `max`.
    pub fn set_contrast_percent(&self, percent: u8) -> Result<u8> {
        let p = percent.min(100);
        let max = self.resolve_max(VCP_CONTRAST, &self.cached_max_contrast)?;
        let raw = ((u32::from(p) * u32::from(max) + 50) / 100) as u16;
        self.send_vcp(VCP_CONTRAST, raw, crate::safety::WriteClass::HardwareConfig)?;
        Ok(p)
    }

    /// Set monitor speaker mute state (VCP `0x8D`: `1` = mute, `2` = unmute per MCCS 2.2a).
    pub fn set_mute(&self, muted: bool) -> Result<()> {
        self.send_vcp(
            VCP_AUDIO_MUTE,
            if muted { 0x01 } else { 0x02 },
            crate::safety::WriteClass::HardwareConfig,
        )
    }

    /// Set monitor power mode (VCP `0xD6`: On / Standby / Off).
    pub fn set_power_mode(&self, mode: MonitorPowerMode) -> Result<()> {
        self.send_vcp(
            VCP_POWER_MODE,
            mode as u16,
            crate::safety::WriteClass::HardwareConfig,
        )
    }
}

impl CapabilityBackend for DdcMonitorBackend {
    fn describe(&self) -> HardwareDescriptor {
        HardwareDescriptor {
            dialect: "ddcci",
            name: Some(self.name.clone()),
            capabilities: vec!["brightness", "monitor-input", "monitor-power", "monitor-volume"],
            zones: Vec::new(),
        }
    }

    fn read_brightness_percent(&self) -> Option<u8> {
        let r = self.transport.get_vcp(VCP_LUMINANCE).ok()?;
        if r.max == 0 {
            return None;
        }
        let pct = ((u32::from(r.current.min(r.max)) * 100 + u32::from(r.max) / 2) / u32::from(r.max))
            .min(100) as u8;
        Some(pct)
    }

    fn write_brightness_percent(&self, percent: u8) -> Result<u8> {
        let p = percent.min(100);
        let max = self.resolve_max(VCP_LUMINANCE, &self.cached_max_luminance)?;
        let raw = ((u32::from(p) * u32::from(max) + 50) / 100) as u16;
        self.send_vcp(VCP_LUMINANCE, raw, crate::safety::WriteClass::Lighting)?;
        Ok(p)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ddcci_vcp_frames_and_checksums_match_vesa_spec() {
        // Known VESA vector: Get VCP 0x10 (Brightness) -> [0x51, 0x82, 0x01, 0x10, 0xAC]
        assert_eq!(build_get_vcp(VCP_LUMINANCE), [0x51, 0x82, 0x01, 0x10, 0xAC]);
        // Known VESA vector: Set VCP 0x10 = 50 (0x0032) -> [0x51, 0x84, 0x03, 0x10, 0x00, 0x32, 0x9A]
        assert_eq!(
            build_set_vcp(VCP_LUMINANCE, 50),
            [0x51, 0x84, 0x03, 0x10, 0x00, 0x32, 0x9A]
        );
        // Valid 11-byte Get VCP Reply: luminance current=75, max=100
        let mut reply = [0x6E, 0x88, 0x02, 0x00, 0x10, 0x00, 0x00, 100, 0x00, 75, 0x00];
        let chk = reply[..10].iter().fold(DDCCI_REPLY_XOR_TARGET, |acc, &b| acc ^ b);
        reply[10] = chk;
        let parsed = parse_vcp_reply(&reply).expect("valid reply");
        assert_eq!(parsed, VcpReply { vcp: 0x10, vcp_type: 0, max: 100, current: 75 });
        // Corrupted checksum must be rejected.
        reply[10] ^= 0x01;
        assert_eq!(parse_vcp_reply(&reply), None);
    }

    /// Read-only live DXVA2 monitor enumeration smoke check (writes nothing, sends no VCP sets).
    ///
    /// `cargo test -p neuron --lib ddcci::tests::dxva2_enumerate_attached_monitors -- --ignored --nocapture`
    #[cfg(target_os = "windows")]
    #[test]
    #[ignore = "enumerates physical monitors attached to this Windows machine via DXVA2"]
    fn dxva2_enumerate_attached_monitors() {
        let monitors = WindowsDxva2DdcTransport::enumerate_backends();
        println!("DXVA2 physical monitors: {}", monitors.len());
        for m in &monitors {
            let bri = m.read_brightness_percent();
            println!("  {}  brightness={bri:?}", m.name);
        }
    }

    #[test]
    fn parses_mccs_capabilities_vcp_codes() {
        let caps = "(prot(monitor)type(LCD)vcp(02 04 10 12 60(0F 11 12 1B) 62 8D D6(01 04 05) DF))";
        let codes = parse_capabilities_vcp_codes(caps);
        assert_eq!(codes, vec![0x02, 0x04, 0x10, 0x12, 0x60, 0x62, 0x8D, 0xD6, 0xDF]);
        // Must not match `myvcp(` or accept `+10`.
        assert!(parse_capabilities_vcp_codes("(myvcp(10 12))").is_empty());
        assert_eq!(parse_capabilities_vcp_codes("(vcp(+10 12))"), vec![0x12]);
    }

    #[test]
    fn lg_private_input_frame_and_cyclic_kvm_switching() {
        let lg = build_lg_set_input(0x0090);
        assert_eq!(lg[0], DDCCI_LG_HOST_ADDR);
        assert_eq!(lg[1], 0x84);
        assert_eq!(lg[2], OP_SET_VCP);
        assert_eq!(lg[3], VCP_LG_INPUT_SOURCE);
        assert_eq!(lg[4..6], [0x00, 0x90]);
        assert_eq!(lg[6], ddcci_write_checksum(&lg[..6]));

        let profile = MonitorInputProfile::new(vec![
            MonitorInputSlot::standard("Gaming PC", MonitorInputSource::DisplayPort1),
            MonitorInputSlot::standard("Work Mac", MonitorInputSource::UsbC),
            MonitorInputSlot::lg_private("Console", 0x0090),
        ]);
        assert_eq!(profile.find_by_label("work mac").map(|s| s.value), Some(0x1B));
        assert_eq!(
            profile.next_after(VCP_INPUT_SOURCE, 0x0F).map(|s| s.label.as_str()),
            Some("Work Mac")
        );
        assert_eq!(
            profile.next_after(VCP_INPUT_SOURCE, 0x1B).map(|s| s.label.as_str()),
            Some("Console")
        );
        assert_eq!(
            profile.next_after(VCP_LG_INPUT_SOURCE, 0x90).map(|s| s.label.as_str()),
            Some("Gaming PC")
        );

        struct MockDdc {
            cur: std::sync::Mutex<u16>,
            writes: std::sync::Mutex<Vec<(u8, u8, u16)>>,
        }
        impl DdcTransport for MockDdc {
            fn get_vcp(&self, vcp: u8) -> Result<VcpReply> {
                let c = *self.cur.lock().unwrap_or_else(|e| e.into_inner());
                Ok(VcpReply { vcp, vcp_type: 0, max: 0xFF, current: c })
            }
            fn set_vcp(&self, vcp: u8, value: u16) -> Result<()> {
                self.set_vcp_with_host(DDCCI_HOST_ADDR, vcp, value)
            }
            fn set_vcp_with_host(&self, host: u8, vcp: u8, value: u16) -> Result<()> {
                *self.cur.lock().unwrap_or_else(|e| e.into_inner()) = value;
                self.writes.lock().unwrap_or_else(|e| e.into_inner()).push((host, vcp, value));
                Ok(())
            }
        }

        let mock = std::sync::Arc::new(MockDdc {
            cur: std::sync::Mutex::new(0x0F),
            writes: std::sync::Mutex::new(Vec::new()),
        });
        struct ArcWrap(std::sync::Arc<MockDdc>);
        impl DdcTransport for ArcWrap {
            fn get_vcp(&self, vcp: u8) -> Result<VcpReply> { self.0.get_vcp(vcp) }
            fn set_vcp(&self, vcp: u8, value: u16) -> Result<()> { self.0.set_vcp(vcp, value) }
            fn set_vcp_with_host(&self, h: u8, vcp: u8, val: u16) -> Result<()> {
                self.0.set_vcp_with_host(h, vcp, val)
            }
        }
        let mon = DdcMonitorBackend::new("LG UltraGear", Box::new(ArcWrap(std::sync::Arc::clone(&mock))));
        assert_eq!(mon.cycle_input(&profile).expect("cycle 1").as_deref(), Some("Work Mac"));
        assert_eq!(mon.cycle_input(&profile).expect("cycle 2").as_deref(), Some("Console"));
        let writes = mock.writes.lock().unwrap_or_else(|e| e.into_inner()).clone();
        assert_eq!(writes, vec![
            (DDCCI_HOST_ADDR, VCP_INPUT_SOURCE, 0x1B),
            (DDCCI_LG_HOST_ADDR, VCP_LG_INPUT_SOURCE, 0x90),
        ]);
    }
}
