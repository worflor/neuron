// SPDX-FileCopyrightText: 2026 Woflo Labs
// SPDX-License-Identifier: GPL-3.0-or-later
// Additional permission: Neuron-Woflo exception; see repository-root LICENSE.md.

//! Universal remote control spine: HDMI-CEC + Pulse-Eight USB-CEC framing,
//! NEC / RC-5 / RC-6 MCE IR decoders, Apple IR USB receiver, Flirc USB IR,
//! and Logitech 2.4 GHz presentation clickers.

use std::sync::Arc;

use anyhow::{bail, Result};

use crate::facet::{CapabilityBackend, HardwareDescriptor};
use crate::transport::Transport;

// ============================================================================
// 1. HDMI-CEC Frame Codec & Pulse-Eight USB-CEC (0x2548:0x1001 / 0x1002)
// ============================================================================

pub const VID_PULSE_EIGHT: u16 = 0x2548;
pub const PID_PULSE_EIGHT_CEC_V1: u16 = 0x1001;
pub const PID_PULSE_EIGHT_CEC_V2: u16 = 0x1002;

pub const CEC_LOG_ADDR_TV: u8 = 0x0;
pub const CEC_LOG_ADDR_PLAYBACK_1: u8 = 0x4;
pub const CEC_LOG_ADDR_AUDIO_SYSTEM: u8 = 0x5;
pub const CEC_LOG_ADDR_BROADCAST: u8 = 0xF;

pub const CEC_OP_IMAGE_VIEW_ON: u8 = 0x04;
pub const CEC_OP_STANDBY: u8 = 0x36;
pub const CEC_OP_USER_CONTROL_PRESSED: u8 = 0x44;
pub const CEC_OP_USER_CONTROL_RELEASED: u8 = 0x45;
pub const CEC_OP_ACTIVE_SOURCE: u8 = 0x82;
pub const CEC_OP_GIVE_POWER_STATUS: u8 = 0x8F;
pub const CEC_OP_REPORT_POWER_STATUS: u8 = 0x90;

/// Standard HDMI-CEC User Control UI command codes (`0x44` operand).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(u8)]
pub enum CecUiCommand {
    Select = 0x00,
    Up = 0x01,
    Down = 0x02,
    Left = 0x03,
    Right = 0x04,
    Back = 0x0D,
    VolumeUp = 0x41,
    VolumeDown = 0x42,
    Mute = 0x43,
    Play = 0x44,
    Stop = 0x45,
    Pause = 0x46,
}

/// Validated 4-bit HDMI-CEC logical address (`0..=15`), making out-of-range addresses unrepresentable.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct CecAddress(u8);

impl CecAddress {
    #[must_use]
    pub const fn new(raw: u8) -> Option<Self> {
        if raw <= 0x0F { Some(Self(raw)) } else { None }
    }

    #[must_use]
    pub const fn get(self) -> u8 {
        self.0
    }
}

impl CecUiCommand {
    #[must_use]
    pub const fn from_byte(b: u8) -> Option<Self> {
        match b {
            0x00 => Some(Self::Select),
            0x01 => Some(Self::Up),
            0x02 => Some(Self::Down),
            0x03 => Some(Self::Left),
            0x04 => Some(Self::Right),
            0x0D => Some(Self::Back),
            0x41 => Some(Self::VolumeUp),
            0x42 => Some(Self::VolumeDown),
            0x43 => Some(Self::Mute),
            0x44 => Some(Self::Play),
            0x45 => Some(Self::Stop),
            0x46 => Some(Self::Pause),
            _ => None,
        }
    }
}

/// Decoded HDMI-CEC bus frame (1..=16 bytes).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CecFrame {
    pub initiator: u8,
    pub destination: u8,
    pub opcode: Option<u8>,
    pub operands: Vec<u8>,
}

impl CecFrame {
    pub fn parse(raw: &[u8]) -> Option<Self> {
        let &hdr = raw.first()?;
        if raw.len() > 16 {
            return None;
        }
        Some(Self {
            initiator: hdr >> 4,
            destination: hdr & 0x0F,
            opcode: raw.get(1).copied(),
            operands: if raw.len() > 2 { raw[2..].to_vec() } else { Vec::new() },
        })
    }

