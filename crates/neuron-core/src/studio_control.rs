// SPDX-FileCopyrightText: 2026 Woflo Labs
// SPDX-License-Identifier: GPL-3.0-or-later
// Additional permission: Neuron-Woflo exception; see repository-root LICENSE.md.

//! Creator Studio, Broadcast & Audio-Desk Hardware Protocols.
//!
//! Zero-kernel-driver wire implementations verified from primary open-source specs:
//! 1. **Blackmagic DaVinci Resolve Speed Editor (`0x1EDB:0xDA0E`)**: mandatory 6-step Feature Report
//!    `0x06` challenge-response auth (`bmd_kbd_auth`), weighted jog/shuttle wheel (`0x03`), 6-key
//!    rollover broadcast keys (`0x04`), battery (`0x07`), 21 controllable LEDs (`0x02`/`0x04`),
//!    plus live [`SpeedEditorBackend`].
//! 2. **Elgato Wave:3 Gen 1 (`0x0FD9:0x0070`)**: 16-byte EP0 class config block parser/encoder
//!    (mic mute, Clipguard, HP volume dB, HP mute, mute-ring RGB, dial mode, direct monitor mix,
//!    LED brightness) via unclaimed Interface 3 (`wIndex = 0x3303`).
//! 3. **HyperX QuadCast 2 (`0x03F0:0x09AF` / `0x02B5`)**: 3-byte HID tap-to-mute state report
//!    (`[0x77, 0x06, muted]`) feeding Neuron's `MicMuteState` workplace arbitration.
//! 4. **Akai APC Mini MK2 & DJ TechTools MIDI Fighter Twister**: class-compliant USB-MIDI true RGB
//!    SysEx (`F0 47 7F 4F 24 00 08 ... F7`) and encoder RGB CC feedback.

use anyhow::{bail, ensure, Result};

use crate::facet::{BatteryInfo, CapabilityBackend, HardwareDescriptor};
use crate::transport::Transport;

// ============================================================================
// 1. Blackmagic DaVinci Resolve Speed Editor (0x1EDB:0xDA0E)
// ============================================================================

pub const VID_BLACKMAGIC: u16 = 0x1EDB;
pub const PID_SPEED_EDITOR: u16 = 0xDA0E;

const BMD_AUTH_EVEN_TBL: [u64; 8] = [
    0x3AE1_206F_97C1_0BC8,
    0x2A9A_B32B_EBF2_44C6,
    0x20A6_F8B8_DF9A_DF0A,
    0xAF80_ECE5_2CFC_1719,
    0xEC2E_E2F7_414F_D151,
    0xB055_ADFD_7334_4A15,
    0xA63D_2E30_5900_1187,
    0x751B_F623_F42E_0DDE,
];

const BMD_AUTH_ODD_TBL: [u64; 8] = [
    0x3E22_B34F_502E_7FDE,
    0x2465_6B98_1875_AB1C,
    0xA17F_3456_DF7B_F8C3,
    0x6DF7_2E19_41AE_F698,
    0x7222_6F01_1E66_AB94,
    0x3831_A3C6_0629_6B42,
    0xFD7F_F818_8133_2C89,
    0x61A3_F647_4FF2_36C6,
];

#[inline]
const fn rol8(x: u64) -> u64 {
    x.rotate_right(8)
}

#[inline]
const fn rol8n(mut x: u64, n: u8) -> u64 {
    let mut i = 0;
    while i < n {
        x = rol8(x);
        i += 1;
    }
    x
}

/// Compute the 64-bit Blackmagic Speed Editor HID auth response for a device `challenge`.
#[must_use]
pub const fn bmd_speed_editor_auth(challenge: u64) -> u64 {
    let n = (challenge & 7) as u8;
    let mut v = rol8n(challenge, n);
    let k = if (v & 1) == ((0x78u64 >> n) & 1) {
        BMD_AUTH_EVEN_TBL[n as usize]
    } else {
        v ^= rol8(v);
        BMD_AUTH_ODD_TBL[n as usize]
    };
    v ^ (rol8(v) & 0xA79A_63F5_85D3_7BF0) ^ k
}

