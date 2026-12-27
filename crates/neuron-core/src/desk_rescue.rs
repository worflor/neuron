// SPDX-FileCopyrightText: 2026 Woflo Labs
// SPDX-License-Identifier: GPL-3.0-or-later
// Additional permission: Neuron-Woflo exception; see repository-root LICENSE.md.

//! Rescued desk & niche peripheral codecs integrated into Neuron's universal capability spine:
//!
//! 1. **Stream Dock / Mirabox `"CRT"` LCD Macro Decks** (`UsagePage 0xFFA0`, 512B v1 & 1024B v3
//!    USB HID command/input protocol + policy-gated [`StreamDockBackend`]).
//! 2. **USB HID Foot Pedals** (VEC Infinity `0x05F3:0x00FF` & 3-pedal bitmask edge tracker).
//! 3. **Standing Desk BLE Codecs** (Linak / IKEA Idåsen `99fa0021`/`99fa0002` + Uplift V3
//!    `0xF1F1`/`0xF2F2`/`0x7E` framing with ergonomic height guardrails).
//! 4. **UVC Camera Control Restore Presets** ([`UvcPreset`] + [`UvcControlRange`] clamping so
//!    webcam exposure, white balance, focus, and PTZ survive OS sleep/reboot).
//! 5. **Name-Based Audio Endpoint Resolver & Headset ChatMix** (stable friendly-name matching
//!    immune to OS audio GUID churn + Game/Chat dial gain curve).

use anyhow::{ensure, Result};

use crate::facet::{CapabilityBackend, HardwareDescriptor};
use crate::transport::hid_schema::{frame_hid_write_into, prefix_zero_for_unnumbered_platform};
use crate::transport::Transport;

// ============================================================================
// 1. Stream Dock / Mirabox "CRT" LCD Macro Deck (UsagePage 0xFFA0)
// ============================================================================

/// Vendor-defined HID Usage Page used by `"CRT"`-protocol LCD macro decks.
pub const USAGE_PAGE_STREAM_DOCK: u16 = 0xFFA0;
/// Vendor-defined HID Usage for `"CRT"`-protocol LCD macro decks.
pub const USAGE_STREAM_DOCK: u16 = 0x0001;

/// Known `(VID, PID, protocol)` tuples for `"CRT"`-protocol LCD macro decks.
pub const STREAM_DOCK_KNOWN_IDS: &[(u16, u16, StreamDockProtocol)] = &[
    (0x5548, 0x6670, StreamDockProtocol::V1Packet512),
    (0x6603, 0x1002, StreamDockProtocol::V3Packet1024),
    (0x3142, 0x0060, StreamDockProtocol::V3Packet1024),
    (0x1500, 0x3003, StreamDockProtocol::V3Packet1024),
];

/// Wire packet size variant for `"CRT"`-protocol LCD macro decks.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StreamDockProtocol {
    /// Generation 1 devices using 512-byte unnumbered output reports.
    V1Packet512,
    /// Generation 3 devices using 1024-byte unnumbered output reports.
    V3Packet1024,
}

impl StreamDockProtocol {
    #[must_use]
    pub const fn packet_size(self) -> usize {
        match self {
            Self::V1Packet512 => 512,
            Self::V3Packet1024 => 1024,
        }
    }

    /// Infer protocol variant from known `(vid, pid)` or output report length.
    #[must_use]
    pub fn detect(vid: u16, pid: u16, output_bytes: u16) -> Option<Self> {
        for &(v, p, proto) in STREAM_DOCK_KNOWN_IDS {
            if v == vid && p == pid {
                return Some(proto);
            }
        }
        if output_bytes >= 1024 {
            Some(Self::V3Packet1024)
        } else if output_bytes >= 512 {
            Some(Self::V1Packet512)
        } else {
            None
        }
    }
}

/// Returns `true` if `(vid, pid)` is a known `"CRT"`-protocol LCD macro deck.
#[must_use]
pub fn is_known_stream_dock(vid: u16, pid: u16) -> bool {
    STREAM_DOCK_KNOWN_IDS
        .iter()
        .any(|&(v, p, _)| v == vid && p == pid)
}

fn build_crt_packet(proto: StreamDockProtocol, payload: &[u8]) -> Vec<u8> {
    let mut pkt = vec![0u8; proto.packet_size()];
    let n = payload.len().min(pkt.len());
    pkt[..n].copy_from_slice(&payload[..n]);
    pkt
}