    pub fn to_bytes(&self) -> Result<Vec<u8>> {
        if self.initiator > 0x0F || self.destination > 0x0F {
            bail!("HDMI-CEC logical addresses must be 0..=15");
        }
        if self.opcode.is_none() && !self.operands.is_empty() {
            bail!("HDMI-CEC frame with operands must specify an opcode");
        }
        if self.operands.len() > 14 {
            bail!("HDMI-CEC frame exceeds 16-byte maximum");
        }
        let mut out = Vec::with_capacity(2 + self.operands.len());
        out.push(((self.initiator & 0x0F) << 4) | (self.destination & 0x0F));
        if let Some(op) = self.opcode {
            out.push(op);
            out.extend_from_slice(&self.operands);
        }
        Ok(out)
    }

    pub fn user_control_key(&self) -> Option<CecUiCommand> {
        if self.opcode == Some(CEC_OP_USER_CONTROL_PRESSED) {
            self.operands.first().copied().and_then(CecUiCommand::from_byte)
        } else {
            None
        }
    }
}

// ── Pulse-Eight USB-CEC Serial Framing ───────────────────────────────────────
pub const PULSE8_MSGSTART: u8 = 0xFF;
pub const PULSE8_MSGEND: u8 = 0xFE;
pub const PULSE8_MSGESC: u8 = 0xFD;
pub const PULSE8_MSGOFFSET: u8 = 3;

pub const PULSE8_MSGCODE_PING: u8 = 0x01;
pub const PULSE8_MSGCODE_FRAME_START: u8 = 0x05;
pub const PULSE8_MSGCODE_FRAME_DATA: u8 = 0x06;
pub const PULSE8_MSGCODE_TRANSMIT: u8 = 0x0B;
pub const PULSE8_MSGCODE_TRANSMIT_EOM: u8 = 0x0C;
pub const PULSE8_MSGCODE_TRANSMIT_IDLETIME: u8 = 0x0D;
pub const PULSE8_MSGCODE_TRANSMIT_ACK_POLARITY: u8 = 0x0E;
pub const PULSE8_MSGCODE_SET_CONTROLLED: u8 = 0x18;
pub const PULSE8_FLAG_EOM: u8 = 0x80;

/// Wrap a raw Pulse-Eight command payload in `MSGSTART .. escaped .. MSGEND`.
pub fn pulse8_encode_packet(payload: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(payload.len() + 4);
    out.push(PULSE8_MSGSTART);
    for &b in payload {
        if b >= PULSE8_MSGESC {
            out.push(PULSE8_MSGESC);
            out.push(b - PULSE8_MSGOFFSET);
        } else {
            out.push(b);
        }
    }
    out.push(PULSE8_MSGEND);
    out
}

/// Unescape a Pulse-Eight wire packet (`MSGSTART .. MSGEND`) back into raw payload bytes.
pub fn pulse8_decode_packet(wire: &[u8]) -> Option<Vec<u8>> {
    if wire.len() < 2 || wire[0] != PULSE8_MSGSTART || *wire.last()? != PULSE8_MSGEND {
        return None;
    }
    let inner = &wire[1..wire.len() - 1];
    let mut out = Vec::with_capacity(inner.len());
    let mut i = 0;
    while i < inner.len() {
        let b = inner[i];
        if b == PULSE8_MSGSTART || b == PULSE8_MSGEND {
            return None;
        }
        if b == PULSE8_MSGESC {
            let escaped = *inner.get(i + 1)?;
            if !matches!(escaped, 0xFA..=0xFC) {
                return None;
            }
            out.push(escaped + PULSE8_MSGOFFSET);
            i += 2;
        } else {
            out.push(b);
            i += 1;
        }
    }
    Some(out)
}

/// Build the complete Pulse-Eight TX sequence for an HDMI-CEC frame (idle time,
/// ACK polarity, non-final `TRANSMIT` bytes, and final `TRANSMIT_EOM` byte).
pub fn pulse8_build_cec_tx(frame: &CecFrame, signal_free_time: u8) -> Result<Vec<Vec<u8>>> {
    let bytes = frame.to_bytes()?;
    let is_broadcast = u8::from(frame.destination == CEC_LOG_ADDR_BROADCAST);
    let mut pkts = Vec::with_capacity(bytes.len() + 2);
    pkts.push(pulse8_encode_packet(&[PULSE8_MSGCODE_TRANSMIT_IDLETIME, signal_free_time]));
    pkts.push(pulse8_encode_packet(&[PULSE8_MSGCODE_TRANSMIT_ACK_POLARITY, is_broadcast]));
    for (idx, &b) in bytes.iter().enumerate() {
        let code = if idx + 1 == bytes.len() {
            PULSE8_MSGCODE_TRANSMIT_EOM
        } else {
            PULSE8_MSGCODE_TRANSMIT
        };
        pkts.push(pulse8_encode_packet(&[code, b]));
    }
    Ok(pkts)
}

