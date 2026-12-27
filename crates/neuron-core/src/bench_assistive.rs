// SPDX-FileCopyrightText: 2026 Woflo Labs
// SPDX-License-Identifier: GPL-3.0-or-later
// Additional permission: Neuron-Woflo exception; see repository-root LICENSE.md.

//! Lab bench HID hardware, zero-cloud BLE Fitness GATT decoders, legacy Wacom
//! raw digitizers, and USB HID Braille displays (Usage Page `0x41`).
//!
//! - **DCTTech / ucreatefun USB HID Relays** (`0x16C0:0x05DF`, disambiguated by
//!   product string `"USBRelay..."` vs `"HIDRelay..."`).
//! - **FNIRSI USB-C PD Inline Power Meters** (`FNB48`, `C1`, `FNB58`, `FNB48S`):
//!   verified CRC-8 (`poly=0x39, init=0x42`), model-specific 64-byte init/keepalive
//!   sequence, and 4×15-byte 100 sps telemetry decoder.
//! - **Bluetooth SIG Open Fitness GATT**: Heart Rate (`0x2A37`), Cycling Power
//!   (`0x2A63`), and FTMS (`0x1826`: Indoor Bike `0x2AD2`, Rower `0x2AD1`,
//!   Treadmill `0x2ACD`) with proper inverted Bit 0 (`More Data`) decoding.
//! - **Legacy Wacom Pen Tablets** (`0x056A`): mode-switch feature report
//!   (`[0x02, 0x02]`), Bamboo P&T little-endian pen decoder, and Intuos
//!   big-endian packed pressure + tilt decoder.
//! - **USB HID Braille Display** (Usage Page `0x41`, HUT v1.21): cell usages
//!   and ISO/TR 11548-1 ↔ Unicode `U+2800..=U+28FF` conversion.

use std::sync::Arc;

use anyhow::{bail, Result};

use crate::facet::{CapabilityBackend, HardwareDescriptor};
use crate::transport::Transport;

// ============================================================================
// 1. DCTTech / ucreatefun USB HID Relay Boards (0x16C0:0x05DF)
// ============================================================================

pub const VID_VUSB_HID_RELAY: u16 = 0x16C0;
pub const PID_VUSB_HID_RELAY: u16 = 0x05DF;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HidRelayFlavor {
    /// Product string starts with `"USBRelay"` — supports 5-char serial + state readback.
    DctTech,
    /// Product string starts with `"HIDRelay"` — write-only (`0xF0 + ch` on / `ch` off).
    Ucreatefun,
}

impl HidRelayFlavor {
    pub fn detect(vid: u16, pid: u16, product_name: Option<&str>) -> Option<Self> {
        if vid != VID_VUSB_HID_RELAY || pid != PID_VUSB_HID_RELAY {
            return None;
        }
        let name = product_name?;
        if name.starts_with("USBRelay") {
            Some(Self::DctTech)
        } else if name.starts_with("HIDRelay") {
            Some(Self::Ucreatefun)
        } else {
            None
        }
    }
}

/// Decoded DCTTech 8-byte HID feature report state.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HidRelayState {
    pub serial: String,
    /// Bit 0 = relay 1 .. bit 7 = relay 8 (`1` = energized/ON).
    pub mask: u8,
}

pub fn parse_dcttech_feature_state(report: &[u8]) -> Option<HidRelayState> {
    // Handles either raw 8-byte payload or 9-byte buffer with leading report ID.
    let body = if report.len() >= 9 {
        &report[1..9]
    } else if report.len() == 8 {
        report
    } else {
        return None;
    };
    let serial_bytes = &body[0..5];
    let serial = String::from_utf8_lossy(serial_bytes)
        .trim_end_matches('\0')
        .to_string();
    Some(HidRelayState {
        serial,
        mask: body[7],
    })
}

/// Build a 9-byte relay control report (`buf[0] = 0x00` Report ID + 8-byte payload).
/// `channel` is 1-indexed (`1..=8`).
pub fn build_hid_relay_cmd(flavor: HidRelayFlavor, channel: u8, on: bool) -> Result<[u8; 9]> {
    if !(1..=8).contains(&channel) {
        bail!("USB HID relay channel must be 1..=8, got {channel}");
    }
    let mut pkt = [0u8; 9];
    match flavor {
        HidRelayFlavor::DctTech => {
            pkt[1] = if on { 0xFF } else { 0xFD };
            pkt[2] = channel;
        }
        HidRelayFlavor::Ucreatefun => {
            pkt[1] = if on { 0xF0 + channel } else { channel };
        }
    }
    Ok(pkt)
}

pub struct UsbHidRelayBackend {
    transport: Arc<dyn Transport>,
    flavor: HidRelayFlavor,
    channels: u8,
}

