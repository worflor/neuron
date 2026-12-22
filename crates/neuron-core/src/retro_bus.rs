// SPDX-FileCopyrightText: 2026 Woflo Labs
// SPDX-License-Identifier: GPL-3.0-or-later
// Additional permission: Neuron-Woflo exception; see repository-root LICENSE.md.

//! Legacy bus codecs and zero-bloatware trackball drivers:
//! - **PS/2 Keyboard Scan Code Set 2** state machine (`0xE0` extended, `0xF0` break,
//!   8-byte Pause/Break) plus host command builders (`0xED` LEDs, `0xF3` typematic).
//! - **PS/2 Mouse / IntelliMouse / IntelliMouse Explorer / IBM TrackPoint**:
//!   standard 3-byte, 4-byte wheel (`200,100,80 -> 0x03`), 4-byte 5-button + H/V scroll
//!   (`200,200,80 -> 0x04`), and TrackPoint `0xE2` extended register commands.
//! - **RS-232 Serial Mice (DB-9 / USB-Serial)**: Microsoft 3-byte 7N1 (`1200 bps`),
//!   Logitech 4th-byte middle button, and Mouse Systems (MSC) 5-byte 8N1 (`0x80..=0x87`).
//! - **Classic USB HID Trackballs**: Kensington (`0x047D`: Expert Mouse, SlimBlade,
//!   Orbit) and Elecom (`0x056E`: EX-G, DEFT, HUGE, DEFT Pro, EX-G Pro), including
//!   the 8-button HID report descriptor fixup exposing Fn1/Fn2/Fn3 without vendor software.

use std::sync::Arc;

use anyhow::Result;

use crate::facet::{CapabilityBackend, HardwareDescriptor};
use crate::transport::Transport;

// ============================================================================
// 1. PS/2 Keyboard Scan Code Set 2 State Machine & Host Commands
// ============================================================================

pub const PS2_KBD_CMD_SET_LEDS: u8 = 0xED;
pub const PS2_KBD_CMD_ECHO: u8 = 0xEE;
pub const PS2_KBD_CMD_SCANCODE_SET: u8 = 0xF0;
pub const PS2_KBD_CMD_READ_ID: u8 = 0xF2;
pub const PS2_KBD_CMD_TYPEMATIC: u8 = 0xF3;
pub const PS2_KBD_CMD_ENABLE: u8 = 0xF4;
pub const PS2_KBD_CMD_DISABLE: u8 = 0xF5;
pub const PS2_KBD_CMD_RESET: u8 = 0xFF;
pub const PS2_RESP_ACK: u8 = 0xFA;
pub const PS2_RESP_RESEND: u8 = 0xFE;

/// Exact 8-byte Set 2 Pause/Break sequence (self-releasing; no separate break code).
pub const PS2_SET2_PAUSE_SEQ: [u8; 8] = [0xE1, 0x14, 0x77, 0xE1, 0xF0, 0x14, 0xF0, 0x77];

/// Build PS/2 keyboard `0xED` LED command `[0xED, mask]` (bit 0 Scroll, bit 1 Num, bit 2 Caps).
pub const fn ps2_kbd_led_cmd(scroll_lock: bool, num_lock: bool, caps_lock: bool) -> [u8; 2] {
    let mask = (scroll_lock as u8) | ((num_lock as u8) << 1) | ((caps_lock as u8) << 2);
    [PS2_KBD_CMD_SET_LEDS, mask]
}

/// Build PS/2 keyboard `0xF3` typematic command (`delay_quarter_sec`: `0..=3` = 250..1000 ms,
/// `rate_code`: `0x00` = 30.0 cps down to `0x1F` = 2.0 cps).
pub const fn ps2_kbd_typematic_cmd(delay_quarter_sec: u8, rate_code: u8) -> [u8; 2] {
    let byte = ((delay_quarter_sec & 0x03) << 5) | (rate_code & 0x1F);
    [PS2_KBD_CMD_TYPEMATIC, byte]
}

/// Decoded PS/2 Scan Code Set 2 key event.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Ps2KeyEvent {
    pub code: u8,
    pub extended: bool,
    pub pressed: bool,
    pub is_pause: bool,
}

/// Zero-allocation streaming decoder for PS/2 Keyboard Scan Code Set 2.
#[derive(Debug, Default, Clone)]
pub struct Ps2Set2Decoder {
    extended: bool,
    release: bool,
    pause_pos: usize,
}

