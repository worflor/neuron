// SPDX-FileCopyrightText: 2026 Woflo Labs
// SPDX-License-Identifier: GPL-3.0-or-later
// Additional permission: Neuron-Woflo exception; see repository-root LICENSE.md.

//! Universal USB-IF UVC 1.5 Camera Control (`V4L2` on Linux, `KSPROPERTY_VIDEOPROCAMP` /
//! `KSPROPERTY_CAMERACONTROL` on Windows).
//!
//! Replaces Logitech G Hub / Logi Tune camera tabs, Elgato Camera Hub, and vendor webcam apps
//! with dependency-ordered, step-quantized exposure, white-balance, focus, zoom, pan/tilt,
//! gain, and backlight presets tied directly to Neuron's `Trigger -> Action` and lighting scenes.

use anyhow::{bail, Result};

use crate::facet::{CapabilityBackend, HardwareDescriptor};

/// USB-IF UVC 1.5 terminal unit kind.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum UvcUnitKind {
    /// Camera Terminal (`CT`, Input Terminal `ITT_CAMERA = 0x0201`).
    CameraTerminal,
    /// Processing Unit (`PU`, `VC_PROCESSING_UNIT = 0x05`).
    ProcessingUnit,
}

/// Cross-platform camera control identifier spanning UVC 1.5, Linux V4L2, and Windows KS.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum CameraControl {
    // --- Processing Unit (PU) ---
    Brightness,
    Contrast,
    Hue,
    Saturation,
    Sharpness,
    Gamma,
    WhiteBalanceAuto,
    WhiteBalanceTemperature,
    BacklightCompensation,
    Gain,
    PowerLineFrequency,
    // --- Camera Terminal (CT) ---
    ExposureAuto,
    ExposureAbsolute,
    FocusAuto,
    FocusAbsolute,
    ZoomAbsolute,
    PanAbsolute,
    TiltAbsolute,
    Privacy,
}

impl CameraControl {
    /// USB-IF UVC 1.5 `(UvcUnitKind, ControlSelector)` pair.
    #[must_use]
    pub const fn uvc_selector(self) -> (UvcUnitKind, u8) {
        match self {
            Self::BacklightCompensation => (UvcUnitKind::ProcessingUnit, 0x01),
            Self::Brightness => (UvcUnitKind::ProcessingUnit, 0x02),
            Self::Contrast => (UvcUnitKind::ProcessingUnit, 0x03),
            Self::Gain => (UvcUnitKind::ProcessingUnit, 0x04),
            Self::PowerLineFrequency => (UvcUnitKind::ProcessingUnit, 0x05),
            Self::Hue => (UvcUnitKind::ProcessingUnit, 0x06),
            Self::Saturation => (UvcUnitKind::ProcessingUnit, 0x07),
            Self::Sharpness => (UvcUnitKind::ProcessingUnit, 0x08),
            Self::Gamma => (UvcUnitKind::ProcessingUnit, 0x09),
            Self::WhiteBalanceTemperature => (UvcUnitKind::ProcessingUnit, 0x0A),
            Self::WhiteBalanceAuto => (UvcUnitKind::ProcessingUnit, 0x0B),
            Self::ExposureAuto => (UvcUnitKind::CameraTerminal, 0x02),
            Self::ExposureAbsolute => (UvcUnitKind::CameraTerminal, 0x04),
            Self::FocusAbsolute => (UvcUnitKind::CameraTerminal, 0x06),
            Self::FocusAuto => (UvcUnitKind::CameraTerminal, 0x08),
            Self::ZoomAbsolute => (UvcUnitKind::CameraTerminal, 0x0B),
            Self::PanAbsolute | Self::TiltAbsolute => (UvcUnitKind::CameraTerminal, 0x0D),
            Self::Privacy => (UvcUnitKind::CameraTerminal, 0x11),
        }
    }

    /// Standard Linux V4L2 control ID (`linux/v4l2-controls.h`).
    #[must_use]
    pub const fn v4l2_cid(self) -> u32 {
        match self {
            Self::Brightness => 0x0098_0900,
            Self::Contrast => 0x0098_0901,
            Self::Saturation => 0x0098_0902,
            Self::Hue => 0x0098_0903,
            Self::WhiteBalanceAuto => 0x0098_090C,
            Self::Gamma => 0x0098_0910,
            Self::Gain => 0x0098_0913,
            Self::PowerLineFrequency => 0x0098_0918,
            Self::WhiteBalanceTemperature => 0x0098_091A,
            Self::Sharpness => 0x0098_091B,
            Self::BacklightCompensation => 0x0098_091C,
            Self::ExposureAuto => 0x009A_0901,
            Self::ExposureAbsolute => 0x009A_0902,
            Self::PanAbsolute => 0x009A_0908,
            Self::TiltAbsolute => 0x009A_0909,
            Self::FocusAbsolute => 0x009A_090A,
            Self::FocusAuto => 0x009A_090C,
            Self::ZoomAbsolute => 0x009A_090D,
            Self::Privacy => 0x009A_0910,
        }
    }

