// SPDX-FileCopyrightText: 2026 Woflo Labs
// SPDX-License-Identifier: GPL-3.0-or-later
// Additional permission: Neuron-Woflo exception; see repository-root LICENSE.md.

//! Zero-Bloatware Mainstream ARGB & Wireless Telemetry Ecosystem.
//!
//! Replaces NZXT CAM, Corsair iCUE, HyperX NGENUITY, and ASUS Armoury Crate with pure RAM-only
//! (zero flash-wear), zero-kernel-driver USB HID protocols:
//! 1. **NZXT Hue 2 / Smart Device V2 / RGB & Fan Controller / Kraken 2024 Elite (`0x1E71`)**:
//!    exact 64-byte GRB direct ARGB 3-packet frame (`0x22 0x10` LEDs 0..19, `0x22 0x11` LEDs
//!    20..39, `0x22 0xA0` apply/commit), accessory discovery (`0x20 0x03`), plus [`NzxtHue2Backend`].
//! 2. **HyperX Pulsefire Haste / Haste 2 / Haste 2 S Wireless (`0x03F0`)**: battery %, charge
//!    state, temperature °C, and mV telemetry (`0x50 0x02` / `0x52 0x01`) + [`HyperXWirelessBackend`].
//! 3. **ASUS ROG Wireless Mice / Keyboards / OMNI Receiver / Pelta & Delta II (`0x0B05`)**:
//!    battery %, charging, mV, and `FF AA` wake-NAK detection + [`AsusRogWirelessBackend`].
//! 4. **Corsair Commander Pro / Lighting Node Pro (`0x1B1C`)** temp/voltage/fan RPM decoder &
//!    `0x33` LED commit framing.

use anyhow::Result;

use crate::facet::{BatteryInfo, CapabilityBackend, HardwareDescriptor, ZoneGeometry};
use crate::transport::Transport;

// ============================================================================
// 1. NZXT Hue 2 / Smart Device V2 / Kraken 2024 Elite Direct ARGB (0x1E71)
// ============================================================================

pub const VID_NZXT: u16 = 0x1E71;
pub const NZXT_HUE2_PIDS: &[u16] = &[0x2001, 0x2006, 0x200E, 0x200F, 0x2012, 0x2021, 0x3012];
pub const NZXT_MAX_LEDS_PER_CHANNEL: usize = 40;

#[must_use]
pub fn is_nzxt_hue2_controller(vid: u16, pid: u16) -> bool {
    vid == VID_NZXT && NZXT_HUE2_PIDS.contains(&pid)
}

/// Build the 64-byte NZXT Hue 2 accessory discovery request (`[0x20, 0x03, 0...]`).
#[must_use]
pub const fn build_nzxt_discovery_req() -> [u8; 64] {
    let mut pkt = [0u8; 64];
    pkt[0] = 0x20;
    pkt[1] = 0x03;
    pkt
}

/// Encode RAM-only direct GRB ARGB frames for one NZXT Hue 2 / Kraken channel (`channel_idx` 0..7,
/// up to 40 LEDs):
/// - Packet 1 (`0x22 0x10`): LEDs `0..20` in **GRB** byte order.
/// - Packet 2 (`0x22 0x11`): LEDs `20..40` in **GRB** byte order (emitted when `pixels.len() > 20`).
/// - Commit (`0x22 0xA0`): applies frame in RAM with zero flash wear.
///
/// Zero-allocation encoder writing 2 or 3 64-byte NZXT Hue 2 direct-mode frames into `out`,
/// returning the exact packet count (`2` for `<= 20` LEDs, `3` for `21..=40` LEDs).
#[must_use]
pub fn encode_nzxt_hue2_direct_frames_into(
    channel_idx: u8,
    pixels: &[[u8; 3]],
    out: &mut [[u8; 64]; 3],
) -> usize {
    let mask = 1u8 << (channel_idx & 7);
    let capped = pixels.len().min(NZXT_MAX_LEDS_PER_CHANNEL);
    let mut count = 0usize;

    let p1 = &mut out[count];
    p1.fill(0);
    p1[0] = 0x22;
    p1[1] = 0x10;
    p1[2] = mask;
    for (i, &[r, g, b]) in pixels.iter().take(capped.min(20)).enumerate() {
        let off = 4 + i * 3;
        p1[off] = g;
        p1[off + 1] = r;
        p1[off + 2] = b;
    }
    count += 1;

    if capped > 20 {
        let p2 = &mut out[count];
        p2.fill(0);
        p2[0] = 0x22;
        p2[1] = 0x11;
        p2[2] = mask;
        for (i, &[r, g, b]) in pixels[20..capped].iter().enumerate() {
            let off = 4 + i * 3;
            p2[off] = g;
            p2[off + 1] = r;
            p2[off + 2] = b;
        }
        count += 1;
    }

    let commit = &mut out[count];
    commit.fill(0);
    commit[..16].copy_from_slice(&[
        0x22, 0xA0, mask, 0x00, 0x01, 0x00, 0x00, 0x28, 0x00, 0x00, 0x80, 0x00, 0x32, 0x00, 0x00,
        0x01,
    ]);
    count += 1;
    count
}