impl Ps2Set2Decoder {
    pub const fn new() -> Self {
        Self {
            extended: false,
            release: false,
            pause_pos: 0,
        }
    }

    /// Feed a single byte from a PS/2 keyboard stream (or PS/2-to-USB raw bridge).
    pub fn push_byte(&mut self, byte: u8) -> Option<Ps2KeyEvent> {
        if self.pause_pos > 0 || byte == 0xE1 {
            if self.pause_pos == 0 {
                self.extended = false;
                self.release = false;
            }
            if byte == PS2_SET2_PAUSE_SEQ[self.pause_pos] {
                self.pause_pos += 1;
                if self.pause_pos == PS2_SET2_PAUSE_SEQ.len() {
                    self.pause_pos = 0;
                    self.extended = false;
                    self.release = false;
                    return Some(Ps2KeyEvent {
                        code: 0x77,
                        extended: false,
                        pressed: true,
                        is_pause: true,
                    });
                }
                return None;
            }
            if byte == 0xE1 {
                self.pause_pos = 1;
                self.extended = false;
                self.release = false;
                return None;
            }
            self.pause_pos = 0;
        }

        match byte {
            0xE0 => {
                self.extended = true;
                self.release = false;
                None
            }
            0xF0 => {
                self.release = true;
                None
            }
            code => {
                let ev = Ps2KeyEvent {
                    code,
                    extended: self.extended,
                    pressed: !self.release,
                    is_pause: false,
                };
                self.extended = false;
                self.release = false;
                Some(ev)
            }
        }
    }
}

// ============================================================================
// 2. PS/2 Mouse, IntelliMouse, IntelliMouse Explorer & IBM TrackPoint
// ============================================================================

/// IntelliMouse 4-byte wheel knock sequence (`Set Sample Rate` 200, 100, 80, then `Get ID`).
pub const PS2_MOUSE_KNOCK_INTELLIMOUSE: [u8; 7] = [0xF3, 200, 0xF3, 100, 0xF3, 80, 0xF2];
/// IntelliMouse Explorer 5-button knock sequence (`Set Sample Rate` 200, 200, 80, then `Get ID`).
pub const PS2_MOUSE_KNOCK_EXPLORER: [u8; 7] = [0xF3, 200, 0xF3, 200, 0xF3, 80, 0xF2];

/// IBM TrackPoint extended command prefix & key registers.
pub const TRACKPOINT_CMD_PREFIX: u8 = 0xE2;
pub const TRACKPOINT_CMD_READ_ID: u8 = 0xE1;
pub const TRACKPOINT_REG_SENSITIVITY: u8 = 0x4A;
pub const TRACKPOINT_REG_MIDDLE_BTN: u8 = 0x4C;
pub const TRACKPOINT_REG_INERTIA: u8 = 0x4D;
pub const TRACKPOINT_REG_TOGGLE_PTS: u8 = 0x2C;
pub const TRACKPOINT_MASK_PTS_ON: u8 = 0x01;

/// Build an IBM TrackPoint register write sequence (`[0xE2, 0x81, reg, value]`).
pub const fn trackpoint_write_reg_cmd(reg: u8, value: u8) -> [u8; 4] {
    [TRACKPOINT_CMD_PREFIX, 0x81, reg, value]
}

/// Active PS/2 mouse protocol mode (identified by `0xF2` Device ID).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Ps2MouseMode {
    /// Device ID `0x00`: 3-byte standard packet.
    Standard3Byte,
    /// Device ID `0x03`: 4-byte IntelliMouse with signed 8-bit wheel.
    IntelliMouse4Byte,
    /// Device ID `0x04`: 4-byte IntelliMouse Explorer with 4-bit wheel + Btn4/Btn5.
    Explorer5Button,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Ps2MousePacket {
    pub dx: i16,
    pub dy: i16,
    pub wheel_v: i8,
    pub wheel_h: i8,
    pub left: bool,
    pub right: bool,
    pub middle: bool,
    pub btn4: bool,
    pub btn5: bool,
    pub x_overflow: bool,
    pub y_overflow: bool,
}

