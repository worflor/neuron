// SPDX-FileCopyrightText: 2026 Woflo Labs
// SPDX-License-Identifier: GPL-3.0-or-later
// Additional permission: Neuron-Woflo exception; see repository-root LICENSE.md.

//! Zero-dependency pure-Rust MIDI 1.0 byte-stream parser, SysEx encoder, and built-in controller
//! profiles for Novation Launchpad X, DJ TechTools MIDI Fighter Twister, Behringer X-Touch Mini,
//! and Korg nanoKONTROL2.
//!
//! Verified against the Launchpad X Programmer's Reference Manual, MIDI Fighter Twister User
//! Guide, Behringer X-Touch Mini Quick Start Guide, and Korg nanoKONTROL2 MIDI Implementation Rev 1.00.

/// Maximum total SysEx bytes buffered (including `0xF0` and `0xF7` framing) before dropping.
pub const MAX_SYSEX_LEN: usize = 65_536;

/// Decoded MIDI 1.0 message (0-indexed channels `0..=15` matching wire status nibbles).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum MidiMessage {
    NoteOff { channel: u8, note: u8, velocity: u8 },
    NoteOn { channel: u8, note: u8, velocity: u8 },
    PolyAftertouch { channel: u8, note: u8, pressure: u8 },
    ControlChange { channel: u8, controller: u8, value: u8 },
    ProgramChange { channel: u8, program: u8 },
    ChannelAftertouch { channel: u8, pressure: u8 },
    /// 14-bit pitch bend (`0..=16383`, center = `8192`).
    PitchBend { channel: u8, value: u16 },
    /// Complete SysEx message including framing `0xF0`..`0xF7`.
    SysEx(Vec<u8>),
}

/// Stateful MIDI 1.0 real-time byte-stream parser supporting Running Status, interleaved System
/// Real-Time bytes (`0xF8..=0xFF`), and bounded SysEx framing (`0xF0..=0xF7`).
#[derive(Debug, Clone, Default)]
pub struct MidiStreamParser {
    running_status: u8,
    data: [u8; 2],
    data_len: usize,
    expected_data: usize,
    in_sysex: bool,
    sysex_overflow: bool,
    sysex_buf: Vec<u8>,
}

impl MidiStreamParser {
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    pub fn reset(&mut self) {
        self.running_status = 0;
        self.data_len = 0;
        self.expected_data = 0;
        self.in_sysex = false;
        self.sysex_overflow = false;
        self.sysex_buf.clear();
    }

    /// Feed a slice of raw MIDI bytes and append completed messages into `out`.
    pub fn push_bytes_into(&mut self, bytes: &[u8], out: &mut Vec<MidiMessage>) {
        for &b in bytes {
            if let Some(msg) = self.push_byte(b) {
                out.push(msg);
            }
        }
    }

    /// Feed a slice of raw MIDI bytes and return all completed messages in order.
    pub fn push_bytes(&mut self, bytes: &[u8]) -> Vec<MidiMessage> {
        let mut out = Vec::new();
        self.push_bytes_into(bytes, &mut out);
        out
    }

