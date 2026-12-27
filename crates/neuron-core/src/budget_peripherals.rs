// SPDX-FileCopyrightText: 2026 Woflo Labs
// SPDX-License-Identifier: GPL-3.0-or-later
// Additional permission: Neuron-Woflo exception; see repository-root LICENSE.md.

//! Ubiquitous budget / Temu / Amazon & mainstream third-party peripheral protocols:
//!
//! 1. **CH57x / WCH Programmable Macro Pads** (`VID 0x1189` / `0x514C`, `ch57x-1`, 65-byte Report ID `0x03`)
//!    — the universal 3/6/12-key + rotary-knob USB/BT macro pads. Never exposes `0xEF` ISP
//!    bootloader or `0xFC` geometry-brick commands.
//! 2. **Compx 17-Byte Report ID `0x08` Wireless Gaming Mice** (`VID 0x3554` / `0x3710` / `0x373B`
//!    — Pulsar X2, VGN Dragonfly, ATK/VXE R1, Zaopin Z2, LAMZU Atlantis/Thorn, Redragon M916 Pro,
//!    Ajazz AJ199, Attack Shark R11 Ultra).
//! 3. **Corsair Bragi (`VID 0x1B1C`, `FF42:0001`)** — unified Slipstream multi-slot (`0x08` / `0x08+n`)
//!    mouse/keyboard/headset property reader with double-read cross-talk guard.
//! 4. **SteelSeries (`VID 0x1038`, `0xFFC0:0001`)** — Aerox/Prime (`0x92`/`0xD2`) & Rival 3/650
//!    (`0xAA 0x01`) battery readers + Rival 110/106 wired polling/DPI/RGB frames.

use crate::facet::{BatteryInfo, CapabilityBackend, HardwareDescriptor};
use crate::transport::Transport;

// ============================================================================
// 1. CH57x / WCH Programmable Macro Pads (`0x1189` / `0x514C`, Report ID 0x03)
// ============================================================================

pub const VID_CH57X_PRIMARY: u16 = 0x1189;
pub const VID_CH57X_ALT: u16 = 0x514C;
pub const CH57X_REPORT_ID: u8 = 0x03;
pub const CH57X_WIRE_LEN: usize = 65;

/// Verified `ch57x-1` layout returned by `0xFB 0xFB 0xFB` identify.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Ch57xLayout {
    pub keys: u8,
    pub knobs: u8,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(u8)]
pub enum Ch57xLedColor {
    White = 0,
    Red = 1,
    Orange = 2,
    Yellow = 3,
    Green = 4,
    Cyan = 5,
    Blue = 6,
    Purple = 7,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(u8)]
pub enum Ch57xLedMode {
    Off = 0,
    Static = 1,
    Wave = 2,
    ReverseWave = 3,
    Keypress = 4,
    SteadyWhite = 5,
}

/// True if `(vid, pid)` belongs to the CH57x/WCH programmable macro pad family.
#[must_use]
pub const fn is_ch57x_macropad(vid: u16, pid: u16) -> bool {
    matches!(
        (vid, pid),
        (VID_CH57X_PRIMARY, 0x8830..=0x8833 | 0x8840 | 0x8842 | 0x8850 | 0x8851 | 0x8890)
            | (VID_CH57X_ALT, 0x8850 | 0x8851)
    )
}

/// Build the `ch57x-1` identify probe (`[0x03, 0xFB, 0xFB, 0xFB, ...]`).
#[must_use]
pub const fn build_ch57x_identify() -> [u8; CH57X_WIRE_LEN] {
    let mut pkt = [0u8; CH57X_WIRE_LEN];
    pkt[0] = CH57X_REPORT_ID;
    pkt[1] = 0xFB;
    pkt[2] = 0xFB;
    pkt[3] = 0xFB;
    pkt
}

/// Parse a `ch57x-1` `0xFB <keys> <knobs>` reply (accepts with or without leading Report ID `0x03`).
#[must_use]
pub fn parse_ch57x_identify(reply: &[u8]) -> Option<Ch57xLayout> {
    let payload = if reply.first() == Some(&CH57X_REPORT_ID) {
        &reply[1..]
    } else {
        reply
    };
    if payload.len() < 3 || payload[0] != 0xFB || payload[1] == 0 {
        return None;
    }
    Some(Ch57xLayout {
        keys: payload[1],
        knobs: payload[2],
    })
}

