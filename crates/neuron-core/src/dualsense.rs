// SPDX-FileCopyrightText: 2026 Woflo Labs
// SPDX-License-Identifier: GPL-3.0-or-later
// Additional permission: Neuron-Woflo exception; see repository-root LICENSE.md.

//! Sony DualSense (`0x054C:0x0CE6`) & DualSense Edge (`0x054C:0x0DF2`) HID output dialect.
//!
//! Verified against Linux `drivers/hid/hid-playstation.c`, `nowrep/dualsensectl`, and Nielk1's
//! DualSense trigger effect generator:
//! - **USB Output Report `0x02`** (63 bytes: `1B report_id + 47B common + 15B pad`).
//! - **Bluetooth Output Report `0x31`** (78 bytes: `0x31, (seq << 4), 0x10, 47B common, 24B pad, 4B LE CRC-32`).
//! - **Bluetooth CRC-32**: standard reflected IEEE 802.3 (`0xEDB88320`) seeded with prefix byte
//!   `0xA2` (`PS_OUTPUT_CRC32_SEED`) hashed over `report[0..74]` and written little-endian to
//!   `report[74..78]`.
//! - **Bluetooth lightbar init**: exposes `valid_flag2` (`BIT(1)` lightbar setup) + `lightbar_setup`
//!   (`BIT(1)` fade-out) and `COMPATIBLE_VIBRATION2` (`BIT(2)`) for DualSense fw >= 0x0224 / Edge.
//! - **Official Adaptive Trigger opcodes**: `0x05` Off, `0x21` Feedback, `0x25` Weapon, `0x26`
//!   Vibration (zero-valued strength/amplitude/frequency emits `Off` per Sony's official behavior).

use std::sync::atomic::{AtomicU8, Ordering};

use anyhow::Result;

use crate::facet::{CapabilityBackend, HardwareDescriptor, ZoneGeometry};
use crate::transport::Transport;

pub const VID_SONY: u16 = 0x054C;
pub const PID_DUALSENSE: u16 = 0x0CE6;
pub const PID_DUALSENSE_EDGE: u16 = 0x0DF2;

pub const DUALSENSE_USB_REPORT_ID: u8 = 0x02;
pub const DUALSENSE_USB_REPORT_LEN: usize = 63;

pub const DUALSENSE_BT_REPORT_ID: u8 = 0x31;
pub const DUALSENSE_BT_REPORT_LEN: usize = 78;

/// DualSense USB standard input report (`0x01`, 64 bytes).
pub const DS_USB_IN_REPORT_ID: u8 = 0x01;
/// DualSense Bluetooth full input report (`0x31`, 78 bytes).
pub const DS_BT_IN_REPORT_ID: u8 = 0x31;

/// Decoded DualSense input state (sticks, analog triggers, D-pad, buttons, battery).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DualSenseInputState {
    pub lx: u8,
    pub ly: u8,
    pub rx: u8,
    pub ry: u8,
    pub l2: u8,
    pub r2: u8,
    /// D-pad hat value (`0` = N, `1` = NE, ..., `7` = NW, `8` = released).
    pub dpad: u8,
    /// Packed button bitmask (bits 0..3: Square/Cross/Circle/Triangle, bits 4..11: L1/R1/L2/R2/Create/Options/L3/R3, bits 12..14: PS/Touchpad/Mute).
    pub buttons: u16,
    /// Battery percentage (`0..=100`, 10% hardware steps).
    pub battery_percent: u8,
    pub charging: bool,
}

fn decode_input_payload(p: &[u8]) -> Option<DualSenseInputState> {
    if p.len() < 54 {
        return None;
    }
    let lx = p[0];
    let ly = p[1];
    let rx = p[2];
    let ry = p[3];
    let l2 = p[4];
    let r2 = p[5];
    let b0 = p[7];
    let b1 = p[8];
    let b2 = p[9];
    let dpad = b0 & 0x0F;
    let face = u16::from((b0 >> 4) & 0x0F);
    let buttons = face | (u16::from(b1) << 4) | (u16::from(b2 & 0x07) << 12);
    let batt_raw = p[52];
    let level_nib = batt_raw & 0x0F;
    let status_nib = (batt_raw >> 4) & 0x0F;
    let charging = matches!(status_nib, 0x01 | 0x02);
    let battery_percent = if status_nib == 0x02 {
        100
    } else {
        (level_nib.saturating_mul(10).saturating_add(5)).min(100)
    };
    Some(DualSenseInputState {
        lx,
        ly,
        rx,
        ry,
        l2,
        r2,
        dpad,
        buttons,
        battery_percent,
        charging,
    })
}