impl UsbHidRelayBackend {
    pub fn new(transport: Arc<dyn Transport>, flavor: HidRelayFlavor, channels: u8) -> Self {
        Self {
            transport,
            flavor,
            channels: channels.clamp(1, 8),
        }
    }

    fn write_relay_feature(&self, pkt: &[u8; 9]) -> Result<()> {
        if crate::transport::hid_schema::prefix_zero_for_unnumbered_platform() {
            self.transport.set_feature(pkt)
        } else {
            self.transport.set_feature(&pkt[1..])
        }
    }

    pub fn set_channel(&self, channel: u8, on: bool) -> Result<()> {
        crate::safety::gate_write(
            crate::safety::WriteClass::HardwareConfig,
            Some(VID_VUSB_HID_RELAY),
        )?;
        crate::safety::gate_experimental_hardware_write("USB HID relay")?;
        if channel == 0 || channel > self.channels {
            bail!("relay channel {channel} out of bounds (1..={})", self.channels);
        }
        let pkt = build_hid_relay_cmd(self.flavor, channel, on)?;
        let wire = self.transport.wire_lock();
        let _wire = wire.as_ref().map(|w| w.acquire());
        self.write_relay_feature(&pkt)
    }

    /// Safely switch all channels by looping per channel (avoids firmware-dependent `0xFE`/`0xFC`).
    pub fn set_all(&self, on: bool) -> Result<()> {
        crate::safety::gate_write(
            crate::safety::WriteClass::HardwareConfig,
            Some(VID_VUSB_HID_RELAY),
        )?;
        crate::safety::gate_experimental_hardware_write("USB HID relay")?;
        let wire = self.transport.wire_lock();
        let _wire = wire.as_ref().map(|w| w.acquire());
        for ch in 1..=self.channels {
            let pkt = build_hid_relay_cmd(self.flavor, ch, on)?;
            self.write_relay_feature(&pkt)?;
        }
        Ok(())
    }

    pub fn read_state(&self) -> Result<HidRelayState> {
        if self.flavor != HidRelayFlavor::DctTech {
            bail!("HIDRelay (ucreatefun) boards do not support HID feature state readback");
        }
        let wire = self.transport.wire_lock();
        let _wire = wire.as_ref().map(|w| w.acquire());
        let mut buf = [0u8; 9];
        buf[0] = 0x00;
        let n = self.transport.get_feature(&mut buf)?.min(buf.len());
        parse_dcttech_feature_state(&buf[..n])
            .ok_or_else(|| anyhow::anyhow!("short DCTTech feature report ({n} bytes)"))
    }
}

impl CapabilityBackend for UsbHidRelayBackend {
    fn describe(&self) -> HardwareDescriptor {
        HardwareDescriptor {
            dialect: "usb-hid-relay",
            name: Some(match self.flavor {
                HidRelayFlavor::DctTech => format!("DCTTech USBRelay-{}", self.channels),
                HidRelayFlavor::Ucreatefun => format!("HIDRelay-{}", self.channels),
            }),
            capabilities: vec!["hid-relay", "bench-automation"],
            zones: Vec::new(),
        }
    }

    fn dialect(&self) -> &'static str {
        "usb-hid-relay"
    }
}

// ============================================================================
// 2. FNIRSI USB-C PD Inline Power Meters (FNB48 / C1 / FNB58 / FNB48S)
// ============================================================================

pub const VID_FNIRSI_STM: u16 = 0x0483;
pub const PID_FNIRSI_FNB48: u16 = 0x003A;
pub const PID_FNIRSI_C1: u16 = 0x003B;
pub const VID_FNIRSI_AT32: u16 = 0x2E3C;
pub const PID_FNIRSI_FNB48S: u16 = 0x0049;
pub const PID_FNIRSI_FNB58: u16 = 0x5558;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FnirsiModel {
    Fnb48,
    C1,
    Fnb48s,
    Fnb58,
}

impl FnirsiModel {
    pub fn detect(vid: u16, pid: u16) -> Option<Self> {
        match (vid, pid) {
            (VID_FNIRSI_STM, PID_FNIRSI_FNB48) => Some(Self::Fnb48),
            (VID_FNIRSI_STM, PID_FNIRSI_C1) => Some(Self::C1),
            (VID_FNIRSI_AT32, PID_FNIRSI_FNB48S) => Some(Self::Fnb48s),
            (VID_FNIRSI_AT32, PID_FNIRSI_FNB58) => Some(Self::Fnb58),
            _ => None,
        }
    }

