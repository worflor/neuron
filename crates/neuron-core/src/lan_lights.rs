// SPDX-FileCopyrightText: 2026 Woflo Labs
// SPDX-License-Identifier: GPL-3.0-or-later
// Additional permission: Neuron-Woflo exception; see repository-root LICENSE.md.

//! Zero-dependency local LAN smart-lighting protocols:
//!
//! 1. **LIFX LAN Binary Protocol (UDP `56700`)**: 36-byte little-endian header + `SetColor` (`102`,
//!    49-byte stack frame), `SetLightPower` (`117`, 42-byte stack frame), and `SetPower` (`21`,
//!    38-byte stack frame) — zero heap allocations per frame, 60 FPS capable.
//! 2. **Govee LAN Control API (UDP `4003`)**: Local `turn`, `brightness` (`1..=100`), and `colorwc`
//!    (RGB or `colorTemInKelvin` `2000..=9000`) JSON commands.

use std::net::{SocketAddr, UdpSocket};
use std::sync::atomic::{AtomicU8, Ordering};

use anyhow::{bail, Result};

use crate::facet::{CapabilityBackend, HardwareDescriptor, ZoneGeometry};

// ============================================================================
// 1. LIFX LAN Binary Protocol (UDP 56700)
// ============================================================================

pub const LIFX_DEFAULT_PORT: u16 = 56700;
pub const LIFX_PROTOCOL: u16 = 1024;
pub const LIFX_MSG_SET_POWER: u16 = 21;
pub const LIFX_MSG_SET_COLOR: u16 = 102;
pub const LIFX_MSG_SET_LIGHT_POWER: u16 = 117;

/// Convert 8-bit RGB into LIFX HSBK (`hue`, `saturation`, `brightness` in `0..=65535`).
#[must_use]
pub fn rgb_to_lifx_hsb(rgb: [u8; 3]) -> (u16, u16, u16) {
    let r = f32::from(rgb[0]) / 255.0;
    let g = f32::from(rgb[1]) / 255.0;
    let b = f32::from(rgb[2]) / 255.0;
    let max = r.max(g).max(b);
    let min = r.min(g).min(b);
    let delta = max - min;
    let hue_frac = if delta <= 1e-6 {
        0.0
    } else if (max - r).abs() <= 1e-6 {
        ((g - b) / delta).rem_euclid(6.0) / 6.0
    } else if (max - g).abs() <= 1e-6 {
        (((b - r) / delta) + 2.0) / 6.0
    } else {
        (((r - g) / delta) + 4.0) / 6.0
    };
    let sat = if max <= 1e-6 { 0.0 } else { delta / max };
    (
        (hue_frac * 65535.0).round().clamp(0.0, 65535.0) as u16,
        (sat * 65535.0).round().clamp(0.0, 65535.0) as u16,
        (max * 65535.0).round().clamp(0.0, 65535.0) as u16,
    )
}

#[inline]
#[allow(clippy::too_many_arguments)]
const fn write_lifx_header(
    buf: &mut [u8],
    size: u16,
    tagged: bool,
    source: u32,
    target_mac: [u8; 6],
    ack_required: bool,
    sequence: u8,
    msg_type: u16,
) {
    let [sz0, sz1] = size.to_le_bytes();
    buf[0] = sz0;
    buf[1] = sz1;
    // bits 0..11 = 1024 (0x0400), bit 12 = addressable (1), bit 13 = tagged
    let proto_flags: u16 = LIFX_PROTOCOL | (1 << 12) | if tagged { 1 << 13 } else { 0 };
    let [p0, p1] = proto_flags.to_le_bytes();
    buf[2] = p0;
    buf[3] = p1;
    let [s0, s1, s2, s3] = source.to_le_bytes();
    buf[4] = s0;
    buf[5] = s1;
    buf[6] = s2;
    buf[7] = s3;
    buf[8] = target_mac[0];
    buf[9] = target_mac[1];
    buf[10] = target_mac[2];
    buf[11] = target_mac[3];
    buf[12] = target_mac[4];
    buf[13] = target_mac[5];
    buf[22] = if ack_required { 0x02 } else { 0x00 };
    buf[23] = sequence;
    let [t0, t1] = msg_type.to_le_bytes();
    buf[32] = t0;
    buf[33] = t1;
}

