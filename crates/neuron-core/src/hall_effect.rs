// SPDX-FileCopyrightText: 2026 Woflo Labs
// SPDX-License-Identifier: GPL-3.0-or-later
// Additional permission: Neuron-Woflo exception; see repository-root LICENSE.md.

//! Hall-Effect / Analog keyboard protocols for Wooting (`VID 0x31E3`) and Keychron HE
//! (`VID 0x3434` / Lemokey `0x362D`).
//!
//! Verified against `calamity-inc/Soup` (`AnalogueKeyboard.cpp`), `OpenMouse-Project/keyboard-protocol`,
//! `OpenKeyboard-Pr0ject`, and Keychron QMK `analog_matrix_rx` (`0xA9`):
//! - **Wooting Analog Read V1 (`Usage Page 0xFF54`)**: repeating 3-byte `[scancode_hi, scancode_lo, u8]`
//!   tuples (`0..=255`), terminated by `scancode == 0x0000`.
//! - **Wooting Analog Read V2 (`Usage Page 0xFF53`)**: repeating 4-byte packed records
//!   `[matrix_pos(row:3,col:5), scancode_lo, packed(actuated:1,res:1,scancode_hi:4,val_lo:2), val_hi]`
//!   carrying 10-bit travel (`0..=1023`), terminated by 12-bit `scancode == 0`.
//! - **Wooting ARM `0xFF55` Actuation Unit Codec**: `raw = 16384 + round(mm * 4096)` (0.1–4.0 mm).
//! - **Keychron HE (`Usage Page 0xFF60`, 32B Raw HID, prefix `0xA9`)**: `AMC_GET_VERSION (0x01)`,
//!   `AMC_SELECT_PROFILE (0x11)`, `AMC_SET_TRAVAL (0x14)` (0.1 mm actuation + Rapid Trigger press/release,
//!   global/per-row 24-bit masks), `AMC_SAVE_PROFILE (0x1F)`, `AMC_GET_REALTIME_TRAVEL (0x30)`,
//!   and `AMC_GET_REALTIME_TRAVEL_ALL (0x31)` (4×30B = 120B row-major matrix, normalized `/ 235.0`).
//! - **Software Rapid-Trigger & Actuation Tracker**: turns any per-key analog travel stream into
//!   debounced digital press/release edges on Neuron's `Trigger -> Action` spine.


use anyhow::{ensure, Result};

use crate::facet::{CapabilityBackend, HardwareDescriptor, SwitchTuning};
use crate::transport::Transport;

pub const VID_WOOTING: u16 = 0x31E3;
pub const VID_WOOTING_LEGACY_ATMEL: u16 = 0x03EB;
pub const USAGE_PAGE_WOOTING_ANALOG_V2: u16 = 0xFF53;
pub const USAGE_PAGE_WOOTING_ANALOG_V1: u16 = 0xFF54;
pub const USAGE_PAGE_WOOTING_ARM_CFG: u16 = 0xFF55;

pub const VID_KEYCHRON: u16 = 0x3434;
pub const VID_LEMOKEY: u16 = 0x362D;
pub const KEYCHRON_HE_PREFIX: u8 = 0xA9;
pub const KEYCHRON_AMC_GET_VERSION: u8 = 0x01;
pub const KEYCHRON_AMC_SELECT_PROFILE: u8 = 0x11;
pub const KEYCHRON_AMC_SET_TRAVEL: u8 = 0x14;
pub const KEYCHRON_AMC_SAVE_PROFILE: u8 = 0x1F;
pub const KEYCHRON_AMC_GET_REALTIME_TRAVEL: u8 = 0x30;
pub const KEYCHRON_AMC_GET_REALTIME_TRAVEL_ALL: u8 = 0x31;

/// Full physical switch travel in micrometers (`4.0 mm = 4000 µm`).
pub const STANDARD_SWITCH_TRAVEL_UM: u16 = 4000;

/// One decoded per-key analog reading from any Hall-Effect keyboard.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct AnalogKeySample {
    /// HID Usage (Page `0x07` for `0x00xx`, Consumer `0x0C` for `0x03xx`, OEM `0x04xx`) or matrix index.
    pub scancode: u16,
    /// Optional `(row, col)` matrix position (populated on Wooting V2 and Keychron HE).
    pub matrix_pos: Option<(u8, u8)>,
    /// Normalized travel depth in `[0.0, 1.0]`.
    pub travel: f32,
    /// Firmware-reported digital actuation flag when present (Wooting V2 bit 0).
    pub firmware_actuated: Option<bool>,
}

/// Check if `(vid, pid)` is a known Wooting Hall-Effect keyboard.
#[must_use]
pub const fn is_wooting(vid: u16, pid: u16) -> bool {
    match vid {
        VID_WOOTING => matches!(
            pid & 0xFFF0,
            0x1100 | 0x1200 | 0x1210 | 0x1220 | 0x1230 | 0x1300 | 0x1310 | 0x1320 | 0x1340 | 0x1400 | 0x1410 | 0x1500 | 0x1510
        ),
        VID_WOOTING_LEGACY_ATMEL => matches!(pid, 0xFF01 | 0xFF02),
        _ => false,
    }
}