// ============================================================================
// 2. Universal IR Protocol Decoders (NEC / NECX, Philips RC-5, RC-6 MCE)
// ============================================================================

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum IrScancode {
    Nec { address: u8, command: u8 },
    NecExtended { address: u16, command: u8 },
    Rc5 { toggle: bool, address: u8, command: u8 },
    Rc6Mce { toggle: bool, command: u16 },
    Rc6Mode6A { vendor: u16, code: u16 },
}

/// Decode a 32-bit NEC / NECX IR frame (`[addr_lo, addr_hi_or_inv, cmd, inv_cmd]`).
pub fn decode_nec_bytes(raw: [u8; 4]) -> Option<IrScancode> {
    if raw[2] != !raw[3] {
        return None;
    }
    if raw[0] == !raw[1] {
        Some(IrScancode::Nec {
            address: raw[0],
            command: raw[2],
        })
    } else {
        Some(IrScancode::NecExtended {
            address: u16::from_le_bytes([raw[0], raw[1]]),
            command: raw[2],
        })
    }
}

/// Decode a 14-bit Philips RC-5 / RC-5X frame (`S1 S2 T A4..A0 C5..C0`).
pub fn decode_rc5_frame(bits14: u16) -> Option<IrScancode> {
    if (bits14 & !0x3FFF) != 0 || (bits14 & (1 << 13)) == 0 {
        return None; // 14-bit frame only; S1 start bit must be 1
    }
    let s2 = (bits14 & (1 << 12)) != 0;
    let toggle = (bits14 & (1 << 11)) != 0;
    let address = ((bits14 >> 6) & 0x1F) as u8;
    // In RC-5X, S2 == 0 sets command bit 6 (inverted).
    let cmd_hi = if s2 { 0 } else { 0x40 };
    let command = cmd_hi | ((bits14 & 0x3F) as u8);
    Some(IrScancode::Rc5 {
        toggle,
        address,
        command,
    })
}

/// Decode a 32-bit Philips RC-6 Mode 6A / Windows MCE scancode.
pub fn decode_rc6_mode6a(scancode: u32) -> IrScancode {
    let vendor = ((scancode >> 16) & 0xFFFF) as u16;
    if vendor == 0x800F {
        IrScancode::Rc6Mce {
            toggle: (scancode & 0x8000) != 0,
            command: (scancode & 0x7FFF) as u16,
        }
    } else {
        IrScancode::Rc6Mode6A {
            vendor,
            code: (scancode & 0xFFFF) as u16,
        }
    }
}

// ============================================================================
// 3. Apple IR USB Receiver (0x05AC:0x8240..=0x8243, 0x1440)
// ============================================================================

pub const VID_APPLE: u16 = 0x05AC;
pub const PID_APPLE_IR_1: u16 = 0x8240;
pub const PID_APPLE_IR_2: u16 = 0x8241;
pub const PID_APPLE_IR_4: u16 = 0x8242;
pub const PID_APPLE_IR_5: u16 = 0x8243;
pub const PID_APPLE_IR_ALT: u16 = 0x1440;

