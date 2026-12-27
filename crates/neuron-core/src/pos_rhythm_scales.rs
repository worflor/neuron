// SPDX-FileCopyrightText: 2026 Woflo Labs
// SPDX-License-Identifier: GPL-3.0-or-later
// Additional permission: Neuron-Woflo exception; see repository-root LICENSE.md.

//! Rhythm instruments, USB HID weighing scales, PCsensor foot-switch programming,
//! ESC/POS thermal receipt printers, and 2×20 VFD customer pole displays.
//!
//! - **Guitar Hero Live (`0x12BA:0x074B` PS3/Wii U, `0x1430:0x07BB` PS4)**:
//!   magic keepalive packets (`0x02 0x08 0x20 ...` / `0x30 0x02 0x08 0x0A ...`) and
//!   27-byte 6-fret + strum + whammy/tilt input decoder.
//! - **HORI Taiko no Tatsujin Tatacon Drum (`0x0F0D:0x00F0`)**: Left/Right Don & Ka zones.
//! - **USB HID Weighing Scales (Usage Page `0x8D`)**: DYMO M10/M25/M5/S100, Stamps.com,
//!   Mettler Toledo — 6-byte Report `0x03` parser with status, unit, base-10 exponent,
//!   gram normalization, stale-first-read discard, and Report `0x02` tare.
//! - **PCsensor / RDing USB Foot Switches (`0x0C45:0x7403`/`7404`, `0x413D:0x2107`,
//!   `0x1A86:0xE026`, `0x3553:0xB001`)**: 8-byte HID pedal read/write programming protocol.
//! - **ESC/POS Thermal Printers & 2×20 VFD Pole Displays**: fluent command builders for
//!   receipts, QR codes (`GS ( k`), banded raster bitmaps (`GS v 0`), paper cuts, and
//!   2×20 green VFD status tickers (`US $ x y`, `US X n`, `US E n`, `CLR`).

use std::sync::Arc;

use anyhow::{bail, Result};

use crate::facet::{CapabilityBackend, HardwareDescriptor};
use crate::transport::Transport;

// ============================================================================
// 1. Guitar Hero Live USB Dongles & HORI Taiko Tatacon Drum
// ============================================================================

pub const VID_GHL_PS3_WIIU: u16 = 0x12BA;
pub const PID_GHL_PS3_WIIU: u16 = 0x074B;
pub const VID_GHL_REDOCTANE: u16 = 0x1430;
pub const PID_GHL_PS4: u16 = 0x07BB;

pub const VID_HORI: u16 = 0x0F0D;
pub const PID_HORI_TAIKO_SWITCH: u16 = 0x00F0;

/// 8-byte magic wake/keepalive payload for PS3 / Wii U GHL dongle (send every ~10 s).
pub const GHL_PS3_WIIU_MAGIC_WAKE: [u8; 8] = [0x02, 0x08, 0x20, 0x00, 0x00, 0x00, 0x00, 0x00];
/// 9-byte magic wake/keepalive payload for PS4 GHL dongle.
pub const GHL_PS4_MAGIC_WAKE: [u8; 9] = [0x30, 0x02, 0x08, 0x0A, 0x00, 0x00, 0x00, 0x00, 0x00];

pub fn is_known_ghl_dongle(vid: u16, pid: u16) -> bool {
    (vid == VID_GHL_PS3_WIIU && pid == PID_GHL_PS3_WIIU)
        || (vid == VID_GHL_REDOCTANE && pid == PID_GHL_PS4)
}

pub fn is_known_taiko_drum(vid: u16, pid: u16) -> bool {
    vid == VID_HORI && pid == PID_HORI_TAIKO_SWITCH
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum GhlStrum {
    Up,
    Neutral,
    Down,
}

/// Decoded 27-byte PS3 / Wii U Guitar Hero Live 6-fret input report.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct GhlPs3State {
    pub white_1: bool,
    pub white_2: bool,
    pub white_3: bool,
    pub black_1: bool,
    pub black_2: bool,
    pub black_3: bool,
    pub hero_power: bool,
    pub pause: bool,
    pub ghtv: bool,
    pub sync: bool,
    pub strum: GhlStrum,
    pub axis_a: u8,
    pub axis_b: u8,
}

