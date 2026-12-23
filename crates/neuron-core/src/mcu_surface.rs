// SPDX-FileCopyrightText: 2026 Woflo Labs
// SPDX-License-Identifier: GPL-3.0-or-later
// Additional permission: Neuron-Woflo exception; see repository-root LICENSE.md.

//! Mackie Control Universal (MCU) & HUI Motorized-Fader Control Surface Protocol.
//!
//! Turns motorized-fader MIDI surfaces (Behringer X-Touch, SSL UF8, PreSonus FaderPort,
//! Icon QCon Pro, Mackie MCU Pro) into live Neuron app-mixer, lighting-fader, and macro
//! control banks with 14-bit motorized fader feedback, finger-touch servo lockout,
//! V-Pot LED rings, and 2x56-character LCD scribble strips — zero heap allocations on wire frames.

/// MCU SysEx header for the 2x56 LCD scribble strip (`F0 00 00 66 14 12`).
pub const MCU_LCD_SYSEX_HEADER: [u8; 6] = [0xF0, 0x00, 0x00, 0x66, 0x14, 0x12];

/// Standard MCU 0 dB unity-gain 14-bit pitch-bend position (`0x3100 = 12544`).
pub const MCU_FADER_UNITY_14BIT: u16 = 0x3100;

/// HUI ping/heartbeat response packet (`Note On ch0, note 0, vel 127`).
pub const HUI_PING_REPLY: [u8; 3] = [0x90, 0x00, 0x7F];

/// Channel strip button types in MCU Note space.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum McuChannelButton {
    Rec,
    Solo,
    Mute,
    Select,
    VSelect,
    FaderTouch,
}

/// Transport button types in MCU Note space (`0x5B..=0x5F`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum McuTransportButton {
    Rewind,
    FastForward,
    Stop,
    Play,
    Record,
}

/// LED state for MCU channel/transport buttons.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum McuLedState {
    Off = 0x00,
    Blink = 0x01,
    Solid = 0x7F,
}

/// Display mode for an MCU V-Pot 11-segment LED ring.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum VPotRingMode {
    /// Single lit LED dot (`0..=11`).
    SingleDot = 0,
    /// Boost/cut bar extending from center (`1..=11`).
    BoostCut = 1,
    /// Wrap-around fill from left (`0..=11`).
    Wrap = 2,
    /// Symmetrical spread from center (`0..=6`).
    Spread = 3,
}

/// Decoded inbound MCU event from a 3-byte MIDI channel message.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum McuEvent {
    /// 14-bit fader move: `channel` `0..=7` (tracks 1–8) or `8` (Master), `value` `0..=16383`.
    FaderMove { channel: u8, value: u16 },
    /// Finger touched or released a capacitive motorized fader cap (`channel` `0..=8`).
    FaderTouch { channel: u8, touched: bool },
    /// Relative V-Pot rotary encoder tick (`channel` `0..=7`, signed `delta`).
    VPotTurn { channel: u8, delta: i8 },
    /// Channel strip button press/release (`channel` `0..=7`).
    ChannelButton { channel: u8, button: McuChannelButton, pressed: bool },
    /// Transport button press/release.
    Transport { button: McuTransportButton, pressed: bool },
}

/// Convert a 14-bit MCU fader value (`0..=16383`) into normalized `[0.0, 1.0]`.
#[must_use]
pub fn fader_14bit_to_norm(val: u16) -> f32 {
    (val.min(16383) as f32) / 16383.0
}

/// Convert normalized `[0.0, 1.0]` into a 14-bit MCU fader value (`0..=16383`).
#[must_use]
pub fn norm_to_fader_14bit(norm: f32) -> u16 {
    let t = if norm.is_finite() { norm.clamp(0.0, 1.0) } else { 0.0 };
    (t * 16383.0).round() as u16
}

/// Encode a 3-byte MIDI Pitch Bend message to drive a motorized MCU fader (`channel` `0..=8`).
#[must_use]
pub const fn encode_motor_fader(channel: u8, value_14bit: u16) -> [u8; 3] {
    let ch = if channel > 8 { 8 } else { channel };
    let v = if value_14bit > 16383 { 16383 } else { value_14bit };
    let lsb = (v & 0x7F) as u8;
    let msb = ((v >> 7) & 0x7F) as u8;
    [0xE0 | ch, lsb, msb]
}

/// Encode a 3-byte MIDI Note On message to drive an MCU channel button LED (`channel` `0..=7`),
/// returning `None` if `channel >= 8` (preventing master channel `8` from aliasing track `0`).
#[must_use]
pub const fn encode_channel_led_checked(
    channel: u8,
    button: McuChannelButton,
    state: McuLedState,
) -> Option<[u8; 3]> {
    if channel >= 8 {
        return None;
    }
    Some(encode_channel_led(channel, button, state))
}

/// Encode a 3-byte MIDI Note On message to drive an MCU channel button LED (`channel` `0..=7`).
#[must_use]
pub const fn encode_channel_led(channel: u8, button: McuChannelButton, state: McuLedState) -> [u8; 3] {
    let ch = channel & 0x07;
    let base = match button {
        McuChannelButton::Rec => 0x00,
        McuChannelButton::Solo => 0x08,
        McuChannelButton::Mute => 0x10,
        McuChannelButton::Select => 0x18,
        McuChannelButton::VSelect => 0x20,
        McuChannelButton::FaderTouch => 0x68,
    };
    [0x90, base + ch, state as u8]
}