    /// True for FNB58 / FNB48S which use `[0x81, 0x82, 0x82]` init and 1 s keepalive.
    pub const fn uses_dual_82_init(self) -> bool {
        matches!(self, Self::Fnb58 | Self::Fnb48s)
    }

    pub const fn name(self) -> &'static str {
        match self {
            Self::Fnb48 => "FNIRSI FNB48",
            Self::C1 => "FNIRSI C1",
            Self::Fnb48s => "FNIRSI FNB48S",
            Self::Fnb58 => "FNIRSI FNB58",
        }
    }
}

pub fn is_known_fnirsi_meter(vid: u16, pid: u16) -> bool {
    FnirsiModel::detect(vid, pid).is_some()
}

/// FNIRSI CRC-8 (`poly = 0x39`, `init = 0x42`, MSB-first, no reflection, `xorout = 0x00`).
pub fn fnirsi_crc8(bytes: &[u8]) -> u8 {
    let mut crc = 0x42u8;
    for &b in bytes {
        crc ^= b;
        for _ in 0..8 {
            if (crc & 0x80) != 0 {
                crc = (crc << 1) ^ 0x39;
            } else {
                crc <<= 1;
            }
        }
    }
    crc
}

/// Build a 64-byte FNIRSI HID command packet (`0xAA`, `cmd`, 61 zeroes, CRC-8 over `pkt[1..63]`).
pub fn build_fnirsi_cmd(cmd: u8) -> [u8; 64] {
    let mut pkt = [0u8; 64];
    pkt[0] = 0xAA;
    pkt[1] = cmd;
    pkt[63] = fnirsi_crc8(&pkt[1..63]);
    pkt
}

/// Single 10 ms telemetry sample decoded from a FNIRSI `0xAA 0x04` data packet.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct FnirsiSample {
    pub voltage_v: f64,
    pub current_a: f64,
    pub power_w: f64,
    pub dp_v: f64,
    pub dn_v: f64,
    pub temp_c: f64,
}

/// Parse a 64-byte FNIRSI `0xAA 0x04` data packet (verifying CRC-8) into 4 telemetry samples.
pub fn parse_fnirsi_data_packet(pkt: &[u8]) -> Option<[FnirsiSample; 4]> {
    if pkt.len() < 64 || pkt[0] != 0xAA || pkt[1] != 0x04 {
        return None;
    }
    if fnirsi_crc8(&pkt[1..63]) != pkt[63] {
        return None;
    }
    let mut out = [FnirsiSample {
        voltage_v: 0.0,
        current_a: 0.0,
        power_w: 0.0,
        dp_v: 0.0,
        dn_v: 0.0,
        temp_c: 0.0,
    }; 4];
    for (i, slot) in out.iter_mut().enumerate() {
        let base = 2 + i * 15;
        let v_raw = u32::from_le_bytes([pkt[base], pkt[base + 1], pkt[base + 2], pkt[base + 3]]);
        let i_raw = u32::from_le_bytes([pkt[base + 4], pkt[base + 5], pkt[base + 6], pkt[base + 7]]);
        let dp_raw = u16::from_le_bytes([pkt[base + 8], pkt[base + 9]]);
        let dn_raw = u16::from_le_bytes([pkt[base + 10], pkt[base + 11]]);
        let t_raw = u16::from_le_bytes([pkt[base + 13], pkt[base + 14]]);
        let voltage_v = f64::from(v_raw) / 100_000.0;
        let current_a = f64::from(i_raw) / 100_000.0;
        *slot = FnirsiSample {
            voltage_v,
            current_a,
            power_w: voltage_v * current_a,
            dp_v: f64::from(dp_raw) / 1_000.0,
            dn_v: f64::from(dn_raw) / 1_000.0,
            temp_c: f64::from(t_raw) / 10.0,
        };
    }
    Some(out)
}

pub struct FnirsiPowerMeterBackend {
    transport: Arc<dyn Transport>,
    model: FnirsiModel,
}

impl FnirsiPowerMeterBackend {
    pub fn new(transport: Arc<dyn Transport>, model: FnirsiModel) -> Self {
        Self { transport, model }
    }

    pub fn init_stream(&self) -> Result<()> {
        let vid = match self.model {
            FnirsiModel::Fnb48 | FnirsiModel::C1 => VID_FNIRSI_STM,
            FnirsiModel::Fnb48s | FnirsiModel::Fnb58 => VID_FNIRSI_AT32,
        };
        crate::safety::gate_write(crate::safety::WriteClass::HardwareConfig, Some(vid))?;
        let wire = self.transport.wire_lock();
        let _wire = wire.as_ref().map(|w| w.acquire());
        let third = if self.model.uses_dual_82_init() { 0x82 } else { 0x83 };
        for cmd in [0x81u8, 0x82, third] {
            let raw = build_fnirsi_cmd(cmd);
            if crate::transport::hid_schema::prefix_zero_for_unnumbered_platform() {
                let mut pkt = [0u8; 65];
                pkt[1..65].copy_from_slice(&raw);
                self.transport.write_output(&pkt)?;
            } else {
                self.transport.write_output(&raw)?;
            }
        }
        Ok(())
    }