/// Parse a DualSense USB input report (Report ID `0x01`, >= 55 bytes).
#[must_use]
pub fn parse_usb_input_report(report: &[u8]) -> Option<DualSenseInputState> {
    if report.first() != Some(&DS_USB_IN_REPORT_ID) || report.len() < 55 {
        return None;
    }
    decode_input_payload(&report[1..])
}

/// Parse a DualSense Bluetooth full input report (Report ID `0x31`, >= 56 bytes).
#[must_use]
pub fn parse_bt_input_report(report: &[u8]) -> Option<DualSenseInputState> {
    if report.first() != Some(&DS_BT_IN_REPORT_ID) || report.len() < 56 {
        return None;
    }
    decode_input_payload(&report[2..])
}
const DUALSENSE_BT_OUTPUT_TAG: u8 = 0x10;
const PS_OUTPUT_CRC32_SEED: u8 = 0xA2;

const VALID0_COMPAT_VIBRATION: u8 = 1 << 0;
const VALID0_HAPTICS_SELECT: u8 = 1 << 1;
const VALID0_RIGHT_TRIGGER: u8 = 1 << 2;
const VALID0_LEFT_TRIGGER: u8 = 1 << 3;

const VALID1_MIC_MUTE_LED: u8 = 1 << 0;
const VALID1_LIGHTBAR_CTRL: u8 = 1 << 2;
const VALID1_RELEASE_LEDS: u8 = 1 << 3;
const VALID1_PLAYER_LEDS: u8 = 1 << 4;

const VALID2_LIGHTBAR_SETUP_CTRL: u8 = 1 << 1;
const VALID2_COMPATIBLE_VIBRATION2: u8 = 1 << 2;
const LIGHTBAR_SETUP_LIGHT_OUT: u8 = 1 << 1;

const TRIGGER_OP_OFF: u8 = 0x05;
const TRIGGER_OP_FEEDBACK: u8 = 0x21;
const TRIGGER_OP_WEAPON: u8 = 0x25;
const TRIGGER_OP_VIBRATION: u8 = 0x26;

/// DualSense transport framing mode.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DualSenseBus {
    Usb,
    Bluetooth,
}

/// Official Sony DualSense adaptive trigger effect encoded into an 11-byte trigger block.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TriggerEffect {
    /// Disable resistance and release motor (`0x05`).
    Off,
    /// Continuous resistance starting at `position` (`0..=9`) with `strength` (`1..=8`, `0` -> `Off`).
    Feedback { position: u8, strength: u8 },
    /// Clickable resistance section between `start` (`2..=7`) and `end` (`start+1..=8`, `strength == 0` -> `Off`).
    Weapon { start: u8, end: u8, strength: u8 },
    /// Trigger motor vibration starting at `position` (`0..=9`), `amplitude` (`1..=8`), `frequency_hz` (`1..=255`; `0` -> `Off`).
    Vibration {
        position: u8,
        amplitude: u8,
        frequency_hz: u8,
    },
}

