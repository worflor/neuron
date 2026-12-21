// SPDX-FileCopyrightText: 2026 Woflo Labs
// SPDX-License-Identifier: GPL-3.0-or-later
// Additional permission: Neuron-Woflo exception; see repository-root LICENSE.md.

//! Universal VESA DDC/CI & MCCS Monitor Control (`I2C 0x37`, host `0x51`).
//!
//! Controls monitor backlight brightness (`0x10`), contrast (`0x12`), input source / KVM switching
//! (`0x60`), audio speaker volume (`0x62`), and power mode (`0xD6`) directly over DisplayPort,
//! HDMI, or USB-C without vendor monitor bloatware.

use anyhow::{bail, ensure, Result};

use crate::facet::{CapabilityBackend, HardwareDescriptor};

/// 7-bit I2C slave address for DDC/CI monitors (8-bit write `0x6E`, read `0x6F`).
pub const DDCCI_I2C_ADDR: u8 = 0x37;
/// Implicit 8-bit write address seeded into outbound DDC/CI XOR checksums.
pub const DDCCI_WRITE_ADDR: u8 = 0x6E;
/// Host source address byte (first payload byte written to `i2c-dev`).
pub const DDCCI_HOST_ADDR: u8 = 0x51;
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

/// Build a 7-byte `Set VCP Feature` (`0x03`) frame ready for `i2c-dev` `write()`.
#[must_use]
pub const fn build_set_vcp(vcp: u8, value: u16) -> [u8; 7] {
    let [hi, lo] = value.to_be_bytes();
    let body = [DDCCI_HOST_ADDR, 0x84, OP_SET_VCP, vcp, hi, lo];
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
    let lower = caps.to_ascii_lowercase();
    let Some(start) = lower.find("vcp(") else {
        return Vec::new();
    };
    let bytes = &caps.as_bytes()[start + 4..];
    let mut depth = 1usize;
    let mut codes = Vec::new();
    let mut tok = String::new();
    for &b in bytes {
        match b {
            b'(' => {
                if depth == 1 && !tok.is_empty() {
                    if let Ok(code) = u8::from_str_radix(&tok, 16) {
                        if !codes.contains(&code) {
                            codes.push(code);
                        }
                    }
                    tok.clear();
                }
                depth += 1;
            }
            b')' => {
                if depth == 1 && !tok.is_empty() {
                    if let Ok(code) = u8::from_str_radix(&tok, 16) {
                        if !codes.contains(&code) {
                            codes.push(code);
                        }
                    }
                    tok.clear();
                }
                depth = depth.saturating_sub(1);
                if depth == 0 {
                    break;
                }
            }
            c if c.is_ascii_whitespace() => {
                if depth == 1 && !tok.is_empty() {
                    if let Ok(code) = u8::from_str_radix(&tok, 16) {
                        if !codes.contains(&code) {
                            codes.push(code);
                        }
                    }
                    tok.clear();
                }
            }
            c => {
                if depth == 1 {
                    tok.push(c as char);
                }
            }
        }
    }
    codes
}

/// Windows native DXVA2 (`dxva2.dll`) DDC/CI transport using a physical monitor `HANDLE`.
/// Zero kernel drivers required — uses the inbox Windows Display Configuration API.
#[cfg(target_os = "windows")]
pub struct WindowsDxva2DdcTransport {
    hmonitor: usize,
}

#[cfg(target_os = "windows")]
#[link(name = "dxva2")]
unsafe extern "system" {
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
}

#[cfg(target_os = "windows")]
impl WindowsDxva2DdcTransport {
    /// Wrap a Windows physical monitor `HANDLE` obtained from `GetPhysicalMonitorsFromHMONITOR`.
    ///
    /// # Safety
    /// Caller must ensure `hmonitor` remains valid for the lifetime of this transport.
    #[must_use]
    pub const unsafe fn from_raw_handle(hmonitor: *mut core::ffi::c_void) -> Self {
        Self {
            hmonitor: hmonitor as usize,
        }
    }
}