/// Build the `"CRT"` wake-display packet (`CRT\x00\x00DIS\x00\x00\x01`, byte 10 = `0x01`).
#[must_use]
pub fn build_stream_dock_wake(proto: StreamDockProtocol) -> Vec<u8> {
    build_crt_packet(proto, b"CRT\x00\x00DIS\x00\x00\x01")
}

/// Build the `"CRT"` backlight brightness packet (`CRT\x00\x00LIG\x00\x00<pct 0..=100>`).
#[must_use]
pub fn build_stream_dock_brightness(proto: StreamDockProtocol, percent: u8) -> Vec<u8> {
    let p = percent.min(100);
    build_crt_packet(
        proto,
        &[b'C', b'R', b'T', 0x00, 0x00, b'L', b'I', b'G', 0x00, 0x00, p],
    )
}

/// Build the `"CRT"` clear-key packet (`CRT\x00\x00CLE\x00\x00\x00<key>`, `0xFF` clears all keys).
#[must_use]
pub fn build_stream_dock_clear(proto: StreamDockProtocol, key_1based: u8) -> Vec<u8> {
    build_crt_packet(
        proto,
        &[
            b'C', b'R', b'T', 0x00, 0x00, b'C', b'L', b'E', 0x00, 0x00, 0x00, key_1based,
        ],
    )
}

/// Build the `"CRT"` sleep-screen packet (`CRT\x00\x00HAN`).
#[must_use]
pub fn build_stream_dock_sleep(proto: StreamDockProtocol) -> Vec<u8> {
    build_crt_packet(proto, b"CRT\x00\x00HAN")
}

/// Build the `"CRT"` frame-commit packet (`CRT\x00\x00STP\x00\x00`).
#[must_use]
pub fn build_stream_dock_commit(proto: StreamDockProtocol) -> Vec<u8> {
    build_crt_packet(proto, b"CRT\x00\x00STP\x00\x00")
}

/// Build the `"CRT"` keepalive heartbeat packet (`CRT\x00\x00CONNECT\x00\x00\x00`).
#[must_use]
pub fn build_stream_dock_keepalive(proto: StreamDockProtocol) -> Vec<u8> {
    build_crt_packet(proto, b"CRT\x00\x00CONNECT\x00\x00\x00")
}

/// Decoded key press or release event from a `"CRT"`-protocol LCD macro deck.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct StreamDockEvent {
    /// 1-based physical key index reported by the deck.
    pub key: u8,
    /// `true` on key press, `false` on key release.
    pub pressed: bool,
}

/// Decode a `"CRT"`-protocol 512-byte input report (`ACK..OK` header, key at byte 9, state at 10).
/// Automatically strips a leading `0x00` Report ID byte on Windows/macOS padded reports.
#[must_use]
pub fn parse_stream_dock_input(report: &[u8]) -> Option<StreamDockEvent> {
    let payload = if report.len() >= 12 && report[0] == 0x00 && &report[1..4] == b"ACK" {
        &report[1..]
    } else {
        report
    };
    if payload.len() < 11 {
        return None;
    }
    if &payload[0..3] != b"ACK" || &payload[5..7] != b"OK" {
        return None;
    }
    let key = payload[9];
    if key == 0 {
        return None;
    }
    Some(StreamDockEvent {
        key,
        pressed: payload[10] != 0,
    })
}

/// Live [`CapabilityBackend`] for `"CRT"`-protocol LCD macro decks.
pub struct StreamDockBackend {
    pub name: String,
    pub vid: u16,
    pub protocol: StreamDockProtocol,
    transport: Box<dyn Transport>,
}

impl StreamDockBackend {
    #[must_use]
    pub fn new(
        name: impl Into<String>,
        vid: u16,
        protocol: StreamDockProtocol,
        transport: Box<dyn Transport>,
    ) -> Self {
        Self {
            name: name.into(),
            vid,
            protocol,
            transport,
        }
    }

    /// Zero-allocation command framing directly into a stack wire buffer.
    fn send_crt_cmd(&self, cmd: &[u8]) -> Result<()> {
        let mut wire = [0u8; 1025];
        let prefix_zero = prefix_zero_for_unnumbered_platform();
        let pkt_size = self.protocol.packet_size();
        let expected = self
            .transport
            .output_report_len(0)
            .unwrap_or_else(|| pkt_size + usize::from(prefix_zero));
        let n = frame_hid_write_into(0, cmd, expected, prefix_zero, &mut wire)
            .ok_or_else(|| anyhow::anyhow!("Stream Dock packet exceeds 1025-byte wire buffer"))?;
        self.transport.write_output(&wire[..n])
    }