/// Build a 49-byte LIFX `SetColor` (`type = 102`) stack frame (zero heap allocations).
#[must_use]
#[allow(clippy::too_many_arguments)]
pub const fn build_lifx_set_color(
    source: u32,
    target_mac: [u8; 6],
    sequence: u8,
    ack_required: bool,
    hue: u16,
    sat: u16,
    bri: u16,
    kelvin: u16,
    duration_ms: u32,
) -> [u8; 49] {
    let mut pkt = [0u8; 49];
    let tagged = target_mac[0] == 0
        && target_mac[1] == 0
        && target_mac[2] == 0
        && target_mac[3] == 0
        && target_mac[4] == 0
        && target_mac[5] == 0;
    write_lifx_header(
        &mut pkt,
        49,
        tagged,
        source,
        target_mac,
        ack_required,
        sequence,
        LIFX_MSG_SET_COLOR,
    );
    let [h0, h1] = hue.to_le_bytes();
    let [sa0, sa1] = sat.to_le_bytes();
    let [b0, b1] = bri.to_le_bytes();
    let [k0, k1] = kelvin.to_le_bytes();
    let [d0, d1, d2, d3] = duration_ms.to_le_bytes();
    pkt[36] = 0; // reserved
    pkt[37] = h0;
    pkt[38] = h1;
    pkt[39] = sa0;
    pkt[40] = sa1;
    pkt[41] = b0;
    pkt[42] = b1;
    pkt[43] = k0;
    pkt[44] = k1;
    pkt[45] = d0;
    pkt[46] = d1;
    pkt[47] = d2;
    pkt[48] = d3;
    pkt
}

/// Build a 42-byte LIFX `SetLightPower` (`type = 117`) stack frame (`on` -> `65535`, `off` -> `0`).
#[must_use]
pub const fn build_lifx_set_light_power(
    source: u32,
    target_mac: [u8; 6],
    sequence: u8,
    on: bool,
    duration_ms: u32,
) -> [u8; 42] {
    let mut pkt = [0u8; 42];
    let tagged = target_mac[0] == 0
        && target_mac[1] == 0
        && target_mac[2] == 0
        && target_mac[3] == 0
        && target_mac[4] == 0
        && target_mac[5] == 0;
    write_lifx_header(
        &mut pkt,
        42,
        tagged,
        source,
        target_mac,
        false,
        sequence,
        LIFX_MSG_SET_LIGHT_POWER,
    );
    let level: u16 = if on { 65535 } else { 0 };
    let [l0, l1] = level.to_le_bytes();
    let [d0, d1, d2, d3] = duration_ms.to_le_bytes();
    pkt[36] = l0;
    pkt[37] = l1;
    pkt[38] = d0;
    pkt[39] = d1;
    pkt[40] = d2;
    pkt[41] = d3;
    pkt
}

/// Local LAN UDP client for LIFX bulbs, beams, and strips.
pub struct LifxBackend {
    pub name: String,
    pub addr: SocketAddr,
    pub target_mac: [u8; 6],
    pub source: u32,
    seq: AtomicU8,
}

impl LifxBackend {
    #[must_use]
    pub fn new(name: impl Into<String>, addr: SocketAddr, target_mac: [u8; 6]) -> Self {
        Self {
            name: name.into(),
            addr,
            target_mac,
            source: {
                let pid = std::process::id();
                let nanos = std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .map_or(0u32, |d| d.subsec_nanos());
                let mixed = 0x4E45_5552u32 ^ pid.rotate_left(13) ^ nanos;
                if mixed <= 1 { 0x4E45_5552 } else { mixed }
            },
            seq: AtomicU8::new(1),
        }
    }

    /// Transmit an RGB color to the LIFX light (zero heap allocations).
    pub fn send_rgb(&self, socket: &UdpSocket, rgb: [u8; 3], duration_ms: u32) -> Result<()> {
        let policy = crate::ambient_workplace::active_workplace_policy_arc();
        self.send_rgb_with_policy(socket, rgb, duration_ms, &policy)
    }

    /// Zero-allocation LIFX RGB send using a caller-verified workplace policy.
    pub fn send_rgb_with_policy(
        &self,
        socket: &UdpSocket,
        rgb: [u8; 3],
        duration_ms: u32,
        policy: &crate::ambient_workplace::WorkplacePolicy,
    ) -> Result<()> {
        self.send_rgb_inner(socket, rgb, duration_ms, policy, false)
    }