pub fn parse_ghl_ps3_report(report: &[u8]) -> Option<GhlPs3State> {
    if report.len() < 20 {
        return None;
    }
    let b0 = report[0];
    let b1 = report[1];
    let strum = match report[4] {
        0x00 => GhlStrum::Up,
        0xFF => GhlStrum::Down,
        _ => GhlStrum::Neutral,
    };
    Some(GhlPs3State {
        white_1: (b0 & 0x01) != 0,
        black_1: (b0 & 0x02) != 0,
        black_2: (b0 & 0x04) != 0,
        black_3: (b0 & 0x08) != 0,
        white_2: (b0 & 0x10) != 0,
        white_3: (b0 & 0x20) != 0,
        hero_power: (b1 & 0x01) != 0,
        pause: (b1 & 0x02) != 0,
        ghtv: (b1 & 0x04) != 0,
        sync: (b1 & 0x10) != 0,
        strum,
        axis_a: report[6],
        axis_b: report[19],
    })
}

/// HORI Switch Taiko Tatacon drum zones decoded from standard 16-bit Switch gamepad buttons.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TaikoDrumHit {
    pub left_ka: bool,  // b6 (ZL)
    pub right_ka: bool, // b7 (ZR)
    pub left_don: bool, // b10 (L3)
    pub right_don: bool, // b11 (R3)
}

pub fn parse_taiko_buttons(button_mask: u16) -> TaikoDrumHit {
    TaikoDrumHit {
        left_ka: (button_mask & (1 << 6)) != 0,
        right_ka: (button_mask & (1 << 7)) != 0,
        left_don: (button_mask & (1 << 10)) != 0,
        right_don: (button_mask & (1 << 11)) != 0,
    }
}

pub struct GhlGuitarBackend {
    transport: Arc<dyn Transport>,
    is_ps4: bool,
    vid: Option<u16>,
}

impl GhlGuitarBackend {
    pub fn new(transport: Arc<dyn Transport>, is_ps4: bool) -> Self {
        Self {
            transport,
            is_ps4,
            vid: Some(if is_ps4 { VID_GHL_REDOCTANE } else { VID_GHL_PS3_WIIU }),
        }
    }

    #[must_use]
    pub fn with_vid(mut self, vid: u16) -> Self {
        self.vid = Some(vid);
        self
    }

    /// Send the periodic magic wake/keepalive packet to unlock the strum bar.
    pub fn send_magic_wake(&self) -> Result<()> {
        crate::safety::gate_write(crate::safety::WriteClass::HardwareConfig, self.vid)?;
        let wire = self.transport.wire_lock();
        let _wire = wire.as_ref().map(|w| w.acquire());
        let payload: &[u8] = if self.is_ps4 {
            &GHL_PS4_MAGIC_WAKE
        } else {
            &GHL_PS3_WIIU_MAGIC_WAKE
        };
        if crate::transport::hid_schema::prefix_zero_for_unnumbered_platform() {
            let mut framed = [0u8; 10];
            framed[1..1 + payload.len()].copy_from_slice(payload);
            self.transport.write_output(&framed[..1 + payload.len()])
        } else {
            self.transport.write_output(payload)
        }
    }
}

impl CapabilityBackend for GhlGuitarBackend {
    fn describe(&self) -> HardwareDescriptor {
        HardwareDescriptor {
            dialect: "ghl-guitar",
            name: Some(if self.is_ps4 {
                "Guitar Hero Live Dongle (PS4)".to_string()
            } else {
                "Guitar Hero Live Dongle (PS3/Wii U)".to_string()
            }),
            capabilities: vec!["hid-input", "rhythm-guitar-6fret", "keepalive-wake"],
            zones: Vec::new(),
        }
    }

    fn dialect(&self) -> &'static str {
        "ghl-guitar"
    }
}