    /// Windows `PROPSETID_VIDCAP_VIDEOPROCAMP` (false) or `PROPSETID_VIDCAP_CAMERACONTROL` (true)
    /// property ID. For auto-vs-manual flag distinction, see [`Self::windows_ks_property_flags`].
    #[must_use]
    pub const fn windows_ks_property(self) -> (bool, u32) {
        let (is_cam, prop, _) = self.windows_ks_property_flags();
        (is_cam, prop)
    }

    /// Windows KS property mapping returning `(is_camera_control, property_id, is_auto_flag)`.
    /// When `is_auto_flag` is `true`, the KS `Flags` field toggles `KSPROPERTY_*_FLAGS_AUTO` (`0x01`)
    /// vs `MANUAL` (`0x02`) rather than writing a scalar value directly.
    #[must_use]
    pub const fn windows_ks_property_flags(self) -> (bool, u32, bool) {
        match self {
            Self::Brightness => (false, 0, false),
            Self::Contrast => (false, 1, false),
            Self::Hue => (false, 2, false),
            Self::Saturation => (false, 3, false),
            Self::Sharpness => (false, 4, false),
            Self::Gamma => (false, 5, false),
            Self::WhiteBalanceTemperature => (false, 7, false),
            Self::WhiteBalanceAuto => (false, 7, true),
            Self::BacklightCompensation => (false, 8, false),
            Self::Gain => (false, 9, false),
            Self::PowerLineFrequency => (false, 13, false),
            Self::PanAbsolute => (true, 0, false),
            Self::TiltAbsolute => (true, 1, false),
            Self::ZoomAbsolute => (true, 3, false),
            Self::ExposureAbsolute => (true, 4, false),
            Self::ExposureAuto => (true, 4, true),
            Self::FocusAbsolute => (true, 6, false),
            Self::FocusAuto => (true, 6, true),
            Self::Privacy => (true, 18, false),
        }
    }

    /// If setting this control manually requires disabling an auto-mode toggle first on UVC/V4L2
    /// firmware (e.g., Logitech C920/Brio, Elgato Facecam), returns `(auto_control, manual_mode_value)`.
    #[must_use]
    pub const fn manual_prerequisite(self) -> Option<(Self, i32)> {
        match self {
            // V4L2_EXPOSURE_MANUAL = 1 (Aperture Priority Auto = 3)
            Self::ExposureAbsolute => Some((Self::ExposureAuto, 1)),
            Self::WhiteBalanceTemperature => Some((Self::WhiteBalanceAuto, 0)),
            Self::FocusAbsolute => Some((Self::FocusAuto, 0)),
            _ => None,
        }
    }

    /// Sort key so auto-mode gates are always written before their dependent manual values.
    #[must_use]
    const fn apply_order(self) -> u8 {
        match self {
            Self::ExposureAuto | Self::WhiteBalanceAuto | Self::FocusAuto => 0,
            _ => 1,
        }
    }
}

/// Hardware-advertised range and step size for a single camera control.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ControlRange {
    pub min: i32,
    pub max: i32,
    pub step: i32,
    pub default: i32,
}

impl ControlRange {
    /// Returns `true` when `min <= max` and `step >= 1`.
    #[must_use]
    pub const fn is_valid(self) -> bool {
        self.min <= self.max && self.step >= 1
    }

    /// Clamp `value` to `[min, max]` and snap it to the nearest valid hardware step grid point.
    #[must_use]
    pub const fn clamp_and_quantize(self, value: i32) -> i32 {
        if self.min >= self.max {
            return self.min;
        }
        let clamped = if value < self.min {
            self.min
        } else if value > self.max {
            self.max
        } else {
            value
        };
        if self.step <= 1 {
            return clamped;
        }
        let offset = (clamped as i64) - (self.min as i64);
        let step = self.step as i64;
        let snapped = ((offset + step / 2) / step) * step;
        let res = (self.min as i64) + snapped;
        if res > self.max as i64 {
            self.max
        } else if res < self.min as i64 {
            self.min
        } else {
            res as i32
        }
    }