#[must_use]
pub fn encode_nzxt_hue2_direct_frames(channel_idx: u8, pixels: &[[u8; 3]]) -> Vec<[u8; 64]> {
    let mut buf = [[0u8; 64]; 3];
    let n = encode_nzxt_hue2_direct_frames_into(channel_idx, pixels, &mut buf);
    buf[..n].to_vec()
}

/// Live [`CapabilityBackend`] & ARGB sink for NZXT Hue 2 / Smart Device V2 / Kraken 2024 Elite.
pub struct NzxtHue2Backend {
    pub name: String,
    pub channel_idx: u8,
    pub led_count: u16,
    needs_zero_prefix: bool,
    transport: Box<dyn Transport>,
}

impl NzxtHue2Backend {
    #[must_use]
    pub fn new(
        name: impl Into<String>,
        channel_idx: u8,
        led_count: u16,
        transport: Box<dyn Transport>,
    ) -> Self {
        let needs_zero_prefix = crate::transport::hid_schema::prefix_zero_for_unnumbered_platform()
            && transport.output_report_len(0x22).is_none()
            && transport.output_report_len(0x00).is_none_or(|n| n >= 65);
        Self {
            name: name.into(),
            channel_idx,
            led_count: led_count.clamp(1, NZXT_MAX_LEDS_PER_CHANNEL as u16),
            needs_zero_prefix,
            transport,
        }
    }

    /// Paint a resampled RGB slice onto the NZXT channel in RAM (policy-gated, zero-alloc).
    pub fn push_rgb_frame(&self, pixels: &[[u8; 3]]) -> Result<()> {
        let policy = crate::ambient_workplace::active_workplace_policy_arc();
        self.push_rgb_frame_with_policy(pixels, &policy)
    }

    pub(crate) fn push_rgb_frame_with_policy(
        &self,
        pixels: &[[u8; 3]],
        policy: &crate::ambient_workplace::WorkplacePolicy,
    ) -> Result<()> {
        self.push_rgb_frame_inner(pixels, policy, false)
    }

    pub(crate) fn blackout_with_policy(
        &self,
        pixels: &[[u8; 3]],
        policy: &crate::ambient_workplace::WorkplacePolicy,
    ) -> Result<()> {
        self.push_rgb_frame_inner(pixels, policy, true)
    }

    fn push_rgb_frame_inner(
        &self,
        pixels: &[[u8; 3]],
        policy: &crate::ambient_workplace::WorkplacePolicy,
        is_explicit_blackout: bool,
    ) -> Result<()> {
        if crate::safety::writes_paused() {
            anyhow::bail!("device writes are paused");
        }
        let check = if is_explicit_blackout {
            policy.enforce_vid(VID_NZXT)
        } else {
            policy.enforce_lighting(VID_NZXT)
        };
        if let Err(denial) = check {
            anyhow::bail!("workplace policy denied {}: {}", denial.boundary, denial.reason);
        }
        let wire = self.transport.wire_lock();
        let _guard = wire.as_ref().map(|w| w.acquire());
        let mut frames = [[0u8; 64]; 3];
        let count = encode_nzxt_hue2_direct_frames_into(self.channel_idx, pixels, &mut frames);
        for pkt in &frames[..count] {
            if self.needs_zero_prefix {
                let mut framed = [0u8; 65];
                framed[1..65].copy_from_slice(pkt);
                self.transport.write_output(&framed)?;
            } else {
                self.transport.write_output(pkt)?;
            }
        }
        Ok(())
    }
}

impl CapabilityBackend for NzxtHue2Backend {
    fn describe(&self) -> HardwareDescriptor {
        HardwareDescriptor {
            dialect: "nzxt-hue2",
            name: Some(self.name.clone()),
            capabilities: vec!["lighting-rgb"],
            zones: vec![ZoneGeometry::Linear {
                count: self.led_count,
            }],
        }
    }
}

// ============================================================================
// 2. HyperX Pulsefire Haste 2 / 2 S Wireless Telemetry (0x03F0)
// ============================================================================

pub const VID_HYPERX_HP: u16 = 0x03F0;
pub const HYPERX_HASTE2_PIDS: &[u16] = &[0x0F98, 0x0D97, 0x0BB8, 0x0AB8];

#[must_use]
pub fn is_hyperx_haste2_wireless(vid: u16, pid: u16) -> bool {
    vid == VID_HYPERX_HP && HYPERX_HASTE2_PIDS.contains(&pid)
}

