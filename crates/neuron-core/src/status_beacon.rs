// SPDX-FileCopyrightText: 2026 Woflo Labs
// SPDX-License-Identifier: GPL-3.0-or-later
// Additional permission: Neuron-Woflo exception; see repository-root LICENSE.md.

//! Unified USB HID desk status beacons (`blink(1)`, Luxafor Flag, Kuando Busylight).
//!
//! Compact, zero-cloud HID output sinks for Neuron's `OnAir`, focus, call, and build-status
//! indicators with verified HID feature/output report wire layouts.

use anyhow::Result;

use crate::facet::{CapabilityBackend, HardwareDescriptor, ZoneGeometry};
use crate::transport::Transport;

pub const VID_BLINK1: u16 = 0x27B8;
pub const PID_BLINK1: u16 = 0x01ED;

pub const VID_LUXAFOR: u16 = 0x04D8;
pub const PID_LUXAFOR_FLAG: u16 = 0xF372;

pub const VID_KUANDO: u16 = 0x27BB;
pub const PID_KUANDO_ALPHA_A: u16 = 0x3BCA;
pub const PID_KUANDO_ALPHA_B: u16 = 0x3BCB;
pub const PID_KUANDO_OMEGA_A: u16 = 0x3BCD;
pub const PID_KUANDO_ALPHA_C: u16 = 0x3BCE;
pub const PID_KUANDO_OMEGA_B: u16 = 0x3BCF;

/// Supported USB HID desk status beacon families.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BeaconKind {
    /// ThingM `blink(1)` (`0x27B8:0x01ED`) — 2 RGB LEDs, Feature Report `0x01` + `servertickle` watchdog.
    Blink1,
    /// Luxafor Flag (`0x04D8:0xF372`) — 6 RGB LEDs (3 per side), 8-byte Output Report.
    LuxaforFlag,
    /// Kuando Busylight Alpha/Omega (`0x27BB:*`) — single RGB dome, 64-byte Output Report with 0..100 RGB scale + BE16 checksum.
    KuandoBusylight,
}

impl BeaconKind {
    /// Classify a USB HID beacon from `(vid, pid)`.
    #[must_use]
    pub const fn from_vid_pid(vid: u16, pid: u16) -> Option<Self> {
        match (vid, pid) {
            (VID_BLINK1, PID_BLINK1) => Some(Self::Blink1),
            (VID_LUXAFOR, PID_LUXAFOR_FLAG) => Some(Self::LuxaforFlag),
            (
                VID_KUANDO,
                PID_KUANDO_ALPHA_A
                | PID_KUANDO_ALPHA_B
                | PID_KUANDO_OMEGA_A
                | PID_KUANDO_ALPHA_C
                | PID_KUANDO_OMEGA_B,
            ) => Some(Self::KuandoBusylight),
            _ => None,
        }
    }

    #[must_use]
    pub const fn dialect_name(self) -> &'static str {
        match self {
            Self::Blink1 => "beacon-blink1",
            Self::LuxaforFlag => "beacon-luxafor",
            Self::KuandoBusylight => "beacon-kuando",
        }
    }
}

// ============================================================================
// ThingM blink(1) (0x27B8:0x01ED) — Feature Report 0x01 (9-byte buffer)
// ============================================================================

#[inline]
const fn normalize_blink1_led(led: u8) -> u8 {
    if led > 2 { 0 } else { led }
}

/// Build a `blink(1)` `'c'` fade-to-RGB Feature Report (`fade_ms` quantized to 10 ms units,
/// minimum `1` tick when `fade_ms > 0`). `led`: `0` = all, `1` = LED 1, `2` = LED 2 (mk2+).
#[must_use]
pub fn blink1_fade_rgb(r: u8, g: u8, b: u8, fade_ms: u32, led: u8) -> [u8; 9] {
    let raw_ticks = fade_ms.div_ceil(10);
    let ticks = raw_ticks.min(u32::from(u16::MAX)) as u16;
    let [th, tl] = ticks.to_be_bytes();
    [0x01, b'c', r, g, b, th, tl, normalize_blink1_led(led), 0x00]
}