#[cfg(target_os = "windows")]
impl DdcTransport for WindowsDxva2DdcTransport {
    fn get_vcp(&self, vcp: u8) -> Result<VcpReply> {
        let mut vct: u32 = 0;
        let mut cur: u32 = 0;
        let mut max: u32 = 0;
        // SAFETY: `hmonitor` is a caller-validated Windows physical monitor handle and output
        // pointers are valid stack locals.
        let ok = unsafe {
            GetVCPFeatureAndVCPFeatureReply(
                self.hmonitor as *mut core::ffi::c_void,
                vcp,
                &mut vct,
                &mut cur,
                &mut max,
            )
        };
        if ok == 0 {
            return Err(std::io::Error::last_os_error().into());
        }
        Ok(VcpReply {
            vcp,
            vcp_type: (vct & 0xFF) as u8,
            max: max.min(u32::from(u16::MAX)) as u16,
            current: cur.min(u32::from(u16::MAX)) as u16,
        })
    }

    fn set_vcp(&self, vcp: u8, value: u16) -> Result<()> {
        // SAFETY: `hmonitor` is a caller-validated Windows physical monitor handle.
        let ok = unsafe {
            SetVCPFeature(
                self.hmonitor as *mut core::ffi::c_void,
                vcp,
                u32::from(value),
            )
        };
        if ok == 0 {
            return Err(std::io::Error::last_os_error().into());
        }
        Ok(())
    }
}

/// Platform-agnostic DDC/CI I2C / DXVA2 transport seam.
pub trait DdcTransport: Send + Sync {
    fn get_vcp(&self, vcp: u8) -> Result<VcpReply>;
    fn set_vcp(&self, vcp: u8, value: u16) -> Result<()>;
}

/// Linux `/dev/i2c-*` DDC/CI transport (`I2C_SLAVE = 0x0703`, addr `0x37`, 50 ms settle wait).
#[cfg(target_os = "linux")]
pub struct LinuxI2cDdcTransport {
    file: std::sync::Mutex<std::fs::File>,
}

#[cfg(target_os = "linux")]
impl LinuxI2cDdcTransport {
    /// Open `/dev/i2c-<bus>` and bind slave address `0x37`.
    pub fn open(path: &std::path::Path) -> Result<Self> {
        use std::os::fd::AsRawFd as _;
        use std::os::unix::fs::OpenOptionsExt as _;
        const I2C_SLAVE: libc::c_ulong = 0x0703;
        let file = std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .custom_flags(libc::O_NOFOLLOW)
            .open(path)?;
        // SAFETY: `file` is a valid open `/dev/i2c-*` fd and `I2C_SLAVE` takes a 7-bit address integer.
        let rc = unsafe { libc::ioctl(file.as_raw_fd(), I2C_SLAVE as _, libc::c_ulong::from(DDCCI_I2C_ADDR)) };
        if rc < 0 {
            return Err(std::io::Error::last_os_error().into());
        }
        Ok(Self {
            file: std::sync::Mutex::new(file),
        })
    }
}

#[cfg(target_os = "linux")]
impl DdcTransport for LinuxI2cDdcTransport {
    fn get_vcp(&self, vcp: u8) -> Result<VcpReply> {
        use std::io::{Read as _, Write as _};
        let mut f = self
            .file
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let req = build_get_vcp(vcp);
        let mut reply = [0u8; 11];
        for _ in 0..3 {
            f.write_all(&req)?;
            std::thread::sleep(std::time::Duration::from_millis(50));
            if f.read_exact(&mut reply).is_ok() {
                if let Some(parsed) = parse_vcp_reply(&reply) {
                    if parsed.vcp == vcp {
                        return Ok(parsed);
                    }
                }
            }
        }
        bail!("DDC/CI Get VCP {vcp:#04x} did not return a valid reply")
    }

