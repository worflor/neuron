// SPDX-FileCopyrightText: 2026 Woflo Labs
// SPDX-License-Identifier: GPL-3.0-or-later
// Additional permission: Neuron-Woflo exception; see repository-root LICENSE.md.

//! Creative Desk Environment, Sub-Display, Hardware KVM & Local Smart-Plug Protocols.
//!
//! Zero-kernel-driver, local-first codecs & backends verified from primary open-source specs:
//! 1. **Holtek / ZyAura CO2Mini (`0x04D9:0xA052`)**: 9-byte `SET_FEATURE` key handshake, 4-stage
//!    decryption (`shuffle -> XOR -> ror3 -> sub nibble-swapped "Htemp99e"`), plaintext bypass for
//!    `bcdDevice > 0x0100`, CO2 ppm (`0x50`), Temperature °C (`0x42`), Relative Humidity % (`0x41`),
//!    plus live [`Co2MiniBackend`].
//! 2. **PCsensor TEMPer USB Thermometers (`0x0C45:0x7401/7402`, `0x413D:0x2107`, `0x1A86:0xE025`)**:
//!    8-byte HID query (`01 80 33 01...`), `0x4E20` absent sentinel, SHT20 & standard scaling.
//! 3. **Aranet4 BLE (`0xFCE0` / Company ID `0x0702`)**: 13-byte `f0cd3001` GATT characteristic &
//!    22-byte connectionless BLE advertisement decoder (CO2, temp, pressure, RH, battery, status).
//! 4. **Turing Smart Screen / UsbMonitor 3.5" USB-C IPS (`0x1A86:0x5722`)**: 6-byte bit-packed
//!    coordinate command header (`HELLO`, `SCREEN_ON/OFF`, `SET_BRIGHTNESS`, `SET_ORIENTATION`,
//!    `DISPLAY_BITMAP` RGB565 LE).
//! 5. **TESMart HDMI/DP Hardware KVM (TCP 5000 / RS-232)**: 6-byte `AA BB 03 01 <CH> EE` switch &
//!    `AA BB 03 10 00 EE` query (pairs with Neuron's `KvmSwitchPlan`).
//! 6. **TP-Link Kasa Local Smart Plugs (TCP 9999)** (`0xAB` XOR-autokey JSON) & **Tasmota / ESPHome**
//!    local HTTP command builders.

use anyhow::{ensure, Result};

use crate::facet::{CapabilityBackend, HardwareDescriptor};
use crate::transport::Transport;

// ============================================================================
// 1. Holtek / ZyAura CO2Mini (0x04D9:0xA052)
// ============================================================================

pub const VID_HOLTEK: u16 = 0x04D9;
pub const PID_CO2MINI: u16 = 0xA052;

/// Default 8-byte key sent in the 9-byte `SET_FEATURE` init report (`[0x00, key...]`).
pub const CO2MINI_DEFAULT_KEY: [u8; 8] = [0xC4, 0xC6, 0xC0, 0x92, 0x40, 0x23, 0xDC, 0x96];

/// Nibble-swapped ASCII `"Htemp99e"` constant used in phase 4 of CO2Mini decryption.
const CO2MINI_CSTATE: [u8; 8] = [0x48, 0x74, 0x65, 0x6D, 0x70, 0x39, 0x39, 0x65];

/// Build the mandatory 9-byte `SET_FEATURE` initialization report (`[0x00, key...]`).
#[must_use]
pub const fn build_co2mini_init_feature(key: [u8; 8]) -> [u8; 9] {
    [0x00, key[0], key[1], key[2], key[3], key[4], key[5], key[6], key[7]]
}