/// Build a `blink(1)` `'n'` immediate RGB Feature Report.
#[must_use]
pub const fn blink1_set_rgb(r: u8, g: u8, b: u8, led: u8) -> [u8; 9] {
    [0x01, b'n', r, g, b, 0x00, 0x00, normalize_blink1_led(led), 0x00]
}

/// Build a `blink(1)` `'D'` `servertickle` hardware watchdog Feature Report.
/// When `enable` is `true`, `timeout_ms` is clamped to at least 1 tick (`10 ms`) so sub-10ms
/// values never arm an instant-fire `0`-tick watchdog.
#[must_use]
pub fn blink1_servertickle(enable: bool, timeout_ms: u32, maintain_state: bool) -> [u8; 9] {
    let min_ticks = u32::from(enable);
    let ticks = (timeout_ms / 10).max(min_ticks).min(u32::from(u16::MAX)) as u16;
    let [th, tl] = ticks.to_be_bytes();
    [
        0x01,
        b'D',
        u8::from(enable),
        th,
        tl,
        u8::from(maintain_state),
        0x00,
        0x00,
        0x00,
    ]
}

/// Build a `blink(1)` `'v'` firmware version query Feature Report.
#[must_use]
pub const fn blink1_version_query() -> [u8; 9] {
    [0x01, b'v', 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00]
}

/// Parse a `blink(1)` `'v'` Feature Report reply into `major * 100 + minor` (e.g. `302`).
/// Validates Report ID (`0x01`), command echo (`'v'`), minimum length (`>= 8`), and ASCII digits.
#[must_use]
pub fn blink1_parse_version(reply: &[u8]) -> Option<u16> {
    if reply.len() < 8 || reply[0] != 0x01 || reply[1] != b'v' {
        return None;
    }
    let major = reply[3];
    let minor = reply[4];
    if !major.is_ascii_digit() || !minor.is_ascii_digit() {
        return None;
    }
    Some(u16::from(major - b'0') * 100 + u16::from(minor - b'0'))
}

// ============================================================================
// Luxafor Flag (0x04D8:0xF372) — 8-byte Output Report (+ leading 0x00 Report ID)
// ============================================================================

/// Target LED selector for Luxafor Flag.
///
/// Note: hardware revisions and host tools disagree on whether `0x41`/`0x42` maps to Back vs
/// Front, so they are named `SideA (0x41)` and `SideB (0x42)` unambiguously here.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LuxaforTarget {
    All,
    SideA,
    SideB,
    Led(u8),
}

impl LuxaforTarget {
    /// Wire target byte (`Led(n)` clamps to `1..=6` so 0-indexed bugs never light `All`).
    #[must_use]
    pub const fn wire_byte(self) -> u8 {
        match self {
            Self::All => 0xFF,
            Self::SideA => 0x41,
            Self::SideB => 0x42,
            Self::Led(n) => {
                if n < 1 {
                    1
                } else if n > 6 {
                    6
                } else {
                    n
                }
            }
        }
    }
}

/// Build a Luxafor static RGB Output Report (9 bytes with leading `0x00` Report ID for Windows/hidraw parity).
#[must_use]
pub const fn luxafor_static_rgb(target: LuxaforTarget, r: u8, g: u8, b: u8) -> [u8; 9] {
    [0x00, 0x01, target.wire_byte(), r, g, b, 0x00, 0x00, 0x00]
}

/// Build a Luxafor fade-to-RGB Output Report (`speed`: `0..=255`, lower = faster).
#[must_use]
pub const fn luxafor_fade_rgb(target: LuxaforTarget, r: u8, g: u8, b: u8, speed: u8) -> [u8; 9] {
    [0x00, 0x02, target.wire_byte(), r, g, b, speed, 0x00, 0x00]
}

// ============================================================================
// Kuando Busylight (0x27BB:*) — 64-byte Output Report (+ leading 0x00 Report ID)
// ============================================================================

const KUANDO_OP_JUMP: u8 = 0x10;
const KUANDO_OP_KEEPALIVE: u8 = 0x80;

/// Recommended Kuando Busylight hardware keepalive timeout (max 15s).
pub const KUANDO_KEEPALIVE_TIMEOUT_SECS: u8 = 15;
/// Recommended host keepalive refresh interval (8-10s prevents uncommanded flash).
pub const KUANDO_KEEPALIVE_INTERVAL_SECS: u64 = 8;