    /// Map a normalized `[0.0, 1.0]` knob/fader position onto the quantized hardware range.
    #[must_use]
    pub fn from_normalized(self, norm: f32) -> i32 {
        let t = if norm.is_finite() {
            norm.clamp(0.0, 1.0)
        } else {
            0.0
        };
        let span = (self.max as f64) - (self.min as f64);
        let raw = (self.min as f64) + span * (t as f64);
        self.clamp_and_quantize(raw.round() as i32)
    }

    /// Map a hardware control value back to `[0.0, 1.0]`.
    #[must_use]
    pub fn to_normalized(self, value: i32) -> f32 {
        let span = (self.max as f64) - (self.min as f64);
        if span <= 0.0 {
            return 0.0;
        }
        (((value.clamp(self.min, self.max) as f64) - (self.min as f64)) / span) as f32
    }
}

/// Named UVC camera preset (e.g., `"studio-keylight"`, `"daylight"`, `"privacy"`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CameraPreset {
    pub name: String,
    pub settings: Vec<(CameraControl, i32)>,
}

impl CameraPreset {
    #[must_use]
    pub fn new(name: impl Into<String>, settings: Vec<(CameraControl, i32)>) -> Self {
        Self {
            name: name.into(),
            settings,
        }
    }

    /// Validated write sequence that rejects presets pairing a manual-only control with an
    /// incompatible auto-mode value (which real V4L2/UVC firmware rejects with `EBUSY`).
    pub fn ordered_writes_checked(&self) -> anyhow::Result<Vec<(CameraControl, i32)>> {
        for &(ctrl, _) in &self.settings {
            if let Some((auto_ctrl, manual_val)) = ctrl.manual_prerequisite() {
                if let Some(&(_, auto_val)) = self.settings.iter().find(|&&(c, _)| c == auto_ctrl) {
                    anyhow::ensure!(
                        auto_val == manual_val,
                        "camera preset '{}' pairs {:?} with incompatible {:?}={auto_val} (requires {manual_val})",
                        self.name,
                        ctrl,
                        auto_ctrl
                    );
                }
            }
        }
        Ok(self.ordered_writes())
    }

    #[must_use]
    pub fn ordered_writes(&self) -> Vec<(CameraControl, i32)> {
        let mut out: Vec<(CameraControl, i32)> = Vec::with_capacity(self.settings.len() + 3);
        for &(ctrl, val) in &self.settings {
            if let Some((auto_ctrl, manual_val)) = ctrl.manual_prerequisite() {
                let already_present = self.settings.iter().any(|&(c, _)| c == auto_ctrl)
                    || out.iter().any(|&(c, _)| c == auto_ctrl);
                if !already_present {
                    out.push((auto_ctrl, manual_val));
                }
            }
            out.push((ctrl, val));
        }
        out.sort_by_key(|&(c, _)| c.apply_order());
        out
    }
}

/// OS-agnostic UVC control transport (implemented over V4L2 on Linux, KS/DirectShow on Windows,
/// or a mock in tests).
pub trait CameraTransport {
    fn query_range(&self, control: CameraControl) -> Result<ControlRange>;
    fn get_control(&self, control: CameraControl) -> Result<i32>;
    fn set_control(&mut self, control: CameraControl, value: i32) -> Result<()>;
}

/// Discovered local UVC camera endpoint metadata.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UvcCameraInfo {
    pub device_path: String,
    pub name: String,
}

/// Enumerate `/sys/class/video4linux/video*` capture nodes safely on Linux (read-only).
#[cfg(target_os = "linux")]
#[must_use]
pub fn enumerate_linux_uvc_cameras() -> Vec<UvcCameraInfo> {
    let mut cameras = Vec::new();
    let Ok(entries) = std::fs::read_dir("/sys/class/video4linux") else {
        return cameras;
    };
    for entry in entries.flatten() {
        let node = entry.file_name().to_string_lossy().into_owned();
        if !node.starts_with("video") {
            continue;
        }
        let name_path = entry.path().join("name");
        let name = std::fs::read_to_string(name_path)
            .map(|s| s.trim().to_string())
            .unwrap_or_else(|_| node.clone());
        cameras.push(UvcCameraInfo {
            device_path: format!("/dev/{node}"),
            name,
        });
    }
    cameras.sort_by(|a, b| a.device_path.cmp(&b.device_path));
    cameras
}

/// Neuron [`CapabilityBackend`] wrapper for any UVC 1.5 camera.
pub struct UvcCameraBackend<T: CameraTransport> {
    pub name: String,
    transport: T,
}