pub struct TaikoDrumBackend {
    transport: Arc<dyn Transport>,
}

impl TaikoDrumBackend {
    pub fn new(transport: Arc<dyn Transport>) -> Self {
        Self { transport }
    }

    pub fn read_raw(&self, out: &mut [u8], timeout_ms: u32) -> Result<usize> {
        self.transport.read_input(out, timeout_ms)
    }
}

impl CapabilityBackend for TaikoDrumBackend {
    fn describe(&self) -> HardwareDescriptor {
        HardwareDescriptor {
            dialect: "hori-taiko-drum",
            name: Some("HORI Taiko no Tatsujin Tatacon".to_string()),
            capabilities: vec!["hid-input", "rhythm-drum-4zone"],
            zones: Vec::new(),
        }
    }

    fn dialect(&self) -> &'static str {
        "hori-taiko-drum"
    }
}

// ============================================================================
// 2. USB HID Weighing Scales (USB-IF Usage Page 0x8D)
// ============================================================================

pub const USAGE_PAGE_WEIGHING_SCALE: u16 = 0x008D;

pub fn is_known_usb_scale(vid: u16, pid: u16) -> bool {
    matches!(
        (vid, pid),
        (0x0922, 0x8003 | 0x8004 | 0x8005 | 0x8009)
            | (0x1446, 0x6A73)
            | (0x0EB8, 0xF000 | 0xF001)
    )
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(u8)]
pub enum ScaleStatus {
    Fault = 0x01,
    StableAtZero = 0x02,
    InMotion = 0x03,
    StableWeight = 0x04,
    UnderZero = 0x05,
    OverWeightLimit = 0x06,
    RequiresCalibration = 0x07,
    RequiresRezero = 0x08,
}