/// Build a `ch57x-1` keyboard binding record (`0xFE`) for `slot` (`1..=24`), `layer` (`1..=3`),
/// and up to 18 `(modifier_mask, hid_keycode)` steps.
#[must_use]
pub fn build_ch57x_key_record(slot: u8, layer: u8, steps: &[(u8, u8)]) -> [u8; CH57X_WIRE_LEN] {
    let mut pkt = [0u8; CH57X_WIRE_LEN];
    pkt[0] = CH57X_REPORT_ID;
    pkt[1] = 0xFE;
    pkt[2] = slot;
    pkt[3] = layer.clamp(1, 3);
    pkt[4] = 1; // type = keyboard
    if steps.is_empty() {
        pkt[10] = 1; // empty key: count=1, (0, 0)
        return pkt;
    }
    let count = steps.len().min(18);
    pkt[10] = count as u8;
    for (i, &(mods, keycode)) in steps.iter().take(count).enumerate() {
        pkt[11 + i * 2] = mods;
        pkt[12 + i * 2] = keycode;
    }
    pkt
}

/// Build a `ch57x-1` consumer/media key binding record (`0xFE`, type `2`).
#[must_use]
pub const fn build_ch57x_media_record(slot: u8, layer: u8, consumer_usage: u16) -> [u8; CH57X_WIRE_LEN] {
    let mut pkt = [0u8; CH57X_WIRE_LEN];
    let [lo, hi] = consumer_usage.to_le_bytes();
    pkt[0] = CH57X_REPORT_ID;
    pkt[1] = 0xFE;
    pkt[2] = slot;
    pkt[3] = if layer < 1 { 1 } else if layer > 3 { 3 } else { layer };
    pkt[4] = 2; // type = media
    pkt[10] = 0;
    pkt[11] = lo;
    pkt[12] = hi;
    pkt
}

/// Build a `ch57x-1` global LED record (`0xFE 0xB0`, type `8`).
#[must_use]
pub const fn build_ch57x_led_record(
    layer: u8,
    color: Ch57xLedColor,
    mode: Ch57xLedMode,
) -> [u8; CH57X_WIRE_LEN] {
    let mut pkt = [0u8; CH57X_WIRE_LEN];
    pkt[0] = CH57X_REPORT_ID;
    pkt[1] = 0xFE;
    pkt[2] = 0xB0;
    pkt[3] = if layer < 1 { 1 } else if layer > 3 { 3 } else { layer };
    pkt[4] = 8; // type = LED
    pkt[10] = 0x01;
    pkt[12] = ((color as u8) << 4) | (mode as u8);
    pkt
}

/// Build the 3-frame `ch57x-1` flash commit sequence (`AA AA`, `FD FE FF`, `AA AA`).
#[must_use]
pub const fn build_ch57x_commit() -> [[u8; CH57X_WIRE_LEN]; 3] {
    let mut sep = [0u8; CH57X_WIRE_LEN];
    sep[0] = CH57X_REPORT_ID;
    sep[1] = 0xAA;
    sep[2] = 0xAA;

    let mut commit = [0u8; CH57X_WIRE_LEN];
    commit[0] = CH57X_REPORT_ID;
    commit[1] = 0xFD;
    commit[2] = 0xFE;
    commit[3] = 0xFF;

    [sep, commit, sep]
}

// ============================================================================
// 2. Compx 17-Byte Report ID `0x08` Wireless Gaming Mice (`ff02:0002`)
// ============================================================================

pub const COMPX_REPORT_ID: u8 = 0x08;
pub const COMPX_WIRE_LEN: usize = 17;
pub const COMPX_CMD_ONLINE: u8 = 0x03;
pub const COMPX_CMD_BATTERY: u8 = 0x04;
pub const COMPX_CMD_CID_MID: u8 = 0x10;