    /// Explicit blackout (`SetLightPower(false)`) allowed even when workplace policy revokes lighting.
    pub fn blackout_with_policy(
        &self,
        socket: &UdpSocket,
        _policy: &crate::ambient_workplace::WorkplacePolicy,
    ) -> Result<()> {
        crate::ambient_workplace::validate_lan_socket_addr(self.addr)?;
        let seq = self.seq.fetch_add(1, Ordering::Relaxed);
        let pkt = build_lifx_set_light_power(self.source, self.target_mac, seq, false, 0);
        send_udp_exact(socket, self.addr, &pkt, "LIFX")
    }

    fn send_rgb_inner(
        &self,
        socket: &UdpSocket,
        rgb: [u8; 3],
        duration_ms: u32,
        policy: &crate::ambient_workplace::WorkplacePolicy,
        is_explicit_blackout: bool,
    ) -> Result<()> {
        if !is_explicit_blackout && !policy.allow_lighting {
            anyhow::bail!("workplace policy denied LIFX lighting write");
        }
        crate::ambient_workplace::validate_lan_socket_addr(self.addr)?;
        let (h, s, b) = rgb_to_lifx_hsb(rgb);
        let seq = self.seq.fetch_add(1, Ordering::Relaxed);
        let pkt = build_lifx_set_color(self.source, self.target_mac, seq, false, h, s, b, 3500, duration_ms);
        send_udp_exact(socket, self.addr, &pkt, "LIFX")
    }
}

impl CapabilityBackend for LifxBackend {
    fn describe(&self) -> HardwareDescriptor {
        HardwareDescriptor {
            dialect: "lifx-lan",
            name: Some(self.name.clone()),
            capabilities: vec!["lighting-rgb", "brightness"],
            zones: vec![ZoneGeometry::Single],
        }
    }
}

fn send_udp_exact(socket: &UdpSocket, addr: SocketAddr, payload: &[u8], label: &str) -> Result<()> {
    let sent = loop {
        match socket.send_to(payload, addr) {
            Ok(n) => break n,
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(e) => return Err(e.into()),
        }
    };
    if sent != payload.len() {
        bail!("short {label} UDP send: {sent}/{}", payload.len());
    }
    Ok(())
}

// ============================================================================
// 2. Govee LAN Control API (UDP 4003)
// ============================================================================

pub const GOVEE_LAN_CONTROL_PORT: u16 = 4003;
pub const GOVEE_LAN_SCAN_PORT: u16 = 4001;
pub const GOVEE_LAN_LISTEN_PORT: u16 = 4002;