    fn set_vcp(&self, vcp: u8, value: u16) -> Result<()> {
        use std::io::Write as _;
        let mut f = self
            .file
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let req = build_set_vcp(vcp, value);
        f.write_all(&req)?;
        std::thread::sleep(std::time::Duration::from_millis(50));
        Ok(())
    }
}

/// Universal monitor controller implementing Neuron's [`CapabilityBackend`] (`brightness`) plus
/// KVM input switching (`0x60`), audio volume (`0x62`), and power mode (`0xD6`).
pub struct DdcMonitorBackend {
    pub name: String,
    transport: Box<dyn DdcTransport>,
}

impl DdcMonitorBackend {
    #[must_use]
    pub fn new(name: impl Into<String>, transport: Box<dyn DdcTransport>) -> Self {
        Self {
            name: name.into(),
            transport,
        }
    }

    pub fn read_vcp(&self, vcp: u8) -> Result<VcpReply> {
        self.transport.get_vcp(vcp)
    }

    pub fn write_vcp(&self, vcp: u8, value: u16) -> Result<()> {
        self.transport.set_vcp(vcp, value)
    }

    /// Switch monitor active input source (VCP `0x60`, e.g. HDMI-1 / DP-1 / USB-C).
    pub fn set_input_source(&self, input: MonitorInputSource) -> Result<()> {
        self.transport.set_vcp(VCP_INPUT_SOURCE, input.to_vcp_value())
    }

    /// Set monitor speaker volume (`0..=100%`), scaled cleanly against the panel's reported `max`.
    pub fn set_volume_percent(&self, percent: u8) -> Result<u8> {
        let p = percent.min(100);
        let cur = self.transport.get_vcp(VCP_AUDIO_VOLUME)?;
        ensure!(cur.max > 0, "monitor reported max audio volume 0");
        let raw = ((u32::from(p) * u32::from(cur.max) + 50) / 100) as u16;
        self.transport.set_vcp(VCP_AUDIO_VOLUME, raw)?;
        Ok(p)
    }

    /// Set monitor contrast (`0..=100%`, VCP `0x12`), scaled against the panel's reported `max`.
    pub fn set_contrast_percent(&self, percent: u8) -> Result<u8> {
        let p = percent.min(100);
        let cur = self.transport.get_vcp(VCP_CONTRAST)?;
        ensure!(cur.max > 0, "monitor reported max contrast 0");
        let raw = ((u32::from(p) * u32::from(cur.max) + 50) / 100) as u16;
        self.transport.set_vcp(VCP_CONTRAST, raw)?;
        Ok(p)
    }

    /// Set monitor speaker mute state (VCP `0x8D`: `1` = mute, `2` = unmute per MCCS 2.2a).
    pub fn set_mute(&self, muted: bool) -> Result<()> {
        self.transport.set_vcp(VCP_AUDIO_MUTE, if muted { 0x01 } else { 0x02 })
    }

    /// Set monitor power mode (VCP `0xD6`: On / Standby / Off).
    pub fn set_power_mode(&self, mode: MonitorPowerMode) -> Result<()> {
        self.transport.set_vcp(VCP_POWER_MODE, mode as u16)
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
        let cur = self.transport.get_vcp(VCP_LUMINANCE)?;
        ensure!(cur.max > 0, "monitor reported max luminance 0");
        let raw = ((u32::from(p) * u32::from(cur.max) + 50) / 100) as u16;
        self.transport.set_vcp(VCP_LUMINANCE, raw)?;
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

    #[test]
    fn parses_mccs_capabilities_vcp_codes() {
        let caps = "(prot(monitor)type(LCD)vcp(02 04 10 12 60(0F 11 12 1B) 62 8D D6(01 04 05) DF))";
        let codes = parse_capabilities_vcp_codes(caps);
        assert_eq!(codes, vec![0x02, 0x04, 0x10, 0x12, 0x60, 0x62, 0x8D, 0xD6, 0xDF]);
    }
}