/// Known Compx CX52850 / 2.4 GHz wireless mouse Vendor IDs (Pulsar, VGN, ATK/VXE, Zaopin, LAMZU,
/// Redragon M916 Pro, Ajazz AJ199, Attack Shark R11 Ultra).
#[must_use]
pub const fn is_compx_mouse_vid(vid: u16) -> bool {
    matches!(vid, 0x3554 | 0x3710 | 0x373B)
}

/// Build a 17-byte Compx `0x08` frame with exact subtractive checksum (`sum(bytes[0..=16]) == 0x55 mod 256`).
#[must_use]
pub fn build_compx_packet(cmd: u8, payload: &[u8]) -> [u8; COMPX_WIRE_LEN] {
    let mut pkt = [0u8; COMPX_WIRE_LEN];
    pkt[0] = COMPX_REPORT_ID;
    pkt[1] = cmd;
    let take = payload.len().min(10);
    pkt[5] = take as u8;
    pkt[6..6 + take].copy_from_slice(&payload[..take]);
    let sum = pkt[..16].iter().fold(0u8, |acc, &b| acc.wrapping_add(b));
    pkt[16] = 0x55u8.wrapping_sub(sum);
    pkt
}

/// Validate a 17-byte Compx reply frame checksum (`sum(bytes[0..=16]) & 0xFF == 0x55`).
#[must_use]
pub fn valid_compx_checksum(frame: &[u8]) -> bool {
    if frame.len() < COMPX_WIRE_LEN {
        return false;
    }
    let sum = frame[..COMPX_WIRE_LEN]
        .iter()
        .fold(0u8, |acc, &b| acc.wrapping_add(b));
    sum == 0x55
}

/// Parse a Compx `0x04` battery reply (`[6]=percent`, `[7]=charging`, `[8..10]=mV BE`).
#[must_use]
pub fn parse_compx_battery(frame: &[u8]) -> Option<BatteryInfo> {
    if frame.len() < COMPX_WIRE_LEN
        || (frame[0] != COMPX_REPORT_ID && frame[0] != 0x09)
        || frame[1] != COMPX_CMD_BATTERY
        || frame[2] != 0x00
    {
        return None;
    }
    if !valid_compx_checksum(frame) {
        return None;
    }
    let percent = frame[6];
    if percent > 100 {
        return None;
    }
    let charging = frame[7] != 0;
    let mv = u16::from_be_bytes([frame[8], frame[9]]);
    Some(BatteryInfo {
        percent,
        charging,
        voltage_mv: (mv > 0).then_some(mv),
        source: "compx-08",
    })
}

/// Live [`CapabilityBackend`] for Compx 17-byte `0x08` wireless gaming mice.
pub struct CompxMouseBackend {
    pub name: Option<String>,
    transport: Box<dyn Transport>,
}

impl CompxMouseBackend {
    #[must_use]
    pub fn new(name: Option<String>, transport: Box<dyn Transport>) -> Self {
        Self { name, transport }
    }
}

impl CapabilityBackend for CompxMouseBackend {
    fn describe(&self) -> HardwareDescriptor {
        HardwareDescriptor {
            dialect: "compx",
            name: self.name.clone(),
            capabilities: vec!["battery"],
            zones: Vec::new(),
        }
    }

    fn read_battery(&self) -> Option<BatteryInfo> {
        let req = build_compx_packet(COMPX_CMD_BATTERY, &[]);
        self.transport.write_output(&req).ok()?;
        let mut buf = [0u8; 64];
        let n = self.transport.read_input(&mut buf, 150).ok()?;
        parse_compx_battery(&buf[..n])
    }
}

// ============================================================================
// 3. Corsair Bragi (`VID 0x1B1C`, `FF42:0001`, Slipstream Multi-Slot)
// ============================================================================

pub const VID_CORSAIR: u16 = 0x1B1C;
pub const BRAGI_USAGE_PAGE: u16 = 0xFF42;
pub const BRAGI_TARGET_DIRECT: u8 = 0x08;
pub const BRAGI_CMD_GET_PROP: u8 = 0x02;
pub const BRAGI_PROP_BATTERY_LEVEL: u8 = 0x0F;
pub const BRAGI_PROP_CHARGE_STATE: u8 = 0x10;
pub const BRAGI_PROP_DEVICE_PID: u8 = 0x12;
pub const BRAGI_PROP_LINKED_SLOTS: u8 = 0x36;