/// Decoded input event from Blackmagic Speed Editor (`0x03` jog, `0x04` keys, `0x07` battery).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SpeedEditorEvent {
    Jog { mode: u8, value: i32 },
    Keys([u16; 6]),
    Battery { charging: bool, percent: u8 },
}

/// Decode a Speed Editor HID Input report (`0x03`, `0x04`, or `0x07`).
#[must_use]
pub fn decode_speed_editor_input(raw: &[u8]) -> Option<SpeedEditorEvent> {
    match *raw.first()? {
        0x03 if raw.len() >= 7 => Some(SpeedEditorEvent::Jog {
            mode: raw[1],
            value: i32::from_le_bytes([raw[2], raw[3], raw[4], raw[5]]),
        }),
        0x04 if raw.len() >= 13 => {
            let mut keys = [0u16; 6];
            for (i, slot) in keys.iter_mut().enumerate() {
                let off = 1 + i * 2;
                *slot = u16::from_le_bytes([raw[off], raw[off + 1]]);
            }
            Some(SpeedEditorEvent::Keys(keys))
        }
        0x07 if raw.len() >= 3 => Some(SpeedEditorEvent::Battery {
            charging: raw[1] != 0,
            percent: raw[2].min(100),
        }),
        _ => None,
    }
}

/// Build the 5-byte Speed Editor Button LED Output report (`0x02`, 18-bit LE mask).
#[must_use]
pub const fn encode_speed_editor_button_leds(mask: u32) -> [u8; 5] {
    let [b0, b1, b2, b3] = mask.to_le_bytes();
    [0x02, b0, b1, b2, b3]
}

/// Build the 7-byte Speed Editor Jog Mode Output report (`0x03`).
#[must_use]
pub const fn encode_speed_editor_jog_mode(mode: u8) -> [u8; 7] {
    [0x03, mode, 0, 0, 0, 0, 0xFF]
}

/// Build the 2-byte Speed Editor Jog LED Output report (`0x04`, bits: 0=JOG, 1=SHTL, 2=SCRL).
#[must_use]
pub const fn encode_speed_editor_jog_leds(mask: u8) -> [u8; 2] {
    [0x04, mask & 0x07]
}

/// Live [`CapabilityBackend`] for Blackmagic DaVinci Resolve Speed Editor (`0x1EDB:0xDA0E`).
pub struct SpeedEditorBackend {
    pub name: Option<String>,
    transport: Box<dyn Transport>,
    last_battery: std::cell::Cell<Option<BatteryInfo>>,
}

impl SpeedEditorBackend {
    #[must_use]
    pub fn new(name: Option<String>, transport: Box<dyn Transport>) -> Self {
        Self {
            name,
            transport,
            last_battery: std::cell::Cell::new(None),
        }
    }

    /// Execute the mandatory 6-step Feature Report `0x06` authentication handshake.
    /// Returns the device's re-auth timeout in seconds (typically `600`).
    pub fn authenticate(&self) -> Result<u16> {
        // 1. Reset auth state machine
        self.transport.set_feature(&[0x06, 0, 0, 0, 0, 0, 0, 0, 0, 0])?;
        // 2. Read device challenge
        let mut buf = [0u8; 10];
        buf[0] = 0x06;
        let n = self.transport.get_feature(&mut buf)?;
        ensure!(n >= 10 && buf[0] == 0x06 && buf[1] == 0x00, "unexpected Speed Editor challenge");
        let challenge = u64::from_le_bytes([
            buf[2], buf[3], buf[4], buf[5], buf[6], buf[7], buf[8], buf[9],
        ]);
        // 3. Send host challenge (all zeros accepted)
        self.transport.set_feature(&[0x06, 0x01, 0, 0, 0, 0, 0, 0, 0, 0])?;
        // 4. Read keyboard response (0x06 0x02)
        let mut kresp = [0u8; 10];
        kresp[0] = 0x06;
        let n2 = self.transport.get_feature(&mut kresp)?;
        ensure!(n2 >= 2 && kresp[0] == 0x06 && kresp[1] == 0x02, "unexpected Speed Editor kbd resp");
        // 5. Send computed response
        let resp = bmd_speed_editor_auth(challenge).to_le_bytes();
        let mut out = [0u8; 10];
        out[0] = 0x06;
        out[1] = 0x03;
        out[2..10].copy_from_slice(&resp);
        self.transport.set_feature(&out)?;
        // 6. Verify completion (0x06 0x04) & return timeout
        let mut done = [0u8; 10];
        done[0] = 0x06;
        let n3 = self.transport.get_feature(&mut done)?;
        if n3 < 4 || done[0] != 0x06 || done[1] != 0x04 {
            bail!("Speed Editor auth rejected");
        }
        Ok(u16::from_le_bytes([done[2], done[3]]))
    }