/// Scale an 8-bit RGB channel (`0..=255`) into Kuando's `0..=100` wire range (rounded to nearest).
#[inline]
#[must_use]
pub const fn kuando_scale_rgb(channel: u8) -> u8 {
    (((channel as u16) * 100 + 127) / 255) as u8
}

/// Build a 65-byte Kuando Busylight static color Output Report (leading `0x00` Report ID + 64B payload).
#[must_use]
pub fn kuando_solid_rgb(r: u8, g: u8, b: u8) -> [u8; 65] {
    let mut buf = [0u8; 65];
    let mut payload = [0u8; 64];
    // Step 0: Jump to step 0 (steady color), repeat=0, RGB scaled 0..100, duty_on=1, duty_off=0,
    // audio byte = 0x00 (silent: do not set bit 7 update/ringtone).
    payload[0] = KUANDO_OP_JUMP;
    payload[1] = 0;
    payload[2] = kuando_scale_rgb(r);
    payload[3] = kuando_scale_rgb(g);
    payload[4] = kuando_scale_rgb(b);
    payload[5] = 0x01;
    payload[6] = 0x00;
    payload[7] = 0x00;
    kuando_finalize_footer(&mut payload);
    buf[1..65].copy_from_slice(&payload);
    buf
}

/// Build a 65-byte Kuando Busylight pulsing color Output Report (duty cycles in 0.1s ticks,
/// silent `audio = 0x00`, leading `0x00` Report ID for Windows 11 compatibility).
#[must_use]
pub fn kuando_pulse_rgb(r: u8, g: u8, b: u8, duty_on: u8, duty_off: u8) -> [u8; 65] {
    let mut buf = [0u8; 65];
    let mut payload = [0u8; 64];
    payload[0] = KUANDO_OP_JUMP;
    payload[1] = 0;
    payload[2] = kuando_scale_rgb(r);
    payload[3] = kuando_scale_rgb(g);
    payload[4] = kuando_scale_rgb(b);
    payload[5] = duty_on.max(1);
    payload[6] = duty_off;
    payload[7] = 0x00;
    kuando_finalize_footer(&mut payload);
    buf[1..65].copy_from_slice(&payload);
    buf
}


/// Kuando Busylight hardware ringtone IDs (shifted into bits 3..6 of payload byte 7).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(u8)]
pub enum KuandoRingtone {
    Off = 0,
    OpenOffice = 1,
    Quiet = 2,
    Funky = 3,
    FairyTale = 4,
    KuandoTrain = 5,
    TelephoneNordic = 6,
    TelephoneOriginal = 7,
    TelephonePickMeUp = 8,
    Buzz = 11,
}

/// Encode Kuando payload byte 7: bit 7 (`0x80`) = update audio, bits 3..6 = ringtone, bits 0..2 = volume (`0..=7`).
#[must_use]
pub const fn kuando_audio_byte(ringtone: KuandoRingtone, volume_0_to_7: u8) -> u8 {
    if matches!(ringtone, KuandoRingtone::Off) {
        return 0x80; // explicit mute/stop audio
    }
    let vol = if volume_0_to_7 > 7 { 7 } else { volume_0_to_7 };
    0x80 | ((ringtone as u8) << 3) | vol
}

/// Build a 65-byte Kuando Busylight color + optional ringtone/volume Output Report.
#[must_use]
pub fn kuando_rgb_with_audio(
    r: u8,
    g: u8,
    b: u8,
    duty_on: u8,
    duty_off: u8,
    ringtone: KuandoRingtone,
    volume_0_to_7: u8,
) -> [u8; 65] {
    let mut buf = [0u8; 65];
    let mut payload = [0u8; 64];
    payload[0] = KUANDO_OP_JUMP;
    payload[1] = 0;
    payload[2] = kuando_scale_rgb(r);
    payload[3] = kuando_scale_rgb(g);
    payload[4] = kuando_scale_rgb(b);
    payload[5] = duty_on.max(1);
    payload[6] = duty_off;
    payload[7] = kuando_audio_byte(ringtone, volume_0_to_7);
    kuando_finalize_footer(&mut payload);
    buf[1..65].copy_from_slice(&payload);
    buf
}