impl<T: CameraTransport> UvcCameraBackend<T> {
    #[must_use]
    pub fn new(name: impl Into<String>, transport: T) -> Self {
        Self {
            name: name.into(),
            transport,
        }
    }

    /// Safely set a single control, clamping and quantizing to the camera's reported range.
    pub fn set_clamped(&mut self, control: CameraControl, value: i32) -> Result<i32> {
        let range = self.transport.query_range(control)?;
        let q = range.clamp_and_quantize(value);
        self.transport.set_control(control, q)?;
        Ok(q)
    }

    /// Set a control from a normalized `[0.0, 1.0]` fader/knob value.
    pub fn set_normalized(&mut self, control: CameraControl, norm: f32) -> Result<i32> {
        let range = self.transport.query_range(control)?;
        let q = range.from_normalized(norm);
        self.transport.set_control(control, q)?;
        Ok(q)
    }

    /// Apply a full [`CameraPreset`] in dependency order (auto-mode gates first, then manual values).
    pub fn apply_preset(&mut self, preset: &CameraPreset) -> Result<Vec<(CameraControl, i32)>> {
        if preset.settings.is_empty() {
            bail!("uvc preset '{}' has no settings", preset.name);
        }
        let ordered = preset.ordered_writes();
        let mut applied = Vec::with_capacity(ordered.len());
        for (ctrl, val) in ordered {
            let q = self.set_clamped(ctrl, val)?;
            applied.push((ctrl, q));
        }
        Ok(applied)
    }

    #[must_use]
    pub fn transport(&self) -> &T {
        &self.transport
    }
}

impl<T: CameraTransport> CapabilityBackend for UvcCameraBackend<T> {
    fn describe(&self) -> HardwareDescriptor {
        HardwareDescriptor {
            dialect: "uvc-camera",
            name: Some(self.name.clone()),
            capabilities: vec!["camera-exposure", "camera-white-balance", "camera-ptz", "camera-presets"],
            zones: Vec::new(),
        }
    }
}

// ============================================================================
// UVC 1.5 Extension Unit (XU) Discovery & Verified Vendor XU Wire Codecs
// ============================================================================

/// Standard UVC 1.5 class-specific request codes (USB Video Spec Table A-8).
pub const UVC_SET_CUR: u8 = 0x01;
pub const UVC_GET_CUR: u8 = 0x81;
pub const UVC_GET_MIN: u8 = 0x82;
pub const UVC_GET_MAX: u8 = 0x83;
pub const UVC_GET_RES: u8 = 0x84;
pub const UVC_GET_LEN: u8 = 0x85;
pub const UVC_GET_INFO: u8 = 0x86;
pub const UVC_GET_DEF: u8 = 0x87;

/// Verified vendor UVC Extension Unit GUIDs in USB wire (little-endian mixed) byte order.
pub const XU_GUID_LOGITECH_BRIO: [u8; 16] = [
    0x15, 0x02, 0xE4, 0x49, 0x34, 0xF4, 0xFE, 0x47, 0xB1, 0x58, 0x0E, 0x88, 0x50, 0x23, 0xE5, 0x1B,
];
pub const XU_GUID_LOGITECH_PERIPHERAL: [u8; 16] = [
    0x21, 0x2D, 0xE5, 0xFF, 0x30, 0x80, 0x2C, 0x4E, 0x82, 0xD9, 0xF5, 0x87, 0xD0, 0x05, 0x40, 0xBD,
];
pub const XU_GUID_ELGATO_FACECAM: [u8; 16] = [
    0x2B, 0x78, 0xE5, 0xA8, 0xE6, 0x36, 0xA1, 0x4F, 0x87, 0xF8, 0x83, 0xE3, 0x2B, 0x32, 0x31, 0x24,
];
pub const XU_GUID_INSTA360_XU9: [u8; 16] = [
    0x2D, 0x67, 0xF1, 0xFA, 0x1B, 0xB7, 0x93, 0x47, 0x8C, 0x91, 0x7B, 0x1C, 0x9B, 0x7F, 0x95, 0xF8,
];
pub const XU_GUID_INSTA360_XU10: [u8; 16] = [
    0x49, 0xE6, 0x07, 0xE3, 0x18, 0x46, 0xFF, 0xA3, 0x82, 0xFC, 0x2D, 0x8B, 0x5F, 0x21, 0x67, 0x73,
];
pub const XU_GUID_INSTA360_XU11: [u8; 16] = [
    0xF2, 0x5D, 0xBD, 0xA8, 0x98, 0x1A, 0x4E, 0x47, 0x8D, 0xD0, 0xD9, 0x26, 0x72, 0xD1, 0x94, 0xFA,
];
pub const XU_GUID_OBSBOT: [u8; 16] = [
    0x91, 0x72, 0x1E, 0x9A, 0x43, 0x68, 0x83, 0x46, 0x6D, 0x92, 0x39, 0xBC, 0x79, 0x06, 0xEE, 0x49,
];
/// Shared EU1 GUID used by both Razer Kiyo Pro (`1532:0E05`) and Dell WB7022 (`413C:C015`).
/// Callers MUST disambiguate by USB `(vid, pid)` before issuing writes.
pub const XU_GUID_EU1_KIYO_DELL: [u8; 16] = [
    0xD0, 0x9E, 0xE4, 0x23, 0x78, 0x11, 0x31, 0x4F, 0xAE, 0x52, 0xD2, 0xFB, 0x8A, 0x8D, 0x3B, 0x48,
];