/// Build a Govee LAN `turn` JSON command (`0` = off, `1` = on).
#[must_use]
pub fn build_govee_turn(on: bool) -> String {
    format!(r#"{{"msg":{{"cmd":"turn","data":{{"value":{}}}}}}}"#, u8::from(on))
}

/// Build a Govee LAN `brightness` JSON command (`1..=100`).
#[must_use]
pub fn build_govee_brightness(percent: u8) -> String {
    format!(
        r#"{{"msg":{{"cmd":"brightness","data":{{"value":{}}}}}}}"#,
        percent.clamp(1, 100)
    )
}

/// Build a Govee LAN `colorwc` RGB command (`colorTemInKelvin: 0` so RGB takes precedence).
#[must_use]
pub fn build_govee_rgb(rgb: [u8; 3]) -> String {
    format!(
        r#"{{"msg":{{"cmd":"colorwc","data":{{"color":{{"r":{},"g":{},"b":{}}},"colorTemInKelvin":0}}}}}}"#,
        rgb[0], rgb[1], rgb[2]
    )
}

/// Build a Govee LAN `colorwc` white-temperature command (`2000..=9000 K`).
#[must_use]
pub fn build_govee_kelvin(kelvin: u16) -> String {
    format!(
        r#"{{"msg":{{"cmd":"colorwc","data":{{"color":{{"r":0,"g":0,"b":0}},"colorTemInKelvin":{}}}}}}}"#,
        kelvin.clamp(2000, 9000)
    )
}

/// Local LAN UDP client for Govee smart lights (`<ip>:4003`).
#[derive(Debug, Clone)]
pub struct GoveeLanBackend {
    pub name: String,
    pub addr: SocketAddr,
}

impl GoveeLanBackend {
    #[must_use]
    pub fn new(name: impl Into<String>, addr: SocketAddr) -> Self {
        Self {
            name: name.into(),
            addr,
        }
    }

    /// Transmit an RGB color to the Govee LAN light (zero heap allocations).
    pub fn send_rgb(&self, socket: &UdpSocket, rgb: [u8; 3]) -> Result<()> {
        let policy = crate::ambient_workplace::active_workplace_policy_arc();
        self.send_rgb_with_policy(socket, rgb, &policy)
    }

    /// Zero-allocation Govee LAN RGB send using a caller-verified workplace policy.
    pub fn send_rgb_with_policy(
        &self,
        socket: &UdpSocket,
        rgb: [u8; 3],
        policy: &crate::ambient_workplace::WorkplacePolicy,
    ) -> Result<()> {
        self.send_rgb_inner(socket, rgb, policy, false)
    }

    /// Explicit blackout (`turn: 0`) allowed even when workplace policy revokes lighting.
    pub fn blackout_with_policy(
        &self,
        socket: &UdpSocket,
        _policy: &crate::ambient_workplace::WorkplacePolicy,
    ) -> Result<()> {
        crate::ambient_workplace::validate_lan_socket_addr(self.addr)?;
        let pkt = build_govee_turn(false);
        send_udp_exact(socket, self.addr, pkt.as_bytes(), "Govee")
    }

    fn send_rgb_inner(
        &self,
        socket: &UdpSocket,
        rgb: [u8; 3],
        policy: &crate::ambient_workplace::WorkplacePolicy,
        is_explicit_blackout: bool,
    ) -> Result<()> {
        use std::io::Write as _;
        if !is_explicit_blackout && !policy.allow_lighting {
            anyhow::bail!("workplace policy denied Govee lighting write");
        }
        crate::ambient_workplace::validate_lan_socket_addr(self.addr)?;
        let mut buf = [0u8; 128];
        let mut cur = std::io::Cursor::new(&mut buf[..]);
        write!(
            cur,
            r#"{{"msg":{{"cmd":"colorwc","data":{{"color":{{"r":{},"g":{},"b":{}}},"colorTemInKelvin":0}}}}}}"#,
            rgb[0], rgb[1], rgb[2]
        )?;
        let len = cur.position() as usize;
        send_udp_exact(socket, self.addr, &buf[..len], "Govee")
    }
}

impl CapabilityBackend for GoveeLanBackend {
    fn describe(&self) -> HardwareDescriptor {
        HardwareDescriptor {
            dialect: "govee-lan",
            name: Some(self.name.clone()),
            capabilities: vec!["lighting-rgb", "brightness", "color-temperature"],
            zones: vec![ZoneGeometry::Single],
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn lifx_set_color_matches_official_spec_reference_hex() {
        // Official LIFX developer doc reference vector:
        // source=2, target=d0:73:d5:00:13:37, seq=1, ack=1, hue=0x5555 (green), sat=0xFFFF, bri=0xFFFF, kelvin=3500 (0x0DAC), dur=0
        let pkt = build_lifx_set_color(
            2,
            [0xD0, 0x73, 0xD5, 0x00, 0x13, 0x37],
            1,
            true,
            0x5555,
            0xFFFF,
            0xFFFF,
            3500,
            0,
        );
        let expected: [u8; 49] = [
            0x31, 0x00, 0x00, 0x14, 0x02, 0x00, 0x00, 0x00,
            0xD0, 0x73, 0xD5, 0x00, 0x13, 0x37, 0x00, 0x00,
            0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x02, 0x01,
            0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
            0x66, 0x00, 0x00, 0x00, 0x00, 0x55, 0x55, 0xFF,
            0xFF, 0xFF, 0xFF, 0xAC, 0x0D, 0x00, 0x00, 0x00,
            0x00,
        ];
        assert_eq!(pkt, expected);
    }

    #[test]
    fn govee_lan_json_payloads_match_spec() {
        assert_eq!(build_govee_turn(true), r#"{"msg":{"cmd":"turn","data":{"value":1}}}"#);
        assert_eq!(build_govee_brightness(20), r#"{"msg":{"cmd":"brightness","data":{"value":20}}}"#);
        assert_eq!(
            build_govee_rgb([255, 128, 0]),
            r#"{"msg":{"cmd":"colorwc","data":{"color":{"r":255,"g":128,"b":0},"colorTemInKelvin":0}}}"#
        );
    }
}