/// Build a 65-byte Corsair Bragi `GET_PROP` (`0x02`) request for `target` (`0x08` direct/receiver,
/// `0x08 + slot` for Slipstream paired slot `1..=7`).
#[must_use]
pub const fn build_bragi_get_prop(report_id: u8, target: u8, prop_id: u8) -> [u8; 65] {
    let mut pkt = [0u8; 65];
    pkt[0] = report_id;
    pkt[1] = target;
    pkt[2] = BRAGI_CMD_GET_PROP;
    pkt[3] = prop_id;
    pkt
}

/// Parse a Corsair Bragi `GET_PROP` (`0x02`) reply (supports both unprefixed and `0x01`-prefixed
/// frames). Returns the little-endian `u32` property value when `status == 0x00`.
#[must_use]
pub fn parse_bragi_get_prop_reply(frame: &[u8]) -> Option<u32> {
    // Unprefixed: [slot, 0x02, status, v0, v1, v2, v3]
    // Report-ID 0x01 prefixed: [0x01, source, 0x02, status, v0, v1, v2, v3]
    let off = if frame.len() >= 8 && frame[0] == 0x01 && frame[2] == BRAGI_CMD_GET_PROP {
        2
    } else if frame.len() >= 7 && frame[1] == BRAGI_CMD_GET_PROP {
        1
    } else {
        return None;
    };
    if frame[off + 1] != 0x00 {
        return None;
    }
    Some(u32::from_le_bytes([
        frame[off + 2],
        frame[off + 3],
        frame[off + 4],
        frame[off + 5],
    ]))
}

/// Live [`CapabilityBackend`] for Corsair Bragi (`0x1B1C`, `FF42:0001`) devices.
/// Uses double-read agreement because Bragi replies echo `0x02` without echoing `prop_id`.
pub struct BragiBackend {
    pub name: Option<String>,
    pub report_id: u8,
    pub target: u8,
    transport: Box<dyn Transport>,
}

impl BragiBackend {
    #[must_use]
    pub fn new(name: Option<String>, report_id: u8, target: u8, transport: Box<dyn Transport>) -> Self {
        Self {
            name,
            report_id,
            target,
            transport,
        }
    }

    fn read_prop_once(&self, prop_id: u8) -> Option<u32> {
        let req = build_bragi_get_prop(self.report_id, self.target, prop_id);
        let wire = &req[..];
        self.transport.write_output(wire).ok()?;
        let mut buf = [0u8; 65];
        let n = self.transport.read_input(&mut buf, 120).ok()?;
        parse_bragi_get_prop_reply(&buf[..n])
    }

    fn read_prop_verified(&self, prop_id: u8) -> Option<u32> {
        let a = self.read_prop_once(prop_id)?;
        let b = self.read_prop_once(prop_id)?;
        (a == b).then_some(a)
    }
}

/// Build a 64-byte Corsair Bragi mode switch packet (`software_mode = true` enters RAM-only
/// host RGB control `0x02`; `false` restores hardware lighting `0x01`).
#[must_use]
pub const fn build_bragi_set_mode(software_mode: bool) -> [u8; 64] {
    let mut pkt = [0u8; 64];
    pkt[0] = 0x08;
    pkt[1] = 0x01;
    pkt[2] = 0x03;
    pkt[3] = 0x00;
    pkt[4] = if software_mode { 0x02 } else { 0x01 };
    pkt
}

/// Build a 64-byte Corsair Bragi packet opening lighting endpoint handle `0x00` for resource `0x01`.
#[must_use]
pub const fn build_bragi_open_lighting_handle() -> [u8; 64] {
    let mut pkt = [0u8; 64];
    pkt[0] = 0x08;
    pkt[1] = 0x0D;
    pkt[2] = 0x00;
    pkt[3] = 0x01;
    pkt
}