/// Build a 65-byte Kuando Busylight KeepAlive Output Report (`timeout_secs` clamped to `1..=15`s).
#[must_use]
pub fn kuando_keepalive(timeout_secs: u8) -> [u8; 65] {
    let mut buf = [0u8; 65];
    let mut payload = [0u8; 64];
    payload[0] = KUANDO_OP_KEEPALIVE | timeout_secs.clamp(1, 15);
    kuando_finalize_footer(&mut payload);
    buf[1..65].copy_from_slice(&payload);
    buf
}

fn kuando_finalize_footer(payload: &mut [u8; 64]) {
    // Footer pad bytes 59..61 = 0x00, 0x0F, 0xFF; bytes 62..63 = BE16 sum(payload[0..62]).
    payload[59] = 0x00;
    payload[60] = 0x0F;
    payload[61] = 0xFF;
    let checksum: u16 = payload[0..62]
        .iter()
        .fold(0u16, |acc, &b| acc.wrapping_add(u16::from(b)));
    let [hi, lo] = checksum.to_be_bytes();
    payload[62] = hi;
    payload[63] = lo;
}

// ============================================================================
// Unified CapabilityBackend
// ============================================================================

/// Owned USB HID status beacon backend implementing Neuron's [`CapabilityBackend`] spine.
pub struct StatusBeaconBackend {
    pub kind: BeaconKind,
    pub name: Option<String>,
    transport: Box<dyn Transport>,
}

impl StatusBeaconBackend {
    #[must_use]
    pub fn new(kind: BeaconKind, name: Option<String>, transport: Box<dyn Transport>) -> Self {
        Self {
            kind,
            name,
            transport,
        }
    }

    /// Set the beacon's solid status color.
    pub fn set_rgb(&self, r: u8, g: u8, b: u8) -> Result<()> {
        self.set_rgb_inner(r, g, b, false)
    }

    /// Explicit blackout (`0, 0, 0`): allowed even when workplace policy revokes lighting
    /// (still enforces VID allowlist).
    pub fn blackout(&self) -> Result<()> {
        self.set_rgb_inner(0, 0, 0, true)
    }

    fn set_rgb_inner(&self, r: u8, g: u8, b: u8, is_explicit_blackout: bool) -> Result<()> {
        let vid = match self.kind {
            BeaconKind::Blink1 => VID_BLINK1,
            BeaconKind::LuxaforFlag => VID_LUXAFOR,
            BeaconKind::KuandoBusylight => VID_KUANDO,
        };
        let policy = crate::ambient_workplace::active_workplace_policy_arc();
        let check = if is_explicit_blackout {
            policy.enforce_vid(vid)
        } else {
            policy.enforce_lighting(vid)
        };
        if let Err(denial) = check {
            anyhow::bail!("workplace policy denied {}: {}", denial.boundary, denial.reason);
        }
        match self.kind {
            BeaconKind::Blink1 => {
                let pkt = blink1_set_rgb(r, g, b, 0);
                self.transport.set_feature(&pkt)
            }
            BeaconKind::LuxaforFlag => {
                let pkt = luxafor_static_rgb(LuxaforTarget::All, r, g, b);
                self.transport.write_output(&pkt)
            }
            BeaconKind::KuandoBusylight => {
                let pkt = kuando_solid_rgb(r, g, b);
                self.transport.write_output(&pkt)
            }
        }
    }

    /// Send a watchdog / keepalive heartbeat if supported by this beacon family.
    pub fn send_keepalive(&self, timeout_secs: u8) -> Result<()> {
        let vid = match self.kind {
            BeaconKind::Blink1 => VID_BLINK1,
            BeaconKind::LuxaforFlag => VID_LUXAFOR,
            BeaconKind::KuandoBusylight => VID_KUANDO,
        };
        if let Err(denial) = crate::ambient_workplace::active_workplace_policy_arc().enforce_lighting(vid) {
            anyhow::bail!("workplace policy denied {}: {}", denial.boundary, denial.reason);
        }
        match self.kind {
            BeaconKind::Blink1 => {
                let ms = u32::from(timeout_secs.max(1)) * 1000;
                let pkt = blink1_servertickle(true, ms, false);
                self.transport.set_feature(&pkt)
            }
            BeaconKind::KuandoBusylight => {
                let pkt = kuando_keepalive(timeout_secs);
                self.transport.write_output(&pkt)
            }
            BeaconKind::LuxaforFlag => Ok(()),
        }
    }
}