    /// Wake the deck display (`CRT\x00\x00DIS\x00\x00\x01`).
    pub fn wake(&self) -> Result<()> {
        crate::safety::gate_write(crate::safety::WriteClass::HardwareConfig, Some(self.vid))?;
        self.send_crt_cmd(b"CRT\x00\x00DIS\x00\x00\x01")
    }

    /// Put the deck display to sleep (`CRT\x00\x00HAN`).
    pub fn sleep(&self) -> Result<()> {
        crate::safety::gate_write(crate::safety::WriteClass::HardwareConfig, Some(self.vid))?;
        self.send_crt_cmd(b"CRT\x00\x00HAN")
    }

    /// Clear a 1-based key (`0xFF` clears all keys) and commit.
    pub fn clear_key(&self, key_1based: u8) -> Result<()> {
        crate::safety::gate_write(crate::safety::WriteClass::Lighting, Some(self.vid))?;
        self.send_crt_cmd(&[b'C', b'R', b'T', 0, 0, b'C', b'L', b'E', 0, 0, 0, key_1based])?;
        self.send_crt_cmd(b"CRT\x00\x00STP\x00\x00")
    }

    /// Transmit a keepalive heartbeat (`CRT\x00\x00CONNECT\x00\x00\x00`).
    pub fn keepalive(&self) -> Result<()> {
        crate::safety::gate_write(crate::safety::WriteClass::HardwareConfig, Some(self.vid))?;
        self.send_crt_cmd(b"CRT\x00\x00CONNECT\x00\x00\x00")
    }

    /// Poll one key event with `timeout_ms` (sized for both 512B V1 and 1024B V3 decks).
    pub fn poll_event(&self, timeout_ms: u32) -> Result<Option<StreamDockEvent>> {
        let mut buf = [0u8; 1025];
        let n = self.transport.read_input(&mut buf, timeout_ms)?;
        if n == 0 {
            return Ok(None);
        }
        Ok(parse_stream_dock_input(&buf[..n]))
    }
}

impl CapabilityBackend for StreamDockBackend {
    fn describe(&self) -> HardwareDescriptor {
        HardwareDescriptor {
            dialect: "stream-dock-crt",
            name: Some(self.name.clone()),
            capabilities: vec!["brightness", "lcd-keys", "display-power"],
            zones: Vec::new(),
        }
    }

    fn write_brightness_percent(&self, percent: u8) -> Result<u8> {
        crate::safety::gate_write(crate::safety::WriteClass::Lighting, Some(self.vid))?;
        let p = percent.min(100);
        self.send_crt_cmd(&[b'C', b'R', b'T', 0, 0, b'L', b'I', b'G', 0, 0, p])?;
        Ok(p)
    }
}

// ============================================================================
// 2. USB HID Foot Pedals (VEC Infinity 0x05F3:0x00FF & 3-Pedal Bitmask)
// ============================================================================

/// VEC Electronics USB Vendor ID (shared with P.I. Engineering; disambiguated by PID `0x00FF`).
pub const VID_VEC_INFINITY: u16 = 0x05F3;
/// VEC Infinity IN-USB-2 / IN-USB-3 3-pedal USB foot switch PID.
pub const PID_VEC_INFINITY_FOOT_PEDAL: u16 = 0x00FF;

/// Individual foot pedal switch position.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FootPedal {
    Left,
    Center,
    Right,
}

/// Edge transition emitted by [`FootPedalTracker`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct FootPedalEvent {
    pub pedal: FootPedal,
    pub pressed: bool,
}

/// Decode a VEC Infinity 3-pedal bitmask (`Left = 0x01`, `Center = 0x02`, `Right = 0x04`).
/// Accepts raw 1–2 byte reports and Windows 2–3 byte reports with leading `0x00` Report ID.
#[must_use]
pub fn parse_vec_foot_pedal_report(report: &[u8]) -> Option<u8> {
    match report {
        [b] => Some(*b & 0x07),
        [0x00, b] | [0x00, b, 0x00] => Some(*b & 0x07),
        [b, 0x00] => Some(*b & 0x07),
        _ => None,
    }
}

/// Zero-allocation edge detector for 3-pedal foot switches.
#[derive(Debug, Default, Clone, Copy)]
pub struct FootPedalTracker {
    prev_mask: u8,
}