/// Zero-allocation streaming Corsair Bragi `0x06` (write) / `0x07` (continue) 64-byte RGB encoder.
/// Streams RGB bytes directly into a stack `[u8; 64]` buffer with zero heap allocations per frame.
pub fn for_each_bragi_rgb_packet<E>(
    pixels: &[[u8; 3]],
    mut emit: impl FnMut(&[u8; 64]) -> Result<(), E>,
) -> Result<(), E> {
    let total_bytes = pixels.len().saturating_mul(3);
    if total_bytes == 0 {
        return Ok(());
    }
    let total_len = (total_bytes as u32).to_le_bytes();
    let mut pkt = [0u8; 64];
    pkt[0] = 0x08;
    pkt[1] = 0x06;
    pkt[2] = 0x00;
    pkt[3..7].copy_from_slice(&total_len);
    let mut pos = 8usize;
    for &[r, g, b] in pixels {
        for byte in [r, g, b] {
            pkt[pos] = byte;
            pos += 1;
            if pos == 64 {
                emit(&pkt)?;
                pkt = [0u8; 64];
                pkt[0] = 0x08;
                pkt[1] = 0x07;
                pkt[2] = 0x00;
                pos = 4;
            }
        }
    }
    // Emit trailing partial packet (for first packet when total_bytes < 56, or continue packet
    // when remaining bytes > 0).
    let start_pos = if pkt[1] == 0x06 { 8 } else { 4 };
    if pos > start_pos {
        emit(&pkt)?;
    }
    Ok(())
}

/// Chunk an RGB pixel slice into Corsair Bragi `0x06` (write) / `0x07` (continue) 64-byte packets.
#[must_use]
pub fn build_bragi_rgb_packets(pixels: &[[u8; 3]]) -> Vec<[u8; 64]> {
    let total_bytes = pixels.len().saturating_mul(3);
    if total_bytes == 0 {
        return Vec::new();
    }
    let pkt_count = 1 + total_bytes.saturating_sub(56).div_ceil(60);
    let mut out = Vec::with_capacity(pkt_count);
    let _ = for_each_bragi_rgb_packet(pixels, |pkt| -> Result<(), std::convert::Infallible> {
        out.push(*pkt);
        Ok(())
    });
    out
}

impl BragiBackend {
    /// Switch Bragi device between volatile software RGB mode and onboard hardware mode.
    pub fn set_software_lighting_mode(&self, software: bool) -> anyhow::Result<()> {
        crate::safety::gate_write(crate::safety::WriteClass::Lighting, Some(VID_CORSAIR))?;
        let pkt = build_bragi_set_mode(software);
        self.transport.write_output(&pkt)
    }

    /// Push a volatile RAM-only RGB frame over Corsair Bragi `0x06`/`0x07` using a pre-loaded policy
    /// (zero heap allocations per frame).
    pub fn push_rgb_frame_with_policy(
        &self,
        pixels: &[[u8; 3]],
        policy: &crate::ambient_workplace::WorkplacePolicy,
    ) -> anyhow::Result<()> {
        if crate::safety::writes_paused() {
            anyhow::bail!("device writes are paused");
        }
        policy.enforce_lighting(VID_CORSAIR)?;
        let open = build_bragi_open_lighting_handle();
        self.transport.write_output(&open)?;
        for_each_bragi_rgb_packet(pixels, |pkt| self.transport.write_output(pkt))
    }

    /// Push a volatile RAM-only RGB frame over Corsair Bragi `0x06`/`0x07`.
    pub fn push_rgb_frame(&self, pixels: &[[u8; 3]]) -> anyhow::Result<()> {
        let policy = crate::ambient_workplace::active_workplace_policy_arc();
        self.push_rgb_frame_with_policy(pixels, &policy)
    }
}

impl CapabilityBackend for BragiBackend {
    fn describe(&self) -> HardwareDescriptor {
        HardwareDescriptor {
            dialect: "corsair-bragi",
            name: self.name.clone(),
            capabilities: vec!["battery"],
            zones: Vec::new(),
        }
    }