/// Parse a 3-byte or 4-byte PS/2 mouse packet (rejects packets missing the always-1 sync bit).
pub fn parse_ps2_mouse_packet(mode: Ps2MouseMode, pkt: &[u8]) -> Option<Ps2MousePacket> {
    let needed = match mode {
        Ps2MouseMode::Standard3Byte => 3,
        Ps2MouseMode::IntelliMouse4Byte | Ps2MouseMode::Explorer5Button => 4,
    };
    if pkt.len() < needed || (pkt[0] & 0x08) == 0 {
        return None;
    }
    let flags = pkt[0];
    let dx = i16::from(pkt[1]) - if (flags & 0x10) != 0 { 0x100 } else { 0 };
    let dy = i16::from(pkt[2]) - if (flags & 0x20) != 0 { 0x100 } else { 0 };
    let (wheel_v, wheel_h, btn4, btn5) = match mode {
        Ps2MouseMode::Standard3Byte => (0, 0, false, false),
        Ps2MouseMode::IntelliMouse4Byte => (pkt[3] as i8, 0, false, false),
        Ps2MouseMode::Explorer5Button => {
            let z4 = pkt[3] & 0x0F;
            let signed = if (z4 & 0x08) != 0 { (z4 | 0xF0) as i8 } else { z4 as i8 };
            (signed, 0, (pkt[3] & 0x10) != 0, (pkt[3] & 0x20) != 0)
        }
    };
    Some(Ps2MousePacket {
        dx,
        dy,
        wheel_v,
        wheel_h,
        left: (flags & 0x01) != 0,
        right: (flags & 0x02) != 0,
        middle: (flags & 0x04) != 0,
        btn4,
        btn5,
        x_overflow: (flags & 0x40) != 0,
        y_overflow: (flags & 0x80) != 0,
    })
}

// ============================================================================
// 3. RS-232 Serial Mice (Microsoft 7N1 & Mouse Systems 8N1)
// ============================================================================

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SerialMousePacket {
    pub dx: i16,
    pub dy: i16,
    pub left: bool,
    pub middle: bool,
    pub right: bool,
}

/// Streaming decoder for Microsoft 3-byte (7N1 @ 1200 baud) + Logitech 4th-byte serial mice.
#[derive(Debug, Default, Clone)]
pub struct MicrosoftSerialMouseDecoder {
    buf: [u8; 3],
    count: usize,
    middle: bool,
}

impl MicrosoftSerialMouseDecoder {
    pub const fn new() -> Self {
        Self {
            buf: [0; 3],
            count: 0,
            middle: false,
        }
    }

    pub fn push_byte(&mut self, raw: u8) -> Option<SerialMousePacket> {
        let data = raw & 0x7F;
        if (data & 0x40) != 0 {
            self.buf[0] = data;
            self.count = 1;
            return None;
        }
        match self.count {
            0 => None,
            1 => {
                self.buf[1] = data;
                self.count = 2;
                None
            }
            2 => {
                self.buf[2] = data;
                self.count = 3;
                let dx = (((self.buf[0] << 6) & 0xC0) | (self.buf[1] & 0x3F)) as i8;
                let dy = (((self.buf[0] << 4) & 0xC0) | (self.buf[2] & 0x3F)) as i8;
                Some(SerialMousePacket {
                    dx: i16::from(dx),
                    dy: i16::from(dy),
                    left: (self.buf[0] & 0x20) != 0,
                    middle: self.middle,
                    right: (self.buf[0] & 0x10) != 0,
                })
            }
            _ => {
                // Optional Logitech 4th byte: bit 5 = middle button state.
                self.middle = (data & 0x20) != 0;
                self.count = 0;
                Some(SerialMousePacket {
                    dx: 0,
                    dy: 0,
                    left: (self.buf[0] & 0x20) != 0,
                    middle: self.middle,
                    right: (self.buf[0] & 0x10) != 0,
                })
            }
        }
    }
}

/// Streaming decoder for Mouse Systems / Sun 5-byte (8N1 @ 1200 baud) serial mice.
#[derive(Debug, Default, Clone)]
pub struct MouseSystemsSerialDecoder {
    buf: [u8; 5],
    count: usize,
}

impl MouseSystemsSerialDecoder {
    pub const fn new() -> Self {
        Self {
            buf: [0; 5],
            count: 0,
        }
    }