impl FootPedalTracker {
    /// Feed the latest 3-bit pedal mask and return `(events, count)` without heap allocation.
    pub fn update(&mut self, mask: u8) -> ([Option<FootPedalEvent>; 3], usize) {
        let masked = mask & 0x07;
        let diff = self.prev_mask ^ masked;
        self.prev_mask = masked;
        let mut out = [None; 3];
        let mut count = 0usize;
        const BITS: [(u8, FootPedal); 3] = [
            (0x01, FootPedal::Left),
            (0x02, FootPedal::Center),
            (0x04, FootPedal::Right),
        ];
        for (bit, pedal) in BITS {
            if (diff & bit) != 0 {
                out[count] = Some(FootPedalEvent {
                    pedal,
                    pressed: (masked & bit) != 0,
                });
                count += 1;
            }
        }
        (out, count)
    }
}

// ============================================================================
// 3. Standing Desk BLE Codecs (Linak / IKEA Idåsen & Uplift V3)
// ============================================================================

/// Linak / IKEA Idåsen BLE GATT Reference Output characteristic UUID (4B LE height + speed).
pub const LINAK_REF_OUTPUT_UUID: &str = "99fa0021-338a-1024-8a49-009c0215f78a";
/// Linak / IKEA Idåsen BLE GATT Control characteristic UUID (2B LE motion command).
pub const LINAK_CONTROL_UUID: &str = "99fa0002-338a-1024-8a49-009c0215f78a";
/// Base desk height in tenths of a millimeter (`620.0 mm`) added to Linak's relative height.
pub const LINAK_BASE_HEIGHT_TENTHS_MM: u32 = 6200;

/// Ergonomic safe standing-desk height floor (`600 mm`).
pub const DESK_SAFE_MIN_MM: u16 = 600;
/// Ergonomic safe standing-desk height ceiling (`1300 mm`).
pub const DESK_SAFE_MAX_MM: u16 = 1300;

/// Clamp any user or automation desk height target into ergonomic safety bounds (`600..=1300 mm`).
#[must_use]
pub const fn clamp_standing_desk_target_mm(mm: u16) -> u16 {
    if mm < DESK_SAFE_MIN_MM {
        DESK_SAFE_MIN_MM
    } else if mm > DESK_SAFE_MAX_MM {
        DESK_SAFE_MAX_MM
    } else {
        mm
    }
}

/// Origin of a standing-desk command — separates deliberate user control from automation.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DeskCommandOrigin {
    /// Direct, explicit user action (button press, CLI command, or confirmed UI click).
    DirectUserAction,
    /// Background automation, schedule, or autonomous agent event (never permitted to move furniture).
    AutonomousOrBackground,
}

/// Physical safety policy for motorized standing desks.
///
/// Height observation and emergency `Stop` are always permitted. Physical movement (`Up`/`Down`)
/// is **opt-in** (`allow_physical_motion` defaults to `false`) and strictly limited to
/// [`DeskCommandOrigin::DirectUserAction`] so background/agent events can never move furniture.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct DeskMotionPolicy {
    pub allow_physical_motion: bool,
}

impl DeskMotionPolicy {
    /// Authorize a standing-desk motion command. Emergency [`DeskMotion::Stop`] is always allowed.
    pub fn authorize(self, motion: DeskMotion, origin: DeskCommandOrigin) -> Result<()> {
        if matches!(motion, DeskMotion::Stop) {
            return Ok(());
        }
        ensure!(
            self.allow_physical_motion,
            "standing desk physical motion is disabled (opt-in required; height observation and Stop remain active)"
        );
        ensure!(
            matches!(origin, DeskCommandOrigin::DirectUserAction),
            "standing desk physical motion requires DirectUserAction (autonomous/background movement is blocked)"
        );
        Ok(())
    }

    /// Authorize a target height move and clamp into ergonomic bounds (`600..=1300 mm`).
    pub fn authorize_target_mm(self, origin: DeskCommandOrigin, target_mm: u16) -> Result<u16> {
        self.authorize(DeskMotion::Up, origin)?;
        Ok(clamp_standing_desk_target_mm(target_mm))
    }
}

/// Directional motion command for BLE standing desks.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DeskMotion {
    Up,
    Down,
    Stop,
}

