// SPDX-FileCopyrightText: 2026 Woflo Labs
// SPDX-License-Identifier: GPL-3.0-or-later
// Additional permission: Neuron-Woflo exception; see repository-root LICENSE.md.

//! TourBox Neo / Lite / Elite creator controller wire protocol.
//!
//! Verified against `AndyCappDev/tuxbox` and `jasonrohrer/tourBoxEliteLinuxDriver`:
//! - **USB VID:PID**: Elite / Elite Plus (`0xC251:0x2005`, CDC-ACM 115200 baud / vendor bulk
//!   `EP_OUT 0x02`, `EP_IN 0x82`), Neo (`0x2E3C:0x5740`).
//! - **BLE GATT (Elite)**: Service `0000fff0-0000-1000-8000-00805f9b34fb`, Notify `fff1`, Write `fff2`.
//! - **Unlock handshake**: 8-byte `55 00 07 88 94 00 1a fe` → 26-byte reply starting with `0x07`
//!   (packets `>= 20` bytes are discarded as handshake replies so trailing `0x00` bytes never emit
//!   phantom `Tall` presses).
//! - **94-byte Haptic Detent Setup Frame**: `b5 00 5d 04` + 45 `(haptic_byte, id_byte)` pairs +
//!   `fe`, automatically chunkable into 5 BLE 20-byte MTU writes (`20 + 20 + 20 + 20 + 14`).
//! - **1-byte Input Events**: all 14 buttons (`bit 7 = 0x80` release) and 3 rotaries (`Knob`,
//!   `Scroll`, `Dial` with `bit 6 = 0x40` CW/Up and optional `bit 7` stop codes).

pub const VID_TOURBOX_ELITE: u16 = 0xC251;
pub const PID_TOURBOX_ELITE: u16 = 0x2005;
pub const VID_TOURBOX_NEO: u16 = 0x2E3C;
pub const PID_TOURBOX_NEO: u16 = 0x5740;

pub const TOURBOX_BLE_SERVICE_UUID: &str = "0000fff0-0000-1000-8000-00805f9b34fb";
pub const TOURBOX_BLE_NOTIFY_UUID: &str = "0000fff1-0000-1000-8000-00805f9b34fb";
pub const TOURBOX_BLE_WRITE_UUID: &str = "0000fff2-0000-1000-8000-00805f9b34fb";

/// 8-byte application-layer unlock command required before TourBox emits input events.
pub const TOURBOX_UNLOCK_CMD: [u8; 8] = [0x55, 0x00, 0x07, 0x88, 0x94, 0x00, 0x1A, 0xFE];

/// Exact 94-byte all-haptics-off setup frame (verified identically across `tuxbox` & `tourBoxEliteDriver.c`).
const TOURBOX_CONFIG_TEMPLATE: [u8; 94] = [
    0xB5, 0x00, 0x5D, 0x04, 0x00, 0x05, 0x00, 0x06, 0x00, 0x07, 0x00, 0x08, 0x00, 0x09, 0x00, 0x0B, 0x00, 0x0C, 0x00, 0x0D,
    0x00, 0x0E, 0x00, 0x0F, 0x00, 0x26, 0x00, 0x27, 0x00, 0x28, 0x00, 0x29, 0x00, 0x3B, 0x00, 0x3C, 0x00, 0x3D, 0x00, 0x3E,
    0x00, 0x3F, 0x00, 0x40, 0x00, 0x41, 0x00, 0x42, 0x00, 0x43, 0x00, 0x44, 0x00, 0x45, 0x00, 0x46, 0x00, 0x47, 0x00, 0x48,
    0x00, 0x49, 0x00, 0x4A, 0x00, 0x4B, 0x00, 0x4C, 0x00, 0x4D, 0x00, 0x4E, 0x00, 0x4F, 0x00, 0x50, 0x00, 0x51, 0x00, 0x52,
    0x00, 0x53, 0x00, 0x54, 0x00, 0xA8, 0x00, 0xA9, 0x00, 0xAA, 0x00, 0xAB, 0x00, 0xFE,
];

/// Physical TourBox push buttons.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
#[repr(u8)]
pub enum TourBoxButton {
    Tall = 0x00,
    Side = 0x01,
    Top = 0x02,
    Short = 0x03,
    ScrollPress = 0x0A,
    Up = 0x10,
    Down = 0x11,
    Left = 0x12,
    Right = 0x13,
    C1 = 0x22,
    C2 = 0x23,
    Tour = 0x2A,
    KnobPress = 0x37,
    DialPress = 0x38,
}