/// Check if `(vid, pid)` is a known Keychron / Lemokey Hall-Effect keyboard.
#[must_use]
pub const fn is_keychron_he(vid: u16, pid: u16) -> bool {
    match vid {
        VID_KEYCHRON => matches!(
            pid,
            0x0B10 | 0x0B11 | 0x0B12 | 0x0B30 | 0x0B50 | 0x0E20 | 0x0E21 | 0x0E22
        ),
        VID_LEMOKEY => matches!(pid, 0x0610 | 0x0611),
        _ => false,
    }
}

pub use crate::dialect::RAZER_VID as VID_RAZER;
pub const RAZER_ANALOG_REPORT_ID: u8 = 0x07;

/// Check if `(vid, pid)` is a Razer optical-analog keyboard/keypad emitting Input Report `0x07`
/// (Huntsman V2 Analog `0x0266`, Huntsman Mini Analog `0x0282`, Tartarus Pro `0x0244`).
#[must_use]
pub const fn is_razer_analog(vid: u16, pid: u16) -> bool {
    vid == VID_RAZER && matches!(pid, 0x0266 | 0x0282 | 0x0244)
}

/// Map a Razer Analog AT-101 key number (from Input Report `0x07`) to a standard USB HID
/// Keyboard Usage (Page `0x07`).
#[must_use]
pub const fn razer_at101_to_hid_usage(at101: u8) -> Option<u16> {
    Some(match at101 {
        1 => 0x35,   // Grave `
        2 => 0x1E,   // 1
        3 => 0x1F,   // 2
        4 => 0x20,   // 3
        5 => 0x21,   // 4
        6 => 0x22,   // 5
        7 => 0x23,   // 6
        8 => 0x24,   // 7
        9 => 0x25,   // 8
        10 => 0x26,  // 9
        11 => 0x27,  // 0
        12 => 0x2D,  // -
        13 => 0x2E,  // =
        15 => 0x2A,  // Backspace
        16 => 0x2B,  // Tab
        17 => 0x14,  // Q
        18 => 0x1A,  // W
        19 => 0x08,  // E
        20 => 0x15,  // R
        21 => 0x17,  // T
        22 => 0x1C,  // Y
        23 => 0x18,  // U
        24 => 0x0C,  // I
        25 => 0x12,  // O
        26 => 0x13,  // P
        27 => 0x2F,  // [
        28 => 0x30,  // ]
        29 => 0x31,  // Backslash
        30 => 0x39,  // CapsLock
        31 => 0x04,  // A
        32 => 0x16,  // S
        33 => 0x07,  // D
        34 => 0x09,  // F
        35 => 0x0A,  // G
        36 => 0x0B,  // H
        37 => 0x0D,  // J
        38 => 0x0E,  // K
        39 => 0x0F,  // L
        40 => 0x33,  // ;
        41 => 0x34,  // '
        43 => 0x28,  // Enter
        44 => 0xE1,  // LShift
        46 => 0x1D,  // Z
        47 => 0x1B,  // X
        48 => 0x06,  // C
        49 => 0x19,  // V
        50 => 0x05,  // B
        51 => 0x11,  // N
        52 => 0x10,  // M
        53 => 0x36,  // ,
        54 => 0x37,  // .
        55 => 0x38,  // /
        57 => 0xE5,  // RShift
        58 => 0xE0,  // LCtrl
        60 => 0xE2,  // LAlt
        61 => 0x2C,  // Space
        62 => 0xE6,  // RAlt
        64 => 0xE4,  // RCtrl
        75 => 0x49,  // Insert
        76 => 0x4C,  // Delete
        79 => 0x50,  // Left
        80 => 0x4A,  // Home
        81 => 0x4D,  // End
        83 => 0x52,  // Up
        84 => 0x51,  // Down
        85 => 0x4B,  // PageUp
        86 => 0x4E,  // PageDown
        89 => 0x4F,  // Right
        110 => 0x29, // Escape
        112 => 0x3A, // F1
        113 => 0x3B, // F2
        114 => 0x3C, // F3
        115 => 0x3D, // F4
        116 => 0x3E, // F5
        117 => 0x3F, // F6
        118 => 0x40, // F7
        119 => 0x41, // F8
        120 => 0x42, // F9
        121 => 0x43, // F10
        122 => 0x44, // F11
        123 => 0x45, // F12
        _ => return None,
    })
}

/// Decode a Razer Analog Input Report `0x07` (`[0x07, at101_key_0, depth_0, ...]`, zero-terminated)
/// into normalized [`AnalogKeySample`]s compatible with [`AnalogSwitchTracker`].
/// Zero-allocation variant of [`decode_razer_analog_report_07`] appending into `out`.
pub fn decode_razer_analog_report_07_into(report: &[u8], out: &mut Vec<AnalogKeySample>) {
    out.clear();
    if report.first().copied() != Some(RAZER_ANALOG_REPORT_ID) {
        return;
    }
    for pair in report[1..].chunks_exact(2) {
        let at101 = pair[0];
        if at101 == 0 {
            break;
        }
        let scancode = razer_at101_to_hid_usage(at101).unwrap_or(0xFF00 | u16::from(at101));
        out.push(AnalogKeySample {
            scancode,
            matrix_pos: None,
            travel: f32::from(pair[1]) * (1.0 / 255.0),
            firmware_actuated: None,
        });
    }
}

#[must_use]
pub fn decode_razer_analog_report_07(report: &[u8]) -> Vec<AnalogKeySample> {
    let mut out = Vec::new();
    decode_razer_analog_report_07_into(report, &mut out);
    out
}

// ============================================================================
// Wooting Analog Read V1 (0xFF54) & V2 (0xFF53) + ARM 0xFF55 Actuation Units
// ============================================================================