/// Decrypt an 8-byte CO2Mini HID input report (`bcdDevice <= 0x0100`).
/// Newer `bcdDevice > 0x0100` units transmit plaintext and skip this step.
#[must_use]
pub const fn decrypt_co2mini_packet(raw: [u8; 8], key: [u8; 8]) -> [u8; 8] {
    // Phase 1: shuffle [2, 4, 0, 7, 1, 6, 5, 3]
    let p1 = [raw[2], raw[4], raw[0], raw[7], raw[1], raw[6], raw[5], raw[3]];
    // Phase 2: XOR with key
    let mut p2 = [0u8; 8];
    let mut i = 0;
    while i < 8 {
        p2[i] = p1[i] ^ key[i];
        i += 1;
    }
    // Phase 3: rotate right 3 bits across the 8-byte ring
    let mut p3 = [0u8; 8];
    i = 0;
    while i < 8 {
        let prev = p2[(i + 7) & 7];
        p3[i] = (p2[i] >> 3) | (prev << 5);
        i += 1;
    }
    // Phase 4: subtract nibble-swapped "Htemp99e"
    let mut out = [0u8; 8];
    i = 0;
    while i < 8 {
        let ctmp = CO2MINI_CSTATE[i].rotate_left(4);
        out[i] = p3[i].wrapping_sub(ctmp);
        i += 1;
    }
    out
}

/// One decoded environmental reading from a CO2Mini frame.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum Co2MiniReading {
    /// Carbon dioxide concentration in parts per million (`opcode 0x50`).
    Co2Ppm(u16),
    /// Ambient temperature in °C (`opcode 0x42`, `val / 16.0 - 273.15`).
    TempCelsius(f32),
    /// Relative humidity in % (`opcode 0x41`, `val / 100.0`).
    HumidityPercent(f32),
}

/// Validate checksum (`out[4] == 0x0D` and `(op + msb + lsb) & 0xFF == chk`) and decode an
/// already-decrypted (or plaintext `bcdDevice > 0x0100`) 8-byte CO2Mini frame.
#[must_use]
pub fn decode_co2mini_frame(frame: [u8; 8]) -> Option<Co2MiniReading> {
    if frame[4] != 0x0D {
        return None;
    }
    let chk = frame[0].wrapping_add(frame[1]).wrapping_add(frame[2]);
    if chk != frame[3] {
        return None;
    }
    let val = u16::from_be_bytes([frame[1], frame[2]]);
    match frame[0] {
        0x50 => Some(Co2MiniReading::Co2Ppm(val)),
        0x42 => Some(Co2MiniReading::TempCelsius(f32::from(val) / 16.0 - 273.15)),
        0x41 => Some(Co2MiniReading::HumidityPercent(f32::from(val) / 100.0)),
        _ => None,
    }
}

/// Semantic air-quality alert band derived from CO2 ppm for desk lighting / pixel displays.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AirQualityBand {
    Good,     // < 800 ppm
    Moderate, // 800..=1199 ppm
    Poor,     // 1200..=1999 ppm (open a window / amber desk lamp)
    Critical, // >= 2000 ppm (red alert)
}

impl AirQualityBand {
    #[must_use]
    pub const fn from_co2_ppm(ppm: u16) -> Self {
        if ppm < 800 {
            Self::Good
        } else if ppm < 1200 {
            Self::Moderate
        } else if ppm < 2000 {
            Self::Poor
        } else {
            Self::Critical
        }
    }
}

/// Live [`CapabilityBackend`] for Holtek/ZyAura CO2Mini (`0x04D9:0xA052`).
pub struct Co2MiniBackend {
    pub name: Option<String>,
    pub key: [u8; 8],
    pub plaintext_mode: bool,
    transport: Box<dyn Transport>,
}

impl Co2MiniBackend {
    #[must_use]
    pub fn new(
        name: Option<String>,
        plaintext_mode: bool,
        transport: Box<dyn Transport>,
    ) -> Self {
        Self {
            name,
            key: CO2MINI_DEFAULT_KEY,
            plaintext_mode,
            transport,
        }
    }

    /// Send the mandatory 9-byte `SET_FEATURE` handshake to start sensor streaming.
    pub fn init_stream(&self) -> Result<()> {
        crate::safety::gate_write(crate::safety::WriteClass::HardwareConfig, Some(VID_HOLTEK))?;
        let feat = build_co2mini_init_feature(self.key);
        self.transport.set_feature(&feat)
    }