/// Encode a 2-byte Linak / IKEA Idåsen BLE control command (`99fa0002`).
#[must_use]
pub const fn encode_linak_command(motion: DeskMotion) -> [u8; 2] {
    match motion {
        DeskMotion::Up => [0x47, 0x00],
        DeskMotion::Down => [0x46, 0x00],
        DeskMotion::Stop => [0xFF, 0x00],
    }
}

/// Decoded telemetry from Linak / IKEA Idåsen Reference Output (`99fa0021`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct LinakDeskTelemetry {
    /// Absolute desk height in `0.1 mm` units (`LINAK_BASE_HEIGHT_TENTHS_MM + raw_offset`).
    pub height_tenths_mm: u32,
    /// Absolute desk height rounded to whole millimeters.
    pub height_mm: u16,
    /// Raw signed speed reported by the actuator (`0` when stationary).
    pub speed_raw: i16,
}

/// Decode a 4-byte Linak / IKEA Idåsen BLE Reference Output notification.
#[must_use]
pub fn decode_linak_reference_output(bytes: &[u8]) -> Option<LinakDeskTelemetry> {
    if bytes.len() < 4 {
        return None;
    }
    let rel_tenths = u32::from(u16::from_le_bytes([bytes[0], bytes[1]]));
    let speed_raw = i16::from_le_bytes([bytes[2], bytes[3]]);
    let height_tenths_mm = LINAK_BASE_HEIGHT_TENTHS_MM.saturating_add(rel_tenths);
    let height_mm = ((height_tenths_mm + 5) / 10).min(u32::from(u16::MAX)) as u16;
    Some(LinakDeskTelemetry {
        height_tenths_mm,
        height_mm,
        speed_raw,
    })
}

/// Encode an Uplift V3 BLE frame (`[0xF1, 0xF1, cmd, len, payload..., checksum, 0x7E]`).
pub fn encode_uplift_v3_command(cmd: u8, payload: &[u8]) -> Result<Vec<u8>> {
    ensure!(
        payload.len() <= u8::MAX as usize,
        "Uplift V3 payload exceeds 255 bytes"
    );
    let len = payload.len() as u8;
    let mut csum = cmd.wrapping_add(len);
    for &b in payload {
        csum = csum.wrapping_add(b);
    }
    let mut frame = Vec::with_capacity(6 + payload.len());
    frame.push(0xF1);
    frame.push(0xF1);
    frame.push(cmd);
    frame.push(len);
    frame.extend_from_slice(payload);
    frame.push(csum);
    frame.push(0x7E);
    Ok(frame)
}

/// Decode height in millimeters from an Uplift V3 BLE status frame (`0xF2 0xF2 0x01 ... 0x7E`).
#[must_use]
pub fn decode_uplift_v3_height_mm(frame: &[u8]) -> Option<u16> {
    if frame.len() < 8 || frame[0] != 0xF2 || frame[1] != 0xF2 {
        return None;
    }
    let cmd = frame[2];
    let len = usize::from(frame[3]);
    let expected_total = 6 + len;
    if frame.len() < expected_total || frame[expected_total - 1] != 0x7E {
        return None;
    }
    let payload = &frame[4..4 + len];
    let mut csum = cmd.wrapping_add(frame[3]);
    for &b in payload {
        csum = csum.wrapping_add(b);
    }
    if csum != frame[4 + len] {
        return None;
    }
    if cmd != 0x01 || payload.len() < 2 {
        return None;
    }
    Some(u16::from_be_bytes([payload[0], payload[1]]))
}

// ============================================================================
// 4. UVC Camera Control Restore Preset
// ============================================================================

/// Hardware control range reported by a UVC camera (`V4L2` / Windows `IAMCameraControl`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct UvcControlRange {
    pub min: i32,
    pub max: i32,
    pub step: i32,
}

impl UvcControlRange {
    /// Clamp `val` into `[min, max]` and snap to the nearest valid `step` from `min`.
    #[must_use]
    pub const fn clamp_and_snap(self, val: i32) -> i32 {
        let lo = if self.min <= self.max {
            self.min
        } else {
            self.max
        };
        let hi = if self.min <= self.max {
            self.max
        } else {
            self.min
        };
        let clamped = if val < lo {
            lo
        } else if val > hi {
            hi
        } else {
            val
        };
        if self.step <= 1 {
            return clamped;
        }
        let offset = clamped.saturating_sub(lo);
        let snapped_off = (offset / self.step) * self.step;
        let res = lo.saturating_add(snapped_off);
        if res > hi {
            hi
        } else {
            res
        }
    }
}