/// Physical TourBox rotary encoders.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
#[repr(u8)]
pub enum TourBoxRotary {
    Knob = 0x04,
    Scroll = 0x09,
    Dial = 0x0F,
}

/// Decoded TourBox input event.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TourBoxEvent {
    Button { button: TourBoxButton, pressed: bool },
    /// `delta`: `+1` for CW / Up, `-1` for CCW / Down.
    Rotate { rotary: TourBoxRotary, delta: i8 },
    /// Rotary stop/release event emitted on some firmware revisions (`bit 7` set).
    RotateStop { rotary: TourBoxRotary, cw: bool },
}

/// TourBox Elite haptic detent strength (bits 2..3).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
#[repr(u8)]
pub enum HapticStrength {
    #[default]
    Off = 0x00,
    Weak = 0x04,
    Strong = 0x08,
}

/// TourBox Elite haptic detent spacing / speed (bits 0..1).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
#[repr(u8)]
pub enum HapticSpeed {
    #[default]
    Fast = 0x00,
    Medium = 0x01,
    Slow = 0x02,
}

/// Combined haptic detent setting for one rotary encoder.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct RotaryHaptic {
    pub strength: HapticStrength,
    pub speed: HapticSpeed,
}

impl RotaryHaptic {
    #[must_use]
    pub const fn wire_byte(self) -> u8 {
        match self.strength {
            HapticStrength::Off => 0x00,
            _ => (self.strength as u8) | (self.speed as u8),
        }
    }
}

/// Check if `(vid, pid)` matches TourBox Elite or Neo USB hardware.
#[must_use]
pub const fn is_tourbox_usb(vid: u16, pid: u16) -> bool {
    (vid == VID_TOURBOX_ELITE && pid == PID_TOURBOX_ELITE)
        || (vid == VID_TOURBOX_NEO && pid == PID_TOURBOX_NEO)
}

/// Validate a 26-byte TourBox unlock handshake reply (`len >= 20 && reply[0] == 0x07`).
#[must_use]
pub fn is_valid_unlock_reply(reply: &[u8]) -> bool {
    reply.len() >= 20 && reply[0] == 0x07
}

/// Build the 94-byte TourBox Elite haptic configuration frame for the 3 base rotaries
/// (Knob at offset `4`, Scroll at offset `14`, Dial at offset `24`; modifier slots default to base).
#[must_use]
pub fn build_haptic_config_frame(
    knob: RotaryHaptic,
    scroll: RotaryHaptic,
    dial: RotaryHaptic,
) -> [u8; 94] {
    let mut frame = TOURBOX_CONFIG_TEMPLATE;
    // Knob base + 14 modifier slots
    for offset in [4usize, 6, 8, 10, 12, 34, 36, 38, 40, 42, 44, 46, 48, 50, 52] {
        frame[offset] = knob.wire_byte();
    }
    // Scroll base + 14 modifier slots
    for offset in [14usize, 16, 18, 20, 22, 26, 28, 30, 32, 54, 56, 58, 60, 62, 64] {
        frame[offset] = scroll.wire_byte();
    }
    // Dial base + 14 modifier slots
    for offset in [24usize, 66, 68, 70, 72, 74, 76, 78, 80, 82, 84, 86, 88, 90, 92] {
        frame[offset] = dial.wire_byte();
    }
    frame
}

/// Split a 94-byte TourBox config frame into the 5 BLE 20-byte MTU write chunks (`20+20+20+20+14`).
#[must_use]
pub fn split_ble_config_chunks(frame: &[u8; 94]) -> [&[u8]; 5] {
    [
        &frame[0..20],
        &frame[20..40],
        &frame[40..60],
        &frame[60..80],
        &frame[80..94],
    ]
}