    pub fn send_keepalive(&self) -> Result<()> {
        let vid = match self.model {
            FnirsiModel::Fnb48 | FnirsiModel::C1 => VID_FNIRSI_STM,
            FnirsiModel::Fnb48s | FnirsiModel::Fnb58 => VID_FNIRSI_AT32,
        };
        crate::safety::gate_write(crate::safety::WriteClass::HardwareConfig, Some(vid))?;
        let wire = self.transport.wire_lock();
        let _wire = wire.as_ref().map(|w| w.acquire());
        let raw = build_fnirsi_cmd(0x83);
        if crate::transport::hid_schema::prefix_zero_for_unnumbered_platform() {
            let mut pkt = [0u8; 65];
            pkt[1..65].copy_from_slice(&raw);
            self.transport.write_output(&pkt)
        } else {
            self.transport.write_output(&raw)
        }
    }

    pub fn poll_samples(&self, timeout_ms: u32) -> Result<Option<[FnirsiSample; 4]>> {
        let wire = self.transport.wire_lock();
        let _wire = wire.as_ref().map(|w| w.acquire());
        let mut buf = [0u8; 65];
        let n = self.transport.read_input(&mut buf, timeout_ms)?.min(buf.len());
        let slice = crate::transport::hid_schema::strip_unnumbered_report_id(&buf[..n], 65);
        Ok(parse_fnirsi_data_packet(slice))
    }
}

impl CapabilityBackend for FnirsiPowerMeterBackend {
    fn describe(&self) -> HardwareDescriptor {
        HardwareDescriptor {
            dialect: "fnirsi-power-meter",
            name: Some(self.model.name().to_string()),
            capabilities: vec!["hid-sensor", "usb-pd-telemetry", "bench-automation"],
            zones: Vec::new(),
        }
    }

    fn dialect(&self) -> &'static str {
        "fnirsi-power-meter"
    }
}

// ============================================================================
// 3. Bluetooth SIG Open Fitness GATT Decoders (Zero-Cloud)
// ============================================================================

pub const GATT_SVC_HEART_RATE: u16 = 0x180D;
pub const GATT_CHAR_HEART_RATE_MEASUREMENT: u16 = 0x2A37;
pub const GATT_SVC_CYCLING_POWER: u16 = 0x1818;
pub const GATT_CHAR_CYCLING_POWER_MEASUREMENT: u16 = 0x2A63;
pub const GATT_SVC_FTMS: u16 = 0x1826;
pub const GATT_CHAR_FTMS_TREADMILL_DATA: u16 = 0x2ACD;
pub const GATT_CHAR_FTMS_ROWER_DATA: u16 = 0x2AD1;
pub const GATT_CHAR_FTMS_INDOOR_BIKE_DATA: u16 = 0x2AD2;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HeartRateSample {
    pub bpm: u16,
    pub contact_detected: Option<bool>,
    pub energy_expended_kj: Option<u16>,
    /// RR intervals in 1/1024-second ticks.
    pub rr_intervals_1024: Vec<u16>,
}