/// Zero-allocation variant of [`decode_wooting_analog_v1`] appending into `out`.
/// Strips a leading `0x00` Report-ID prefix when `report.len() % 3 == 1` (Windows `hidapi`).
pub fn decode_wooting_analog_v1_into(report: &[u8], out: &mut Vec<AnalogKeySample>) {
    out.clear();
    let payload = if report.len() % 3 == 1 && report.first() == Some(&0x00) {
        &report[1..]
    } else {
        report
    };
    for chunk in payload.chunks_exact(3) {
        let scancode = u16::from_be_bytes([chunk[0], chunk[1]]);
        if scancode == 0 {
            break;
        }
        out.push(AnalogKeySample {
            scancode,
            matrix_pos: None,
            travel: f32::from(chunk[2]) * (1.0 / 255.0),
            firmware_actuated: None,
        });
    }
}

/// Pack 8-bit sRGB `(r, g, b)` into Wooting's 16-bit RGB565 wire format (`RRRRRGGG GGGBBBBB`).
#[must_use]
pub const fn rgb888_to_rgb565(r: u8, g: u8, b: u8) -> u16 {
    (((r as u16) & 0xF8) << 8) | (((g as u16) & 0xFC) << 3) | ((b as u16) >> 3)
}

/// Build an 8-byte volatile Wooting direct single-key RGB Feature report (`0xD0 0xDA 0x1E`,
/// pure RAM, zero flash wear) for `(row, col)`.
#[must_use]
pub const fn encode_wooting_single_key_rgb(row: u8, col: u8, rgb: [u8; 3]) -> [u8; 8] {
    let c565 = rgb888_to_rgb565(rgb[0], rgb[1], rgb[2]);
    [0x00, 0xD0, 0xDA, 0x1E, row, col, (c565 & 0xFF) as u8, (c565 >> 8) as u8]
}

/// Build an 8-byte Wooting `ResetAll` Feature report (`0xD0 0xDA 0x1F`) restoring onboard RGB.
#[must_use]
pub const fn encode_wooting_reset_all_rgb() -> [u8; 8] {
    [0x00, 0xD0, 0xDA, 0x1F, 0x00, 0x00, 0x00, 0x00]
}

/// Encode up to 126 keys (6x21 matrix) into Wooting's 4x65-byte volatile USB HID direct RGB565
/// frame reports (`0x00, 0xD0, 0xDA, 0x0B` header in packet 0, pure RAM).
#[must_use]
pub fn encode_wooting_direct_matrix_packets(matrix: &[[u8; 3]]) -> [[u8; 65]; 4] {
    let mut pkts = [[0u8; 65]; 4];
    pkts[0][1] = 0xD0;
    pkts[0][2] = 0xDA;
    pkts[0][3] = 0x0B;
    let mut raw = [0u8; 252];
    for (i, &[r, g, b]) in matrix.iter().take(126).enumerate() {
        let c = rgb888_to_rgb565(r, g, b).to_le_bytes();
        raw[i * 2] = c[0];
        raw[i * 2 + 1] = c[1];
    }
    // Packet 0 carries 60 payload bytes (bytes 5..65); packets 1..3 carry 64 bytes each (bytes 1..65).
    pkts[0][5..65].copy_from_slice(&raw[0..60]);
    pkts[1][1..65].copy_from_slice(&raw[60..124]);
    pkts[2][1..65].copy_from_slice(&raw[124..188]);
    pkts[3][1..65].copy_from_slice(&raw[188..252]);
    pkts
}

/// Decode a Wooting Analog Read V1 (`0xFF54`) Input Report (repeating 3B `[hi, lo, u8]`,
/// terminated by `scancode == 0x0000`).
#[must_use]
pub fn decode_wooting_analog_v1(report: &[u8]) -> Vec<AnalogKeySample> {
    let mut out = Vec::new();
    decode_wooting_analog_v1_into(report, &mut out);
    out
}

/// Zero-allocation variant of [`decode_wooting_analog_v2`] appending into `out`.
/// Strips a leading `0x00` Report-ID prefix when `report.len() % 4 == 1` (Windows `hidapi`).
pub fn decode_wooting_analog_v2_into(report: &[u8], out: &mut Vec<AnalogKeySample>) {
    out.clear();
    let payload = if report.len() % 4 == 1 && report.first() == Some(&0x00) {
        &report[1..]
    } else {
        report
    };
    for chunk in payload.chunks_exact(4) {
        let matrix_pos = chunk[0];
        let scancode_lo = chunk[1];
        let packed = chunk[2];
        let value_hi = chunk[3];

        let scancode_hi = u16::from((packed >> 2) & 0x0F);
        let scancode = (scancode_hi << 8) | u16::from(scancode_lo);
        if scancode == 0 {
            break;
        }
        let row = (matrix_pos >> 5) & 0x07;
        let col = matrix_pos & 0x1F;
        let actuated = (packed & 0x01) != 0;
        let value_lo = u16::from((packed >> 6) & 0x03);
        let value_10bit = (u16::from(value_hi) << 2) | value_lo;

        out.push(AnalogKeySample {
            scancode,
            matrix_pos: Some((row, col)),
            travel: (f32::from(value_10bit) * (1.0 / 1023.0)).clamp(0.0, 1.0),
            firmware_actuated: Some(actuated),
        });
    }
}