    /// Read and decode one 8-byte environmental packet (auto-detecting plaintext vs encrypted).
    pub fn read_reading(&self, timeout_ms: u32) -> Result<Option<Co2MiniReading>> {
        let mut buf = [0u8; 9];
        let n = self.transport.read_input(&mut buf, timeout_ms)?;
        let slice = if n == 9 && buf[0] == 0x00 {
            &buf[1..9]
        } else if n >= 8 {
            &buf[..8]
        } else {
            return Ok(None);
        };
        let raw = [
            slice[0], slice[1], slice[2], slice[3], slice[4], slice[5], slice[6], slice[7],
        ];
        if self.plaintext_mode {
            return Ok(decode_co2mini_frame(raw));
        }
        let decrypted = decrypt_co2mini_packet(raw, self.key);
        Ok(if raw[4] == 0x0D { decode_co2mini_frame(raw).or_else(|| decode_co2mini_frame(decrypted)) } else { decode_co2mini_frame(decrypted) })
    }
}

impl CapabilityBackend for Co2MiniBackend {
    fn describe(&self) -> HardwareDescriptor {
        HardwareDescriptor {
            dialect: "co2mini",
            name: self.name.clone(),
            capabilities: vec!["env-co2", "env-temperature", "env-humidity"],
            zones: Vec::new(),
        }
    }
}

// ============================================================================
// 2. PCsensor TEMPer USB Thermometers
// ============================================================================

pub const TEMPER_QUERY_FIRMWARE: [u8; 8] = [0x01, 0x86, 0xFF, 0x01, 0x00, 0x00, 0x00, 0x00];
pub const TEMPER_QUERY_TEMP: [u8; 8] = [0x01, 0x80, 0x33, 0x01, 0x00, 0x00, 0x00, 0x00];
pub const TEMPER_ABSENT_SENTINEL: i16 = 0x4E20;

/// Decode a standard TEMPer Gold / TEMPerX / TEMPer2 8-byte response (`[2..4]` / `divisor`).
#[must_use]
pub fn decode_temper_celsius(report: &[u8], divisor: f32) -> Option<f32> {
    if report.len() < 4 || !divisor.is_finite() || divisor <= 0.0 {
        return None;
    }
    let raw = i16::from_be_bytes([report[2], report[3]]);
    if raw == TEMPER_ABSENT_SENTINEL {
        return None;
    }
    Some(f32::from(raw) / divisor)
}

// ============================================================================
// 3. Aranet4 BLE (GATT f0cd3001 & Company ID 0x0702 Advertisement)
// ============================================================================

pub const ARANET4_SERVICE_UUID_V2: u16 = 0xFCE0;
pub const ARANET4_COMPANY_ID: u16 = 0x0702;

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Aranet4Reading {
    pub co2_ppm: Option<u16>,
    pub temp_c: Option<f32>,
    pub pressure_hpa: Option<f32>,
    pub humidity_pct: u8,
    pub battery_pct: u8,
    pub status_color: u8,
    pub interval_secs: u16,
    pub age_secs: u16,
}

/// Decode a 13-byte Aranet4 `f0cd3001` GATT characteristic payload.
#[must_use]
pub fn decode_aranet4_gatt_13b(data: &[u8]) -> Option<Aranet4Reading> {
    if data.len() < 13 {
        return None;
    }
    let co2_raw = u16::from_le_bytes([data[0], data[1]]);
    let temp_raw = u16::from_le_bytes([data[2], data[3]]);
    let pres_raw = u16::from_le_bytes([data[4], data[5]]);
    Some(Aranet4Reading {
        co2_ppm: (co2_raw & 0x8000 == 0).then_some(co2_raw),
        temp_c: (temp_raw & 0x4000 == 0).then_some(f32::from(temp_raw) / 20.0),
        pressure_hpa: (pres_raw & 0x8000 == 0).then_some(f32::from(pres_raw) / 10.0),
        humidity_pct: data[6],
        battery_pct: data[7],
        status_color: data[8],
        interval_secs: u16::from_le_bytes([data[9], data[10]]),
        age_secs: u16::from_le_bytes([data[11], data[12]]),
    })
}

/// Decode a 22-byte connectionless Aranet4 BLE manufacturer advertisement (`Company ID 0x0702`).
#[must_use]
pub fn decode_aranet4_advertisement_22b(adv: &[u8]) -> Option<Aranet4Reading> {
    if adv.len() < 22 || (adv[0] & 0x20) == 0 {
        return None; // Smart Home integration bit (bit 5) must be set
    }
    decode_aranet4_gatt_13b(&adv[8..21])
}

