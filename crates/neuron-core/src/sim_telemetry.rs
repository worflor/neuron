// SPDX-FileCopyrightText: 2026 Woflo Labs
// SPDX-License-Identifier: GPL-3.0-or-later
// Additional permission: Neuron-Woflo exception; see repository-root LICENSE.md.

//! Zero-dependency Sim-Racing UDP telemetry decoders & wheel shift-light encoder.
//!
//! Replaces SimHub, FanaLab, and Logitech G HUB wheel-LED daemons with pure `std` slice decoding:
//! - **Forza Motorsport (2023) / Forza Horizon 4/5/6 "Data Out"** (323B/331B LE, handling the
//!   infamous 12-byte padding gap at bytes `232..244`).
//! - **EA/Codemasters F1 24 / F1 25** (UDP `:20777`, 29-byte `PacketHeader`).
//! - **Logitech G29 / G920** 7-byte HID shift-light output report (`[0xF8, 0x12, mask, ...]`).

/// Default EA/Codemasters F1 24/25 UDP telemetry port.
pub const F1_UDP_PORT: u16 = 20777;

/// Default Forza "Data Out" UDP port convention.
pub const FORZA_DEFAULT_PORT: u16 = 5607;

/// Unified sim-racing telemetry sample extracted with zero heap allocations.
#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub struct SimTelemetrySample {
    pub is_race_on: bool,
    pub timestamp_ms: u32,
    pub rpm: f32,
    pub max_rpm: f32,
    pub idle_rpm: f32,
    pub speed_mps: f32,
    pub power_watts: f32,
    pub torque_nm: f32,
    /// `0` = Reverse, `1..=10` = Forward gear (`None` if unavailable).
    pub gear: Option<u8>,
}

impl SimTelemetrySample {
    /// Normalized engine RPM fraction `[0.0, 1.0]`.
    #[must_use]
    pub fn rpm_fraction(&self) -> f32 {
        if !self.max_rpm.is_finite() || self.max_rpm <= 1.0 {
            return 0.0;
        }
        (self.rpm / self.max_rpm).clamp(0.0, 1.0)
    }
}

fn read_i32_le(buf: &[u8], off: usize) -> Option<i32> {
    let bytes: [u8; 4] = buf.get(off..off + 4)?.try_into().ok()?;
    Some(i32::from_le_bytes(bytes))
}

fn read_u32_le(buf: &[u8], off: usize) -> Option<u32> {
    let bytes: [u8; 4] = buf.get(off..off + 4)?.try_into().ok()?;
    Some(u32::from_le_bytes(bytes))
}

fn read_f32_le(buf: &[u8], off: usize) -> Option<f32> {
    let bytes: [u8; 4] = buf.get(off..off + 4)?.try_into().ok()?;
    Some(f32::from_le_bytes(bytes))
}

/// Decode a Forza Motorsport / Forza Horizon "Data Out" UDP packet (311B Sled/Dash, 323B FH,
/// or 331B FM2023). Automatically strips the 12-byte Horizon padding gap at offsets `232..244`.
#[must_use]
pub fn decode_forza_packet(packet: &[u8]) -> Option<SimTelemetrySample> {
    let (dash_gap, min_len) = match packet.len() {
        323 | 331 => (12usize, 323usize),
        311 => (0usize, 311usize),
        _ => return None,
    };
    if packet.len() < min_len {
        return None;
    }

    let is_race_on_raw = read_i32_le(packet, 0)? != 0;
    let timestamp_ms = read_u32_le(packet, 4)?;
    let max_rpm = read_f32_le(packet, 8)?;
    let idle_rpm = read_f32_le(packet, 12)?;
    let rpm = read_f32_le(packet, 16)?;

    // Fields after byte 232 shift by +12 bytes on FH4/FH5/FH6 (323B) and FM2023 (331B).
    let speed_mps = read_f32_le(packet, 244 + dash_gap)?;
    let power_watts = read_f32_le(packet, 252 + dash_gap)?;
    let torque_nm = read_f32_le(packet, 256 + dash_gap)?;
    if ![max_rpm, idle_rpm, rpm, speed_mps, power_watts, torque_nm]
        .iter()
        .all(|v| v.is_finite())
    {
        return None;
    }
    let gear = packet.get(307 + dash_gap).copied();

    Some(SimTelemetrySample {
        // Horizon leaves IsRaceOn == 0 during free roam even when EngineMaxRpm > 0.
        is_race_on: is_race_on_raw || max_rpm > 0.0,
        timestamp_ms,
        rpm,
        max_rpm,
        idle_rpm,
        speed_mps,
        power_watts,
        torque_nm,
        gear,
    })
}