/// Decode a Wooting Analog Read V2 (`0xFF53`) Input Report (repeating 4B packed records with
/// 10-bit travel `0..=1023`, terminated by `scancode_lo == 0x00`).
#[must_use]
pub fn decode_wooting_analog_v2(report: &[u8]) -> Vec<AnalogKeySample> {
    let mut out = Vec::new();
    decode_wooting_analog_v2_into(report, &mut out);
    out
}

/// Convert micrometers (clamped to `100..=4000 µm` = `0.1..=4.0 mm`) into Wooting ARM `0xFF55`
/// fixed-point actuation units: `16384 + round((um / 1000.0) * 4096.0)`.
#[must_use]
pub fn wooting_um_to_raw(um: u16) -> u16 {
    let clamped = u32::from(um.clamp(100, STANDARD_SWITCH_TRAVEL_UM));
    let frac = (clamped * 4096 + 500) / 1000;
    (16_384 + frac).min(u32::from(u16::MAX)) as u16
}

/// Convert Wooting ARM `0xFF55` fixed-point actuation raw value back to micrometers.
#[must_use]
pub fn wooting_raw_to_um(raw: u16) -> Option<u16> {
    let delta = raw.checked_sub(16_384)?;
    let um = (u32::from(delta) * 1000 + 2048) / 4096;
    let um16 = u16::try_from(um).ok()?;
    (um16 <= STANDARD_SWITCH_TRAVEL_UM).then_some(um16)
}

// ============================================================================
// Keychron HE (VID 0x3434 / 0x362D) QMK/VIA 0xFF60 (0xA9) Frame Builders
// ============================================================================

/// Build a 32-byte Keychron HE `AMC_GET_VERSION` (`0xA9 0x01`) Raw HID request.
#[must_use]
pub fn keychron_he_get_version() -> [u8; 32] {
    let mut pkt = [0u8; 32];
    pkt[0] = KEYCHRON_HE_PREFIX;
    pkt[1] = KEYCHRON_AMC_GET_VERSION;
    pkt
}

/// Parse a Keychron HE `AMC_GET_VERSION` reply: returns `(am_version, supports_bulk_travel)`.
#[must_use]
pub fn keychron_he_parse_version(reply: &[u8]) -> Option<(u8, bool)> {
    if reply.len() < 32 || reply[0] != KEYCHRON_HE_PREFIX || reply[1] != KEYCHRON_AMC_GET_VERSION {
        return None;
    }
    Some((reply[2], reply[31] == 0x45))
}

/// Build a 32-byte Keychron HE `AMC_SELECT_PROFILE` (`0xA9 0x11`, profile `0..=2`).
pub fn keychron_he_select_profile(profile: u8) -> Result<[u8; 32]> {
    ensure!(profile <= 2, "Keychron HE profile must be 0..=2 (got {profile})");
    let mut pkt = [0u8; 32];
    pkt[0] = KEYCHRON_HE_PREFIX;
    pkt[1] = KEYCHRON_AMC_SELECT_PROFILE;
    pkt[2] = profile;
    Ok(pkt)
}

/// Build a 32-byte Keychron HE `AMC_SET_TRAVAL` (`0xA9 0x14`) actuation + Rapid Trigger write.
///
/// Converts [`SwitchTuning`] micrometers into Keychron's 0.1 mm wire units (`100 µm` steps,
/// clamped to `1..=40` when `Some`, `0` = inherit global profile). `entire = true` applies to the
/// whole board; otherwise `row_masks` supplies six 24-bit per-row column bitmasks.
pub fn keychron_he_set_travel(
    profile: u8,
    mode: u8,
    tuning: SwitchTuning,
    entire: bool,
    row_masks: [u32; 6],
) -> Result<[u8; 32]> {
    ensure!(profile <= 2, "Keychron HE profile must be 0..=2 (got {profile})");
    let to_tenth_mm = |opt: Option<u16>| -> u8 {
        match opt {
            None | Some(0) => 0,
            Some(um) => (((u32::from(um) + 50) / 100).clamp(1, 40)) as u8,
        }
    };
    let mut pkt = [0u8; 32];
    pkt[0] = KEYCHRON_HE_PREFIX;
    pkt[1] = KEYCHRON_AMC_SET_TRAVEL;
    pkt[2] = profile;
    pkt[3] = mode;
    pkt[4] = to_tenth_mm(tuning.actuation_um);
    pkt[5] = to_tenth_mm(tuning.rapid_trigger_press_um);
    pkt[6] = to_tenth_mm(tuning.rapid_trigger_release_um);
    pkt[7] = u8::from(entire);
    if !entire {
        ensure!(
            row_masks.iter().any(|&m| m != 0),
            "Keychron HE per-key set_travel requires at least one non-zero row mask when entire=false"
        );
        for (r, &mask) in row_masks.iter().enumerate() {
            ensure!(mask <= 0x00FF_FFFF, "Keychron HE row_mask[{r}] exceeds 24 bits");
            let base = 8 + r * 3;
            let bytes = mask.to_le_bytes();
            pkt[base] = bytes[0];
            pkt[base + 1] = bytes[1];
            pkt[base + 2] = bytes[2];
        }
    }
    Ok(pkt)
}

/// Build a 32-byte Keychron HE `AMC_SAVE_PROFILE` (`0xA9 0x1F`) commit-to-flash request.
#[must_use]
pub fn keychron_he_save_profile() -> [u8; 32] {
    let mut pkt = [0u8; 32];
    pkt[0] = KEYCHRON_HE_PREFIX;
    pkt[1] = KEYCHRON_AMC_SAVE_PROFILE;
    pkt
}