/// Persistent UVC webcam control preset restored automatically after OS sleep or reboot.
#[derive(Debug, Clone, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct UvcPreset {
    pub name: String,
    pub auto_exposure: Option<bool>,
    pub exposure_raw: Option<i32>,
    pub gain: Option<i32>,
    pub auto_white_balance: Option<bool>,
    pub white_balance_kelvin: Option<i32>,
    pub auto_focus: Option<bool>,
    pub focus_raw: Option<i32>,
    pub zoom_raw: Option<i32>,
    pub pan_raw: Option<i32>,
    pub tilt_raw: Option<i32>,
    pub backlight_compensation: Option<bool>,
}

// ============================================================================
// 5. Name-Based Audio Endpoint Matcher & Headset ChatMix
// ============================================================================

/// Snapshot of an OS audio render/capture endpoint (e.g. WASAPI / CoreAudio / PipeWire).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AudioEndpointInfo {
    pub id: String,
    pub friendly_name: String,
    pub active: bool,
}

/// Stable name-matching rule that survives OS audio endpoint GUID regeneration across updates.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub enum AudioEndpointRule {
    Exact(String),
    Prefix(String),
    Contains(String),
}

impl AudioEndpointRule {
    #[must_use]
    pub fn matches(&self, friendly_name: &str) -> bool {
        let hay = friendly_name.to_lowercase();
        match self {
            Self::Exact(needle) => hay == needle.to_lowercase(),
            Self::Prefix(needle) => hay.starts_with(&needle.to_lowercase()),
            Self::Contains(needle) => needle.is_empty() || hay.contains(&needle.to_lowercase()),
        }
    }
}

/// Resolve an audio endpoint by stable name rule, preferring `active == true` endpoints first.
#[must_use]
pub fn resolve_audio_endpoint_by_name<'a>(
    endpoints: &'a [AudioEndpointInfo],
    rule: &AudioEndpointRule,
) -> Option<&'a AudioEndpointInfo> {
    let needle_lc = match rule {
        AudioEndpointRule::Exact(n)
        | AudioEndpointRule::Prefix(n)
        | AudioEndpointRule::Contains(n) => n.to_lowercase(),
    };
    let mut fallback: Option<&'a AudioEndpointInfo> = None;
    for ep in endpoints {
        let hay = ep.friendly_name.to_lowercase();
        let matched = match rule {
            AudioEndpointRule::Exact(_) => hay == needle_lc,
            AudioEndpointRule::Prefix(_) => hay.starts_with(&needle_lc),
            AudioEndpointRule::Contains(_) => needle_lc.is_empty() || hay.contains(&needle_lc),
        };
        if matched {
            if ep.active {
                return Some(ep);
            }
            if fallback.is_none() {
                fallback = Some(ep);
            }
        }
    }
    fallback
}