    pub fn set_button_leds(&self, mask: u32) -> Result<()> {
        if let Err(denial) = crate::ambient_workplace::active_workplace_policy_arc()
            .enforce_lighting(VID_BLACKMAGIC)
        {
            anyhow::bail!("workplace policy denied {}: {}", denial.boundary, denial.reason);
        }
        self.transport.write_output(&encode_speed_editor_button_leds(mask))
    }

    pub fn set_jog_leds(&self, mask: u8) -> Result<()> {
        if let Err(denial) = crate::ambient_workplace::active_workplace_policy_arc()
            .enforce_lighting(VID_BLACKMAGIC)
        {
            anyhow::bail!("workplace policy denied {}: {}", denial.boundary, denial.reason);
        }
        self.transport.write_output(&encode_speed_editor_jog_leds(mask))
    }

    pub fn poll_event(&self, timeout_ms: u32) -> Result<Option<SpeedEditorEvent>> {
        let mut buf = [0u8; 16];
        let n = self.transport.read_input(&mut buf, timeout_ms)?;
        let ev = decode_speed_editor_input(&buf[..n]);
        if let Some(SpeedEditorEvent::Battery { charging, percent }) = ev {
            self.last_battery.set(Some(BatteryInfo {
                percent,
                charging,
                voltage_mv: None,
                source: "speed-editor",
            }));
        }
        Ok(ev)
    }
}

impl CapabilityBackend for SpeedEditorBackend {
    fn describe(&self) -> HardwareDescriptor {
        HardwareDescriptor {
            dialect: "blackmagic-speed-editor",
            name: self.name.clone(),
            capabilities: vec!["jog-wheel", "broadcast-keys", "button-leds", "battery"],
            zones: Vec::new(),
        }
    }

    fn read_battery(&self) -> Option<BatteryInfo> {
        self.last_battery.get()
    }
}

// ============================================================================
// 2. Elgato Wave:3 Gen 1 (0x0FD9:0x0070) — 16-Byte Config Block
// ============================================================================

pub const VID_ELGATO_WAVE: u16 = 0x0FD9;
pub const PID_WAVE3_GEN1: u16 = 0x0070;
/// EP0 Class Control `wIndex` routing through unclaimed Interface 3 (entity `0x33`).
pub const WAVE3_EP0_WINDEX_ENTITY33: u16 = 0x3303;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Wave3Config {
    pub dial_value: u16,
    pub mic_muted: bool,
    pub clipguard: bool,
    pub hp_volume_db: i8,
    pub hp_muted: bool,
    pub ring_rgb: [u8; 3],
    pub dial_mode: u8,
    pub direct_monitor_mix: u8,
    pub led_brightness: u8,
}

impl Wave3Config {
    #[must_use]
    pub const fn decode(raw: [u8; 16]) -> Self {
        Self {
            dial_value: u16::from_le_bytes([raw[0], raw[1]]),
            mic_muted: raw[4] != 0,
            clipguard: raw[5] != 0,
            hp_volume_db: raw[8] as i8,
            hp_muted: raw[9] != 0,
            ring_rgb: [raw[10], raw[11], raw[13]],
            dial_mode: raw[12],
            direct_monitor_mix: raw[14],
            led_brightness: raw[15],
        }
    }

    /// Patch the writable fields into a previously read 16-byte config block (preserving unknown bytes).
    #[must_use]
    pub const fn apply_to(self, mut raw: [u8; 16]) -> [u8; 16] {
        raw[4] = self.mic_muted as u8;
        raw[5] = self.clipguard as u8;
        raw[8] = self.hp_volume_db as u8;
        raw[9] = self.hp_muted as u8;
        raw[10] = self.ring_rgb[0];
        raw[11] = self.ring_rgb[1];
        raw[12] = self.dial_mode;
        raw[13] = self.ring_rgb[2];
        raw[14] = self.direct_monitor_mix;
        raw[15] = self.led_brightness;
        raw
    }
}