/// Decode a single 1-byte TourBox wire event.
#[must_use]
pub const fn decode_event_byte(byte: u8) -> Option<TourBoxEvent> {
    let released = (byte & 0x80) != 0;
    let cw = (byte & 0x40) != 0;
    let id = byte & 0x3F;

    match id {
        0x04 => Some(if released {
            TourBoxEvent::RotateStop { rotary: TourBoxRotary::Knob, cw }
        } else {
            TourBoxEvent::Rotate { rotary: TourBoxRotary::Knob, delta: if cw { 1 } else { -1 } }
        }),
        0x09 => Some(if released {
            TourBoxEvent::RotateStop { rotary: TourBoxRotary::Scroll, cw }
        } else {
            TourBoxEvent::Rotate { rotary: TourBoxRotary::Scroll, delta: if cw { 1 } else { -1 } }
        }),
        0x0F => Some(if released {
            TourBoxEvent::RotateStop { rotary: TourBoxRotary::Dial, cw }
        } else {
            TourBoxEvent::Rotate { rotary: TourBoxRotary::Dial, delta: if cw { 1 } else { -1 } }
        }),
        _ if !cw => {
            let button = match id {
                0x00 => TourBoxButton::Tall,
                0x01 => TourBoxButton::Side,
                0x02 => TourBoxButton::Top,
                0x03 => TourBoxButton::Short,
                0x0A => TourBoxButton::ScrollPress,
                0x10 => TourBoxButton::Up,
                0x11 => TourBoxButton::Down,
                0x12 => TourBoxButton::Left,
                0x13 => TourBoxButton::Right,
                0x22 => TourBoxButton::C1,
                0x23 => TourBoxButton::C2,
                0x2A => TourBoxButton::Tour,
                0x37 => TourBoxButton::KnobPress,
                0x38 => TourBoxButton::DialPress,
                _ => return None,
            };
            Some(TourBoxEvent::Button {
                button,
                pressed: !released,
            })
        }
        _ => None,
    }
}

/// Zero-allocation visitor variant of [`decode_packet`].
pub fn visit_packet(buf: &[u8], mut f: impl FnMut(TourBoxEvent)) {
    if buf.is_empty() || (buf.len() >= 20 && buf[0] == 0x07) || buf.starts_with(b"<!") {
        return;
    }
    for &b in buf {
        if let Some(ev) = decode_event_byte(b) {
            f(ev);
        }
    }
}

/// Decode a raw USB/BLE read buffer into TourBox events, filtering out `>= 20`-byte unlock/status
/// replies so trailing `0x00` bytes are never misread as `Tall` button presses.
#[must_use]
pub fn decode_packet(buf: &[u8]) -> Vec<TourBoxEvent> {
    let mut out = Vec::new();
    visit_packet(buf, |ev| out.push(ev));
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tourbox_events_and_unlock_reply_filter() {
        assert_eq!(
            decode_event_byte(0x00),
            Some(TourBoxEvent::Button { button: TourBoxButton::Tall, pressed: true })
        );
        assert_eq!(
            decode_event_byte(0x80),
            Some(TourBoxEvent::Button { button: TourBoxButton::Tall, pressed: false })
        );
        assert_eq!(
            decode_event_byte(0x44),
            Some(TourBoxEvent::Rotate { rotary: TourBoxRotary::Knob, delta: 1 })
        );
        assert_eq!(
            decode_event_byte(0x0F),
            Some(TourBoxEvent::Rotate { rotary: TourBoxRotary::Dial, delta: -1 })
        );
        assert_eq!(
            decode_event_byte(0xC9),
            Some(TourBoxEvent::RotateStop { rotary: TourBoxRotary::Scroll, cw: true })
        );

        // 26-byte unlock reply with trailing 0x00s must NOT emit phantom Tall presses
        let mut unlock_reply = [0u8; 26];
        unlock_reply[0] = 0x07;
        assert!(is_valid_unlock_reply(&unlock_reply));
        assert!(decode_packet(&unlock_reply).is_empty());
    }

    #[test]
    fn tourbox_94b_haptic_config_and_5_ble_chunks() {
        let frame = build_haptic_config_frame(
            RotaryHaptic { strength: HapticStrength::Strong, speed: HapticSpeed::Slow },
            RotaryHaptic { strength: HapticStrength::Weak, speed: HapticSpeed::Fast },
            RotaryHaptic::default(),
        );
        assert_eq!(frame.len(), 94);
        assert_eq!(&frame[0..4], &[0xB5, 0x00, 0x5D, 0x04]);
        assert_eq!(frame[4], 0x0A); // Strong | Slow
        assert_eq!(frame[14], 0x04); // Weak | Fast
        assert_eq!(frame[24], 0x00); // Off
        assert_eq!(frame[93], 0xFE);

        let chunks = split_ble_config_chunks(&frame);
        assert_eq!(chunks.map(<[u8]>::len), [20, 20, 20, 20, 14]);
    }
}