/// Encode a 3-byte MIDI CC message to drive an MCU V-Pot LED ring (`channel` `0..=7`).
#[must_use]
pub const fn encode_vpot_ring(
    channel: u8,
    mode: VPotRingMode,
    position: u8,
    center_led: bool,
) -> [u8; 3] {
    let ch = channel & 0x07;
    let pos = if position > 11 { 11 } else { position };
    let center = if center_led { 0x40 } else { 0x00 };
    let val = center | ((mode as u8) << 4) | pos;
    [0xB0, 0x30 + ch, val]
}

/// Encode an MCU 2x56 LCD scribble-strip SysEx frame into a stack buffer (zero heap allocations).
///
/// `row`: `0` (top) or `1` (bottom); `col`: `0..56`. Non-ASCII bytes are sanitized to `' '` so
/// no high bit (`>= 0x80`) can ever corrupt the MIDI SysEx stream. Returns the exact frame length.
#[must_use]
pub fn encode_lcd_sysex(row: u8, col: u8, text: &str, out: &mut [u8; 64]) -> usize {
    let row = row.min(1);
    let col = col.min(55);
    let max_chars = (56 - col) as usize;

    out[..6].copy_from_slice(&MCU_LCD_SYSEX_HEADER);
    out[6] = row * 56 + col;

    let mut n = 0usize;
    for ch in text.chars().take(max_chars) {
        let byte = if ch.is_ascii() && (0x20..=0x7E).contains(&(ch as u32)) {
            ch as u8
        } else {
            b' '
        };
        out[7 + n] = byte;
        n += 1;
    }
    out[7 + n] = 0xF7;
    8 + n
}

/// Decode a 3-byte inbound MIDI message from an MCU surface into an [`McuEvent`].
#[must_use]
pub const fn decode_mcu_message(msg: [u8; 3]) -> Option<McuEvent> {
    let status = msg[0];
    let d1 = msg[1] & 0x7F;
    let d2 = msg[2] & 0x7F;
    let kind = status & 0xF0;
    let ch = status & 0x0F;

    match kind {
        // Pitch Bend -> 14-bit Fader (ch 0..=8)
        0xE0 if ch <= 8 => {
            let value = (d1 as u16) | ((d2 as u16) << 7);
            Some(McuEvent::FaderMove { channel: ch, value })
        }
        // Control Change ch 0 -> V-Pot relative encoder (CC 0x10..=0x17)
        0xB0 if ch == 0 && d1 >= 0x10 && d1 <= 0x17 => {
            let cw = (d2 & 0x40) == 0;
            let mag = (d2 & 0x3F) as i8;
            let delta = if cw { mag } else { -mag };
            Some(McuEvent::VPotTurn {
                channel: d1 - 0x10,
                delta,
            })
        }
        // Note On / Note Off ch 0 -> Buttons & Capacitive Fader Touch
        0x90 | 0x80 if ch == 0 => {
            let pressed = kind == 0x90 && d2 > 0;
            match d1 {
                0x00..=0x07 => Some(McuEvent::ChannelButton {
                    channel: d1,
                    button: McuChannelButton::Rec,
                    pressed,
                }),
                0x08..=0x0F => Some(McuEvent::ChannelButton {
                    channel: d1 - 0x08,
                    button: McuChannelButton::Solo,
                    pressed,
                }),
                0x10..=0x17 => Some(McuEvent::ChannelButton {
                    channel: d1 - 0x10,
                    button: McuChannelButton::Mute,
                    pressed,
                }),
                0x18..=0x1F => Some(McuEvent::ChannelButton {
                    channel: d1 - 0x18,
                    button: McuChannelButton::Select,
                    pressed,
                }),
                0x20..=0x27 => Some(McuEvent::ChannelButton {
                    channel: d1 - 0x20,
                    button: McuChannelButton::VSelect,
                    pressed,
                }),
                0x5B => Some(McuEvent::Transport { button: McuTransportButton::Rewind, pressed }),
                0x5C => Some(McuEvent::Transport { button: McuTransportButton::FastForward, pressed }),
                0x5D => Some(McuEvent::Transport { button: McuTransportButton::Stop, pressed }),
                0x5E => Some(McuEvent::Transport { button: McuTransportButton::Play, pressed }),
                0x5F => Some(McuEvent::Transport { button: McuTransportButton::Record, pressed }),
                0x68..=0x70 => Some(McuEvent::FaderTouch {
                    channel: d1 - 0x68,
                    touched: pressed,
                }),
                _ => None,
            }
        }
        _ => None,
    }
}

/// Stateful MCU servo guard tracking which motorized faders currently have a finger on them
/// so Neuron never fights the user's hand during automation playback.
#[derive(Debug, Default, Clone)]
pub struct McuSurfaceState {
    touched: [bool; 9],
    positions: [u16; 9],
}