// ============================================================================
// 3. HyperX QuadCast 2 Tap-to-Mute HID Report (0x03F0:0x09AF / 0x02B5)
// ============================================================================

pub const HYPERX_QC2_REPORT_ID: u8 = 0x77;
pub const HYPERX_QC2_EVENT_MUTE: u8 = 0x06;

/// Decode a HyperX QuadCast 2 / 2 S tap-to-mute 3-byte HID input report (`[0x77, 0x06, muted]`).
/// Returns `Some(true)` if muted, `Some(false)` if live.
#[must_use]
pub fn decode_hyperx_quadcast2_mute(raw: &[u8]) -> Option<bool> {
    if raw.len() >= 3 && raw[0] == HYPERX_QC2_REPORT_ID && raw[1] == HYPERX_QC2_EVENT_MUTE {
        Some(raw[2] != 0)
    } else {
        None
    }
}

// ============================================================================
// 4. Akai APC Mini MK2 RGB SysEx & MIDI Fighter Twister LED CC
// ============================================================================

/// Build a 16-byte Akai APC Mini MK2 true RGB static pad LED SysEx frame for pads `start..=end`.
#[must_use]
pub const fn encode_apc_mini_mk2_rgb_sysex(start_pad: u8, end_pad: u8, rgb: [u8; 3]) -> [u8; 16] {
    let r = rgb[0];
    let g = rgb[1];
    let b = rgb[2];
    [
        0xF0,
        0x47,
        0x7F,
        0x4F,
        0x24,
        0x00,
        0x08,
        start_pad & 0x7F,
        end_pad & 0x7F,
        r >> 7,
        r & 0x7F,
        g >> 7,
        g & 0x7F,
        b >> 7,
        b & 0x7F,
        0xF7,
    ]
}

/// Build a 3-byte DJ TechTools MIDI Fighter Twister encoder RGB LED CC message (default Channel 2).
#[must_use]
pub const fn encode_mft_encoder_color_cc(channel_0based: u8, encoder_cc: u8, color_idx: u8) -> [u8; 3] {
    [0xB0 | (channel_0based & 0x0F), encoder_cc & 0x7F, color_idx & 0x7F]
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn speed_editor_auth_and_input_decoders() {
        // Deterministic verification of auth algorithm + jog/key/battery reports
        let r0 = bmd_speed_editor_auth(0);
        assert_eq!(r0, BMD_AUTH_EVEN_TBL[0]);
        assert_eq!(
            decode_speed_editor_input(&[0x03, 0x00, 0xFC, 0xFF, 0xFF, 0xFF, 0x00]),
            Some(SpeedEditorEvent::Jog { mode: 0, value: -4 })
        );
        assert_eq!(
            decode_speed_editor_input(&[0x07, 0x01, 88]),
            Some(SpeedEditorEvent::Battery { charging: true, percent: 88 })
        );
    }

    #[test]
    fn wave3_quadcast2_and_apc_mini_mk2_frames() {
        let mut raw = [0u8; 16];
        raw[4] = 1;
        raw[5] = 1;
        raw[8] = (-12i8) as u8;
        raw[10] = 255;
        raw[11] = 128;
        raw[13] = 64;
        raw[14] = 0x80;
        raw[15] = 100;
        let cfg = Wave3Config::decode(raw);
        assert!(cfg.mic_muted && cfg.clipguard);
        assert_eq!(cfg.hp_volume_db, -12);
        assert_eq!(cfg.ring_rgb, [255, 128, 64]);
        assert_eq!(cfg.apply_to([0u8; 16]), raw);

        assert_eq!(decode_hyperx_quadcast2_mute(&[0x77, 0x06, 0x01]), Some(true));
        assert_eq!(decode_hyperx_quadcast2_mute(&[0x77, 0x06, 0x00]), Some(false));

        let sysex = encode_apc_mini_mk2_rgb_sysex(0, 63, [255, 0, 128]);
        assert_eq!(sysex[0], 0xF0);
        assert_eq!(sysex[15], 0xF7);
        assert_eq!(&sysex[9..11], &[1, 127]); // 255 = (1<<7)|127 (1+7 split)
    }
}