/// Decoded 29-byte EA/Codemasters F1 24 / F1 25 UDP `PacketHeader`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct F1PacketHeader {
    pub packet_format: u16,
    pub game_year: u8,
    pub game_major_version: u8,
    pub game_minor_version: u8,
    pub packet_version: u8,
    pub packet_id: u8,
    pub session_uid: u64,
    pub frame_identifier: u32,
    pub player_car_index: u8,
}

/// Decode the 29-byte F1 24 / F1 25 UDP `PacketHeader`.
#[must_use]
pub fn decode_f1_header(packet: &[u8]) -> Option<F1PacketHeader> {
    if packet.len() < 29 {
        return None;
    }
    let fmt = u16::from_le_bytes([packet[0], packet[1]]);
    if fmt < 2020 {
        return None;
    }
    let uid: [u8; 8] = packet.get(7..15)?.try_into().ok()?;
    let frame: [u8; 4] = packet.get(19..23)?.try_into().ok()?;
    Some(F1PacketHeader {
        packet_format: fmt,
        game_year: packet[2],
        game_major_version: packet[3],
        game_minor_version: packet[4],
        packet_version: packet[5],
        packet_id: packet[6],
        session_uid: u64::from_le_bytes(uid),
        frame_identifier: u32::from_le_bytes(frame),
        player_car_index: packet[27],
    })
}

/// Encode a Logitech G29 / G920 7-byte HID shift-light output report (5 LEDs per side, bits `0..5`).
#[must_use]
pub const fn encode_g29_shift_leds(rpm_fraction: f32) -> [u8; 7] {
    let mask: u8 = if rpm_fraction >= 0.92 {
        0b0001_1111
    } else if rpm_fraction >= 0.85 {
        0b0000_1111
    } else if rpm_fraction >= 0.78 {
        0b0000_0111
    } else if rpm_fraction >= 0.70 {
        0b0000_0011
    } else if rpm_fraction >= 0.60 {
        0b0000_0001
    } else {
        0b0000_0000
    };
    [0xF8, 0x12, mask, 0x00, 0x00, 0x00, 0x00]
}


/// Windows/hidapi-safe 8-byte Logitech G29/G920 shift-light report (leading `0x00` Report ID).
#[must_use]
pub const fn encode_g29_shift_leds_hid(rpm_fraction: f32) -> [u8; 8] {
    let p = encode_g29_shift_leds(rpm_fraction);
    [0x00, p[0], p[1], p[2], p[3], p[4], p[5], p[6]]
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn forza_323_gap_strip_f1_header_and_g29_shift_leds() {
        let mut pkt = [0u8; 323];
        pkt[0..4].copy_from_slice(&1i32.to_le_bytes());
        pkt[4..8].copy_from_slice(&12_345u32.to_le_bytes());
        pkt[8..12].copy_from_slice(&8000.0f32.to_le_bytes());
        pkt[12..16].copy_from_slice(&900.0f32.to_le_bytes());
        pkt[16..20].copy_from_slice(&7200.0f32.to_le_bytes());
        // With +12B Horizon gap: speed at 256, power at 264, torque at 268, gear at 319
        pkt[256..260].copy_from_slice(&60.5f32.to_le_bytes());
        pkt[264..268].copy_from_slice(&350_000.0f32.to_le_bytes());
        pkt[268..272].copy_from_slice(&450.0f32.to_le_bytes());
        pkt[319] = 5;

        let s = decode_forza_packet(&pkt).unwrap();
        assert!(s.is_race_on);
        assert_eq!(s.timestamp_ms, 12_345);
        assert!((s.rpm_fraction() - 0.90).abs() < 1e-4);
        assert!((s.speed_mps - 60.5).abs() < 1e-3);
        assert_eq!(s.gear, Some(5));
        assert_eq!(encode_g29_shift_leds(s.rpm_fraction()), [0xF8, 0x12, 0b0000_1111, 0, 0, 0, 0]);

        let mut f1 = [0u8; 29];
        f1[0..2].copy_from_slice(&2025u16.to_le_bytes());
        f1[2] = 25;
        f1[6] = 6; // CarTelemetry
        f1[27] = 3;
        let hdr = decode_f1_header(&f1).unwrap();
        assert_eq!(hdr.packet_format, 2025);
        assert_eq!(hdr.packet_id, 6);
        assert_eq!(hdr.player_car_index, 3);
    }
}