/// Dynamically parse a raw USB configuration descriptor stream (e.g. Linux sysfs `descriptors`)
/// to locate the `bUnitID` of a UVC Extension Unit (`bDescriptorType = 0x24 CS_INTERFACE`,
/// `bDescriptorSubtype = 0x06 VC_EXTENSION_UNIT`) matching `guid_le` **strictly inside a USB
/// VideoControl interface** (`bDescriptorType = 0x04`, `bInterfaceClass = 0x0E CC_VIDEO`,
/// `bInterfaceSubClass = 0x01 SC_VIDEOCONTROL`). Never hardcode `bUnitID`.
#[must_use]
pub fn find_xu_unit_id(raw_usb_desc: &[u8], guid_le: &[u8; 16]) -> Option<u8> {
    let mut off = 0usize;
    let mut in_videocontrol = false;
    while off + 2 <= raw_usb_desc.len() {
        let len = usize::from(raw_usb_desc[off]);
        if len < 2 || off + len > raw_usb_desc.len() {
            break;
        }
        let desc_type = raw_usb_desc[off + 1];
        if desc_type == 0x04 && len >= 9 {
            // INTERFACE descriptor: [bLength, 0x04, bIfNum, bAlt, bNumEP, bClass, bSubClass, ...]
            let class = raw_usb_desc[off + 5];
            let subclass = raw_usb_desc[off + 6];
            in_videocontrol = class == 0x0E && subclass == 0x01;
        } else if in_videocontrol
            && len >= 20
            && desc_type == 0x24
            && raw_usb_desc[off + 2] == 0x06
            && &raw_usb_desc[off + 4..off + 20] == guid_le
        {
            // VC_EXTENSION_UNIT: [bLength, 0x24, 0x06, bUnitID, guidExtensionCode[16], ...]
            return Some(raw_usb_desc[off + 3]);
        }
        off += len;
    }
    None
}

/// Logitech Brio / MX Brio / Brio 50x FOV presets (`XU_GUID_LOGITECH_BRIO`, selector `0x05`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(u8)]
pub enum LogitechBrioFov {
    Wide90 = 0x00,
    Medium78 = 0x01,
    Narrow65 = 0x02,
}

#[must_use]
pub const fn encode_logitech_brio_fov(fov: LogitechBrioFov) -> (u8, [u8; 1]) {
    (0x05, [fov as u8])
}

/// Logitech Brio / MX Brio Show Mode (`XU_GUID_LOGITECH_BRIO`, selector `0x0D`).
/// Note: on MX Brio, Show Mode must be `false` (`0x00`) before writing FOV `0x05`.
#[must_use]
pub const fn encode_logitech_brio_show_mode(on: bool) -> (u8, [u8; 1]) {
    (0x0D, [if on { 0x01 } else { 0x00 }])
}

/// Elgato Facecam (`0FD9:0078`) manual shutter speed (`XU_GUID_ELGATO_FACECAM`, selector `20`).
/// `denom` is the shutter denominator (e.g. `60` for `1/60 s`, clamped to `30..=250`).
#[must_use]
pub const fn encode_elgato_facecam_shutter(denom: u32) -> (u8, [u8; 4]) {
    let d = if denom < 30 { 30 } else if denom > 250 { 250 } else { denom };
    let units_50us = 20_000u32 / d;
    (20, units_50us.to_le_bytes())
}

/// Elgato Facecam AE metering (`sel 8`: `1`=center, `2`=average) & noise reduction (`sel 18`).
#[must_use]
pub const fn encode_elgato_facecam_noise_reduction(on: bool) -> (u8, [u8; 1]) {
    (18, [if on { 0x01 } else { 0x00 }])
}