// ============================================================================
// 4. Turing Smart Screen / UsbMonitor 3.5" USB-C IPS (0x1A86:0x5722)
// ============================================================================

pub const VID_TURING_SCREEN: u16 = 0x1A86;
pub const PID_TURING_SCREEN: u16 = 0x5722;

pub const TURING_CMD_HELLO: u8 = 0x45;
pub const TURING_CMD_RESET: u8 = 0x65;
pub const TURING_CMD_CLEAR: u8 = 0x66;
pub const TURING_CMD_SCREEN_OFF: u8 = 0x6C;
pub const TURING_CMD_SCREEN_ON: u8 = 0x6D;
pub const TURING_CMD_SET_BRIGHTNESS: u8 = 0x6E;
pub const TURING_CMD_SET_ORIENTATION: u8 = 0x79;
pub const TURING_CMD_DISPLAY_BITMAP: u8 = 0xC5;

/// Pack a 6-byte Turing Smart Screen Rev A command header with 10-bit `(x, y, ex, ey)` + `cmd`.
#[must_use]
pub const fn encode_turing_header(x: u16, y: u16, ex: u16, ey: u16, cmd: u8) -> [u8; 6] {
    [
        (x >> 2) as u8,
        (((x & 3) << 6) | (y >> 4)) as u8,
        (((y & 15) << 4) | (ex >> 6)) as u8,
        (((ex & 63) << 2) | (ey >> 8)) as u8,
        (ey & 0xFF) as u8,
        cmd,
    ]
}

/// Build a 6-byte Turing brightness command (hardware scale is inverted: `0` = brightest, `255` = off).
#[must_use]
pub const fn encode_turing_brightness(percent: u8) -> [u8; 6] {
    let p = if percent > 100 { 100 } else { percent };
    let level_abs = 255u16 - ((p as u16 * 255) / 100);
    encode_turing_header(level_abs, 0, 0, 0, TURING_CMD_SET_BRIGHTNESS)
}

/// Build a 16-byte Turing `SET_ORIENTATION` command (`orientation`: `0`=Portrait, `1`=ReversePortrait,
/// `2`=Landscape, `3`=ReverseLandscape).
#[must_use]
pub const fn encode_turing_orientation(orientation: u8, width: u16, height: u16) -> [u8; 16] {
    let hdr = encode_turing_header(0, 0, 0, 0, TURING_CMD_SET_ORIENTATION);
    let [wh, wl] = width.to_be_bytes();
    let [hh, hl] = height.to_be_bytes();
    [
        hdr[0],
        hdr[1],
        hdr[2],
        hdr[3],
        hdr[4],
        hdr[5],
        orientation.saturating_add(100),
        wh,
        wl,
        hh,
        hl,
        0,
        0,
        0,
        0,
        0,
    ]
}

/// Convert an 8-bit `(r, g, b)` triplet into little-endian RGB565 bytes for Turing `DISPLAY_BITMAP`.
#[must_use]
pub const fn rgb888_to_rgb565_le(r: u8, g: u8, b: u8) -> [u8; 2] {
    let v = (((r as u16) & 0xF8) << 8) | (((g as u16) & 0xFC) << 3) | ((b as u16) >> 3);
    v.to_le_bytes()
}

// ============================================================================
// 5. TESMart HDMI/DP Hardware KVM (TCP 5000 / RS-232)
// ============================================================================

pub const TESMART_DEFAULT_PORT: u16 = 5000;

/// Build a 6-byte TESMart KVM input-select command (`channel`: 1-based `1..=16`).
#[must_use]
pub fn encode_tesmart_select_port(channel_1based: u8) -> Option<[u8; 6]> {
    if !(1..=16).contains(&channel_1based) {
        return None;
    }
    Some([0xAA, 0xBB, 0x03, 0x01, channel_1based, 0xEE])
}

/// Build the 6-byte TESMart KVM active-port query frame.
#[must_use]
pub const fn encode_tesmart_query_port() -> [u8; 6] {
    [0xAA, 0xBB, 0x03, 0x10, 0x00, 0xEE]
}