/// Decode Bluetooth SIG Heart Rate Measurement (`0x2A37`).
pub fn parse_gatt_heart_rate(data: &[u8]) -> Option<HeartRateSample> {
    let &flags = data.first()?;
    let mut off = 1usize;
    let bpm = if (flags & 0x01) != 0 {
        let lo = *data.get(off)?;
        let hi = *data.get(off + 1)?;
        off += 2;
        u16::from_le_bytes([lo, hi])
    } else {
        let v = *data.get(off)?;
        off += 1;
        u16::from(v)
    };
    let contact_detected = match (flags >> 1) & 0x03 {
        2 => Some(false),
        3 => Some(true),
        _ => None,
    };
    let energy_expended_kj = if (flags & 0x08) != 0 {
        let lo = *data.get(off)?;
        let hi = *data.get(off + 1)?;
        off += 2;
        Some(u16::from_le_bytes([lo, hi]))
    } else {
        None
    };
    let mut rr_intervals_1024 = Vec::new();
    if (flags & 0x10) != 0 {
        while off + 1 < data.len() {
            rr_intervals_1024.push(u16::from_le_bytes([data[off], data[off + 1]]));
            off += 2;
        }
    }
    Some(HeartRateSample {
        bpm,
        contact_detected,
        energy_expended_kj,
        rr_intervals_1024,
    })
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CyclingPowerSample {
    pub watts: i16,
    pub pedal_balance_half_pct: Option<u8>,
    pub accumulated_torque_nm_32: Option<u16>,
}

/// Decode Bluetooth SIG Cycling Power Measurement (`0x2A63`).
pub fn parse_gatt_cycling_power(data: &[u8]) -> Option<CyclingPowerSample> {
    if data.len() < 4 {
        return None;
    }
    let flags = u16::from_le_bytes([data[0], data[1]]);
    let watts = i16::from_le_bytes([data[2], data[3]]);
    let mut off = 4usize;
    let pedal_balance_half_pct = if (flags & 0x0001) != 0 {
        let v = *data.get(off)?;
        off += 1;
        Some(v)
    } else {
        None
    };
    let accumulated_torque_nm_32 = if (flags & 0x0004) != 0 {
        let lo = *data.get(off)?;
        let hi = *data.get(off + 1)?;
        Some(u16::from_le_bytes([lo, hi]))
    } else {
        None
    };
    Some(CyclingPowerSample {
        watts,
        pedal_balance_half_pct,
        accumulated_torque_nm_32,
    })
}

#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub struct FtmsIndoorBikeSample {
    pub speed_kmh: Option<f32>,
    pub avg_speed_kmh: Option<f32>,
    pub cadence_rpm: Option<f32>,
    pub total_distance_m: Option<u32>,
    pub resistance: Option<i16>,
    pub power_w: Option<i16>,
    pub heart_rate_bpm: Option<u8>,
    pub elapsed_secs: Option<u16>,
}

/// Decode Bluetooth SIG FTMS Indoor Bike Data (`0x2AD2`).
/// Note: Bit 0 (`More Data`) is inverted (`0` => Instantaneous Speed present).
pub fn parse_ftms_indoor_bike(data: &[u8]) -> Option<FtmsIndoorBikeSample> {
    if data.len() < 2 {
        return None;
    }
    let flags = u16::from_le_bytes([data[0], data[1]]);
    let mut off = 2usize;
    let mut s = FtmsIndoorBikeSample::default();

    let read_u16 = |o: &mut usize| -> Option<u16> {
        let v = u16::from_le_bytes([*data.get(*o)?, *data.get(*o + 1)?]);
        *o += 2;
        Some(v)
    };
    let read_i16 = |o: &mut usize| -> Option<i16> {
        let v = i16::from_le_bytes([*data.get(*o)?, *data.get(*o + 1)?]);
        *o += 2;
        Some(v)
    };

    if (flags & (1 << 0)) == 0 {
        s.speed_kmh = Some(f32::from(read_u16(&mut off)?) * 0.01);
    }
    if (flags & (1 << 1)) != 0 {
        s.avg_speed_kmh = Some(f32::from(read_u16(&mut off)?) * 0.01);
    }
    if (flags & (1 << 2)) != 0 {
        s.cadence_rpm = Some(f32::from(read_u16(&mut off)?) * 0.5);
    }
    if (flags & (1 << 3)) != 0 {
        let _avg_cadence = read_u16(&mut off)?;
    }
    if (flags & (1 << 4)) != 0 {
        let b0 = *data.get(off)?;
        let b1 = *data.get(off + 1)?;
        let b2 = *data.get(off + 2)?;
        off += 3;
        s.total_distance_m = Some(u32::from(b0) | (u32::from(b1) << 8) | (u32::from(b2) << 16));
    }
    if (flags & (1 << 5)) != 0 {
        s.resistance = Some(read_i16(&mut off)?);
    }
    if (flags & (1 << 6)) != 0 {
        s.power_w = Some(read_i16(&mut off)?);
    }
    if (flags & (1 << 7)) != 0 {
        let _avg_power = read_i16(&mut off)?;
    }
    if (flags & (1 << 8)) != 0 {
        // Expended Energy: total u16 + per-hour u16 + per-min u8 (5 bytes)
        let _ = data.get(off..off + 5)?;
        off += 5;
    }
    if (flags & (1 << 9)) != 0 {
        s.heart_rate_bpm = Some(*data.get(off)?);
        off += 1;
    }
    if (flags & (1 << 10)) != 0 {
        let _met = *data.get(off)?;
        off += 1;
    }
    if (flags & (1 << 11)) != 0 {
        s.elapsed_secs = Some(read_u16(&mut off)?);
    }
    Some(s)
}

#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub struct FtmsRowerSample {
    pub stroke_rate_spm: Option<f32>,
    pub stroke_count: Option<u16>,
    pub total_distance_m: Option<u32>,
    pub pace_secs_per_500m: Option<u16>,
    pub power_w: Option<i16>,
    pub heart_rate_bpm: Option<u8>,
}