/// Build a 32-byte Keychron HE `AMC_GET_REALTIME_TRAVEL` (`0xA9 0x30`) single-key poll.
#[must_use]
pub fn keychron_he_poll_travel(row: u8, col: u8) -> [u8; 32] {
    let mut pkt = [0u8; 32];
    pkt[0] = KEYCHRON_HE_PREFIX;
    pkt[1] = KEYCHRON_AMC_GET_REALTIME_TRAVEL;
    pkt[2] = row;
    pkt[3] = col;
    pkt
}

/// Parse a Keychron HE `AMC_GET_REALTIME_TRAVEL` reply into normalized `[0.0, 1.0]` travel.
#[must_use]
pub fn keychron_he_parse_travel(reply: &[u8], am_version: u8) -> Option<f32> {
    if reply.len() < 7 || reply[0] != KEYCHRON_HE_PREFIX || reply[1] != KEYCHRON_AMC_GET_REALTIME_TRAVEL {
        return None;
    }
    let raw = if am_version >= 4 { reply[6] } else { reply[3] };
    Some((f32::from(raw) / 235.0).clamp(0.0, 1.0))
}

/// Decode four consecutive 32-byte `AMC_GET_REALTIME_TRAVEL_ALL` (`0xA9 0x31`) replies into a
/// 120-element row-major travel array (`[0.0, 1.0]`).
#[must_use]
pub fn keychron_he_parse_travel_all(reports: &[[u8; 32]; 4]) -> Option<[f32; 120]> {
    let mut out = [0.0f32; 120];
    for (chunk_idx, rep) in reports.iter().enumerate() {
        if rep[0] != KEYCHRON_HE_PREFIX || rep[1] != KEYCHRON_AMC_GET_REALTIME_TRAVEL_ALL {
            return None;
        }
        for (i, &raw) in rep[2..32].iter().enumerate() {
            out[chunk_idx * 30 + i] = (f32::from(raw) / 235.0).clamp(0.0, 1.0);
        }
    }
    Some(out)
}

// ============================================================================
// Host-Side Software Rapid-Trigger & Actuation Edge Tracker
// ============================================================================

/// Digital edge emitted by [`AnalogSwitchTracker`] from a continuous Hall-Effect stream.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct AnalogEdgeEvent {
    pub scancode: u16,
    pub pressed: bool,
}

/// Exact integer-micrometer state for one non-resting Hall-Effect key.
/// Absence from `AnalogSwitchTracker::keys` represents the resting (`<= REST_UM`) state, making
/// impossible boolean combinations (`pressed && !armed_rt`) unrepresentable.
#[derive(Debug, Clone, Copy)]
enum KeyRtPhase {
    Pressed { peak_um: u16 },
    ReleasedRtArmed { trough_um: u16 },
}

#[derive(Debug, Clone, Copy)]
struct KeyRtEntry {
    phase: KeyRtPhase,
    seen_gen: u32,
    frame_max_um: u16,
}

/// Rest deadband in micrometers (`0.01 * 4000 µm = 40 µm`).
const REST_DEADBAND_UM: u16 = 40;
/// Non-RT release hysteresis in micrometers (`0.03 * 4000 µm = 120 µm`).
const NON_RT_HYSTERESIS_UM: u16 = 120;

/// Turns any per-key [`AnalogKeySample`] stream (Wooting V1/V2, Keychron HE, or Razer Analog) into
/// crisp digital press/release edges using exact integer-micrometer [`SwitchTuning`] math in a
/// flat L1-cache-contiguous `Vec` (zero BTree node allocations on every keystroke).
#[derive(Debug, Clone)]
pub struct AnalogSwitchTracker {
    tuning: SwitchTuning,
    /// Active non-resting keys kept sorted by `scancode` for deterministic edge order.
    keys: Vec<(u16, KeyRtEntry)>,
    frame_gen: u32,
    scratch_present: Vec<(u16, u16)>,
}

impl AnalogSwitchTracker {
    #[must_use]
    pub fn new(tuning: SwitchTuning) -> Self {
        Self {
            tuning,
            keys: Vec::new(),
            frame_gen: 0,
            scratch_present: Vec::new(),
        }
    }

    pub fn reset(&mut self) {
        self.keys.clear();
        self.scratch_present.clear();
    }

    /// Feed a full frame of currently-depressed analog samples (keys absent from `samples` are
    /// treated as resting at `0.0`).
    pub fn update(&mut self, samples: &[AnalogKeySample]) -> Vec<AnalogEdgeEvent> {
        let mut events = Vec::new();
        self.update_into(samples, &mut events);
        events
    }