    /// Feed a single raw MIDI wire byte.
    pub fn push_byte(&mut self, b: u8) -> Option<MidiMessage> {
        // System Real-Time (0xF8..=0xFF) may interleave anywhere without disturbing running status or SysEx.
        if b >= 0xF8 {
            return None;
        }

        if b == 0xF0 {
            self.in_sysex = true;
            self.sysex_overflow = false;
            self.sysex_buf.clear();
            self.sysex_buf.push(0xF0);
            self.running_status = 0;
            self.data_len = 0;
            self.expected_data = 0;
            return None;
        }

        if b == 0xF7 {
            // 0xF7 (EOX) is System Common and must cancel Running Status even when orphaned.
            self.running_status = 0;
            self.data_len = 0;
            self.expected_data = 0;
            if self.in_sysex {
                self.in_sysex = false;
                if !self.sysex_overflow && self.sysex_buf.len() < MAX_SYSEX_LEN {
                    self.sysex_buf.push(0xF7);
                    return Some(MidiMessage::SysEx(std::mem::take(&mut self.sysex_buf)));
                }
                self.sysex_buf.clear();
                self.sysex_overflow = false;
            }
            return None;
        }

        if b & 0x80 != 0 {
            // Any other status byte aborts an open SysEx and updates running status.
            self.in_sysex = false;
            self.sysex_overflow = false;
            self.sysex_buf.clear();
            self.data_len = 0;

            if b >= 0xF0 {
                // System Common cancels running status; data bytes are ignored until next status.
                self.running_status = 0;
                self.expected_data = 0;
            } else {
                self.running_status = b;
                self.expected_data = match b & 0xF0 {
                    0xC0 | 0xD0 => 1,
                    _ => 2,
                };
            }
            return None;
        }

        // Data byte (0x00..=0x7F): reserve 1 byte for terminating 0xF7 so total <= MAX_SYSEX_LEN.
        if self.in_sysex {
            if self.sysex_buf.len() + 1 < MAX_SYSEX_LEN {
                self.sysex_buf.push(b);
            } else {
                self.sysex_overflow = true;
            }
            return None;
        }

        if self.running_status == 0 || self.expected_data == 0 {
            return None;
        }

        self.data[self.data_len] = b;
        self.data_len += 1;
        if self.data_len < self.expected_data {
            return None;
        }
        self.data_len = 0;

        let status = self.running_status;
        let kind = status & 0xF0;
        let channel = status & 0x0F;
        let d1 = self.data[0];
        let d2 = self.data[1];

        match kind {
            0x80 => Some(MidiMessage::NoteOff { channel, note: d1, velocity: d2 }),
            0x90 if d2 == 0 => Some(MidiMessage::NoteOff { channel, note: d1, velocity: 0 }),
            0x90 => Some(MidiMessage::NoteOn { channel, note: d1, velocity: d2 }),
            0xA0 => Some(MidiMessage::PolyAftertouch { channel, note: d1, pressure: d2 }),
            0xB0 => Some(MidiMessage::ControlChange { channel, controller: d1, value: d2 }),
            0xC0 => Some(MidiMessage::ProgramChange { channel, program: d1 }),
            0xD0 => Some(MidiMessage::ChannelAftertouch { channel, pressure: d1 }),
            0xE0 => Some(MidiMessage::PitchBend {
                channel,
                value: (u16::from(d2) << 7) | u16::from(d1),
            }),
            _ => None,
        }
    }
}

// ============================================================================
// Novation Launchpad X (8x8 RGB Matrix, Programmer Mode SysEx)
// ============================================================================

const LPX_SYSEX_HEADER: [u8; 6] = [0xF0, 0x00, 0x20, 0x29, 0x02, 0x0C];

/// Build the Launchpad X Programmer Mode enable (`true`) / Live Mode (`false`) SysEx packet.
#[must_use]
pub const fn launchpad_x_programmer_mode(enable: bool) -> [u8; 9] {
    [0xF0, 0x00, 0x20, 0x29, 0x02, 0x0C, 0x0E, if enable { 0x01 } else { 0x00 }, 0xF7]
}

/// Convert a top-down `(row: 0..=7, col: 0..=7)` matrix cell into a Launchpad X Programmer Mode
/// pad index (`bottom-left = 11`, `top-left = 81`, `bottom-right = 18`, `top-right = 88`).
#[must_use]
pub const fn launchpad_x_grid_to_pad(row: u8, col: u8) -> Option<u8> {
    if row >= 8 || col >= 8 {
        return None;
    }
    let hw_row = 7 - row;
    Some((hw_row + 1) * 10 + (col + 1))
}

/// Convert a Launchpad X Programmer Mode pad index (`11..=88`) into top-down `(row, col)`.
#[must_use]
pub const fn launchpad_x_pad_to_grid(pad: u8) -> Option<(u8, u8)> {
    let tens = pad / 10;
    let ones = pad % 10;
    if tens < 1 || tens > 8 || ones < 1 || ones > 8 {
        return None;
    }
    Some((8 - tens, ones - 1))
}

/// Build Launchpad X direct RGB lighting SysEx packet(s) (`cmd = 0x03`, `type = 0x03`, 7-bit RGB).
/// Automatically chunks at 81 LED entries per SysEx message per Novation's reference manual.
#[must_use]
pub fn launchpad_x_rgb_sysex(entries: &[(u8, [u8; 3])]) -> Vec<Vec<u8>> {
    let valid: Vec<(u8, [u8; 3])> = entries
        .iter()
        .copied()
        .filter(|(idx, _)| *idx <= 0x7F)
        .take(128)
        .collect();
    if valid.is_empty() {
        return Vec::new();
    }
    valid
        .chunks(81)
        .map(|chunk| {
            let mut pkt = Vec::with_capacity(8 + chunk.len() * 5);
            pkt.extend_from_slice(&LPX_SYSEX_HEADER);
            pkt.push(0x03);
            for &(led_idx, [r, g, b]) in chunk {
                pkt.push(0x03); // direct RGB spec
                pkt.push(led_idx);
                pkt.push(r >> 1); // 8-bit -> 7-bit (0..=127)
                pkt.push(g >> 1);
                pkt.push(b >> 1);
            }
            pkt.push(0xF7);
            pkt
        })
        .collect()
}