    fn read_battery(&self) -> Option<BatteryInfo> {
        let tenths = self.read_prop_verified(BRAGI_PROP_BATTERY_LEVEL)?;
        if tenths > 1000 {
            return None;
        }
        let state = self.read_prop_verified(BRAGI_PROP_CHARGE_STATE).unwrap_or(2);
        Some(BatteryInfo {
            percent: ((tenths + 5) / 10).min(100) as u8,
            charging: state == 1,
            voltage_mv: None,
            source: "corsair-bragi",
        })
    }
}

// ============================================================================
// 4. SteelSeries (`VID 0x1038`, `0xFFC0:0001`) — Aerox/Prime & Rival
// ============================================================================

pub const VID_STEELSERIES: u16 = 0x1038;
pub const STEELSERIES_USAGE_PAGE: u16 = 0xFFC0;

/// Build a 65-byte Windows/Linux HID SteelSeries Aerox/Prime battery query (leading `0x00`
/// Report ID + 64-byte payload: `0xD2` wireless, `0x92` wired).
#[must_use]
pub const fn build_steelseries_aerox_battery_req(wireless: bool) -> [u8; 65] {
    let mut pkt = [0u8; 65];
    pkt[0] = 0x00;
    pkt[1] = if wireless { 0xD2 } else { 0x92 };
    pkt
}

/// Parse a SteelSeries Aerox/Prime (`0x92`/`0xD2`) battery reply:
/// bit 7 = charging, bits 0..6 = `1..=21` step (`(v - 1) * 5%`, with `0x7F` = 100%).
#[must_use]
pub fn parse_steelseries_aerox_battery(frame: &[u8]) -> Option<BatteryInfo> {
    let frame = crate::transport::hid_schema::strip_leading_zero_report_id(frame);
    if frame.len() < 2 || (frame[0] != 0xD2 && frame[0] != 0x92) {
        return None;
    }
    let raw = frame[1];
    let charging = (raw & 0x80) != 0;
    let code = raw & 0x7F;
    if code == 0 {
        return None; // device asleep / off
    }
    let percent = if code == 0x7F {
        100
    } else if code <= 21 {
        (code - 1) * 5
    } else {
        return None;
    };
    Some(BatteryInfo {
        percent,
        charging,
        voltage_mv: None,
        source: "steelseries-aerox",
    })
}

/// Build a 32-byte SteelSeries Rival 110/106 polling-rate Output packet (`1000/500/250/125 Hz`).
#[must_use]
pub const fn build_steelseries_rival110_polling(hz: u16) -> Option<[u8; 32]> {
    let code = match hz {
        1000 => 0x01,
        500 => 0x02,
        250 => 0x03,
        125 => 0x04,
        _ => return None,
    };
    let mut pkt = [0u8; 32];
    pkt[0] = 0x04;
    pkt[1] = 0x00;
    pkt[2] = code;
    Some(pkt)
}


/// Build a 33-byte Windows-ready (`0x00` Report ID prefixed) SteelSeries Rival 110/106
/// polling-rate Output packet (`1000/500/250/125 Hz`).
#[must_use]
pub const fn build_steelseries_rival110_polling_hid(hz: u16) -> Option<[u8; 33]> {
    let Some(raw) = build_steelseries_rival110_polling(hz) else {
        return None;
    };
    let mut pkt = [0u8; 33];
    let mut i = 0;
    while i < 32 {
        pkt[i + 1] = raw[i];
        i += 1;
    }
    Some(pkt)
}

/// Live [`CapabilityBackend`] for CH57x/WCH budget programmable macro pads.
pub struct Ch57xMacroPadBackend {
    pub name: Option<String>,
    pub vid: u16,
    transport: Box<dyn Transport>,
}

impl Ch57xMacroPadBackend {
    #[must_use]
    pub fn new(name: Option<String>, transport: Box<dyn Transport>) -> Self {
        Self::with_vid(name, VID_CH57X_ALT, transport)
    }

    #[must_use]
    pub fn with_vid(name: Option<String>, vid: u16, transport: Box<dyn Transport>) -> Self {
        Self { name, vid, transport }
    }