    /// Zero-allocation steady-state variant of [`Self::update`] appending edges into `events`.
    pub fn update_into(&mut self, samples: &[AnalogKeySample], events: &mut Vec<AnalogEdgeEvent>) {
        let act_um = self
            .tuning
            .actuation_um
            .unwrap_or(1500)
            .clamp(100, STANDARD_SWITCH_TRAVEL_UM);
        let rt_press_um = self
            .tuning
            .rapid_trigger_press_um
            .filter(|&v| v > 0)
            .map(|v| v.min(STANDARD_SWITCH_TRAVEL_UM));
        let rt_release_um = self
            .tuning
            .rapid_trigger_release_um
            .filter(|&v| v > 0)
            .map(|v| v.min(STANDARD_SWITCH_TRAVEL_UM));

        const MAX_TRACKED_KEYS: usize = 512;
        self.frame_gen = self.frame_gen.wrapping_add(1);
        if self.frame_gen == 0 {
            for (_, entry) in &mut self.keys {
                entry.seen_gen = 0;
            }
            self.frame_gen = 1;
        }
        let gen = self.frame_gen;

        // Pass 1: fold duplicate scancodes in `samples` directly into L1-resident flat vec.
        self.scratch_present.clear();
        for s in samples {
            let t = if s.travel.is_finite() {
                s.travel.clamp(0.0, 1.0)
            } else {
                0.0
            };
            let travel_um = (t * f32::from(STANDARD_SWITCH_TRAVEL_UM)).round() as u16;
            if let Ok(idx) = self.keys.binary_search_by_key(&s.scancode, |&(c, _)| c) {
                let entry = &mut self.keys[idx].1;
                if entry.seen_gen == gen {
                    entry.frame_max_um = entry.frame_max_um.max(travel_um);
                } else {
                    entry.seen_gen = gen;
                    entry.frame_max_um = travel_um;
                }
            } else if travel_um >= act_um {
                // Only newly actuated keys can transition out of Rest.
                if let Some(slot) = self.scratch_present.iter_mut().find(|(c, _)| *c == s.scancode) {
                    slot.1 = slot.1.max(travel_um);
                } else if self.keys.len() + self.scratch_present.len() < MAX_TRACKED_KEYS {
                    self.scratch_present.push((s.scancode, travel_um));
                }
            }
        }

        // Pass 2: advance all currently tracked keys in-place and drop keys returning to Rest.
        self.keys.retain_mut(|(code, entry)| {
            let code = *code;
            let travel_um = if entry.seen_gen == gen {
                entry.frame_max_um
            } else {
                0
            };
            match entry.phase {
                KeyRtPhase::Pressed { mut peak_um } => {
                    if travel_um > peak_um {
                        peak_um = travel_um;
                    }
                    let released = if let Some(rtr) = rt_release_um {
                        travel_um <= REST_DEADBAND_UM || peak_um.saturating_sub(travel_um) >= rtr
                    } else {
                        let floor = act_um.saturating_sub(NON_RT_HYSTERESIS_UM).max(REST_DEADBAND_UM);
                        travel_um < floor
                    };
                    if released {
                        events.push(AnalogEdgeEvent {
                            scancode: code,
                            pressed: false,
                        });
                        if travel_um <= REST_DEADBAND_UM {
                            return false;
                        }
                        entry.phase = KeyRtPhase::ReleasedRtArmed {
                            trough_um: travel_um,
                        };
                    } else {
                        entry.phase = KeyRtPhase::Pressed { peak_um };
                    }
                    true
                }
                KeyRtPhase::ReleasedRtArmed { mut trough_um } => {
                    if travel_um <= REST_DEADBAND_UM {
                        return false;
                    }
                    if travel_um < trough_um {
                        trough_um = travel_um;
                    }
                    let triggered = if let Some(rtp) = rt_press_um {
                        // Rapid Trigger only re-actuates on genuine upward travel from the trough,
                        // never while the user is still lifting the key above `act_um`.
                        travel_um.saturating_sub(trough_um) >= rtp
                    } else {
                        travel_um >= act_um
                            && trough_um < act_um.saturating_sub(NON_RT_HYSTERESIS_UM).max(REST_DEADBAND_UM)
                    };
                    if triggered {
                        entry.phase = KeyRtPhase::Pressed { peak_um: travel_um };
                        events.push(AnalogEdgeEvent {
                            scancode: code,
                            pressed: true,
                        });
                    } else {
                        entry.phase = KeyRtPhase::ReleasedRtArmed { trough_um };
                    }
                    true
                }
            }
        });

        // Pass 3: admit newly actuated keys in deterministic scancode order.
        if !self.scratch_present.is_empty() {
            self.scratch_present.sort_unstable_by_key(|&(code, _)| code);
            for &(code, travel_um) in &self.scratch_present {
                let pos = self
                    .keys
                    .binary_search_by_key(&code, |&(c, _)| c)
                    .unwrap_or_else(|i| i);
                self.keys.insert(
                    pos,
                    (
                        code,
                        KeyRtEntry {
                            phase: KeyRtPhase::Pressed { peak_um: travel_um },
                            seen_gen: gen,
                            frame_max_um: travel_um,
                        },
                    ),
                );
                events.push(AnalogEdgeEvent {
                    scancode: code,
                    pressed: true,
                });
            }
        }
    }
}


// ============================================================================
// HallEffectBackend (CapabilityBackend adapter for Wooting & Keychron HE)
// ============================================================================

const RAW_HID_WIRE_LEN: usize = 33;
const RAW_HID_DATA_LEN: usize = 32;
const KEYCHRON_READ_WINDOW_MS: u32 = 100;
const KEYCHRON_MAX_SILENT_WINDOWS: u32 = 3;
const KEYCHRON_MAX_FOREIGN_FRAMES: u32 = 16;

/// Concrete Hall-Effect wire dialect attached to a [`HallEffectBackend`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HallEffectProtocol {
    WootingV1,
    WootingV2,
    WootingArmCfg,
    KeychronHe {
        am_version: u8,
        supports_bulk_travel: bool,
    },
    RazerAnalog,
}