/// Build the 64-byte HyperX NGENUITY universal battery query (`[0x50, 0x02, 0...]`).
#[must_use]
pub const fn build_hyperx_haste2_battery_req() -> [u8; 64] {
    let mut pkt = [0u8; 64];
    pkt[0] = 0x50;
    pkt[1] = 0x02;
    pkt
}

/// Parse a HyperX Pulsefire Haste 2 / 2 S battery reply (`51 02 <pct> <charge> <temp_i16> <mv_u16>`).
#[must_use]
pub fn parse_hyperx_haste2_battery(raw: &[u8]) -> Option<BatteryInfo> {
    let frame = crate::transport::hid_schema::strip_leading_zero_report_id(raw);
    if frame.len() < 8 || frame[0] != 0x51 || frame[1] != 0x02 {
        return None;
    }
    let percent = frame[2];
    if percent == 0 || percent > 100 {
        return None;
    }
    let charging = matches!(frame[3], 1 | 2);
    let voltage_mv = u16::from_le_bytes([frame[6], frame[7]]);
    Some(BatteryInfo {
        percent,
        charging,
        voltage_mv: (voltage_mv > 0).then_some(voltage_mv),
        source: "hyperx-ngenuity",
    })
}

/// Live [`CapabilityBackend`] for HyperX Pulsefire Haste 2 / 2 S wireless mice.
pub struct HyperXWirelessBackend {
    pub name: Option<String>,
    transport: Box<dyn Transport>,
}

impl HyperXWirelessBackend {
    #[must_use]
    pub fn new(name: Option<String>, transport: Box<dyn Transport>) -> Self {
        Self { name, transport }
    }
}

impl CapabilityBackend for HyperXWirelessBackend {
    fn describe(&self) -> HardwareDescriptor {
        HardwareDescriptor {
            dialect: "hyperx-wireless",
            name: self.name.clone(),
            capabilities: vec!["battery"],
            zones: Vec::new(),
        }
    }

    fn read_battery(&self) -> Option<BatteryInfo> {
        let wire = self.transport.wire_lock();
        let _guard = wire.as_ref().map(|w| w.acquire());
        let req = build_hyperx_haste2_battery_req();
        let needs_zero_prefix = crate::transport::hid_schema::prefix_zero_for_unnumbered_platform()
            && self.transport.output_report_len(0x50).is_none()
            && self.transport.output_report_len(0x00).is_none_or(|n| n >= 65);
        if needs_zero_prefix {
            let mut framed = [0u8; 65];
            framed[1..65].copy_from_slice(&req);
            self.transport.write_output(&framed).ok()?;
        } else {
            self.transport.write_output(&req).ok()?;
        }
        let mut buf = [0u8; 65];
        let n = self.transport.read_input(&mut buf, 120).ok()?;
        parse_hyperx_haste2_battery(&buf[..n])
    }
}

// ============================================================================
// 3. ASUS ROG Wireless Mice / Keyboards / OMNI Receiver (0x0B05)
// ============================================================================

pub const VID_ASUS: u16 = 0x0B05;

/// Build a 65-byte ASUS ROG mouse battery request (`[report_id, 0x12, 0x07, 0...]`).
#[must_use]
pub const fn build_asus_rog_mouse_battery_req(report_id: u8) -> [u8; 65] {
    let mut pkt = [0u8; 65];
    pkt[0] = report_id;
    pkt[1] = 0x12;
    pkt[2] = 0x07;
    pkt
}

/// True if an ASUS ROG reply starts with `FF AA` (firmware wake-from-idle NAK; retry after 40 ms).
#[must_use]
pub fn is_asus_rog_wake_nak(raw: &[u8]) -> bool {
    let f = crate::transport::hid_schema::strip_leading_zero_report_id(raw);
    f.len() >= 2 && f[0] == 0xFF && f[1] == 0xAA
}

/// Parse an ASUS ROG mouse battery reply (`[opt_rid, 0x12, 0x07, ..., pct@5, ..., charging@10]`).
#[must_use]
pub fn parse_asus_rog_mouse_battery(raw: &[u8]) -> Option<BatteryInfo> {
    if is_asus_rog_wake_nak(raw) {
        return None;
    }
    let f = if raw.len() >= 11 && raw[1] == 0x12 && raw[2] == 0x07 {
        &raw[1..]
    } else if raw.len() >= 10 && raw[0] == 0x12 && raw[1] == 0x07 {
        raw
    } else {
        return None;
    };
    let percent = f.get(4).copied()?;
    let charging = f.get(9).copied().unwrap_or(0) != 0;
    if percent > 100 || (percent == 0 && !charging) {
        return None;
    }
    Some(BatteryInfo {
        percent,
        charging,
        voltage_mv: None,
        source: "asus-rog",
    })
}