impl ScaleStatus {
    pub fn from_byte(b: u8) -> Option<Self> {
        match b {
            0x01 => Some(Self::Fault),
            0x02 => Some(Self::StableAtZero),
            0x03 => Some(Self::InMotion),
            0x04 => Some(Self::StableWeight),
            0x05 => Some(Self::UnderZero),
            0x06 => Some(Self::OverWeightLimit),
            0x07 => Some(Self::RequiresCalibration),
            0x08 => Some(Self::RequiresRezero),
            _ => None,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(u8)]
pub enum ScaleUnit {
    Milligram = 0x01,
    Gram = 0x02,
    Kilogram = 0x03,
    Carat = 0x04,
    Tael = 0x05,
    Grain = 0x06,
    Pennyweight = 0x07,
    MetricTon = 0x08,
    AvoirTon = 0x09,
    TroyOunce = 0x0A,
    Ounce = 0x0B,
    Pound = 0x0C,
}

impl ScaleUnit {
    pub fn from_byte(b: u8) -> Option<Self> {
        match b {
            0x01 => Some(Self::Milligram),
            0x02 => Some(Self::Gram),
            0x03 => Some(Self::Kilogram),
            0x04 => Some(Self::Carat),
            0x05 => Some(Self::Tael),
            0x06 => Some(Self::Grain),
            0x07 => Some(Self::Pennyweight),
            0x08 => Some(Self::MetricTon),
            0x09 => Some(Self::AvoirTon),
            0x0A => Some(Self::TroyOunce),
            0x0B => Some(Self::Ounce),
            0x0C => Some(Self::Pound),
            _ => None,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct ScaleReading {
    pub status: ScaleStatus,
    pub unit: ScaleUnit,
    pub exponent: i8,
    pub raw_value: u16,
    pub value: f64,
    pub grams: Option<f64>,
}

/// Parse a 6-byte USB-IF Usage Page `0x8D` Scale Data Input Report (Report ID `0x03`).
pub fn parse_usb_scale_report(report: &[u8]) -> Option<ScaleReading> {
    if report.len() < 6 || report[0] != 0x03 {
        return None;
    }
    let status = ScaleStatus::from_byte(report[1])?;
    let unit = ScaleUnit::from_byte(report[2])?;
    let exponent = report[3] as i8;
    if !(-12..=12).contains(&exponent) {
        return None;
    }
    let raw_value = u16::from_le_bytes([report[4], report[5]]);
    let value = f64::from(raw_value) * 10f64.powi(i32::from(exponent));
    let grams = match unit {
        ScaleUnit::Milligram => Some(value * 0.001),
        ScaleUnit::Gram => Some(value),
        ScaleUnit::Kilogram => Some(value * 1000.0),
        ScaleUnit::Ounce => Some(value * 28.349_523_125),
        ScaleUnit::TroyOunce => Some(value * 31.103_476_8),
        ScaleUnit::Pound => Some(value * 453.592_37),
        _ => None,
    };
    Some(ScaleReading {
        status,
        unit,
        exponent,
        raw_value,
        value,
        grams,
    })
}

pub struct UsbScaleBackend {
    transport: Arc<dyn Transport>,
    name: String,
    vid: Option<u16>,
}

impl UsbScaleBackend {
    pub fn new(transport: Arc<dyn Transport>, name: impl Into<String>) -> Self {
        Self {
            transport,
            name: name.into(),
            vid: None,
        }
    }

    #[must_use]
    pub fn with_vid(mut self, vid: u16) -> Self {
        self.vid = Some(vid);
        self
    }

    /// Discard the potentially stale buffered first report and read a fresh weight sample.
    pub fn read_fresh_weight(&self, timeout_ms: u32) -> Result<Option<ScaleReading>> {
        let wire = self.transport.wire_lock();
        let _wire = wire.as_ref().map(|w| w.acquire());
        let mut buf = [0u8; 8];
        let drained = self
            .transport
            .read_input(&mut buf, timeout_ms.min(5))
            .ok()
            .and_then(|n| parse_usb_scale_report(&buf[..n.min(buf.len())]));
        match self.transport.read_input(&mut buf, timeout_ms) {
            Ok(n) if n > 0 => {
                let n = n.min(buf.len());
                Ok(parse_usb_scale_report(&buf[..n]).or(drained))
            }
            _ => Ok(drained),
        }
    }

    /// Send USB-IF Scale Control Feature Report (`0x02`) to re-zero/tare the scale.
    pub fn zero_scale(&self) -> Result<()> {
        crate::safety::gate_write(crate::safety::WriteClass::HardwareConfig, self.vid)?;
        let wire = self.transport.wire_lock();
        let _wire = wire.as_ref().map(|w| w.acquire());
        self.transport.set_feature(&[0x02, 0x02])
    }
}

impl CapabilityBackend for UsbScaleBackend {
    fn describe(&self) -> HardwareDescriptor {
        HardwareDescriptor {
            dialect: "usb-hid-scale",
            name: Some(self.name.clone()),
            capabilities: vec!["hid-sensor", "weighing-scale", "tare"],
            zones: Vec::new(),
        }
    }

    fn dialect(&self) -> &'static str {
        "usb-hid-scale"
    }
}

// ============================================================================
// 3. PCsensor / RDing USB Foot Switches (8-Byte Config Protocol)
// ============================================================================

pub fn is_known_pcsensor_footswitch(vid: u16, pid: u16) -> bool {
    matches!(
        (vid, pid),
        (0x0C45, 0x7403 | 0x7404)
            | (0x413D, 0x2107)
            | (0x1A86, 0xE026)
            | (0x3553, 0xB001)
    )
}

/// Typed 1-based PCsensor foot pedal selector (`1..=3`), making out-of-range pedal indices unrepresentable.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
#[repr(u8)]
pub enum PcSensorPedal {
    P1 = 1,
    P2 = 2,
    P3 = 3,
}

impl PcSensorPedal {
    #[must_use]
    pub const fn read_cmd(self) -> [u8; 8] {
        [0x01, 0x82, 0x08, self as u8, 0x00, 0x00, 0x00, 0x00]
    }
}

pub const PCSENSOR_START_WRITE: [u8; 8] = [0x01, 0x80, 0x08, 0x00, 0x00, 0x00, 0x00, 0x00];

pub fn pcsensor_read_pedal_cmd(pedal_1based: u8) -> Result<[u8; 8]> {
    if !(1..=3).contains(&pedal_1based) {
        bail!("PCsensor pedal index must be 1..=3, got {pedal_1based}");
    }
    Ok([0x01, 0x82, 0x08, pedal_1based, 0x00, 0x00, 0x00, 0x00])
}

pub fn pcsensor_write_pedal_header(pedal_1based: u8, payload_len: u8) -> Result<[u8; 8]> {
    if !(1..=3).contains(&pedal_1based) {
        bail!("PCsensor pedal index must be 1..=3, got {pedal_1based}");
    }
    if !(8..=40).contains(&payload_len) {
        bail!("PCsensor payload length must be 8..=40, got {payload_len}");
    }
    Ok([0x01, 0x81, payload_len, pedal_1based, 0x00, 0x00, 0x00, 0x00])
}

/// Decoded or encodable 8-byte PCsensor pedal binding (keyboard + optional mouse action).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PcSensorPedalBinding {
    pub modifiers: u8,
    pub hid_keycode: u8,
    pub mouse_buttons: u8,
    pub mouse_x: i8,
    pub mouse_y: i8,
    pub mouse_wheel: i8,
}

impl PcSensorPedalBinding {
    pub fn to_packet(self) -> [u8; 8] {
        let has_key = self.modifiers != 0 || self.hid_keycode != 0;
        let has_mouse = self.mouse_buttons != 0
            || self.mouse_x != 0
            || self.mouse_y != 0
            || self.mouse_wheel != 0;
        let kind = u8::from(has_key) | (u8::from(has_mouse) << 1);
        [
            0x08,
            kind,
            self.modifiers,
            self.hid_keycode,
            self.mouse_buttons,
            self.mouse_x as u8,
            self.mouse_y as u8,
            self.mouse_wheel as u8,
        ]
    }

    pub fn from_packet(pkt: &[u8]) -> Option<Self> {
        let stripped = crate::transport::hid_schema::strip_unnumbered_report_id(pkt, 9);
        if stripped.len() < 8 {
            return None;
        }
        let body = &stripped[..8];
        Some(Self {
            modifiers: body[2],
            hid_keycode: body[3],
            mouse_buttons: body[4],
            mouse_x: body[5] as i8,
            mouse_y: body[6] as i8,
            mouse_wheel: body[7] as i8,
        })
    }
}

pub struct PcSensorFootSwitchBackend {
    transport: Arc<dyn Transport>,
}

impl PcSensorFootSwitchBackend {
    pub fn new(transport: Arc<dyn Transport>) -> Self {
        Self { transport }
    }

    pub fn read_pedal_binding(&self, pedal_1based: u8) -> Result<Option<PcSensorPedalBinding>> {
        let query = pcsensor_read_pedal_cmd(pedal_1based)?;
        let wire = self.transport.wire_lock();
        let _wire = wire.as_ref().map(|w| w.acquire());
        if crate::transport::hid_schema::prefix_zero_for_unnumbered_platform() {
            let mut framed = [0u8; 9];
            framed[1..9].copy_from_slice(&query);
            self.transport.write_output(&framed)?;
        } else {
            self.transport.write_output(&query)?;
        }
        let mut buf = [0u8; 9];
        let n = self.transport.read_input(&mut buf, 100)?.min(buf.len());
        Ok(PcSensorPedalBinding::from_packet(&buf[..n]))
    }
}

impl CapabilityBackend for PcSensorFootSwitchBackend {
    fn describe(&self) -> HardwareDescriptor {
        HardwareDescriptor {
            dialect: "pcsensor-footswitch",
            name: Some("PCsensor / RDing USB Foot Switch".to_string()),
            capabilities: vec!["hid-foot-pedal", "onboard-key-programming"],
            zones: Vec::new(),
        }
    }

    fn dialect(&self) -> &'static str {
        "pcsensor-footswitch"
    }
}

// ============================================================================
// 4. ESC/POS Thermal Receipt Printers & 2×20 VFD Customer Pole Displays
// ============================================================================

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(u8)]
pub enum EscPosAlign {
    Left = 0,
    Center = 1,
    Right = 2,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(u8)]
pub enum EscPosQrEc {
    Low7Pct = 0x30,
    Medium15Pct = 0x31,
    Quartile25Pct = 0x32,
    High30Pct = 0x33,
}

/// Fluent wire-byte builder for standard ESC/POS 58mm/80mm thermal receipt printers.
#[derive(Debug, Default, Clone)]
pub struct EscPosBuilder {
    buf: Vec<u8>,
}

impl EscPosBuilder {
    pub fn new() -> Self {
        let mut b = Self { buf: Vec::new() };
        b.init();
        b
    }

