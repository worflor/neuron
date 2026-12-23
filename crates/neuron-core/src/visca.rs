// SPDX-FileCopyrightText: 2026 Woflo Labs
// SPDX-License-Identifier: GPL-3.0-or-later
// Additional permission: Neuron-Woflo exception; see repository-root LICENSE.md.

//! Zero-dependency VISCA-over-IP (Sony UDP `:52381`) & raw VISCA (`:1259`) PTZ camera control.
//!
//! Replaces vendor PTZ desktop utilities and serial bridges across both broadcast studios and
//! corporate conference rooms (Sony, PTZOptics, BirdDog, and VISCA-compatible IP cameras).

/// Standard Sony VISCA-over-IP UDP port.
pub const VISCA_SONY_PORT: u16 = 52381;

/// Common PTZOptics raw headerless VISCA UDP port.
pub const VISCA_RAW_PORT: u16 = 1259;

/// Sony VISCA-over-IP 8-byte header payload types.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(u16)]
pub enum ViscaPayloadType {
    Command = 0x0100,
    Inquiry = 0x0110,
    Reply = 0x0111,
    DeviceSetting = 0x0120,
    ControlCommand = 0x0200,
    ControlReply = 0x0201,
}

impl ViscaPayloadType {
    #[must_use]
    pub const fn from_u16(v: u16) -> Option<Self> {
        match v {
            0x0100 => Some(Self::Command),
            0x0110 => Some(Self::Inquiry),
            0x0111 => Some(Self::Reply),
            0x0120 => Some(Self::DeviceSetting),
            0x0200 => Some(Self::ControlCommand),
            0x0201 => Some(Self::ControlReply),
            _ => None,
        }
    }
}

/// Decoded Sony VISCA-over-IP packet header.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ViscaHeader {
    pub payload_type: ViscaPayloadType,
    pub payload_len: u16,
    pub sequence: u32,
}

/// Maximum total Sony VISCA-over-IP packet size (8B header + 16B max VISCA payload).
pub const VISCA_MAX_PACKET_LEN: usize = 24;

/// Build a Sony VISCA-over-IP packet into a fixed 24-byte stack buffer (zero heap allocs).
///
/// Returns `Some(total_len)` if `payload.len()` fits in `1..=16`, else `None`.
#[must_use]
pub fn encode_sony_visca(
    payload_type: ViscaPayloadType,
    sequence: u32,
    payload: &[u8],
    out: &mut [u8; VISCA_MAX_PACKET_LEN],
) -> Option<usize> {
    if payload.is_empty() || payload.len() > 16 {
        return None;
    }
    let pt = (payload_type as u16).to_be_bytes();
    let len = (payload.len() as u16).to_be_bytes();
    let seq = sequence.to_be_bytes();
    out[0..2].copy_from_slice(&pt);
    out[2..4].copy_from_slice(&len);
    out[4..8].copy_from_slice(&seq);
    out[8..8 + payload.len()].copy_from_slice(payload);
    Some(8 + payload.len())
}

/// Decode a Sony VISCA-over-IP header and return `(header, payload_slice)`.
#[must_use]
pub fn decode_sony_visca(packet: &[u8]) -> Option<(ViscaHeader, &[u8])> {
    if packet.len() < 9 {
        return None;
    }
    let pt = ViscaPayloadType::from_u16(u16::from_be_bytes([packet[0], packet[1]]))?;
    let payload_len = u16::from_be_bytes([packet[2], packet[3]]);
    let sequence = u32::from_be_bytes([packet[4], packet[5], packet[6], packet[7]]);
    let plen = payload_len as usize;
    if plen == 0 || plen > 16 || packet.len() < 8 + plen {
        return None;
    }
    Some((
        ViscaHeader {
            payload_type: pt,
            payload_len,
            sequence,
        },
        &packet[8..8 + plen],
    ))
}

/// Build the 9-byte sequence `RESET` control packet (`0x0200`, payload `[0x01]`).
#[must_use]
pub fn build_sequence_reset(out: &mut [u8; VISCA_MAX_PACKET_LEN]) -> usize {
    let pt = (ViscaPayloadType::ControlCommand as u16).to_be_bytes();
    out[0..2].copy_from_slice(&pt);
    out[2..4].copy_from_slice(&1u16.to_be_bytes());
    out[4..8].copy_from_slice(&0u32.to_be_bytes());
    out[8] = 0x01;
    9
}