fn raw_hid_data_of(buf: &[u8]) -> Option<&[u8]> {
    match buf.len() {
        RAW_HID_WIRE_LEN if buf[0] == 0 => Some(&buf[1..]),
        RAW_HID_DATA_LEN => Some(buf),
        _ => None,
    }
}

fn keychron_exchange(t: &dyn Transport, payload: &[u8; 32], expected_cmd: u8) -> Option<[u8; 32]> {
    let wire = t.wire_lock();
    let _guard = wire.as_ref().map(|w| w.acquire());
    let mut wire_req = [0u8; RAW_HID_WIRE_LEN];
    wire_req[1..].copy_from_slice(payload);
    t.write_output(&wire_req).ok()?;

    let (mut silent, mut foreign) = (0u32, 0u32);
    while silent < KEYCHRON_MAX_SILENT_WINDOWS && foreign < KEYCHRON_MAX_FOREIGN_FRAMES {
        let mut buf = [0u8; RAW_HID_WIRE_LEN];
        let n = match t.read_input(&mut buf, KEYCHRON_READ_WINDOW_MS) {
            Ok(n) if n <= RAW_HID_WIRE_LEN => n,
            Ok(_) => {
                foreign += 1;
                continue;
            }
            Err(_) => {
                silent += 1;
                continue;
            }
        };
        let Some(data) = raw_hid_data_of(&buf[..n]) else {
            foreign += 1;
            continue;
        };
        if data[0] == KEYCHRON_HE_PREFIX && data[1] == expected_cmd {
            let mut out = [0u8; 32];
            out.copy_from_slice(data);
            return Some(out);
        }
        if data[0] == 0xFF {
            return None;
        }
        foreign += 1;
    }
    None
}

/// Probe a Raw HID `0xFF60` transport for Keychron HE `AMC_GET_VERSION` (`0xA9 0x01`) support
/// without consuming the transport (so callers can fall through to VIA/Vial if non-HE).
#[must_use]
pub fn probe_keychron_he_version(t: &dyn Transport) -> Option<(u8, bool)> {
    let reply = keychron_exchange(t, &keychron_he_get_version(), KEYCHRON_AMC_GET_VERSION)?;
    keychron_he_parse_version(&reply)
}

/// Protocol-agnostic [`CapabilityBackend`] adapter over a Wooting or Keychron HE keyboard.
pub struct HallEffectBackend {
    pub protocol: HallEffectProtocol,
    pub name: Option<String>,
    transport: Box<dyn Transport>,
}

impl HallEffectBackend {
    #[must_use]
    pub fn new_wooting(
        protocol: HallEffectProtocol,
        name: Option<String>,
        transport: Box<dyn Transport>,
    ) -> Self {
        Self {
            protocol,
            name,
            transport,
        }
    }

    #[must_use]
    pub fn new_keychron_he(
        am_version: u8,
        supports_bulk_travel: bool,
        name: Option<String>,
        transport: Box<dyn Transport>,
    ) -> Self {
        Self {
            protocol: HallEffectProtocol::KeychronHe {
                am_version,
                supports_bulk_travel,
            },
            name,
            transport,
        }
    }

    /// Zero-allocation variant of [`Self::read_analog_frame`] writing samples into `out`.
    pub fn read_analog_frame_into(
        &self,
        timeout_ms: u32,
        out: &mut Vec<AnalogKeySample>,
    ) -> Result<()> {
        out.clear();
        let mut buf = [0u8; 65];
        let n = self.transport.read_input(&mut buf, timeout_ms)?;
        let raw = &buf[..n.min(buf.len())];
        let slice = if raw.len() == 65 && raw[0] == 0 { &raw[1..] } else { raw };
        match self.protocol {
            HallEffectProtocol::WootingV1 => decode_wooting_analog_v1_into(slice, out),
            HallEffectProtocol::WootingV2 => decode_wooting_analog_v2_into(slice, out),
            HallEffectProtocol::RazerAnalog => decode_razer_analog_report_07_into(slice, out),
            HallEffectProtocol::WootingArmCfg | HallEffectProtocol::KeychronHe { .. } => {}
        }
        Ok(())
    }

    /// Read one live analog travel frame from a Wooting V1/V2 analog interface.
    pub fn read_analog_frame(&self, timeout_ms: u32) -> Result<Vec<AnalogKeySample>> {
        let mut out = Vec::new();
        self.read_analog_frame_into(timeout_ms, &mut out)?;
        Ok(out)
    }

    /// Poll a single key's realtime travel on a Keychron HE board (`AMC_GET_REALTIME_TRAVEL`).
    #[must_use]
    pub fn poll_keychron_travel(&self, row: u8, col: u8) -> Option<f32> {
        let HallEffectProtocol::KeychronHe { am_version, .. } = self.protocol else {
            return None;
        };
        let reply = keychron_exchange(
            self.transport.as_ref(),
            &keychron_he_poll_travel(row, col),
            KEYCHRON_AMC_GET_REALTIME_TRAVEL,
        )?;
        keychron_he_parse_travel(&reply, am_version)
    }
}