    pub fn init(&mut self) -> &mut Self {
        self.buf.extend_from_slice(&[0x1B, 0x40]);
        self
    }

    pub fn align(&mut self, align: EscPosAlign) -> &mut Self {
        self.buf.extend_from_slice(&[0x1B, 0x61, align as u8]);
        self
    }

    pub fn bold(&mut self, on: bool) -> &mut Self {
        self.buf.extend_from_slice(&[0x1B, 0x45, u8::from(on)]);
        self
    }

    /// `width_mult` & `height_mult`: `1..=8` (encoded as `(w-1)<<4 | (h-1)`).
    pub fn char_size(&mut self, width_mult: u8, height_mult: u8) -> &mut Self {
        let w = width_mult.clamp(1, 8) - 1;
        let h = height_mult.clamp(1, 8) - 1;
        self.buf.extend_from_slice(&[0x1D, 0x21, (w << 4) | h]);
        self
    }

    pub fn text_line(&mut self, line: &str) -> &mut Self {
        for &b in line.as_bytes() {
            if (b >= 0x20 && b != 0x7F) || b == b'\t' {
                self.buf.push(b);
            }
        }
        self.buf.push(0x0A);
        self
    }

    pub fn feed_lines(&mut self, lines: u8) -> &mut Self {
        self.buf.extend_from_slice(&[0x1B, 0x64, lines]);
        self
    }