    pub fn push_byte(&mut self, data: u8) -> Option<SerialMousePacket> {
        if self.count == 0 {
            if (data & 0xF8) != 0x80 {
                return None;
            }
            self.buf[0] = data;
            self.count = 1;
            return None;
        }
        self.buf[self.count] = data;
        self.count += 1;
        if self.count < 5 {
            return None;
        }
        self.count = 0;
        let dx = i16::from(self.buf[1] as i8) + i16::from(self.buf[3] as i8);
        let dy = -(i16::from(self.buf[2] as i8) + i16::from(self.buf[4] as i8));
        Some(SerialMousePacket {
            dx,
            dy,
            left: (self.buf[0] & 0x04) == 0,
            middle: (self.buf[0] & 0x02) == 0,
            right: (self.buf[0] & 0x01) == 0,
        })
    }
}

// ============================================================================
// 4. Classic USB HID Trackballs (Kensington & Elecom Zero-Bloatware Rescue)
// ============================================================================

pub const VID_KENSINGTON: u16 = 0x047D;
pub const PID_KENSINGTON_ORBIT_MAC: u16 = 0x1009;
pub const PID_KENSINGTON_EXPERT_WIRED: u16 = 0x1020;
pub const PID_KENSINGTON_SLIMBLADE: u16 = 0x2041;
pub const PID_KENSINGTON_ORBIT_SCROLL: u16 = 0x2048;
pub const PID_KENSINGTON_EXPERT_WIRELESS: u16 = 0x8018;

pub const VID_ELECOM: u16 = 0x056E;
pub const PID_ELECOM_EXG_WIRED: u16 = 0x00FB;
pub const PID_ELECOM_EXG_WIRELESS: u16 = 0x00FC;
pub const PID_ELECOM_EXG_LEFT: u16 = 0x00FD;
pub const PID_ELECOM_DEFT_WIRED: u16 = 0x00FE;
pub const PID_ELECOM_DEFT_WIRELESS: u16 = 0x00FF;
pub const PID_ELECOM_HUGE_WIRED: u16 = 0x010C;
pub const PID_ELECOM_HUGE_WIRELESS: u16 = 0x010D;
pub const PID_ELECOM_EXG_PRO_WIRELESS: u16 = 0x0129;
pub const PID_ELECOM_EXG_PRO_BT: u16 = 0x0130;
pub const PID_ELECOM_DEFT_PRO_WIRED: u16 = 0x0131;
pub const PID_ELECOM_DEFT_PRO_WIRELESS: u16 = 0x0132;
pub const PID_ELECOM_DEFT_PRO_BT: u16 = 0x0133;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ClassicTrackballModel {
    KensingtonExpertWired,
    KensingtonExpertWireless,
    KensingtonSlimBlade,
    KensingtonOrbitScroll,
    KensingtonOrbitMac,
    ElecomExG { buttons: u8 },
    ElecomDeft { buttons: u8 },
    ElecomHuge,
    ElecomDeftPro,
    ElecomExGPro,
}

impl ClassicTrackballModel {
    pub fn detect(vid: u16, pid: u16) -> Option<Self> {
        match (vid, pid) {
            (VID_KENSINGTON, PID_KENSINGTON_EXPERT_WIRED) => Some(Self::KensingtonExpertWired),
            (VID_KENSINGTON, PID_KENSINGTON_EXPERT_WIRELESS) => {
                Some(Self::KensingtonExpertWireless)
            }
            (VID_KENSINGTON, PID_KENSINGTON_SLIMBLADE) => Some(Self::KensingtonSlimBlade),
            (VID_KENSINGTON, PID_KENSINGTON_ORBIT_SCROLL) => Some(Self::KensingtonOrbitScroll),
            (VID_KENSINGTON, PID_KENSINGTON_ORBIT_MAC) => Some(Self::KensingtonOrbitMac),
            (VID_ELECOM, PID_ELECOM_EXG_WIRED | PID_ELECOM_EXG_WIRELESS | PID_ELECOM_EXG_LEFT) => {
                Some(Self::ElecomExG { buttons: 6 })
            }
            (VID_ELECOM, PID_ELECOM_DEFT_WIRED | PID_ELECOM_DEFT_WIRELESS) => {
                Some(Self::ElecomDeft { buttons: 8 })
            }
            (VID_ELECOM, PID_ELECOM_HUGE_WIRED | PID_ELECOM_HUGE_WIRELESS) => Some(Self::ElecomHuge),
            (
                VID_ELECOM,
                PID_ELECOM_DEFT_PRO_WIRED | PID_ELECOM_DEFT_PRO_WIRELESS | PID_ELECOM_DEFT_PRO_BT,
            ) => Some(Self::ElecomDeftPro),
            (VID_ELECOM, PID_ELECOM_EXG_PRO_WIRELESS | PID_ELECOM_EXG_PRO_BT) => {
                Some(Self::ElecomExGPro)
            }
            _ => None,
        }
    }