impl TriggerEffect {
    /// Encode into the 11-byte DualSense trigger block (`[mode, param0..param9]`).
    /// Zero-valued `strength`, `amplitude`, or `frequency_hz` emits `Off` (`0x05`) per Sony spec.
    #[must_use]
    pub fn encode(self) -> [u8; 11] {
        let mut block = [0u8; 11];
        match self {
            Self::Off => {
                block[0] = TRIGGER_OP_OFF;
            }
            Self::Feedback { position, strength } => {
                if strength == 0 {
                    block[0] = TRIGGER_OP_OFF;
                    return block;
                }
                let pos = position.min(9);
                let force = strength.min(8) - 1;
                let mut active_zones: u16 = 0;
                let mut force_zones: u32 = 0;
                for zone in pos..10 {
                    active_zones |= 1u16 << zone;
                    force_zones |= u32::from(force) << (u32::from(zone) * 3);
                }
                block[0] = TRIGGER_OP_FEEDBACK;
                block[1] = (active_zones & 0xFF) as u8;
                block[2] = (active_zones >> 8) as u8;
                let fz = force_zones.to_le_bytes();
                block[3] = fz[0];
                block[4] = fz[1];
                block[5] = fz[2];
                block[6] = fz[3];
            }
            Self::Weapon {
                start,
                end,
                strength,
            } => {
                if strength == 0 {
                    block[0] = TRIGGER_OP_OFF;
                    return block;
                }
                let s = start.clamp(2, 7);
                let e = end.clamp(s + 1, 8);
                let force = strength.min(8) - 1;
                let start_and_stop: u16 = (1u16 << s) | (1u16 << e);
                block[0] = TRIGGER_OP_WEAPON;
                block[1] = (start_and_stop & 0xFF) as u8;
                block[2] = (start_and_stop >> 8) as u8;
                block[3] = force;
            }
            Self::Vibration {
                position,
                amplitude,
                frequency_hz,
            } => {
                if amplitude == 0 || frequency_hz == 0 {
                    block[0] = TRIGGER_OP_OFF;
                    return block;
                }
                let pos = position.min(9);
                let amp = amplitude.min(8) - 1;
                let mut active_zones: u16 = 0;
                let mut amp_zones: u32 = 0;
                for zone in pos..10 {
                    active_zones |= 1u16 << zone;
                    amp_zones |= u32::from(amp) << (u32::from(zone) * 3);
                }
                block[0] = TRIGGER_OP_VIBRATION;
                block[1] = (active_zones & 0xFF) as u8;
                block[2] = (active_zones >> 8) as u8;
                let az = amp_zones.to_le_bytes();
                block[3] = az[0];
                block[4] = az[1];
                block[5] = az[2];
                block[6] = az[3];
                block[9] = frequency_hz;
            }
        }
        block
    }
}

/// Desired DualSense output state update (only `Some(...)` / `true` facets set their valid bits).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct DualSenseOutputState {
    pub rumble: Option<(u8, u8)>,
    /// Enable `COMPATIBLE_VIBRATION2` (`valid_flag2 BIT(2)`) for DualSense fw >= 0x0224 / Edge.
    pub compat_vibration2: bool,
    pub left_trigger: Option<TriggerEffect>,
    pub right_trigger: Option<TriggerEffect>,
    pub lightbar_rgb: Option<[u8; 3]>,
    /// Fade out firmware startup lightbar animation (required on Bluetooth before RGB updates take hold).
    pub lightbar_fade_out: bool,
    /// Release LED control back to firmware (`valid_flag1 BIT(3)`).
    pub release_leds: bool,
    pub player_leds: Option<u8>,
    pub mute_led: Option<u8>,
}

/// Encode the 47-byte `dualsense_output_report_common` payload shared by USB `0x02` and BT `0x31`.
#[must_use]
pub fn encode_common_payload(state: DualSenseOutputState) -> [u8; 47] {
    let mut c = [0u8; 47];
    let mut valid0 = 0u8;
    let mut valid1 = 0u8;
    let mut valid2 = 0u8;

    if let Some((left, right)) = state.rumble {
        valid0 |= VALID0_COMPAT_VIBRATION | VALID0_HAPTICS_SELECT;
        if state.compat_vibration2 {
            valid2 |= VALID2_COMPATIBLE_VIBRATION2;
        }
        c[2] = right;
        c[3] = left;
    }
    if let Some(mute) = state.mute_led {
        valid1 |= VALID1_MIC_MUTE_LED;
        c[8] = mute.min(2);
    }
    if let Some(rt) = state.right_trigger {
        valid0 |= VALID0_RIGHT_TRIGGER;
        c[10..21].copy_from_slice(&rt.encode());
    }
    if let Some(lt) = state.left_trigger {
        valid0 |= VALID0_LEFT_TRIGGER;
        c[21..32].copy_from_slice(&lt.encode());
    }
    if state.lightbar_fade_out {
        valid2 |= VALID2_LIGHTBAR_SETUP_CTRL;
        c[41] = LIGHTBAR_SETUP_LIGHT_OUT;
    }
    if state.release_leds {
        valid1 |= VALID1_RELEASE_LEDS;
    } else {
        if let Some(mask) = state.player_leds {
            valid1 |= VALID1_PLAYER_LEDS;
            c[43] = mask & 0x1F;
        }
        if let Some([r, g, b]) = state.lightbar_rgb {
            valid1 |= VALID1_LIGHTBAR_CTRL;
            c[44] = r;
            c[45] = g;
            c[46] = b;
        }
    }

    c[0] = valid0;
    c[1] = valid1;
    c[38] = valid2;
    c
}