    /// Emit ESC/POS QR Code (`GS ( k` Fn 165 Model 2, Fn 167 size, Fn 169 EC, Fn 180 store, Fn 181 print).
    pub fn qr_code(&mut self, payload: &[u8], module_size: u8, ec: EscPosQrEc) -> Result<&mut Self> {
        let store_len = payload.len().checked_add(3).ok_or_else(|| anyhow::anyhow!("QR payload too large"))?;
        if store_len > u16::MAX as usize {
            bail!("QR payload exceeds ESC/POS 16-bit parameter length");
        }
        let pl = (store_len & 0xFF) as u8;
        let ph = ((store_len >> 8) & 0xFF) as u8;
        self.buf.extend_from_slice(&[0x1D, 0x28, 0x6B, 0x04, 0x00, 0x31, 0x41, 0x32, 0x00]);
        self.buf.extend_from_slice(&[0x1D, 0x28, 0x6B, 0x03, 0x00, 0x31, 0x43, module_size.clamp(1, 16)]);
        self.buf.extend_from_slice(&[0x1D, 0x28, 0x6B, 0x03, 0x00, 0x31, 0x45, ec as u8]);
        self.buf.extend_from_slice(&[0x1D, 0x28, 0x6B, pl, ph, 0x31, 0x50, 0x30]);
        self.buf.extend_from_slice(payload);
        self.buf.extend_from_slice(&[0x1D, 0x28, 0x6B, 0x03, 0x00, 0x31, 0x51, 0x30]);
        Ok(self)
    }