/// Pan/Tilt direction byte pair `(pan_dir, tilt_dir)` for VISCA `0x81 0x01 0x06 0x01`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PanTiltDir {
    Left,
    Right,
    Up,
    Down,
    UpLeft,
    UpRight,
    DownLeft,
    DownRight,
    Stop,
}

impl PanTiltDir {
    #[must_use]
    pub const fn bytes(self) -> (u8, u8) {
        match self {
            Self::Left => (0x01, 0x03),
            Self::Right => (0x02, 0x03),
            Self::Up => (0x03, 0x01),
            Self::Down => (0x03, 0x02),
            Self::UpLeft => (0x01, 0x01),
            Self::UpRight => (0x02, 0x01),
            Self::DownLeft => (0x01, 0x02),
            Self::DownRight => (0x02, 0x02),
            Self::Stop => (0x03, 0x03),
        }
    }
}

/// Build a 9-byte VISCA Pan/Tilt Drive command (`pan_speed` clamped `1..=24`, `tilt_speed` `1..=20`).
#[must_use]
pub const fn cmd_pan_tilt_drive(pan_speed: u8, tilt_speed: u8, dir: PanTiltDir) -> [u8; 9] {
    let ps = if pan_speed < 1 { 1 } else if pan_speed > 24 { 24 } else { pan_speed };
    let ts = if tilt_speed < 1 { 1 } else if tilt_speed > 20 { 20 } else { tilt_speed };
    let (pd, td) = dir.bytes();
    [0x81, 0x01, 0x06, 0x01, ps, ts, pd, td, 0xFF]
}

/// Build a 6-byte VISCA Zoom Stop / Tele / Wide command.
#[must_use]
pub const fn cmd_zoom_variable(tele: Option<bool>, speed_0_to_7: u8) -> [u8; 6] {
    let s = if speed_0_to_7 > 7 { 7 } else { speed_0_to_7 };
    let code = match tele {
        None => 0x00,
        Some(true) => 0x20 | s,
        Some(false) => 0x30 | s,
    };
    [0x81, 0x01, 0x04, 0x07, code, 0xFF]
}

/// Build a 7-byte VISCA Recall Preset command (`preset` `0..=127`).
#[must_use]
pub const fn cmd_preset_recall(preset: u8) -> [u8; 7] {
    [0x81, 0x01, 0x04, 0x3F, 0x02, preset & 0x7F, 0xFF]
}

/// Build a 7-byte VISCA Set/Save Preset command (`preset` `0..=127`).
#[must_use]
pub const fn cmd_preset_set(preset: u8) -> [u8; 7] {
    [0x81, 0x01, 0x04, 0x3F, 0x01, preset & 0x7F, 0xFF]
}

/// Build a 6-byte VISCA Power On/Off command.
#[must_use]
pub const fn cmd_power(on: bool) -> [u8; 6] {
    [0x81, 0x01, 0x04, 0x00, if on { 0x02 } else { 0x03 }, 0xFF]
}

/// Build a 6-byte VISCA Auto-Focus / Manual-Focus toggle command.
#[must_use]
pub const fn cmd_focus_auto(auto: bool) -> [u8; 6] {
    [0x81, 0x01, 0x04, 0x38, if auto { 0x02 } else { 0x03 }, 0xFF]
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn visca_sony_header_roundtrip_and_commands() {
        let mut buf = [0u8; VISCA_MAX_PACKET_LEN];
        let payload = cmd_preset_recall(3);
        let len = encode_sony_visca(ViscaPayloadType::Command, 42, &payload, &mut buf).unwrap();
        assert_eq!(len, 15);
        assert_eq!(&buf[..8], &[0x01, 0x00, 0x00, 0x07, 0x00, 0x00, 0x00, 42]);

        let (hdr, body) = decode_sony_visca(&buf[..len]).unwrap();
        assert_eq!(hdr.payload_type, ViscaPayloadType::Command);
        assert_eq!(hdr.payload_len, 7);
        assert_eq!(hdr.sequence, 42);
        assert_eq!(body, &payload);

        let rlen = build_sequence_reset(&mut buf);
        assert_eq!(rlen, 9);
        assert_eq!(&buf[..9], &[0x02, 0x00, 0x00, 0x01, 0, 0, 0, 0, 0x01]);

        assert_eq!(cmd_pan_tilt_drive(99, 0, PanTiltDir::UpRight), [0x81, 0x01, 0x06, 0x01, 24, 1, 0x02, 0x01, 0xFF]);
        assert_eq!(cmd_zoom_variable(Some(true), 5), [0x81, 0x01, 0x04, 0x07, 0x25, 0xFF]);
    }
}