/// Zero-allocation, compile-time-capable Launchpad X 8×8 RGB SysEx frame (`328` bytes on stack).
#[must_use]
pub const fn launchpad_x_matrix_sysex_array(pixels: &[[u8; 3]; 64]) -> [u8; 328] {
    let mut pkt = [0u8; 328];
    pkt[0] = 0xF0;
    pkt[1] = 0x00;
    pkt[2] = 0x20;
    pkt[3] = 0x29;
    pkt[4] = 0x02;
    pkt[5] = 0x0C;
    pkt[6] = 0x03;
    let mut off = 7;
    let mut row = 0u8;
    while row < 8 {
        let hw_row = 7 - row;
        let mut col = 0u8;
        while col < 8 {
            let [r, g, b] = pixels[(row as usize) * 8 + (col as usize)];
            pkt[off] = 0x03;
            pkt[off + 1] = (hw_row + 1) * 10 + (col + 1);
            pkt[off + 2] = r >> 1;
            pkt[off + 3] = g >> 1;
            pkt[off + 4] = b >> 1;
            off += 5;
            col += 1;
        }
        row += 1;
    }
    pkt[327] = 0xF7;
    pkt
}

/// Render an 8×8 row-major RGB canvas (`64` pixels, top-left first) into a single Launchpad X
/// RGB SysEx frame (`64 <= 81` entries -> 1 atomic SysEx packet!).
#[must_use]
pub fn launchpad_x_matrix_sysex(pixels: &[[u8; 3]; 64]) -> Vec<u8> {
    launchpad_x_matrix_sysex_array(pixels).to_vec()
}

// ============================================================================
// DJ TechTools MIDI Fighter Twister (Wire 0-Indexed Ch 0..3)
// ============================================================================

/// Set MIDI Fighter Twister encoder indicator ring position (`enc: 0..=15`, `val: 0..=127`) on Ch 0 (`0xB0`).
#[must_use]
pub const fn twister_ring_position(enc: u8, value: u8) -> [u8; 3] {
    [0xB0, if enc > 15 { 15 } else { enc }, if value > 127 { 127 } else { value }]
}

/// Set MIDI Fighter Twister RGB ring color (`enc: 0..=15`, `hue: 0..=127`) on Ch 1 (`0xB1`).
#[must_use]
pub const fn twister_rgb_hue(enc: u8, hue: u8) -> [u8; 3] {
    [0xB1, if enc > 15 { 15 } else { enc }, if hue > 127 { 127 } else { hue }]
}

/// Set MIDI Fighter Twister RGB brightness (`enc: 0..=15`, `level: 0..=30` -> wire `17..=47`) on Ch 2 (`0xB2`).
#[must_use]
pub const fn twister_rgb_brightness(enc: u8, level: u8) -> [u8; 3] {
    let clamped = if level > 30 { 30 } else { level };
    [0xB2, if enc > 15 { 15 } else { enc }, 17 + clamped]
}

// ============================================================================
// Behringer X-Touch Mini (Global Ch 0 / 0xB0 & 0x90)
// ============================================================================

/// Switch Behringer X-Touch Mini between Standard Mode (`false`) and MC Mode (`true`) (`B0 7F 00/01`).
#[must_use]
pub const fn xtouch_mode_select(mc_mode: bool) -> [u8; 3] {
    [0xB0, 0x7F, if mc_mode { 0x01 } else { 0x00 }]
}

/// Set X-Touch Mini encoder LED ring value (`enc: 0..=7`, `val: 0..=28`) via Global Ch `CC 9..=16`.
#[must_use]
pub const fn xtouch_led_ring_value(enc: u8, val: u8) -> [u8; 3] {
    let cc = 9 + (if enc > 7 { 7 } else { enc });
    let v = if val > 28 { 28 } else { val };
    [0xB0, cc, v]
}

/// Set X-Touch Mini button LED (`btn: 0..=15`, `state: 0=off, 1=on, 2=blink`) via Global Ch `Note 0..=15`.
#[must_use]
pub const fn xtouch_button_led(btn: u8, state: u8) -> [u8; 3] {
    let note = if btn > 15 { 15 } else { btn };
    let vel = if state > 2 { 2 } else { state };
    [0x90, note, vel]
}