    /// Program a key/knob binding on the CH57x pad and commit to flash.
    pub fn program_key(&self, slot: u8, layer: u8, steps: &[(u8, u8)]) -> anyhow::Result<()> {
        crate::safety::gate_write(crate::safety::WriteClass::HardwareConfig, Some(self.vid))?;
        crate::safety::gate_experimental_hardware_write("CH57x macro pad flash commit")?;
        let pkt = build_ch57x_key_record(slot, layer, steps);
        self.transport.write_output(&pkt)?;
        for commit in build_ch57x_commit() {
            self.transport.write_output(&commit)?;
        }
        Ok(())
    }

    /// Set the CH57x pad onboard LED mode & color and commit.
    pub fn set_led_mode(&self, layer: u8, color: Ch57xLedColor, mode: Ch57xLedMode) -> anyhow::Result<()> {
        crate::safety::gate_write(crate::safety::WriteClass::HardwareConfig, Some(self.vid))?;
        crate::safety::gate_experimental_hardware_write("CH57x macro pad flash commit")?;
        let pkt = build_ch57x_led_record(layer, color, mode);
        self.transport.write_output(&pkt)?;
        for commit in build_ch57x_commit() {
            self.transport.write_output(&commit)?;
        }
        Ok(())
    }
}

impl CapabilityBackend for Ch57xMacroPadBackend {
    fn describe(&self) -> HardwareDescriptor {
        HardwareDescriptor {
            dialect: "ch57x-macropad",
            name: self.name.clone(),
            capabilities: vec!["hid-macro-pad"],
            zones: Vec::new(),
        }
    }
}

/// Live [`CapabilityBackend`] for SteelSeries Aerox/Prime/Rival HID peripherals.
pub struct SteelSeriesBackend {
    pub name: Option<String>,
    pub wireless: bool,
    transport: Box<dyn Transport>,
}

impl SteelSeriesBackend {
    #[must_use]
    pub fn new(name: Option<String>, wireless: bool, transport: Box<dyn Transport>) -> Self {
        Self { name, wireless, transport }
    }
}

/// Build a 64-byte SteelSeries Apex/Prism volatile per-key RGB packet (`0x21`, up to 15 keys).
#[must_use]
pub fn build_steelseries_apex_per_key_packet(entries: &[(u8, [u8; 3])]) -> [u8; 64] {
    let mut pkt = [0u8; 64];
    let take = entries.len().min(15);
    pkt[0] = 0x00;
    pkt[1] = 0x21;
    pkt[2] = take as u8;
    for (i, &(key_id, [r, g, b])) in entries.iter().take(take).enumerate() {
        let off = 3 + i * 4;
        pkt[off] = key_id;
        pkt[off + 1] = r;
        pkt[off + 2] = g;
        pkt[off + 3] = b;
    }
    pkt
}

/// Build a 64-byte SteelSeries Prism/Apex zone RGB packet (`0x22`, RAM-only).
#[must_use]
pub const fn build_steelseries_zone_rgb_packet(zone: u8, rgb: [u8; 3]) -> [u8; 64] {
    let mut pkt = [0u8; 64];
    pkt[0] = 0x00;
    pkt[1] = 0x22;
    pkt[2] = zone;
    pkt[3] = rgb[0];
    pkt[4] = rgb[1];
    pkt[5] = rgb[2];
    pkt
}

impl SteelSeriesBackend {
    /// Push volatile per-key RGB updates to a SteelSeries Apex/Prism keyboard.
    pub fn push_per_key_rgb(&self, entries: &[(u8, [u8; 3])]) -> anyhow::Result<()> {
        crate::safety::gate_write(crate::safety::WriteClass::Lighting, Some(VID_STEELSERIES))?;
        for chunk in entries.chunks(15) {
            let pkt = build_steelseries_apex_per_key_packet(chunk);
            self.transport.set_feature(&pkt)?;
        }
        Ok(())
    }