/// Insta360 Link / Link 2 safe AI Tracking toggle (`XU_GUID_INSTA360_XU11`, selector `0x02`).
#[must_use]
pub const fn encode_insta360_ai_tracking(on: bool) -> (u8, [u8; 1]) {
    (0x02, [if on { 0x01 } else { 0x00 }])
}

/// OBSBOT Tiny SE / Tiny 2 / Meet 2 Channel 1 (`XU_GUID_OBSBOT`, selector `2`) 60-byte framed
/// command with exact `CRC-16/USB` header and body checksums.
#[must_use]
pub fn encode_obsbot_ch1_frame(
    seq: u16,
    dst: u8,
    cmd: u16,
    payload: &[u8],
) -> [u8; 60] {
    let mut pkt = [0u8; 60];
    let take = payload.len().min(44);
    pkt[0] = 0xAA;
    pkt[1] = 0x25; // Command flags
    pkt[2..4].copy_from_slice(&seq.to_le_bytes());
    pkt[4..6].copy_from_slice(&0x000Cu16.to_le_bytes());
    // Header token = CRC-16/USB over bytes 0..12 with token bytes [6..8] zeroed
    pkt[8] = 0x0A; // Host sender
    pkt[9] = dst;
    pkt[10..12].copy_from_slice(&cmd.to_le_bytes());
    let hdr_crc = crate::desk_hardware::crc16_usb(&pkt[0..12]);
    pkt[6..8].copy_from_slice(&hdr_crc.to_le_bytes());

    pkt[12..14].copy_from_slice(&(take as u16).to_le_bytes());
    pkt[16..16 + take].copy_from_slice(&payload[..take]);
    let body_crc = crate::desk_hardware::crc16_usb(&pkt[12..16 + take]);
    pkt[14..16].copy_from_slice(&body_crc.to_le_bytes());
    pkt
}

/// OBSBOT Channel 2 (`XU_GUID_OBSBOT`, selector `6`) short TLV setting packet
/// (e.g. AI mode `0x16`: `0`=off, `1`=group, `2`=human, `3`=hand; HDR `0x01`; Mirror `0x14`).
#[must_use]
pub const fn encode_obsbot_ch2_ai_mode(mode: u8) -> [u8; 60] {
    let mut pkt = [0u8; 60];
    pkt[0] = 0x16;
    pkt[1] = 0x02;
    pkt[2] = if mode <= 3 { mode } else { 0 };
    pkt[3] = 0x00;
    pkt
}

/// Razer Kiyo Pro (`1532:0E05`, `XU_GUID_EU1_KIYO_DELL`, selector `0x01`) HDR on/off payload.
#[must_use]
pub const fn encode_kiyo_pro_hdr(on: bool) -> [u8; 8] {
    [0xFF, 0x02, if on { 0x01 } else { 0x00 }, 0, 0, 0, 0, 0]
}

/// Dell UltraSharp WB7022 (`413C:C015`, `XU_GUID_EU1_KIYO_DELL`, selector `0x01`) FOV payload
/// (`65`, `78`, or `90` degrees).
#[must_use]
pub const fn encode_dell_wb7022_fov(degrees: u8) -> [u8; 8] {
    let deg = match degrees {
        ..=71 => 65u8,
        72..=84 => 78u8,
        _ => 90u8,
    };
    [0xFF, 0x10, 0x01, deg, 0, 0, 0, 0]
}

// ============================================================================
// Native Linux V4L2 + UVC XU Transport (`VIDIOC_*` + `UVCIOC_CTRL_QUERY`, 0 deps)
// ============================================================================

#[cfg(target_os = "linux")]
pub struct LinuxV4l2CameraTransport {
    file: std::fs::File,
}

#[cfg(target_os = "linux")]
#[repr(C)]
struct V4l2Control {
    id: u32,
    value: i32,
}

#[cfg(target_os = "linux")]
#[repr(C)]
struct V4l2QueryCtrl {
    id: u32,
    ctrl_type: u32,
    name: [u8; 32],
    minimum: i32,
    maximum: i32,
    step: i32,
    default_value: i32,
    flags: u32,
    reserved: [u32; 2],
}

#[cfg(target_os = "linux")]
#[repr(C)]
struct UvcXuControlQuery {
    unit: u8,
    selector: u8,
    query: u8,
    size: u16,
    data: *mut u8,
}

#[cfg(target_os = "linux")]
const fn v4l2_iowr(ty: u8, nr: u8, size: usize) -> libc::c_ulong {
    ((3u64 << 30) | ((size as u64) << 16) | ((ty as u64) << 8) | (nr as u64)) as libc::c_ulong
}