/// Decode Bluetooth SIG FTMS Rower Data (`0x2AD1`, e.g. Concept2 PM5).
pub fn parse_ftms_rower(data: &[u8]) -> Option<FtmsRowerSample> {
    if data.len() < 2 {
        return None;
    }
    let flags = u16::from_le_bytes([data[0], data[1]]);
    let mut off = 2usize;
    let mut s = FtmsRowerSample::default();

    let read_u16 = |o: &mut usize| -> Option<u16> {
        let v = u16::from_le_bytes([*data.get(*o)?, *data.get(*o + 1)?]);
        *o += 2;
        Some(v)
    };

    if (flags & (1 << 0)) == 0 {
        s.stroke_rate_spm = Some(f32::from(*data.get(off)?) * 0.5);
        off += 1;
        s.stroke_count = Some(read_u16(&mut off)?);
    }
    if (flags & (1 << 1)) != 0 {
        let _avg_stroke_rate = *data.get(off)?;
        off += 1;
    }
    if (flags & (1 << 2)) != 0 {
        let b0 = *data.get(off)?;
        let b1 = *data.get(off + 1)?;
        let b2 = *data.get(off + 2)?;
        off += 3;
        s.total_distance_m = Some(u32::from(b0) | (u32::from(b1) << 8) | (u32::from(b2) << 16));
    }
    if (flags & (1 << 3)) != 0 {
        s.pace_secs_per_500m = Some(read_u16(&mut off)?);
    }
    if (flags & (1 << 4)) != 0 {
        let _avg_pace = read_u16(&mut off)?;
    }
    if (flags & (1 << 5)) != 0 {
        s.power_w = Some(read_u16(&mut off)? as i16);
    }
    if (flags & (1 << 6)) != 0 {
        let _avg_power = read_u16(&mut off)?;
    }
    if (flags & (1 << 7)) != 0 {
        let _resistance = read_u16(&mut off)?;
    }
    if (flags & (1 << 8)) != 0 {
        let _ = data.get(off..off + 5)?;
        off += 5;
    }
    if (flags & (1 << 9)) != 0 {
        s.heart_rate_bpm = Some(*data.get(off)?);
    }
    Some(s)
}

// ============================================================================
// 4. Legacy Wacom Raw HID Digitizers (0x056A)
// ============================================================================

pub const VID_WACOM: u16 = 0x056A;
/// Feature report to switch legacy Wacom Bamboo/Intuos tablets into raw Wacom pen mode.
pub const WACOM_MODE_SWITCH_FEATURE: [u8; 2] = [0x02, 0x02];

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct WacomPenSample {
    pub in_range: bool,
    pub tip: bool,
    pub barrel1: bool,
    pub barrel2: bool,
    pub eraser: bool,
    pub x: u32,
    pub y: u32,
    pub pressure: u16,
    pub tilt_x: Option<i8>,
    pub tilt_y: Option<i8>,
    pub distance: Option<u8>,
}

/// Parse legacy Wacom Bamboo P&T little-endian Report ID `0x02` (`wacom_bpt_pen`).
pub fn parse_wacom_bpt_pen(report: &[u8]) -> Option<WacomPenSample> {
    if report.len() < 8 || report[0] != 0x02 {
        return None;
    }
    let flags = report[1];
    Some(WacomPenSample {
        in_range: (flags & 0x80) != 0,
        tip: (flags & 0x01) != 0,
        barrel1: (flags & 0x02) != 0,
        barrel2: (flags & 0x04) != 0,
        eraser: (flags & 0x08) != 0,
        x: u32::from(u16::from_le_bytes([report[2], report[3]])),
        y: u32::from(u16::from_le_bytes([report[4], report[5]])),
        pressure: u16::from_le_bytes([report[6], report[7]]),
        tilt_x: None,
        tilt_y: None,
        distance: None,
    })
}

/// Parse legacy Wacom Intuos/Cintiq big-endian Report ID `0x02` or `0x10` (`wacom_intuos_general`).
pub fn parse_wacom_intuos_pen(report: &[u8]) -> Option<WacomPenSample> {
    if report.len() < 10 || !matches!(report[0], 0x02 | 0x10) {
        return None;
    }
    let x = (u32::from(u16::from_be_bytes([report[2], report[3]])) << 1)
        | u32::from((report[9] >> 1) & 1);
    let y = (u32::from(u16::from_be_bytes([report[4], report[5]])) << 1)
        | u32::from(report[9] & 1);
    let pressure = (u16::from(report[6]) << 3)
        | (u16::from(report[7] & 0xC0) >> 5)
        | u16::from(report[1] & 1);
    let tilt_x_raw = ((report[7] << 1) & 0x7E) | (report[8] >> 7);
    let tilt_y_raw = report[8] & 0x7F;
    Some(WacomPenSample {
        in_range: (report[1] & 0xC0) == 0xC0,
        tip: pressure > 10,
        barrel1: (report[1] & 0x02) != 0,
        barrel2: (report[1] & 0x04) != 0,
        eraser: false,
        x,
        y,
        pressure,
        tilt_x: Some((i16::from(tilt_x_raw) - 64) as i8),
        tilt_y: Some((i16::from(tilt_y_raw) - 64) as i8),
        distance: Some(report[9] >> 2),
    })
}