/// Compute `(game_gain, chat_gain)` in `0.0..=1.0` from a hardware ChatMix dial (`-100..=100`).
///
/// - `balance == 0` (center): `(1.0, 1.0)` — full gain on both Game and Chat channels.
/// - `balance < 0` (toward Game): Game stays `1.0`, Chat attenuates linearly to `0.0` at `-100`.
/// - `balance > 0` (toward Chat): Chat stays `1.0`, Game attenuates linearly to `0.0` at `+100`.
#[must_use]
pub fn chatmix_gains(balance: i8) -> (f32, f32) {
    let b = balance.clamp(-100, 100);
    if b < 0 {
        let chat = (100 + i32::from(b)) as f32 / 100.0;
        (1.0, chat.clamp(0.0, 1.0))
    } else if b > 0 {
        let game = (100 - i32::from(b)) as f32 / 100.0;
        (game.clamp(0.0, 1.0), 1.0)
    } else {
        (1.0, 1.0)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::{Arc, Mutex};

    struct TestHid {
        writes: Arc<Mutex<Vec<Vec<u8>>>>,
        reads: Arc<Mutex<Vec<Vec<u8>>>>,
    }
    impl TestHid {
        fn new(in_reports: Vec<Vec<u8>>) -> Self {
            Self {
                writes: Arc::new(Mutex::new(Vec::new())),
                reads: Arc::new(Mutex::new(in_reports)),
            }
        }
    }
    impl Transport for TestHid {
        fn set_feature(&self, _buf: &[u8]) -> Result<()> { Ok(()) }
        fn get_feature(&self, _buf: &mut [u8]) -> Result<usize> { Ok(0) }
        fn write_output(&self, buf: &[u8]) -> Result<()> {
            self.writes.lock().unwrap_or_else(|e| e.into_inner()).push(buf.to_vec());
            Ok(())
        }
        fn read_input(&self, buf: &mut [u8], _timeout_ms: u32) -> Result<usize> {
            let mut q = self.reads.lock().unwrap_or_else(|e| e.into_inner());
            if q.is_empty() {
                return Ok(0);
            }
            let pkt = q.remove(0);
            let n = pkt.len().min(buf.len());
            buf[..n].copy_from_slice(&pkt[..n]);
            Ok(n)
        }
    }

    #[test]
    fn stream_dock_crt_packets_and_input_decoding() {
        let wake = build_stream_dock_wake(StreamDockProtocol::V1Packet512);
        assert_eq!(wake.len(), 512);
        assert_eq!(&wake[..11], b"CRT\x00\x00DIS\x00\x00\x01");

        let bright = build_stream_dock_brightness(StreamDockProtocol::V3Packet1024, 150);
        assert_eq!(bright.len(), 1024);
        assert_eq!(&bright[..11], &[b'C', b'R', b'T', 0, 0, b'L', b'I', b'G', 0, 0, 100]);

        let clear_all = build_stream_dock_clear(StreamDockProtocol::V1Packet512, 0xFF);
        assert_eq!(&clear_all[..12], &[b'C', b'R', b'T', 0, 0, b'C', b'L', b'E', 0, 0, 0, 0xFF]);

        let sleep = build_stream_dock_sleep(StreamDockProtocol::V1Packet512);
        assert_eq!(&sleep[..8], b"CRT\x00\x00HAN");

        let commit = build_stream_dock_commit(StreamDockProtocol::V1Packet512);
        assert_eq!(&commit[..10], b"CRT\x00\x00STP\x00\x00");

        let keepalive = build_stream_dock_keepalive(StreamDockProtocol::V1Packet512);
        assert_eq!(&keepalive[..15], b"CRT\x00\x00CONNECT\x00\x00\x00");

        // Raw Linux report (unprefixed)
        let mut raw = [0u8; 512];
        raw[0..3].copy_from_slice(b"ACK");
        raw[5..7].copy_from_slice(b"OK");
        raw[9] = 5;
        raw[10] = 1;
        assert_eq!(
            parse_stream_dock_input(&raw),
            Some(StreamDockEvent { key: 5, pressed: true })
        );

        // Windows report with leading 0x00 Report ID
        let mut win = [0u8; 513];
        win[1..4].copy_from_slice(b"ACK");
        win[6..8].copy_from_slice(b"OK");
        win[10] = 5;
        win[11] = 0;
        assert_eq!(
            parse_stream_dock_input(&win),
            Some(StreamDockEvent { key: 5, pressed: false })
        );
    }

    #[test]
    fn stream_dock_backend_writes_brightness_and_polls_keys() -> Result<()> {
        let mut raw = vec![0u8; 512];
        raw[0..3].copy_from_slice(b"ACK");
        raw[5..7].copy_from_slice(b"OK");
        raw[9] = 3;
        raw[10] = 1;
        let mock = TestHid::new(vec![raw]);
        let writes = Arc::clone(&mock.writes);
        let backend = StreamDockBackend::new(
            "Stream Dock N3",
            0x6603,
            StreamDockProtocol::V3Packet1024,
            Box::new(mock),
        );
        assert_eq!(backend.describe().dialect, "stream-dock-crt");
        assert_eq!(backend.write_brightness_percent(75)?, 75);
        backend.wake()?;
        backend.clear_key(0xFF)?;
        backend.keepalive()?;
        backend.sleep()?;
        assert_eq!(
            backend.poll_event(10)?,
            Some(StreamDockEvent { key: 3, pressed: true })
        );
        assert!(writes.lock().unwrap_or_else(|e| e.into_inner()).len() >= 5);
        Ok(())
    }

    #[test]
    fn vec_foot_pedal_decoder_and_zero_alloc_edge_tracker() {
        assert_eq!(parse_vec_foot_pedal_report(&[0x05]), Some(0x05));
        assert_eq!(parse_vec_foot_pedal_report(&[0x00, 0x02]), Some(0x02));
        assert_eq!(parse_vec_foot_pedal_report(&[]), None);

        let mut tr = FootPedalTracker::default();
        let (evs, n) = tr.update(0x01 | 0x04);
        assert_eq!(n, 2);
        assert_eq!(evs[0], Some(FootPedalEvent { pedal: FootPedal::Left, pressed: true }));
        assert_eq!(evs[1], Some(FootPedalEvent { pedal: FootPedal::Right, pressed: true }));

        let (evs2, n2) = tr.update(0x04);
        assert_eq!(n2, 1);
        assert_eq!(evs2[0], Some(FootPedalEvent { pedal: FootPedal::Left, pressed: false }));
    }

    #[test]
    fn standing_desk_linak_and_uplift_v3_codecs() -> Result<()> {
        assert_eq!(encode_linak_command(DeskMotion::Up), [0x47, 0x00]);
        assert_eq!(encode_linak_command(DeskMotion::Down), [0x46, 0x00]);
        assert_eq!(encode_linak_command(DeskMotion::Stop), [0xFF, 0x00]);

        // 100.0 mm above 620.0 mm base = 720.0 mm (1000 tenths = 0x03E8 LE)
        let tel = decode_linak_reference_output(&[0xE8, 0x03, 0x00, 0x00]).expect("valid linak");
        assert_eq!(tel.height_tenths_mm, 7200);
        assert_eq!(tel.height_mm, 720);
        assert_eq!(tel.speed_raw, 0);

        let cmd = encode_uplift_v3_command(0x07, &[])?;
        assert_eq!(cmd, vec![0xF1, 0xF1, 0x07, 0x00, 0x07, 0x7E]);

        // Uplift V3 status: height 1050 mm (0x041A), cmd=0x01, len=0x02, csum=(1+2+4+0x1A)=0x21
        let status = [0xF2, 0xF2, 0x01, 0x02, 0x04, 0x1A, 0x21, 0x7E];
        assert_eq!(decode_uplift_v3_height_mm(&status), Some(1050));
        // Corrupted checksum rejected
        let bad = [0xF2, 0xF2, 0x01, 0x02, 0x04, 0x1A, 0x22, 0x7E];
        assert_eq!(decode_uplift_v3_height_mm(&bad), None);

        assert_eq!(clamp_standing_desk_target_mm(400), 600);
        assert_eq!(clamp_standing_desk_target_mm(1500), 1300);
        assert_eq!(clamp_standing_desk_target_mm(1050), 1050);

        // Physical motion safety gate: Stop always allowed, Up/Down opt-in + DirectUserAction only
        let default_pol = DeskMotionPolicy::default();
        assert!(default_pol.authorize(DeskMotion::Stop, DeskCommandOrigin::AutonomousOrBackground).is_ok());
        assert!(default_pol.authorize(DeskMotion::Up, DeskCommandOrigin::DirectUserAction).is_err());
        let opted_in = DeskMotionPolicy { allow_physical_motion: true };
        assert!(opted_in.authorize(DeskMotion::Up, DeskCommandOrigin::AutonomousOrBackground).is_err());
        assert!(opted_in.authorize(DeskMotion::Up, DeskCommandOrigin::DirectUserAction).is_ok());
        Ok(())
    }

    #[test]
    fn uvc_preset_range_clamping_and_audio_endpoint_chatmix() {
        let range = UvcControlRange { min: 2800, max: 6500, step: 100 };
        assert_eq!(range.clamp_and_snap(1000), 2800);
        assert_eq!(range.clamp_and_snap(5050), 5000);
        assert_eq!(range.clamp_and_snap(9000), 6500);

        let eps = vec![
            AudioEndpointInfo {
                id: "{old-disconnected}".into(),
                friendly_name: "Headphones (Arctis Nova Pro Game)".into(),
                active: false,
            },
            AudioEndpointInfo {
                id: "{new-after-win-update}".into(),
                friendly_name: "Headphones (Arctis Nova Pro Game)".into(),
                active: true,
            },
        ];
        let matched = resolve_audio_endpoint_by_name(
            &eps,
            &AudioEndpointRule::Contains("Arctis Nova Pro Game".into()),
        );
        assert_eq!(matched.map(|e| e.id.as_str()), Some("{new-after-win-update}"));

        assert_eq!(chatmix_gains(0), (1.0, 1.0));
        assert_eq!(chatmix_gains(-100), (1.0, 0.0));
        assert_eq!(chatmix_gains(100), (0.0, 1.0));
        assert_eq!(chatmix_gains(-50), (1.0, 0.5));
        assert_eq!(chatmix_gains(50), (0.5, 1.0));
    }
}