#[cfg(target_os = "linux")]
impl LinuxV4l2CameraTransport {
    /// Open a Linux `/dev/videoN` node safely (`O_RDWR | O_CLOEXEC | O_NOFOLLOW` + `S_ISCHR`).
    pub fn open(dev_node: &std::path::Path) -> Result<Self> {
        use std::os::unix::ffi::OsStrExt as _;
        use std::os::unix::io::FromRawFd as _;
        let c_path = std::ffi::CString::new(dev_node.as_os_str().as_bytes())
            .map_err(|_| anyhow::anyhow!("invalid NUL byte in V4L2 device path"))?;
        // SAFETY: `c_path` is NUL-terminated; `O_NOFOLLOW | O_CLOEXEC` prevents symlink attacks.
        let fd = unsafe {
            libc::open(
                c_path.as_ptr(),
                libc::O_RDWR | libc::O_CLOEXEC | libc::O_NOFOLLOW | libc::O_NONBLOCK,
            )
        };
        if fd < 0 {
            return Err(std::io::Error::last_os_error().into());
        }
        // SAFETY: `fd` is an open file descriptor owned by this scope.
        let file = unsafe { std::fs::File::from_raw_fd(fd) };
        let mut st: libc::stat = unsafe { std::mem::zeroed() };
        if unsafe { libc::fstat(fd, &mut st) } != 0 {
            return Err(std::io::Error::last_os_error().into());
        }
        if (st.st_mode & libc::S_IFMT) != libc::S_IFCHR {
            bail!("V4L2 path '{}' is not a character device", dev_node.display());
        }
        Ok(Self { file })
    }

    /// Issue a raw UVC Extension Unit query (`UVCIOC_CTRL_QUERY`) to dynamically-discovered `unit`.
    /// Enforces workplace policy on `UVC_SET_CUR` writes at the kernel boundary.
    pub fn uvc_xu_query(
        &self,
        unit: u8,
        selector: u8,
        query: u8,
        data: &mut [u8],
    ) -> Result<()> {
        use std::os::unix::io::AsRawFd as _;
        if query == UVC_SET_CUR
            && !crate::ambient_workplace::active_workplace_policy_arc().allow_hardware_writes
        {
            bail!("workplace policy denied UVC Extension Unit write (unit={unit}, sel={selector})");
        }
        if data.is_empty() || data.len() > usize::from(u16::MAX) {
            bail!("invalid UVC XU payload length {}", data.len());
        }
        let mut req = UvcXuControlQuery {
            unit,
            selector,
            query,
            size: data.len() as u16,
            data: data.as_mut_ptr(),
        };
        const UVCIOC_CTRL_QUERY: libc::c_ulong =
            v4l2_iowr(b'u', 0x21, core::mem::size_of::<UvcXuControlQuery>());
        // SAFETY: `self.file` is a verified V4L2 char device and `req.data` points to `data`.
        let rc = unsafe { libc::ioctl(self.file.as_raw_fd(), UVCIOC_CTRL_QUERY as _, &mut req) };
        if rc < 0 {
            return Err(std::io::Error::last_os_error().into());
        }
        Ok(())
    }
}

#[cfg(target_os = "linux")]
impl CameraTransport for LinuxV4l2CameraTransport {
    fn query_range(&self, control: CameraControl) -> Result<ControlRange> {
        use std::os::unix::io::AsRawFd as _;
        let mut qc: V4l2QueryCtrl = unsafe { std::mem::zeroed() };
        qc.id = control.v4l2_cid();
        const VIDIOC_QUERYCTRL: libc::c_ulong =
            v4l2_iowr(b'V', 36, core::mem::size_of::<V4l2QueryCtrl>());
        // SAFETY: `qc` matches Linux `struct v4l2_queryctrl`.
        let rc = unsafe { libc::ioctl(self.file.as_raw_fd(), VIDIOC_QUERYCTRL as _, &mut qc) };
        if rc < 0 {
            return Err(std::io::Error::last_os_error().into());
        }
        Ok(ControlRange {
            min: qc.minimum,
            max: qc.maximum,
            step: qc.step.max(1),
            default: qc.default_value,
        })
    }

    fn get_control(&self, control: CameraControl) -> Result<i32> {
        use std::os::unix::io::AsRawFd as _;
        let mut c = V4l2Control {
            id: control.v4l2_cid(),
            value: 0,
        };
        const VIDIOC_G_CTRL: libc::c_ulong =
            v4l2_iowr(b'V', 27, core::mem::size_of::<V4l2Control>());
        let rc = unsafe { libc::ioctl(self.file.as_raw_fd(), VIDIOC_G_CTRL as _, &mut c) };
        if rc < 0 {
            return Err(std::io::Error::last_os_error().into());
        }
        Ok(c.value)
    }