/// Build a 63-byte DualSense USB Output Report (`0x02`).
#[must_use]
pub fn build_usb_output_report(state: DualSenseOutputState) -> [u8; DUALSENSE_USB_REPORT_LEN] {
    let mut out = [0u8; DUALSENSE_USB_REPORT_LEN];
    out[0] = DUALSENSE_USB_REPORT_ID;
    out[1..48].copy_from_slice(&encode_common_payload(state));
    out
}

/// Build a 78-byte DualSense Bluetooth Output Report (`0x31`) with trailing LE CRC-32 seeded with `0xA2`.
#[must_use]
pub fn build_bt_output_report(
    state: DualSenseOutputState,
    seq: u8,
) -> [u8; DUALSENSE_BT_REPORT_LEN] {
    let mut out = [0u8; DUALSENSE_BT_REPORT_LEN];
    out[0] = DUALSENSE_BT_REPORT_ID;
    out[1] = (seq & 0x0F) << 4;
    out[2] = DUALSENSE_BT_OUTPUT_TAG;
    out[3..50].copy_from_slice(&encode_common_payload(state));

    let crc = dualsense_bt_crc32(&out[..74]);
    out[74..78].copy_from_slice(&crc.to_le_bytes());
    out
}

/// Pure-Rust IEEE 802.3 reflected CRC-32 (`0xEDB88320`) seeded with `0xA2` (`PS_OUTPUT_CRC32_SEED`)
/// followed by `report_prefix` (`&bt_report[..74]`).
#[must_use]
pub fn dualsense_bt_crc32(report_prefix: &[u8]) -> u32 {
    let mut crc = crc32_update(0xFFFF_FFFF, &[PS_OUTPUT_CRC32_SEED]);
    crc = crc32_update(crc, report_prefix);
    !crc
}

const CRC32_TABLE: [u32; 256] = {
    let mut table = [0u32; 256];
    let mut i = 0usize;
    while i < 256 {
        let mut c = i as u32;
        let mut b = 0;
        while b < 8 {
            let mask = (c & 1).wrapping_neg();
            c = (c >> 1) ^ (0xEDB8_8320 & mask);
            b += 1;
        }
        table[i] = c;
        i += 1;
    }
    table
};

#[inline]
pub(crate) fn crc32_update(mut crc: u32, data: &[u8]) -> u32 {
    for &byte in data {
        crc = CRC32_TABLE[((crc ^ u32::from(byte)) & 0xFF) as usize] ^ (crc >> 8);
    }
    crc
}

/// Check if `(vid, pid)` is a Sony DualSense / DualSense Edge controller.
#[must_use]
pub const fn is_dualsense(vid: u16, pid: u16) -> bool {
    vid == VID_SONY && matches!(pid, PID_DUALSENSE | PID_DUALSENSE_EDGE)
}

/// Owned Sony DualSense backend implementing Neuron's [`CapabilityBackend`] spine.
pub struct DualSenseBackend {
    pub name: Option<String>,
    pub bus: DualSenseBus,
    transport: Box<dyn Transport>,
    bt_seq: AtomicU8,
    bt_lightbar_initialized: std::sync::atomic::AtomicBool,
}

impl DualSenseBackend {
    #[must_use]
    pub fn new(name: Option<String>, bus: DualSenseBus, transport: Box<dyn Transport>) -> Self {
        Self {
            name,
            bus,
            transport,
            bt_seq: AtomicU8::new(0),
            bt_lightbar_initialized: std::sync::atomic::AtomicBool::new(false),
        }
    }

    /// Fade out the firmware startup animation over Bluetooth so subsequent lightbar RGB writes
    /// take immediate effect (matches Linux `hid-playstation.c`).
    pub fn init_bluetooth_lightbar(&self) -> Result<()> {
        if self.bus != DualSenseBus::Bluetooth {
            return Ok(());
        }
        self.write_state(DualSenseOutputState {
            lightbar_fade_out: true,
            ..DualSenseOutputState::default()
        })
    }

    /// Transmit an output state update (adaptive triggers, rumble, lightbar, player LEDs).
    /// On Bluetooth, automatically sends `lightbar_fade_out = true` on the first lightbar RGB
    /// write so Sony's BT startup animation yields control to host RGB frames.
    /// Explicit lightbar blackout (`[0, 0, 0]`): allowed even when workplace policy revokes
    /// lighting (still enforces VID allowlist).
    pub fn blackout(&self) -> Result<()> {
        self.write_state_inner(
            DualSenseOutputState {
                lightbar_rgb: Some([0, 0, 0]),
                ..DualSenseOutputState::default()
            },
            true,
        )
    }