    pub const fn expected_buttons(self) -> u8 {
        match self {
            Self::KensingtonOrbitScroll | Self::KensingtonOrbitMac => 2,
            Self::KensingtonExpertWired
            | Self::KensingtonExpertWireless
            | Self::KensingtonSlimBlade => 4,
            Self::ElecomExG { buttons } | Self::ElecomDeft { buttons } => buttons,
            Self::ElecomHuge | Self::ElecomDeftPro | Self::ElecomExGPro => 8,
        }
    }

    pub const fn name(self) -> &'static str {
        match self {
            Self::KensingtonExpertWired => "Kensington Expert Mouse (Wired)",
            Self::KensingtonExpertWireless => "Kensington Expert Mouse (Wireless)",
            Self::KensingtonSlimBlade => "Kensington SlimBlade Trackball",
            Self::KensingtonOrbitScroll => "Kensington Orbit with Scroll Ring",
            Self::KensingtonOrbitMac => "Kensington Orbit Trackball",
            Self::ElecomExG { .. } => "Elecom EX-G Trackball",
            Self::ElecomDeft { .. } => "Elecom DEFT Trackball",
            Self::ElecomHuge => "Elecom HUGE Trackball",
            Self::ElecomDeftPro => "Elecom DEFT Pro Trackball",
            Self::ElecomExGPro => "Elecom EX-G Pro Trackball",
        }
    }
}

pub fn is_known_classic_trackball(vid: u16, pid: u16) -> bool {
    ClassicTrackballModel::detect(vid, pid).is_some()
}

/// Patch an Elecom HID report descriptor in-place so hidden Fn1/Fn2/Fn3 padding bits
/// become first-class button usages (`1..=nbuttons`, max 8). Returns `true` if patched.
pub fn patch_elecom_descriptor(rdesc: &mut [u8], nbuttons: u8) -> bool {
    if nbuttons == 0 || nbuttons > 8 || rdesc.len() < 32 {
        return false;
    }
    let n = nbuttons;
    if rdesc[12] == 0x95
        && rdesc[13] < n
        && rdesc[14] == 0x75
        && rdesc[15] == 0x01
        && rdesc[20] == 0x29
        && rdesc[21] == rdesc[13]
        && rdesc[28] == 0x95
        && rdesc[29] == 0x01
        && rdesc[30] == 0x75
        && rdesc[31] == 8 - rdesc[13]
    {
        rdesc[13] = n;
        rdesc[21] = n;
        rdesc[31] = 8 - n;
        return true;
    }
    false
}

pub struct TrackballBackend {
    transport: Arc<dyn Transport>,
    model: ClassicTrackballModel,
}

impl TrackballBackend {
    pub fn new(transport: Arc<dyn Transport>, model: ClassicTrackballModel) -> Self {
        Self { transport, model }
    }

    /// Read a raw HID packet (exposing all 8 Elecom buttons including Fn1/Fn2/Fn3 directly).
    pub fn read_raw_packet(&self, out: &mut [u8], timeout_ms: u32) -> Result<usize> {
        self.transport.read_input(out, timeout_ms)
    }
}

impl CapabilityBackend for TrackballBackend {
    fn describe(&self) -> HardwareDescriptor {
        let mut caps = vec!["hid-input", "trackball"];
        if self.model.expected_buttons() >= 6 {
            caps.push("elecom-fn-buttons");
        }
        if matches!(self.model, ClassicTrackballModel::KensingtonSlimBlade) {
            caps.push("twist-scroll");
        }
        HardwareDescriptor {
            dialect: "classic-trackball",
            name: Some(self.model.name().to_string()),
            capabilities: caps,
            zones: Vec::new(),
        }
    }