impl McuSurfaceState {
    /// Update state from an inbound [`McuEvent`].
    pub fn observe(&mut self, event: McuEvent) {
        match event {
            McuEvent::FaderTouch { channel, touched } if (channel as usize) < 9 => {
                self.touched[channel as usize] = touched;
            }
            McuEvent::FaderMove { channel, value } if (channel as usize) < 9 => {
                self.positions[channel as usize] = value;
            }
            _ => {}
        }
    }

    /// Returns `Some([u8; 3])` motor drive packet only if the user is NOT currently touching
    /// that fader cap (preventing servo fight).
    #[must_use]
    pub fn motor_drive_if_released(&mut self, channel: u8, target_14bit: u16) -> Option<[u8; 3]> {
        let idx = channel as usize;
        if idx >= 9 || self.touched[idx] {
            return None;
        }
        let clamped = target_14bit.min(16383);
        self.positions[idx] = clamped;
        Some(encode_motor_fader(channel, clamped))
    }

    #[must_use]
    pub fn is_touched(&self, channel: u8) -> bool {
        self.touched.get(channel as usize).copied().unwrap_or(false)
    }
}

/// Decoded HUI zone/port event (used by Pro Tools / HUI-mode surfaces).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HuiEvent {
    /// Host must reply with [`HUI_PING_REPLY`] (`90 00 7F`) to keep surface online.
    Ping,
    /// Zone/port switch change (`zone` `0x00..=0x1F`, `port` `0..=7`, `pressed`).
    ZonePort { zone: u8, port: u8, pressed: bool },
}

/// Two-message HUI decoder (`CC 0x0F` zone select + `CC 0x2F` port/state).
#[derive(Debug, Default, Clone, Copy)]
pub struct HuiDecoder {
    active_zone: Option<u8>,
}

impl HuiDecoder {
    pub fn decode(&mut self, msg: [u8; 3]) -> Option<HuiEvent> {
        if msg == [0x90, 0x00, 0x00] {
            return Some(HuiEvent::Ping);
        }
        if msg[0] == 0xB0 && msg[1] == 0x0F {
            let zone = msg[2] & 0x7F;
            self.active_zone = if zone <= 0x1F { Some(zone) } else { None };
            return None;
        }
        if msg[0] == 0xB0 && msg[1] == 0x2F {
            let zone = self.active_zone?;
            let pressed = (msg[2] & 0x40) != 0;
            let port = msg[2] & 0x07;
            return Some(HuiEvent::ZonePort { zone, port, pressed });
        }
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn mcu_fader_14bit_roundtrip_and_touch_lockout() {
        let pkt = encode_motor_fader(2, MCU_FADER_UNITY_14BIT);
        assert_eq!(pkt, [0xE2, 0x00, 0x62]);
        assert_eq!(
            decode_mcu_message(pkt),
            Some(McuEvent::FaderMove { channel: 2, value: MCU_FADER_UNITY_14BIT })
        );

        let mut state = McuSurfaceState::default();
        // Finger touches fader 2 -> servo locked out
        let touch_on = decode_mcu_message([0x90, 0x6A, 0x7F]).unwrap();
        assert_eq!(touch_on, McuEvent::FaderTouch { channel: 2, touched: true });
        state.observe(touch_on);
        assert!(state.motor_drive_if_released(2, 8000).is_none());

        // Finger lifts -> motor drive resumes
        let touch_off = decode_mcu_message([0x90, 0x6A, 0x00]).unwrap();
        state.observe(touch_off);
        assert_eq!(state.motor_drive_if_released(2, 8000), Some(encode_motor_fader(2, 8000)));
    }

    #[test]
    fn mcu_lcd_sysex_sanitizes_non_ascii_and_vpot_decodes_signed() {
        let mut buf = [0u8; 64];
        let len = encode_lcd_sysex(1, 7, "MIC\u{2603}01", &mut buf);
        assert_eq!(&buf[..7], &[0xF0, 0x00, 0x00, 0x66, 0x14, 0x12, 63]);
        assert_eq!(&buf[7..13], b"MIC 01");
        assert_eq!(buf[13], 0xF7);
        assert_eq!(len, 14);

        // V-Pot ch 3 CCW by 2 ticks (0x40 | 2 = 0x42)
        assert_eq!(
            decode_mcu_message([0xB0, 0x13, 0x42]),
            Some(McuEvent::VPotTurn { channel: 3, delta: -2 })
        );
        // V-Pot LED ring BoostCut pos 6 with center LED
        assert_eq!(encode_vpot_ring(3, VPotRingMode::BoostCut, 6, true), [0xB0, 0x33, 0x56]);
    }

    #[test]
    fn hui_ping_and_zone_port_decode() {
        let mut hui = HuiDecoder::default();
        assert_eq!(hui.decode([0x90, 0x00, 0x00]), Some(HuiEvent::Ping));
        assert_eq!(hui.decode([0xB0, 0x0F, 0x02]), None);
        assert_eq!(
            hui.decode([0xB0, 0x2F, 0x42]),
            Some(HuiEvent::ZonePort { zone: 2, port: 2, pressed: true })
        );
    }
}