    /// Push a volatile zone RGB color to a SteelSeries Apex/Prism device.
    pub fn set_zone_rgb(&self, zone: u8, rgb: [u8; 3]) -> anyhow::Result<()> {
        crate::safety::gate_write(crate::safety::WriteClass::Lighting, Some(VID_STEELSERIES))?;
        let pkt = build_steelseries_zone_rgb_packet(zone, rgb);
        self.transport.set_feature(&pkt)
    }
}

impl CapabilityBackend for SteelSeriesBackend {
    fn describe(&self) -> HardwareDescriptor {
        HardwareDescriptor {
            dialect: "steelseries",
            name: self.name.clone(),
            capabilities: vec!["battery"],
            zones: Vec::new(),
        }
    }

    fn read_battery(&self) -> Option<BatteryInfo> {
        let wire = self.transport.wire_lock();
        let _guard = wire.as_ref().map(|w| w.acquire());
        let req = build_steelseries_aerox_battery_req(self.wireless);
        self.transport.write_output(&req).ok()?;
        let mut buf = [0u8; 65];
        let n = self.transport.read_input(&mut buf, 120).ok()?;
        parse_steelseries_aerox_battery(&buf[..n])
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ch57x_identify_record_and_commit_frames_are_exact() {
        let probe = build_ch57x_identify();
        assert_eq!(&probe[..4], &[0x03, 0xFB, 0xFB, 0xFB]);
        let layout = parse_ch57x_identify(&[0x03, 0xFB, 12, 2]).expect("layout");
        assert_eq!(layout, Ch57xLayout { keys: 12, knobs: 2 });

        let rec = build_ch57x_key_record(1, 1, &[(0x01, 0x06)]); // Ctrl+C
        assert_eq!(&rec[..5], &[0x03, 0xFE, 1, 1, 1]);
        assert_eq!(rec[10], 1);
        assert_eq!(&rec[11..13], &[0x01, 0x06]);

        let led = build_ch57x_led_record(1, Ch57xLedColor::Cyan, Ch57xLedMode::Static);
        assert_eq!(led[2], 0xB0);
        assert_eq!(led[12], 0x51);

        let commit = build_ch57x_commit();
        assert_eq!(&commit[0][..3], &[0x03, 0xAA, 0xAA]);
        assert_eq!(&commit[1][..4], &[0x03, 0xFD, 0xFE, 0xFF]);
    }

    #[test]
    fn compx_checksum_and_battery_parsing_are_exact() {
        let req = build_compx_packet(COMPX_CMD_BATTERY, &[]);
        assert!(valid_compx_checksum(&req));
        assert_eq!(req[0], 0x08);
        assert_eq!(req[1], 0x04);

        let mut reply = [0u8; 17];
        reply[0] = 0x08;
        reply[1] = 0x04;
        reply[2] = 0x00;
        reply[5] = 0x04;
        reply[6] = 70; // 70%
        reply[7] = 1; // charging
        reply[8..10].copy_from_slice(&3980u16.to_be_bytes());
        let sum = reply[..16].iter().fold(0u8, |a, &b| a.wrapping_add(b));
        reply[16] = 0x55u8.wrapping_sub(sum);

        let batt = parse_compx_battery(&reply).expect("compx batt");
        assert_eq!(batt.percent, 70);
        assert!(batt.charging);
        assert_eq!(batt.voltage_mv, Some(3980));
    }

    #[test]
    fn bragi_and_steelseries_battery_decoders_are_exact() {
        // Corsair Bragi: 550 tenths = 55% (0x0226 LE)
        let reply = [0x01, 0x01, 0x02, 0x00, 0x26, 0x02, 0x00, 0x00];
        assert_eq!(parse_bragi_get_prop_reply(&reply), Some(550));

        // SteelSeries Aerox: 0x80 | 17 => charging, (17-1)*5 = 80%
        let ss = parse_steelseries_aerox_battery(&[0xD2, 0x80 | 17]).expect("ss");
        assert_eq!(ss.percent, 80);
        assert!(ss.charging);
        // Aerox 5/9 100% sentinel 0x7F
        let ss_full = parse_steelseries_aerox_battery(&[0xD2, 0x7F]).expect("ss full");
        assert_eq!(ss_full.percent, 100);
        assert!(!ss_full.charging);
    }
}