    /// Emit `GS v 0` raster bit image automatically banded into <= 128-row slices.
    pub fn raster_image_banded(&mut self, width_bytes: u16, height_rows: u16, bitmap: &[u8]) -> Result<&mut Self> {
        let expected = usize::from(width_bytes) * usize::from(height_rows);
        if bitmap.len() != expected {
            bail!("raster bitmap length {} does not match {}x{} ({expected})", bitmap.len(), width_bytes, height_rows);
        }
        if width_bytes == 0 || height_rows == 0 {
            return Ok(self);
        }
        let wb = usize::from(width_bytes);
        let mut row = 0usize;
        let total = usize::from(height_rows);
        while row < total {
            let band = (total - row).min(128) as u16;
            let xl = (width_bytes & 0xFF) as u8;
            let xh = (width_bytes >> 8) as u8;
            let yl = (band & 0xFF) as u8;
            let yh = (band >> 8) as u8;
            self.buf.extend_from_slice(&[0x1D, 0x76, 0x30, 0x00, xl, xh, yl, yh]);
            let start = row * wb;
            let end = start + usize::from(band) * wb;
            self.buf.extend_from_slice(&bitmap[start..end]);
            row += usize::from(band);
        }
        Ok(self)
    }

    pub fn cut_full(&mut self) -> &mut Self {
        self.buf.extend_from_slice(&[0x1D, 0x56, 0x00]);
        self
    }

    pub fn cut_partial_feed(&mut self, feed_units: u8) -> &mut Self {
        self.buf.extend_from_slice(&[0x1D, 0x56, 0x42, feed_units]);
        self
    }

    pub fn finish(self) -> Vec<u8> {
        self.buf
    }
}

/// Fluent wire-byte builder for 2×20 ESC/POS Vacuum Fluorescent Customer Pole Displays
/// (Epson DM-D110/DM-D210 & CD5220 compatible).
#[derive(Debug, Default, Clone)]
pub struct VfdPoleDisplayBuilder {
    buf: Vec<u8>,
}

impl VfdPoleDisplayBuilder {
    pub fn new() -> Self {
        Self { buf: Vec::new() }
    }

    pub fn init(&mut self) -> &mut Self {
        self.buf.extend_from_slice(&[0x1B, 0x40]);
        self
    }

    pub fn clear(&mut self) -> &mut Self {
        self.buf.push(0x0C);
        self
    }

    pub fn clear_line(&mut self) -> &mut Self {
        self.buf.push(0x18);
        self
    }

    /// Move cursor to 1-indexed `(col 1..=20, row 1..=2)`.
    pub fn move_cursor(&mut self, col: u8, row: u8) -> &mut Self {
        self.buf
            .extend_from_slice(&[0x1F, 0x24, col.clamp(1, 20), row.clamp(1, 2)]);
        self
    }

    /// Set VFD brightness level `1..=4` (`US X n`).
    pub fn brightness(&mut self, level: u8) -> &mut Self {
        self.buf.extend_from_slice(&[0x1F, 0x58, level.clamp(1, 4)]);
        self
    }

    /// Set VFD blink interval (`n * 50 ms`; `0` cancels blink, `255` blanks display).
    pub fn blink(&mut self, units_50ms: u8) -> &mut Self {
        self.buf.extend_from_slice(&[0x1F, 0x45, units_50ms]);
        self
    }

    /// Render two 20-character ASCII lines cleanly onto a 2×20 VFD ticker.
    pub fn render_two_lines(&mut self, top: &str, bottom: &str) -> &mut Self {
        self.buf.extend_from_slice(&[0x1F, 0x01]); // overwrite mode
        self.clear();
        self.move_cursor(1, 1);
        for ch in top.chars().take(20) {
            self.buf.push(if ch.is_ascii_graphic() || ch == ' ' { ch as u8 } else { b' ' });
        }
        self.move_cursor(1, 2);
        for ch in bottom.chars().take(20) {
            self.buf.push(if ch.is_ascii_graphic() || ch == ' ' { ch as u8 } else { b' ' });
        }
        self
    }