pub fn is_known_apple_ir(vid: u16, pid: u16) -> bool {
    vid == VID_APPLE
        && matches!(
            pid,
            PID_APPLE_IR_1 | PID_APPLE_IR_2 | PID_APPLE_IR_4 | PID_APPLE_IR_5 | PID_APPLE_IR_ALT
        )
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AppleIrEvent {
    Menu { pair_id: u8 },
    PlayPause { pair_id: u8 },
    Right { pair_id: u8 },
    Left { pair_id: u8 },
    Up { pair_id: u8 },
    Down { pair_id: u8 },
    Select { pair_id: u8 },
    Repeat,
    FlatBattery { pair_id: u8 },
}

/// Parse a 5-byte Apple IR USB HID input report (`0x25` key down/battery or `0x26` repeat).
pub fn parse_apple_ir_report(report: &[u8]) -> Option<AppleIrEvent> {
    if report.len() < 5 {
        return None;
    }
    if report[0] == 0x26 {
        return Some(AppleIrEvent::Repeat);
    }
    if report[0] != 0x25 || report[1] != 0x87 {
        return None;
    }
    if report[2] == 0xE0 {
        return Some(AppleIrEvent::FlatBattery { pair_id: report[3] });
    }
    if report[2] != 0xEE {
        return None;
    }
    let pair_id = report[3];
    let key_idx = (report[4] >> 1) & 0x0F;
    let two_pkt = (report[4] & 0x40) != 0;
    match (two_pkt, key_idx) {
        (false, 1) => Some(AppleIrEvent::Menu { pair_id }),
        (false, 2) => Some(AppleIrEvent::PlayPause { pair_id }),
        (false, 3) => Some(AppleIrEvent::Right { pair_id }),
        (false, 4) => Some(AppleIrEvent::Left { pair_id }),
        (false, 5) => Some(AppleIrEvent::Up { pair_id }),
        (false, 6) => Some(AppleIrEvent::Down { pair_id }),
        (true, 14) => Some(AppleIrEvent::Select { pair_id }),
        (true, 15) => Some(AppleIrEvent::PlayPause { pair_id }),
        _ => None,
    }
}

pub struct AppleIrBackend {
    transport: Arc<dyn Transport>,
}

impl AppleIrBackend {
    pub fn new(transport: Arc<dyn Transport>) -> Self {
        Self { transport }
    }

    pub fn poll_event(&self, timeout_ms: u32) -> Result<Option<AppleIrEvent>> {
        let wire = self.transport.wire_lock();
        let _wire = wire.as_ref().map(|w| w.acquire());
        let mut buf = [0u8; 8];
        let n = self.transport.read_input(&mut buf, timeout_ms)?.min(buf.len());
        let slice = crate::transport::hid_schema::strip_unnumbered_report_id(&buf[..n], 6);
        Ok(parse_apple_ir_report(slice))
    }
}

impl CapabilityBackend for AppleIrBackend {
    fn describe(&self) -> HardwareDescriptor {
        HardwareDescriptor {
            dialect: "apple-ir",
            name: Some("Apple IR Receiver".to_string()),
            capabilities: vec!["hid-input", "ir-remote", "media-control"],
            zones: Vec::new(),
        }
    }

    fn dialect(&self) -> &'static str {
        "apple-ir"
    }
}

// ============================================================================
// 4. Flirc USB IR & Logitech 2.4 GHz Presentation Clickers
// ============================================================================

pub const VID_FLIRC: u16 = 0x20A0;
pub const PID_FLIRC_SE: u16 = 0x0001;
pub const PID_FLIRC_V1: u16 = 0x0004;
pub const PID_FLIRC_V2: u16 = 0x0006;

pub const VID_LOGITECH_REMOTE: u16 = 0x046D;
pub const PID_LOGI_R400_R800_A: u16 = 0xC52D;
pub const PID_LOGI_R400_R800_B: u16 = 0xC538;
pub const PID_LOGI_R500: u16 = 0xC53E;
pub const PID_LOGI_SPOTLIGHT: u16 = 0xC540;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MediaRemoteKind {
    FlircIr,
    LogitechPresenter,
}

impl MediaRemoteKind {
    pub fn detect(vid: u16, pid: u16) -> Option<Self> {
        match (vid, pid) {
            (VID_FLIRC, PID_FLIRC_SE | PID_FLIRC_V1 | PID_FLIRC_V2) => Some(Self::FlircIr),
            (
                VID_LOGITECH_REMOTE,
                PID_LOGI_R400_R800_A | PID_LOGI_R400_R800_B | PID_LOGI_R500 | PID_LOGI_SPOTLIGHT,
            ) => Some(Self::LogitechPresenter),
            _ => None,
        }
    }

    pub const fn name(self) -> &'static str {
        match self {
            Self::FlircIr => "Flirc USB IR Receiver",
            Self::LogitechPresenter => "Logitech Wireless Presenter",
        }
    }
}