    pub fn write_state(&self, state: DualSenseOutputState) -> Result<()> {
        self.write_state_inner(state, false)
    }

    fn write_state_inner(
        &self,
        mut state: DualSenseOutputState,
        is_explicit_blackout: bool,
    ) -> Result<()> {
        let class = if is_explicit_blackout {
            crate::safety::WriteClass::BlackoutOrRelease
        } else if state.lightbar_rgb.is_some() || state.player_leds.is_some() || state.mute_led.is_some() {
            crate::safety::WriteClass::Lighting
        } else {
            crate::safety::WriteClass::HardwareConfig
        };
        crate::safety::gate_write(class, Some(VID_SONY))?;
        match self.bus {
            DualSenseBus::Usb => {
                let pkt = build_usb_output_report(state);
                self.transport.write_output(&pkt)
            }
            DualSenseBus::Bluetooth => {
                if state.lightbar_rgb.is_some()
                    && !self.bt_lightbar_initialized.load(Ordering::Relaxed)
                {
                    state.lightbar_fade_out = true;
                }
                let seq = self.bt_seq.fetch_add(1, Ordering::Relaxed) & 0x0F;
                let pkt = build_bt_output_report(state, seq);
                self.transport.write_output(&pkt)?;
                if state.lightbar_fade_out {
                    self.bt_lightbar_initialized.store(true, Ordering::Relaxed);
                }
                Ok(())
            }
        }
    }
}

impl CapabilityBackend for DualSenseBackend {
    fn describe(&self) -> HardwareDescriptor {
        HardwareDescriptor {
            dialect: "dualsense",
            name: self.name.clone(),
            capabilities: vec!["lighting", "haptics", "adaptive-triggers"],
            zones: vec![ZoneGeometry::Single],
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn usb_and_bt_report_offsets_valid_flag2_and_crc32_match_linux_driver() {
        let state = DualSenseOutputState {
            rumble: Some((0x40, 0x80)),
            compat_vibration2: true,
            right_trigger: Some(TriggerEffect::Feedback {
                position: 2,
                strength: 6,
            }),
            left_trigger: Some(TriggerEffect::Weapon {
                start: 2,
                end: 6,
                strength: 8,
            }),
            lightbar_rgb: Some([0x11, 0x22, 0x33]),
            lightbar_fade_out: true,
            release_leds: false,
            player_leds: Some(0x04),
            mute_led: Some(1),
        };

        let usb = build_usb_output_report(state);
        assert_eq!(usb.len(), 63);
        assert_eq!(usb[0], 0x02);
        assert_eq!(usb[39], VALID2_LIGHTBAR_SETUP_CTRL | VALID2_COMPATIBLE_VIBRATION2);
        assert_eq!(usb[42], LIGHTBAR_SETUP_LIGHT_OUT);

        let bt = build_bt_output_report(state, 5);
        assert_eq!(bt.len(), 78);
        assert_eq!(bt[0], 0x31);
        assert_eq!(bt[1], 0x50);
        assert_eq!(bt[2], 0x10);
        assert_eq!(&bt[3..50], &usb[1..48]);

        let mut combined = Vec::with_capacity(75);
        combined.push(PS_OUTPUT_CRC32_SEED);
        combined.extend_from_slice(&bt[..74]);
        let expected_crc = !crc32_update(0xFFFF_FFFF, &combined);
        assert_eq!(&bt[74..78], &expected_crc.to_le_bytes());
    }

    #[test]
    fn zero_trigger_params_emit_off_per_sony_spec() {
        assert_eq!(TriggerEffect::Feedback { position: 2, strength: 0 }.encode()[0], TRIGGER_OP_OFF);
        assert_eq!(TriggerEffect::Weapon { start: 2, end: 6, strength: 0 }.encode()[0], TRIGGER_OP_OFF);
        assert_eq!(
            TriggerEffect::Vibration { position: 0, amplitude: 0, frequency_hz: 40 }.encode()[0],
            TRIGGER_OP_OFF
        );
        assert_eq!(
            TriggerEffect::Vibration { position: 0, amplitude: 4, frequency_hz: 0 }.encode()[0],
            TRIGGER_OP_OFF
        );
    }

    #[test]
    fn crc32_standard_check_vector_123456789() {
        let crc = !crc32_update(0xFFFF_FFFF, b"123456789");
        assert_eq!(crc, 0xCBF4_3926);
    }
}