// ============================================================================
// 5. USB HID Braille Display (Usage Page 0x41, USB-IF HUT v1.21)
// ============================================================================

pub const USAGE_PAGE_BRAILLE: u16 = 0x0041;
pub const USAGE_BRAILLE_DISPLAY: u16 = 0x0001;
pub const USAGE_BRAILLE_ROW: u16 = 0x0002;
/// Authoritative USB-IF HUT v1.21 Table 23.1: `0x03` = 8-Dot Braille Cell.
pub const USAGE_BRAILLE_8DOT_CELL: u16 = 0x0003;
/// Authoritative USB-IF HUT v1.21 Table 23.1: `0x04` = 6-Dot Braille Cell.
pub const USAGE_BRAILLE_6DOT_CELL: u16 = 0x0004;
pub const USAGE_BRAILLE_ROUTER_SET_1: u16 = 0x00FA;
pub const USAGE_BRAILLE_ROUTER_KEY: u16 = 0x0100;

/// Convert an ISO/TR 11548-1 8-dot Braille byte (`bit 0 = dot 1 .. bit 7 = dot 8`)
/// to its Unicode Braille Pattern character (`U+2800..=U+28FF`).
pub fn braille_byte_to_unicode(dots: u8) -> char {
    // 0x2800..=0x28FF are all valid Unicode scalar values.
    char::from_u32(0x2800 + u32::from(dots)).unwrap_or('\u{2800}')
}

/// Convert a Unicode Braille Pattern character (`U+2800..=U+28FF`) back to its 8-dot byte.
pub fn unicode_to_braille_byte(ch: char) -> Option<u8> {
    let cp = u32::from(ch);
    if (0x2800..=0x28FF).contains(&cp) {
        Some((cp - 0x2800) as u8)
    } else {
        None
    }
}

/// Encode a Unicode Braille string into fixed-width 8-dot HID cells (blank-padded with `0x00`).
pub fn encode_braille_cells(text: &str, cell_count: usize) -> Vec<u8> {
    let mut cells = vec![0u8; cell_count];
    for (slot, ch) in cells.iter_mut().zip(text.chars()) {
        *slot = unicode_to_braille_byte(ch).unwrap_or(0x00);
    }
    cells
}

pub struct BrailleDisplayBackend {
    transport: Arc<dyn Transport>,
    cell_count: usize,
    report_id: u8,
    name: String,
    vid: Option<u16>,
}

impl BrailleDisplayBackend {
    pub fn new(
        transport: Arc<dyn Transport>,
        cell_count: usize,
        report_id: u8,
        name: impl Into<String>,
    ) -> Self {
        Self {
            transport,
            cell_count: cell_count.clamp(1, 128),
            report_id,
            name: name.into(),
            vid: None,
        }
    }

    #[must_use]
    pub fn with_vid(mut self, vid: u16) -> Self {
        self.vid = Some(vid);
        self
    }

    pub fn write_cells(&self, cells: &[u8]) -> Result<()> {
        crate::safety::gate_write(crate::safety::WriteClass::Assistive, self.vid)?;
        let include_id =
            self.report_id != 0 || crate::transport::hid_schema::prefix_zero_for_unnumbered_platform();
        let total = self.cell_count + usize::from(include_id);
        let copy_len = cells.len().min(self.cell_count);
        let mut pkt = [0u8; 129];
        let written = crate::transport::hid_schema::frame_hid_write_into(
            self.report_id,
            &cells[..copy_len],
            total,
            crate::transport::hid_schema::prefix_zero_for_unnumbered_platform(),
            &mut pkt,
        )
        .ok_or_else(|| anyhow::anyhow!("braille cell buffer exceeds 128-cell stack cap"))?;
        let wire = self.transport.wire_lock();
        let _wire = wire.as_ref().map(|w| w.acquire());
        self.transport.write_output(&pkt[..written])
    }
}