impl CapabilityBackend for HallEffectBackend {
    fn describe(&self) -> HardwareDescriptor {
        let mut capabilities = vec!["analog-travel", "rapid-trigger"];
        match self.protocol {
            HallEffectProtocol::WootingV1
            | HallEffectProtocol::WootingV2
            | HallEffectProtocol::RazerAnalog => {}
            HallEffectProtocol::WootingArmCfg => {
                capabilities.push("switch-tuning");
            }
            HallEffectProtocol::KeychronHe {
                supports_bulk_travel,
                ..
            } => {
                capabilities.push("switch-tuning");
                if supports_bulk_travel {
                    capabilities.push("bulk-travel");
                }
            }
        }
        HardwareDescriptor {
            dialect: "hall-effect",
            name: self.name.clone(),
            capabilities,
            zones: Vec::new(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn wooting_v1_and_v2_analog_decoders_and_fixed_point_units() {
        // V1: 'W' (0x001A) at 128/255, 'A' (0x0004) at 255/255, terminator 0x0000
        let v1 = [0x00, 0x1A, 128, 0x00, 0x04, 255, 0x00, 0x00, 0x00];
        let s1 = decode_wooting_analog_v1(&v1);
        assert_eq!(s1.len(), 2);
        assert_eq!(s1[0].scancode, 0x001A);
        assert!((s1[0].travel - 128.0 / 255.0).abs() < 1e-5);
        assert_eq!(s1[1].scancode, 0x0004);
        assert!((s1[1].travel - 1.0).abs() < 1e-5);

        // V2: row=2, col=5 -> matrix_pos = (2<<5)|5 = 0x45; scancode=0x03B5 (hi=3, lo=0xB5);
        // actuated=1; 10-bit value = 515 (hi=128 = 0x80, lo=3 -> packed bits 7..6 = 0b11)
        let packed = 0x01 | (3 << 2) | (3 << 6);
        let v2 = [0x45, 0xB5, packed, 0x80, 0x00, 0x00, 0x00, 0x00];
        let s2 = decode_wooting_analog_v2(&v2);
        assert_eq!(s2.len(), 1);
        assert_eq!(s2[0].matrix_pos, Some((2, 5)));
        assert_eq!(s2[0].scancode, 0x03B5);
        assert_eq!(s2[0].firmware_actuated, Some(true));
        assert!((s2[0].travel - 515.0 / 1023.0).abs() < 1e-5);

        // Wooting ARM 0xFF55 fixed-point: 0.30 mm -> 0x44CD (17613)
        assert_eq!(wooting_um_to_raw(300), 0x44CD);
        assert_eq!(wooting_raw_to_um(0x44CD), Some(300));
    }

    #[test]
    fn keychron_he_set_travel_and_realtime_travel_roundtrip() -> Result<()> {
        let tuning = SwitchTuning {
            actuation_um: Some(1200),
            rapid_trigger_press_um: Some(400),
            rapid_trigger_release_um: Some(300),
            socd: None,
        };
        let pkt = keychron_he_set_travel(1, 2, tuning, true, [0; 6])?;
        assert_eq!(&pkt[0..8], &[0xA9, 0x14, 1, 2, 12, 4, 3, 1]);

        let mut rep = [0u8; 32];
        rep[0] = 0xA9;
        rep[1] = 0x30;
        rep[6] = 235;
        assert_eq!(keychron_he_parse_travel(&rep, 4), Some(1.0));
        Ok(())
    }

    #[test]
    fn software_rapid_trigger_fires_and_resets_mid_travel() {
        let mut rt = AnalogSwitchTracker::new(SwitchTuning {
            actuation_um: Some(1000),            // 0.25
            rapid_trigger_press_um: Some(400),   // 0.10
            rapid_trigger_release_um: Some(400), // 0.10
            socd: None,
        });
        let sample = |t: f32| [AnalogKeySample { scancode: 0x04, matrix_pos: None, travel: t, firmware_actuated: None }];

        assert_eq!(rt.update(&sample(0.30)), vec![AnalogEdgeEvent { scancode: 0x04, pressed: true }]);
        assert_eq!(rt.update(&sample(0.60)), vec![]); // deeper -> peak=0.60
        assert_eq!(rt.update(&sample(0.45)), vec![AnalogEdgeEvent { scancode: 0x04, pressed: false }]); // lifted 0.15 >= 0.10
        assert_eq!(rt.update(&sample(0.56)), vec![AnalogEdgeEvent { scancode: 0x04, pressed: true }]); // pressed +0.11 >= 0.10 mid-travel!
    }

    #[test]
    fn rapid_trigger_exact_micrometer_lift_avoids_f32_rounding_miss() {
        let mut tracker = AnalogSwitchTracker::new(SwitchTuning {
            actuation_um: Some(1000),
            rapid_trigger_press_um: Some(400),
            rapid_trigger_release_um: Some(400),
            socd: None,
        });
        // 0.30 * 4000 = 1200 um (actuates), then lift to 0.20 * 4000 = 800 um (exact 400 um lift).
        // In f32, 0.30_f32 - 0.20_f32 == 0.099999994 < 0.10, which used to miss release.
        let ev1 = tracker.update(&[AnalogKeySample {
            scancode: 0x04,
            matrix_pos: None,
            travel: 0.30,
            firmware_actuated: None,
        }]);
        assert_eq!(ev1, vec![AnalogEdgeEvent { scancode: 0x04, pressed: true }]);
        let ev2 = tracker.update(&[AnalogKeySample {
            scancode: 0x04,
            matrix_pos: None,
            travel: 0.20,
            firmware_actuated: None,
        }]);
        assert_eq!(ev2, vec![AnalogEdgeEvent { scancode: 0x04, pressed: false }]);
    }
}