// ============================================================================
// 6. TP-Link Kasa Local Smart Plugs (TCP 9999 XOR-autokey) & Tasmota HTTP
// ============================================================================

pub const KASA_DEFAULT_PORT: u16 = 9999;

/// Encrypt a UTF-8 JSON payload for legacy TP-Link Kasa TCP/9999 (`>I` length + `0xAB` autokey XOR).
#[must_use]
pub fn encode_kasa_tcp_frame(json: &str) -> Vec<u8> {
    let bytes = json.as_bytes();
    let mut out = Vec::with_capacity(4 + bytes.len());
    out.extend_from_slice(&(bytes.len() as u32).to_be_bytes());
    let mut key: u8 = 0xAB;
    for &b in bytes {
        let enc = key ^ b;
        key = enc;
        out.push(enc);
    }
    out
}

/// Decrypt a legacy TP-Link Kasa TCP/9999 response frame (4-byte BE length + `0xAB` autokey XOR).
pub fn decode_kasa_tcp_frame(frame: &[u8]) -> Result<String> {
    ensure!(frame.len() >= 4, "truncated Kasa TCP frame");
    let len = u32::from_be_bytes([frame[0], frame[1], frame[2], frame[3]]) as usize;
    ensure!(len <= 65536 && frame.len() >= 4 + len, "invalid Kasa frame length {len}");
    let mut out = Vec::with_capacity(len);
    let mut key: u8 = 0xAB;
    for &b in &frame[4..4 + len] {
        out.push(key ^ b);
        key = b;
    }
    Ok(String::from_utf8(out)?)
}

/// Build a Tasmota local HTTP `/cm` path for toggling power (`relay`: `0` = all, `1..=8`).
#[must_use]
pub fn tasmota_power_path(relay: u8, on: bool) -> String {
    let state = if on { "On" } else { "Off" };
    let r = relay.min(8);
    if r == 0 {
        format!("/cm?cmnd=Power0%20{state}")
    } else {
        format!("/cm?cmnd=Power{r}%20{state}")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn co2mini_plaintext_decode_and_air_quality_bands() {
        // CO2 = 1250 ppm (0x04E2), chk = (0x50 + 0x04 + 0xE2) & 0xFF = 0x36
        let frame = [0x50, 0x04, 0xE2, 0x36, 0x0D, 0, 0, 0];
        assert_eq!(decode_co2mini_frame(frame), Some(Co2MiniReading::Co2Ppm(1250)));
        assert_eq!(AirQualityBand::from_co2_ppm(1250), AirQualityBand::Poor);
        // Bad checksum rejected
        assert_eq!(decode_co2mini_frame([0x50, 0x04, 0xE2, 0x37, 0x0D, 0, 0, 0]), None);
    }

    #[test]
    fn aranet4_gatt_turing_tesmart_and_kasa_roundtrip() {
        let mut gatt = [0u8; 13];
        gatt[0..2].copy_from_slice(&850u16.to_le_bytes()); // 850 ppm
        gatt[2..4].copy_from_slice(&440u16.to_le_bytes()); // 22.0 °C
        gatt[4..6].copy_from_slice(&10132u16.to_le_bytes()); // 1013.2 hPa
        gatt[6] = 48;
        gatt[7] = 92;
        gatt[8] = 1;
        let r = decode_aranet4_gatt_13b(&gatt).expect("aranet4");
        assert_eq!(r.co2_ppm, Some(850));
        assert_eq!(r.temp_c, Some(22.0));
        assert_eq!(r.battery_pct, 92);

        let b100 = encode_turing_brightness(100);
        assert_eq!(b100, [0, 0, 0, 0, 0, TURING_CMD_SET_BRIGHTNESS]);
        assert_eq!(encode_tesmart_select_port(2), Some([0xAA, 0xBB, 0x03, 0x01, 0x02, 0xEE]));
        assert_eq!(encode_tesmart_select_port(0), None);

        let json = r#"{"system":{"set_relay_state":{"state":1}}}"#;
        let enc = encode_kasa_tcp_frame(json);
        assert_eq!(decode_kasa_tcp_frame(&enc).expect("kasa"), json);
    }
}