    pub fn finish(self) -> Vec<u8> {
        self.buf
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ghl_and_taiko_decoders_match_wire_layout() {
        let mut rep = [0u8; 27];
        rep[0] = 0x15; // W1 + B2 + W2
        rep[1] = 0x03; // Hero Power + Pause
        rep[4] = 0x00; // Strum Up
        rep[6] = 200;
        rep[19] = 40;
        let g = parse_ghl_ps3_report(&rep).unwrap();
        assert!(g.white_1 && g.black_2 && g.white_2 && !g.black_1);
        assert!(g.hero_power && g.pause && g.strum == GhlStrum::Up);
        assert_eq!((g.axis_a, g.axis_b), (200, 40));

        let hit = parse_taiko_buttons((1 << 6) | (1 << 11));
        assert!(hit.left_ka && !hit.right_ka && !hit.left_don && hit.right_don);
    }

    #[test]
    fn usb_scale_and_pcsensor_footswitch_codecs_work() {
        // 123.4 g: status=0x04 (stable), unit=0x02 (g), exp=-1 (0xFF), raw=1234
        let raw = 1234u16.to_le_bytes();
        let reading = parse_usb_scale_report(&[0x03, 0x04, 0x02, 0xFF, raw[0], raw[1]]).unwrap();
        assert_eq!(reading.status, ScaleStatus::StableWeight);
        assert!((reading.value - 123.4).abs() < 1e-6);
        assert!((reading.grams.unwrap() - 123.4).abs() < 1e-6);

        let b = PcSensorPedalBinding {
            modifiers: 0x01,
            hid_keycode: 0x06, // Ctrl+C
            mouse_buttons: 0,
            mouse_x: 0,
            mouse_y: 0,
            mouse_wheel: 0,
        };
        let pkt = b.to_packet();
        assert_eq!(pkt[1], 0x01);
        assert_eq!(PcSensorPedalBinding::from_packet(&pkt), Some(b));
    }

    #[test]
    fn escpos_and_vfd_builders_emit_exact_command_bytes() {
        let mut p = EscPosBuilder::new();
        p.align(EscPosAlign::Center)
            .bold(true)
            .char_size(2, 2)
            .text_line("NEURON")
            .qr_code(b"https://worflor.dev", 5, EscPosQrEc::Medium15Pct)
            .unwrap()
            .feed_lines(3)
            .cut_partial_feed(0);
        let bytes = p.finish();
        assert_eq!(&bytes[..2], &[0x1B, 0x40]);
        assert!(bytes.windows(4).any(|w| w == [0x1D, 0x56, 0x42, 0x00]));

        let mut vfd = VfdPoleDisplayBuilder::new();
        vfd.init().brightness(4).render_two_lines("NEURON ONLINE", "CPU 12%  42C");
        let v = vfd.finish();
        assert_eq!(&v[..5], &[0x1B, 0x40, 0x1F, 0x58, 0x04]);
        assert!(v.windows(4).any(|w| w == [0x1F, 0x24, 1, 2]));

        // Printer command injection is stripped cleanly
        let mut inj = EscPosBuilder::new();
        inj.text_line("SAFE\x1B@\x1DV\x00\x7FTEXT");
        let out = inj.finish();
        assert!(!out[2..].contains(&0x1B));
        assert!(!out[2..].contains(&0x1D));
        assert!(!out[2..].contains(&0x7F));

        // Multi-byte UTF-8 chars count as 1 cell each, not multiple spaces
        let mut vfd_u = VfdPoleDisplayBuilder::new();
        vfd_u.render_two_lines("25°C OK", "100%");
        let vu = vfd_u.finish();
        assert!(vu.windows(7).any(|w| w == b"25 C OK"));
    }

    #[test]
    fn usb_scale_rejects_out_of_range_exponent_and_empty_raster_is_noop() {
        // Exponent = -128 (0x80) must be rejected so value == raw * 10^exponent always holds
        assert!(parse_usb_scale_report(&[0x03, 0x04, 0x02, 0x80, 0x64, 0x00]).is_none());
        let mut p = EscPosBuilder::new();
        p.raster_image_banded(0, 10, &[]).unwrap();
        p.raster_image_banded(4, 0, &[]).unwrap();
        assert_eq!(p.finish(), vec![0x1B, 0x40]);
    }
}