// ============================================================================
// Korg nanoKONTROL2 Default CC Classifier
// ============================================================================

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NanoKontrol2Control {
    Slider(u8),
    Knob(u8),
    Solo(u8),
    Mute(u8),
    Rec(u8),
    Play,
    Stop,
    Rewind,
    FastForward,
    Record,
    Cycle,
    TrackPrev,
    TrackNext,
    MarkerSet,
    MarkerPrev,
    MarkerNext,
}

/// Map a Korg nanoKONTROL2 CC number to its physical control.
#[must_use]
pub const fn nanokontrol2_control(cc: u8) -> Option<NanoKontrol2Control> {
    match cc {
        0..=7 => Some(NanoKontrol2Control::Slider(cc)),
        16..=23 => Some(NanoKontrol2Control::Knob(cc - 16)),
        32..=39 => Some(NanoKontrol2Control::Solo(cc - 32)),
        48..=55 => Some(NanoKontrol2Control::Mute(cc - 48)),
        64..=71 => Some(NanoKontrol2Control::Rec(cc - 64)),
        41 => Some(NanoKontrol2Control::Play),
        42 => Some(NanoKontrol2Control::Stop),
        43 => Some(NanoKontrol2Control::Rewind),
        44 => Some(NanoKontrol2Control::FastForward),
        45 => Some(NanoKontrol2Control::Record),
        46 => Some(NanoKontrol2Control::Cycle),
        58 => Some(NanoKontrol2Control::TrackPrev),
        59 => Some(NanoKontrol2Control::TrackNext),
        60 => Some(NanoKontrol2Control::MarkerSet),
        61 => Some(NanoKontrol2Control::MarkerPrev),
        62 => Some(NanoKontrol2Control::MarkerNext),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn midi_parser_handles_running_status_realtime_interleave_and_sysex() {
        let mut p = MidiStreamParser::new();
        // Note On ch 0 (0x90), interleaved Clock (0xF8), running-status Note Off (vel 0), then SysEx
        let stream = [0x90, 11, 0xF8, 100, 11, 0, 0xF0, 0x00, 0x20, 0x29, 0xF7];
        let msgs = p.push_bytes(&stream);
        assert_eq!(
            msgs,
            vec![
                MidiMessage::NoteOn { channel: 0, note: 11, velocity: 100 },
                MidiMessage::NoteOff { channel: 0, note: 11, velocity: 0 },
                MidiMessage::SysEx(vec![0xF0, 0x00, 0x20, 0x29, 0xF7]),
            ]
        );
    }

    #[test]
    fn launchpad_x_grid_and_rgb_sysex_match_official_manual() {
        assert_eq!(launchpad_x_programmer_mode(true), [0xF0, 0x00, 0x20, 0x29, 0x02, 0x0C, 0x0E, 0x01, 0xF7]);
        assert_eq!(launchpad_x_grid_to_pad(7, 0), Some(11)); // bottom-left
        assert_eq!(launchpad_x_grid_to_pad(0, 0), Some(81)); // top-left
        assert_eq!(launchpad_x_grid_to_pad(7, 7), Some(18)); // bottom-right
        assert_eq!(launchpad_x_grid_to_pad(0, 7), Some(88)); // top-right
        assert_eq!(launchpad_x_pad_to_grid(88), Some((0, 7)));

        let frame = [[255, 128, 0]; 64];
        let sysex = launchpad_x_matrix_sysex(&frame);
        assert_eq!(sysex.len(), 6 + 1 + 64 * 5 + 1);
        assert_eq!(&sysex[0..7], &[0xF0, 0x00, 0x20, 0x29, 0x02, 0x0C, 0x03]);
        assert_eq!(&sysex[7..12], &[0x03, 81, 127, 64, 0]); // top-left pad 81
        assert_eq!(sysex.last(), Some(&0xF7));
    }

    #[test]
    fn twister_xtouch_and_nanokontrol2_mappings_match_specs() {
        assert_eq!(twister_ring_position(3, 64), [0xB0, 3, 64]);
        assert_eq!(twister_rgb_hue(3, 80), [0xB1, 3, 80]);
        assert_eq!(twister_rgb_brightness(3, 30), [0xB2, 3, 47]);
        assert_eq!(xtouch_mode_select(true), [0xB0, 0x7F, 0x01]);
        assert_eq!(xtouch_led_ring_value(0, 13), [0xB0, 9, 13]);
        assert_eq!(xtouch_button_led(15, 2), [0x90, 15, 2]);
        assert_eq!(nanokontrol2_control(41), Some(NanoKontrol2Control::Play));
        assert_eq!(nanokontrol2_control(19), Some(NanoKontrol2Control::Knob(3)));
    }
}