impl CapabilityBackend for BrailleDisplayBackend {
    fn describe(&self) -> HardwareDescriptor {
        HardwareDescriptor {
            dialect: "hid-braille",
            name: Some(self.name.clone()),
            capabilities: vec!["hid-braille-display", "assistive-output"],
            zones: Vec::new(),
        }
    }

    fn dialect(&self) -> &'static str {
        "hid-braille"
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fnirsi_crc8_matches_wire_verified_command_vectors() {
        assert_eq!(build_fnirsi_cmd(0x81)[63], 0x8E);
        assert_eq!(build_fnirsi_cmd(0x82)[63], 0x96);
        assert_eq!(build_fnirsi_cmd(0x83)[63], 0x9E);

        let mut pkt = [0u8; 64];
        pkt[0] = 0xAA;
        pkt[1] = 0x04;
        // Sample 0: 5.00000 V (500_000), 1.50000 A (150_000), D+ 2.700 V, D- 2.000 V, 31.5 C
        pkt[2..6].copy_from_slice(&500_000u32.to_le_bytes());
        pkt[6..10].copy_from_slice(&150_000u32.to_le_bytes());
        pkt[10..12].copy_from_slice(&2700u16.to_le_bytes());
        pkt[12..14].copy_from_slice(&2000u16.to_le_bytes());
        pkt[15..17].copy_from_slice(&315u16.to_le_bytes());
        pkt[63] = fnirsi_crc8(&pkt[1..63]);
        let samples = parse_fnirsi_data_packet(&pkt).unwrap();
        assert!((samples[0].voltage_v - 5.0).abs() < 1e-6);
        assert!((samples[0].current_a - 1.5).abs() < 1e-6);
        assert!((samples[0].power_w - 7.5).abs() < 1e-6);
        assert!((samples[0].temp_c - 31.5).abs() < 1e-6);
    }

    #[test]
    fn hid_relay_and_fitness_gatt_decoders_work() {
        let mut feat = [0u8; 9];
        feat[1..6].copy_from_slice(b"QAAMZ");
        feat[8] = 0b0000_0101; // relays 1 & 3 on
        let st = parse_dcttech_feature_state(&feat).unwrap();
        assert_eq!(st.serial, "QAAMZ");
        assert_eq!(st.mask, 0x05);
        assert_eq!(build_hid_relay_cmd(HidRelayFlavor::DctTech, 2, true).unwrap()[1..3], [0xFF, 0x02]);
        assert_eq!(build_hid_relay_cmd(HidRelayFlavor::Ucreatefun, 2, true).unwrap()[1], 0xF2);

        // Heart rate: 8-bit bpm=142, contact detected, RR=820
        let hr = parse_gatt_heart_rate(&[0x16, 142, 0x34, 0x03]).unwrap();
        assert_eq!(hr.bpm, 142);
        assert_eq!(hr.contact_detected, Some(true));
        assert_eq!(hr.rr_intervals_1024, vec![0x0334]);

        // FTMS Indoor Bike: MoreData=0 (speed present), Cadence bit2=1, Power bit6=1
        let mut bike = Vec::new();
        bike.extend_from_slice(&0x0044u16.to_le_bytes());
        bike.extend_from_slice(&3250u16.to_le_bytes()); // 32.50 km/h
        bike.extend_from_slice(&180u16.to_le_bytes());  // 90.0 rpm
        bike.extend_from_slice(&245i16.to_le_bytes());  // 245 W
        let decoded = parse_ftms_indoor_bike(&bike).unwrap();
        assert!((decoded.speed_kmh.unwrap() - 32.5).abs() < 0.01);
        assert!((decoded.cadence_rpm.unwrap() - 90.0).abs() < 0.01);
        assert_eq!(decoded.power_w, Some(245));
    }

    #[test]
    fn wacom_and_braille_codecs_work() {
        let mut bpt = [0u8; 8];
        bpt[0] = 0x02;
        bpt[1] = 0x83; // in-range + tip + barrel1
        bpt[2..4].copy_from_slice(&1200u16.to_le_bytes());
        bpt[4..6].copy_from_slice(&800u16.to_le_bytes());
        bpt[6..8].copy_from_slice(&512u16.to_le_bytes());
        let pen = parse_wacom_bpt_pen(&bpt).unwrap();
        assert!(pen.in_range && pen.tip && pen.barrel1 && !pen.eraser);
        assert_eq!((pen.x, pen.y, pen.pressure), (1200, 800, 512));

        assert_eq!(braille_byte_to_unicode(0x13), '\u{2813}'); // dots 1,2,5 ('h')
        assert_eq!(unicode_to_braille_byte('\u{2813}'), Some(0x13));
        assert_eq!(encode_braille_cells("\u{2813}\u{2811}", 4), vec![0x13, 0x11, 0x00, 0x00]);
    }
}