pub fn is_known_media_remote(vid: u16, pid: u16) -> bool {
    MediaRemoteKind::detect(vid, pid).is_some()
}

pub struct MediaRemoteBackend {
    transport: Arc<dyn Transport>,
    kind: MediaRemoteKind,
}

impl MediaRemoteBackend {
    pub fn new(transport: Arc<dyn Transport>, kind: MediaRemoteKind) -> Self {
        Self { transport, kind }
    }

    pub fn read_raw_report(&self, out: &mut [u8], timeout_ms: u32) -> Result<usize> {
        self.transport.read_input(out, timeout_ms)
    }
}

impl CapabilityBackend for MediaRemoteBackend {
    fn describe(&self) -> HardwareDescriptor {
        HardwareDescriptor {
            dialect: "media-remote",
            name: Some(self.kind.name().to_string()),
            capabilities: vec!["hid-input", "remote-control", "media-control"],
            zones: Vec::new(),
        }
    }

    fn dialect(&self) -> &'static str {
        "media-remote"
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pulse8_cec_escaping_and_frame_codec_roundtrip() {
        let payload = [PULSE8_MSGCODE_TRANSMIT, 0xFD, 0xFE, 0xFF, 0x44];
        let wire = pulse8_encode_packet(&payload);
        assert_eq!(wire[0], PULSE8_MSGSTART);
        assert_eq!(*wire.last().unwrap(), PULSE8_MSGEND);
        assert_eq!(pulse8_decode_packet(&wire).unwrap(), payload);

        let frame = CecFrame::parse(&[0x04, CEC_OP_USER_CONTROL_PRESSED, 0x41]).unwrap();
        assert_eq!((frame.initiator, frame.destination), (CEC_LOG_ADDR_TV, CEC_LOG_ADDR_PLAYBACK_1));
        assert_eq!(frame.user_control_key(), Some(CecUiCommand::VolumeUp));
        let tx = pulse8_build_cec_tx(&frame, 5).unwrap();
        assert_eq!(tx.len(), 5);

        // Reject unescaped framing bytes & invalid escape targets
        assert!(pulse8_decode_packet(&[0xFF, 0x05, 0xFF, 0xFE]).is_none());
        assert!(pulse8_decode_packet(&[0xFF, 0xFD, 0x05, 0xFE]).is_none());
        let bad_cec = CecFrame { initiator: 0, destination: 4, opcode: None, operands: vec![1] };
        assert!(bad_cec.to_bytes().is_err());
    }

    #[test]
    fn ir_decoders_and_apple_ir_match_specs() {
        assert_eq!(
            decode_nec_bytes([0x04, 0xFB, 0x08, 0xF7]),
            Some(IrScancode::Nec { address: 0x04, command: 0x08 })
        );
        assert_eq!(
            decode_nec_bytes([0x10, 0x20, 0x08, 0xF7]),
            Some(IrScancode::NecExtended { address: 0x2010, command: 0x08 })
        );
        assert_eq!(decode_nec_bytes([0x04, 0xFB, 0x08, 0x00]), None);

        // RC-5: S1=1, S2=1, T=1, addr=0x05, cmd=0x0C
        let rc5 = (1 << 13) | (1 << 12) | (1 << 11) | (0x05 << 6) | 0x0C;
        assert_eq!(
            decode_rc5_frame(rc5),
            Some(IrScancode::Rc5 { toggle: true, address: 0x05, command: 0x0C })
        );
        assert_eq!(
            decode_rc6_mode6a(0x800F_840C),
            IrScancode::Rc6Mce { toggle: true, command: 0x040C }
        );

        assert_eq!(
            parse_apple_ir_report(&[0x25, 0x87, 0xEE, 0xCA, 0x5C]),
            Some(AppleIrEvent::Select { pair_id: 0xCA })
        );
        assert_eq!(
            parse_apple_ir_report(&[0x26, 0x00, 0x00, 0x00, 0x00]),
            Some(AppleIrEvent::Repeat)
        );
    }

    #[test]
    fn cec_rejects_out_of_range_addresses_and_rc5_rejects_upper_bits() {
        let bad = CecFrame { initiator: 0x10, destination: 0x00, opcode: None, operands: vec![] };
        assert!(bad.to_bytes().is_err());
        assert!(decode_rc5_frame(0xF000).is_none());
    }
}