    fn dialect(&self) -> &'static str {
        "classic-trackball"
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ps2_set2_and_mouse_decoders_handle_extended_pause_and_explorer() {
        let mut kbd = Ps2Set2Decoder::new();
        assert_eq!(kbd.push_byte(0x1C), Some(Ps2KeyEvent { code: 0x1C, extended: false, pressed: true, is_pause: false }));
        assert_eq!(kbd.push_byte(0xE0), None);
        assert_eq!(kbd.push_byte(0xF0), None);
        assert_eq!(kbd.push_byte(0x75), Some(Ps2KeyEvent { code: 0x75, extended: true, pressed: false, is_pause: false }));
        for &b in &PS2_SET2_PAUSE_SEQ[..7] {
            assert_eq!(kbd.push_byte(b), None);
        }
        assert!(kbd.push_byte(PS2_SET2_PAUSE_SEQ[7]).unwrap().is_pause);

        let exp = parse_ps2_mouse_packet(Ps2MouseMode::Explorer5Button, &[0x19, 0xFC, 0x05, 0x3F]).unwrap();
        assert_eq!((exp.dx, exp.dy, exp.wheel_v), (-4, 5, -1));
        assert!(exp.left && exp.btn4 && exp.btn5);
    }

    #[test]
    fn rs232_microsoft_and_msc_serial_mice_resync_and_decode() {
        let mut ms = MicrosoftSerialMouseDecoder::new();
        assert_eq!(ms.push_byte(0x01), None); // garbage before sync ignored
        assert_eq!(ms.push_byte(0x60), None); // sync + left button
        assert_eq!(ms.push_byte(0x0A), None); // dx = +10
        let p = ms.push_byte(0x05).unwrap();  // dy = +5
        assert_eq!((p.dx, p.dy, p.left, p.right), (10, 5, true, false));
        let mid = ms.push_byte(0x20).unwrap(); // Logitech 4th byte middle button
        assert!(mid.middle);

        let mut msc = MouseSystemsSerialDecoder::new();
        assert_eq!(msc.push_byte(0x00), None);
        assert_eq!(msc.push_byte(0x83), None); // left pressed (bit 2 == 0)
        assert_eq!(msc.push_byte(4), None);
        assert_eq!(msc.push_byte(2), None);
        assert_eq!(msc.push_byte(6), None);
        let p2 = msc.push_byte(3).unwrap();
        assert_eq!((p2.dx, p2.dy, p2.left, p2.middle, p2.right), (10, -5, true, false, false));
    }

    #[test]
    fn elecom_descriptor_patch_exposes_all_8_buttons() {
        let mut desc = [0u8; 32];
        desc[12] = 0x95;
        desc[13] = 5;
        desc[14] = 0x75;
        desc[15] = 0x01;
        desc[20] = 0x29;
        desc[21] = 5;
        desc[28] = 0x95;
        desc[29] = 0x01;
        desc[30] = 0x75;
        desc[31] = 3;
        assert!(patch_elecom_descriptor(&mut desc, 8));
        assert_eq!((desc[13], desc[21], desc[31]), (8, 8, 0));
        assert!(!patch_elecom_descriptor(&mut desc, 0));
        assert!(!patch_elecom_descriptor(&mut desc, 8)); // already >= 8

        // Interrupted PS/2 Pause/Break restarts cleanly on second 0xE1 without emitting bogus 0xE1
        let mut kbd = Ps2Set2Decoder::new();
        assert_eq!(kbd.push_byte(0xE0), None); // stale prefix before Pause
        assert_eq!(kbd.push_byte(0xE1), None);
        assert_eq!(kbd.push_byte(0x14), None);
        // Interrupted by a fresh 0xE1 sequence:
        for &b in &PS2_SET2_PAUSE_SEQ[..7] {
            assert_eq!(kbd.push_byte(b), None);
        }
        assert!(kbd.push_byte(PS2_SET2_PAUSE_SEQ[7]).unwrap().is_pause);
    }

    #[test]
    fn ps2_set2_e0_clears_stale_release_flag() {
        let mut dec = Ps2Set2Decoder::new();
        // Stray 0xF0 followed by 0xE0 0x75 (Up Arrow make) must emit pressed=true
        assert!(dec.push_byte(0xF0).is_none());
        assert!(dec.push_byte(0xE0).is_none());
        let ev = dec.push_byte(0x75).unwrap();
        assert!(ev.extended);
        assert!(ev.pressed);
    }
}