/// Live [`CapabilityBackend`] for ASUS ROG wireless mice (`0x0B05`).
pub struct AsusRogWirelessBackend {
    pub name: Option<String>,
    pub report_id: u8,
    transport: Box<dyn Transport>,
}

impl AsusRogWirelessBackend {
    #[must_use]
    pub fn new(name: Option<String>, report_id: u8, transport: Box<dyn Transport>) -> Self {
        Self { name, report_id, transport }
    }
}

impl CapabilityBackend for AsusRogWirelessBackend {
    fn describe(&self) -> HardwareDescriptor {
        HardwareDescriptor {
            dialect: "asus-rog-wireless",
            name: self.name.clone(),
            capabilities: vec!["battery"],
            zones: Vec::new(),
        }
    }

    fn read_battery(&self) -> Option<BatteryInfo> {
        let wire = self.transport.wire_lock();
        let _guard = wire.as_ref().map(|w| w.acquire());
        let req = build_asus_rog_mouse_battery_req(self.report_id);
        let wire_len = self
            .transport
            .output_report_len(self.report_id)
            .unwrap_or(if self.report_id != 0 || crate::transport::hid_schema::prefix_zero_for_unnumbered_platform() { 65 } else { 64 })
            .clamp(3, req.len());
        let req_slice = &req[..wire_len];
        let mut buf = [0u8; 65];
        for attempt in 0..2 {
            self.transport.write_output(req_slice).ok()?;
            let n = self.transport.read_input(&mut buf, 120).ok()?;
            if is_asus_rog_wake_nak(&buf[..n]) && attempt == 0 {
                std::thread::sleep(std::time::Duration::from_millis(40));
                continue;
            }
            return parse_asus_rog_mouse_battery(&buf[..n]);
        }
        None
    }
}

// ============================================================================
// 4. Corsair Commander Pro / Lighting Node Pro Telemetry & Commit (0x1B1C)
// ============================================================================

pub const CORSAIR_CMD_GET_TEMP: u8 = 0x11;
pub const CORSAIR_CMD_GET_VOLTAGE: u8 = 0x12;
pub const CORSAIR_CMD_GET_FAN_RPM: u8 = 0x21;
pub const CORSAIR_CMD_LED_COMMIT: u8 = 0x33;

/// Build a 64-byte Corsair Lighting Node Pro / Commander Pro LED commit frame (`0x33 0xFF`).
#[must_use]
pub const fn build_corsair_node_led_commit() -> [u8; 64] {
    let mut pkt = [0u8; 64];
    pkt[0] = CORSAIR_CMD_LED_COMMIT;
    pkt[1] = 0xFF;
    pkt
}

/// Decode a 16-byte Commander Pro temperature (`0x11`), voltage (`0x12`), or fan RPM (`0x21`) reply.
#[must_use]
pub fn decode_corsair_commander_u16_be(reply: &[u8]) -> Option<u16> {
    let payload = if reply.len() >= 4 && reply[0] == 0x00 && reply[1] == 0x00 {
        &reply[1..]
    } else {
        reply
    };
    if payload.len() < 3 || payload[0] != 0x00 {
        return None;
    }
    Some(u16::from_be_bytes([payload[1], payload[2]]))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn nzxt_hue2_splits_over_20_leds_in_grb_order_and_commits() {
        let pixels = vec![[10u8, 20, 30]; 24];
        let pkts = encode_nzxt_hue2_direct_frames(1, &pixels);
        assert_eq!(pkts.len(), 3);
        assert_eq!(&pkts[0][..7], &[0x22, 0x10, 0x02, 0x00, 20, 10, 30]); // GRB!
        assert_eq!(&pkts[1][..7], &[0x22, 0x11, 0x02, 0x00, 20, 10, 30]);
        assert_eq!(&pkts[2][..4], &[0x22, 0xA0, 0x02, 0x00]);
    }

    #[test]
    fn hyperx_haste2_and_asus_rog_battery_decoders() {
        let hx = [0x00, 0x51, 0x02, 74, 0x01, 0x1E, 0x00, 0x48, 0x0F]; // 74%, charging, 3912 mV
        let b = parse_hyperx_haste2_battery(&hx).expect("hyperx");
        assert_eq!(b.percent, 74);
        assert!(b.charging);
        assert_eq!(b.voltage_mv, Some(3912));

        let rog = [0x03, 0x12, 0x07, 0x00, 0x00, 53, 0x02, 0x14, 0xFD, 0x0E, 0x01, 0x00];
        let rb = parse_asus_rog_mouse_battery(&rog).expect("asus rog");
        assert_eq!(rb.percent, 53);
        assert!(rb.charging);
        assert!(is_asus_rog_wake_nak(&[0xFF, 0xAA, 0x00]));
    }
}