    fn set_control(&mut self, control: CameraControl, value: i32) -> Result<()> {
        use std::os::unix::io::AsRawFd as _;
        if !crate::ambient_workplace::active_workplace_policy_arc().allow_hardware_writes {
            bail!("workplace policy denied V4L2 camera control write ({control:?})");
        }
        let mut c = V4l2Control {
            id: control.v4l2_cid(),
            value,
        };
        const VIDIOC_S_CTRL: libc::c_ulong =
            v4l2_iowr(b'V', 28, core::mem::size_of::<V4l2Control>());
        let rc = unsafe { libc::ioctl(self.file.as_raw_fd(), VIDIOC_S_CTRL as _, &mut c) };
        if rc < 0 {
            return Err(std::io::Error::last_os_error().into());
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::BTreeMap;

    struct MockCamera {
        ranges: BTreeMap<CameraControl, ControlRange>,
        values: BTreeMap<CameraControl, i32>,
        write_log: Vec<(CameraControl, i32)>,
    }

    impl MockCamera {
        fn new() -> Self {
            let mut ranges = BTreeMap::new();
            ranges.insert(CameraControl::ExposureAuto, ControlRange { min: 1, max: 3, step: 1, default: 3 });
            ranges.insert(CameraControl::ExposureAbsolute, ControlRange { min: 3, max: 2047, step: 1, default: 250 });
            ranges.insert(CameraControl::WhiteBalanceAuto, ControlRange { min: 0, max: 1, step: 1, default: 1 });
            ranges.insert(CameraControl::WhiteBalanceTemperature, ControlRange { min: 2800, max: 6500, step: 100, default: 4500 });
            ranges.insert(CameraControl::ZoomAbsolute, ControlRange { min: 100, max: 500, step: 10, default: 100 });
            let mut values = BTreeMap::new();
            for (&k, &r) in &ranges {
                values.insert(k, r.default);
            }
            Self { ranges, values, write_log: Vec::new() }
        }
    }

    impl CameraTransport for MockCamera {
        fn query_range(&self, control: CameraControl) -> Result<ControlRange> {
            self.ranges.get(&control).copied().ok_or_else(|| anyhow::anyhow!("unsupported {control:?}"))
        }
        fn get_control(&self, control: CameraControl) -> Result<i32> {
            self.values.get(&control).copied().ok_or_else(|| anyhow::anyhow!("unsupported {control:?}"))
        }
        fn set_control(&mut self, control: CameraControl, value: i32) -> Result<()> {
            // Enforce real-world UVC firmware rule: manual exposure rejected while auto is active.
            if control == CameraControl::ExposureAbsolute && self.values.get(&CameraControl::ExposureAuto) != Some(&1) {
                bail!("EBUSY: ExposureAuto must be set to manual (1) first");
            }
            if control == CameraControl::WhiteBalanceTemperature && self.values.get(&CameraControl::WhiteBalanceAuto) != Some(&0) {
                bail!("EBUSY: WhiteBalanceAuto must be disabled (0) first");
            }
            self.values.insert(control, value);
            self.write_log.push((control, value));
            Ok(())
        }
    }

    #[test]
    fn uvc_preset_enforces_auto_prerequisite_order_and_step_quantization() {
        let mut cam = UvcCameraBackend::new("Studio Webcam", MockCamera::new());
        let preset = CameraPreset::new(
            "keylight-5600k",
            vec![
                (CameraControl::ExposureAbsolute, 166),
                (CameraControl::WhiteBalanceTemperature, 5560), // snaps to 5600 (step=100)
                (CameraControl::ZoomAbsolute, 999),             // clamps to 500
            ],
        );

        let applied = cam.apply_preset(&preset).unwrap();
        assert_eq!(applied[0], (CameraControl::ExposureAuto, 1));
        assert_eq!(applied[1], (CameraControl::WhiteBalanceAuto, 0));
        assert_eq!(applied[2], (CameraControl::ExposureAbsolute, 166));
        assert_eq!(applied[3], (CameraControl::WhiteBalanceTemperature, 5600));
        assert_eq!(applied[4], (CameraControl::ZoomAbsolute, 500));

        // Normalized knob control -> exact 10-step zoom grid
        let z = cam.set_normalized(CameraControl::ZoomAbsolute, 0.5).unwrap();
        assert_eq!(z, 300);
        assert_eq!(cam.describe().dialect, "uvc-camera");
    }
}