impl CapabilityBackend for StatusBeaconBackend {
    fn describe(&self) -> HardwareDescriptor {
        let zone = match self.kind {
            BeaconKind::Blink1 => ZoneGeometry::Linear { count: 2 },
            BeaconKind::LuxaforFlag => ZoneGeometry::Linear { count: 6 },
            BeaconKind::KuandoBusylight => ZoneGeometry::Single,
        };
        HardwareDescriptor {
            dialect: self.kind.dialect_name(),
            name: self.name.clone(),
            capabilities: vec!["lighting", "status-beacon"],
            zones: vec![zone],
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn blink1_reports_servertickle_min_and_version_validation() {
        let fade = blink1_fade_rgb(0xFF, 0x80, 0x00, 1500, 1);
        assert_eq!(fade, [0x01, b'c', 0xFF, 0x80, 0x00, 0x00, 150, 1, 0x00]);
        // Sub-10ms non-zero fade rounds up to 1 tick instead of snapping to 0
        assert_eq!(blink1_fade_rgb(1, 2, 3, 5, 9)[6], 1);
        assert_eq!(blink1_fade_rgb(1, 2, 3, 5, 9)[7], 0); // out-of-range led wraps to 0 consistently

        // Enabled servertickle with sub-10ms timeout never arms 0 ticks
        let tickle_min = blink1_servertickle(true, 5, false);
        assert_eq!([tickle_min[3], tickle_min[4]], [0x00, 0x01]);

        let tickle = blink1_servertickle(true, 10_000, false);
        assert_eq!(tickle, [0x01, b'D', 1, 0x03, 0xE8, 0, 0, 0, 0]);

        let ver = blink1_parse_version(&[0x01, b'v', 0x00, b'3', b'2', 0, 0, 0, 0]);
        assert_eq!(ver, Some(302));
        // Wrong report ID / command / short length must be rejected
        assert_eq!(blink1_parse_version(&[0x02, b'v', 0, b'3', b'2', 0, 0, 0]), None);
        assert_eq!(blink1_parse_version(&[0x01, b'x', 0, b'3', b'2', 0, 0, 0]), None);
        assert_eq!(blink1_parse_version(&[0x01, b'v', 0, b'3', b'2']), None);
    }

    #[test]
    fn luxafor_encodes_targets_and_clamps_led_indices() {
        assert_eq!(
            luxafor_static_rgb(LuxaforTarget::All, 255, 0, 0),
            [0x00, 0x01, 0xFF, 255, 0, 0, 0, 0, 0]
        );
        assert_eq!(LuxaforTarget::Led(0).wire_byte(), 1);
        assert_eq!(LuxaforTarget::Led(9).wire_byte(), 6);
        assert_eq!(
            luxafor_fade_rgb(LuxaforTarget::Led(3), 0, 128, 255, 20),
            [0x00, 0x02, 0x03, 0, 128, 255, 20, 0, 0]
        );
    }

    #[test]
    fn kuando_rounds_rgb_to_100_clears_audio_bit_and_computes_be16_checksum() {
        let pkt = kuando_solid_rgb(255, 128, 2);
        assert_eq!(pkt[0], 0x00);
        let p = &pkt[1..65];
        assert_eq!(p[0], 0x10);
        assert_eq!(p[2], 100);
        assert_eq!(p[3], 50);
        assert_eq!(p[4], 1); // Rounded, not truncated to 0
        assert_eq!(p[7], 0x00); // Silent, no ringtone update bit
        assert_eq!(&p[59..62], &[0x00, 0x0F, 0xFF]);
        let expected: u16 = p[0..62].iter().map(|&b| u16::from(b)).sum();
        assert_eq!(u16::from_be_bytes([p[62], p[63]]), expected);

        let ka = kuando_keepalive(99);
        assert_eq!(ka[1], 0x8F);
    }
}
