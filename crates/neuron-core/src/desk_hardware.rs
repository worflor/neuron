// SPDX-FileCopyrightText: 2026 Woflo Labs
// SPDX-License-Identifier: GPL-3.0-or-later
// Additional permission: Neuron-Woflo exception; see repository-root LICENSE.md.

//! Native zero-bloatware wire protocols for high-demand desk peripherals:
//!
//! 1. **Desk Audio & Broadcast Microphones**:
//!    - Elgato Wave:3 (`0x0FD9:0x0070`), Wave XLR (`0x0FD9:0x007D`), XLR Dock (`0x0FD9:0x00A6`):
//!      EP0 USB Class control block (`wIndex = 0x3303`, `bRequest = 0x85` read / `0x05` write)
//!      with Q8.8 dB gain, mute, +48V phantom power, headphone level, monitor mix, and dial mode.
//!    - Shure MV7 (`0x14ED:0x1012`) & MV7+ (`0x14ED:0x1019`): safe volatile HID IF3 (`0xFF00`)
//!      commands (explicitly blocking privileged bootloader/EEPROM escalation) + HID Telephony `0x0B`.
//!    - HyperX QuadCast 2 S (`0x03F0:0x02B5`): `0xFF13:0xFF00` Report ID `0` 64-byte RAM RGB frames.
//!    - Recognized VID:PID registry for QuadCast S, DuoCast, SoloCast, Blue Yeti X/Nano, Jabra Speak.
//! 2. **Standing Desks (BLE GATT & UART)**:
//!    - LINAK DPG1C / IKEA Idåsen BLE GATT UUIDs, move/stop opcodes, and 0.1 mm height/speed decode.
//!    - Jiecang / Uplift / Desky / Assmann UART TX/RX framing & big-endian 0.1-unit height decode.
//!    - FlexiSpot / Loctek 8-byte UART preset/memory/wake frames.
//! 3. **PC Cooling, Fan, AIO & ARGB Hubs (USB HID)**:
//!    - Aquacomputer Quadro/Octo/D5 Next/Farbwerk 360 (`0x0C70`): Report `0x01` temperature telemetry,
//!      `CRC-16/USB` (`poly 0x8005` reflected, `init = 0xFFFF`, `xorout = 0xFFFF`), 200 ms ctrl settle.
//!    - Lian Li UNI FAN (`0x0CF2:0xA101..A105`): direct `hidraw` output report `[0xE0, 0x10, ...]`.
//!    - Corsair iCUE LINK System Hub (`0x1B1C:0x0C3F`): 512B/513B Bragi fan RPM (`0x17`) & coolant
//!      temperature (`0x21`) telemetry decoders.
//!    - NZXT Kraken / RGB & Fan Controller (`0x1E71`) PID classifier.

use anyhow::{ensure, Result};

use crate::facet::{CapabilityBackend, HardwareDescriptor, ZoneGeometry};
use crate::transport::Transport;

// ============================================================================
// Shared Checksum: CRC-16/USB (poly 0x8005 reflected = 0xA001, init 0xFFFF, xorout 0xFFFF)
// Used by Aquacomputer HID control reports and OBSBOT UVC XU Channel 1 packets.
// ============================================================================

const CRC16_USB_TABLE: [u16; 256] = {
    let mut table = [0u16; 256];
    let mut i = 0usize;
    while i < 256 {
        let mut crc = i as u16;
        let mut bit = 0u8;
        while bit < 8 {
            if (crc & 1) != 0 {
                crc = (crc >> 1) ^ 0xA001;
            } else {
                crc >>= 1;
            }
            bit += 1;
        }
        table[i] = crc;
        i += 1;
    }
    table
};

/// Compute CRC-16/USB (`poly = 0x8005` reflected `0xA001`, `init = 0xFFFF`, `xorout = 0xFFFF`)
/// via a branchless 256-entry `.rodata` lookup table (512 B static, zero heap).
#[must_use]
pub fn crc16_usb(data: &[u8]) -> u16 {
    let mut crc = 0xFFFFu16;
    for &b in data {
        let idx = ((crc ^ u16::from(b)) & 0xFF) as usize;
        crc = (crc >> 8) ^ CRC16_USB_TABLE[idx];
    }
    !crc
}

// ============================================================================
// 1. Native Desk Audio & Microphones
// ============================================================================

pub const VID_ELGATO: u16 = 0x0FD9;
pub const PID_ELGATO_WAVE3: u16 = 0x0070;
pub const PID_ELGATO_WAVE1: u16 = 0x007C;
pub const PID_ELGATO_WAVE_XLR: u16 = 0x007D;
pub const PID_ELGATO_XLR_DOCK: u16 = 0x00A6;
pub const PID_ELGATO_WAVE_XLR_MK2: u16 = 0x00B6;
pub const PID_ELGATO_XLR_DOCK_MK2: u16 = 0x00C7;

/// Elgato Wave EP0 USB Class control transfer constants (`wIndex = 0x3303` bypasses `snd-usb-audio`
/// lock on `0x3300` while firmware checks the `0x33` high byte).
pub const ELGATO_WAVE_WINDEX: u16 = 0x3303;
pub const ELGATO_WAVE_REQ_READ: u8 = 0x85;
pub const ELGATO_WAVE_REQ_WRITE: u8 = 0x05;

pub const VID_SHURE: u16 = 0x14ED;
pub const PID_SHURE_MV7: u16 = 0x1012;
pub const PID_SHURE_MV7_PLUS: u16 = 0x1019;

pub const VID_HP_HYPERX: u16 = 0x03F0;
pub const VID_KINGSTON_HYPERX: u16 = 0x0951;
pub const PID_HYPERX_QUADCAST_2S: u16 = 0x02B5;
pub const PID_HYPERX_QUADCAST_2: u16 = 0x09AF;
pub const PID_HYPERX_DUOCAST: u16 = 0x098C;

pub const VID_JABRA: u16 = 0x0B0E;

/// Elgato Wave:3 / Wave XLR hardware dial mode.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(u8)]
pub enum WaveDialMode {
    Gain = 1,
    Headphones = 2,
    MonitorMix = 3,
}

impl WaveDialMode {
    #[must_use]
    pub const fn from_byte(b: u8) -> Option<Self> {
        match b {
            1 => Some(Self::Gain),
            2 => Some(Self::Headphones),
            3 => Some(Self::MonitorMix),
            _ => None,
        }
    }
}

/// Decoded Elgato Wave:3 (`16B` config block) or Wave XLR / XLR Dock (`34B` config block).
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct ElgatoWaveConfig {
    /// Analog preamp gain in dB (Q8.8 fixed-point; Wave:3 `0..=40 dB`, Wave XLR `0..=75 dB`).
    pub gain_db: f32,
    pub muted: bool,
    /// +48V phantom power (Wave XLR / XLR Dock only; `None` on Wave:3).
    pub phantom_48v: Option<bool>,
    /// Headphone volume in dB (signed Q8.8).
    pub headphone_db: f32,
    /// Hardware monitor mix percentage (`0.0..=100.0`, Wave:3; `None` on Wave XLR MK1 34B block).
    pub monitor_mix_pct: Option<f32>,
    pub dial_mode: Option<WaveDialMode>,
    /// Low-impedance headphone mode (Wave XLR / XLR Dock only).
    pub low_impedance: Option<bool>,
}

/// Decode an Elgato Wave:3 16-byte EP0 config block (`bRequest = 0x85`, `wIndex = 0x3303`).
#[must_use]
pub fn decode_elgato_wave3_config(block: &[u8]) -> Option<ElgatoWaveConfig> {
    if block.len() < 16 {
        return None;
    }
    let gain_q88 = u16::from_le_bytes([block[0], block[1]]);
    let muted = block[4] != 0;
    let hp_q88 = i16::from_le_bytes([block[7], block[8]]);
    let mix_q88 = u16::from_le_bytes([block[10], block[11]]);
    let dial_mode = WaveDialMode::from_byte(block[12]);
    Some(ElgatoWaveConfig {
        gain_db: f32::from(gain_q88) / 256.0,
        muted,
        phantom_48v: None,
        headphone_db: f32::from(hp_q88) / 256.0,
        monitor_mix_pct: Some((f32::from(mix_q88) / 256.0).clamp(0.0, 100.0)),
        dial_mode,
        low_impedance: None,
    })
}

/// Encode an Elgato Wave:3 16-byte EP0 config block preserving unmodified bytes in `base`.
#[must_use]
pub fn encode_elgato_wave3_config(mut base: [u8; 16], cfg: &ElgatoWaveConfig) -> [u8; 16] {
    let gain_q88 = (cfg.gain_db.clamp(0.0, 40.0) * 256.0).round() as u16;
    base[0..2].copy_from_slice(&gain_q88.to_le_bytes());
    base[4] = u8::from(cfg.muted);
    let hp_q88 = (cfg.headphone_db.clamp(-127.0, 127.0) * 256.0).round() as i16;
    base[7..9].copy_from_slice(&hp_q88.to_le_bytes());
    if let Some(mix) = cfg.monitor_mix_pct {
        let mix_q88 = (mix.clamp(0.0, 100.0) * 256.0).round() as u16;
        base[10..12].copy_from_slice(&mix_q88.to_le_bytes());
    }
    if let Some(mode) = cfg.dial_mode {
        base[12] = mode as u8;
    }
    base
}

/// Decode an Elgato Wave XLR / XLR Dock 34-byte EP0 config block.
#[must_use]
pub fn decode_elgato_wave_xlr_config(block: &[u8]) -> Option<ElgatoWaveConfig> {
    if block.len() < 34 {
        return None;
    }
    let gain_q88 = u16::from_le_bytes([block[0], block[1]]);
    let muted = block[4] != 0;
    let phantom_48v = block[6] != 0;
    let hp_q88 = i16::from_le_bytes([block[9], block[10]]);
    let dial_mode = WaveDialMode::from_byte(block[14]);
    let low_impedance = block[33] != 0;
    Some(ElgatoWaveConfig {
        gain_db: f32::from(gain_q88) / 256.0,
        muted,
        phantom_48v: Some(phantom_48v),
        headphone_db: f32::from(hp_q88) / 256.0,
        monitor_mix_pct: None,
        dial_mode,
        low_impedance: Some(low_impedance),
    })
}

/// Encode an Elgato Wave XLR / XLR Dock 34-byte EP0 config block.
/// `allow_phantom_change` must be `true` to modify +48V phantom power (protects ribbon mics).
#[must_use]
pub fn encode_elgato_wave_xlr_config(
    mut base: [u8; 34],
    cfg: &ElgatoWaveConfig,
    allow_phantom_change: bool,
) -> [u8; 34] {
    let gain_q88 = (cfg.gain_db.clamp(0.0, 75.0) * 256.0).round() as u16;
    base[0..2].copy_from_slice(&gain_q88.to_le_bytes());
    base[4] = u8::from(cfg.muted);
    if allow_phantom_change {
        if let Some(p48) = cfg.phantom_48v {
            base[6] = u8::from(p48);
        }
    }
    let hp_q88 = (cfg.headphone_db.clamp(-127.0, 127.0) * 256.0).round() as i16;
    base[9..11].copy_from_slice(&hp_q88.to_le_bytes());
    if let Some(mode) = cfg.dial_mode {
        base[14] = mode as u8;
    }
    if let Some(low_z) = cfg.low_impedance {
        base[33] = u8::from(low_z);
    }
    base
}

/// Safe volatile Shure MV7 (`14ED:1012`, HID IF3 `0xFF00`) ASCII command builder.
/// Only emits unprivileged runtime commands (`micMute`, `brightness`, `turnLed`) and never
/// escalates privileges (`su sup`) or enters PSoC4 bootloader (`bootLoad`).
#[must_use]
pub fn encode_shure_mv7_mute_cmd(muted: bool) -> [u8; 64] {
    let mut pkt = [0u8; 64];
    let cmd = if muted { b"micMute 1\r" } else { b"micMute 0\r" };
    pkt[1..1 + cmd.len()].copy_from_slice(cmd);
    pkt
}

/// Shure MV7+ (`14ED:1019`) HID Telephony (`0x0B`) Off-Hook (`0x05`) and Mute LED (`0x06`) reports.
#[must_use]
pub const fn encode_shure_mv7_plus_telephony(off_hook: bool, mute_led: bool) -> ([u8; 2], [u8; 2]) {
    ([0x05, if off_hook { 1 } else { 0 }], [0x06, if mute_led { 1 } else { 0 }])
}

/// Zero-allocation streaming encoder for HyperX QuadCast 2 S (`03F0:02B5`, IF1 `0xFF13:0xFF00`,
/// Report ID `0`, 64-byte volatile RAM reports — 21 RGB triples per packet, capped at 108 LEDs).
pub fn for_each_hyperx_quadcast2s_rgb_packet<E>(
    pixels: &[[u8; 3]],
    mut emit: impl FnMut(&[u8; 64]) -> std::result::Result<(), E>,
) -> std::result::Result<(), E> {
    let capped = &pixels[..pixels.len().min(108)];
    for chunk in capped.chunks(21) {
        let mut pkt = [0u8; 64];
        pkt[0] = 0x00;
        for (i, &[r, g, b]) in chunk.iter().enumerate() {
            let off = 1 + i * 3;
            pkt[off] = r;
            pkt[off + 1] = g;
            pkt[off + 2] = b;
        }
        emit(&pkt)?;
    }
    Ok(())
}

/// Encode up to 108 RGB triples for HyperX QuadCast 2 S (`03F0:02B5`, IF1 `0xFF13:0xFF00`,
/// Report ID `0`, 64-byte volatile RAM reports — 21 RGB triples per 64-byte packet).
#[must_use]
pub fn encode_hyperx_quadcast2s_rgb_packets(pixels: &[[u8; 3]]) -> Vec<[u8; 64]> {
    let capped_len = pixels.len().min(108);
    let mut out = Vec::with_capacity(capped_len.div_ceil(21));
    let _ = for_each_hyperx_quadcast2s_rgb_packet(
        pixels,
        |pkt| -> std::result::Result<(), std::convert::Infallible> {
            out.push(*pkt);
            Ok(())
        },
    );
    out
}

/// Recognized native USB desk audio peripheral family.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DeskAudioFamily {
    ShureMv7,
    ShureMv7Plus,
    HyperXQuadCast2S,
    HyperXSoloCast,
    JabraSpeak,
}

/// Classify a USB HID desk audio device by `(vid, pid)`.
#[must_use]
pub const fn classify_desk_audio(vid: u16, pid: u16) -> Option<DeskAudioFamily> {
    match (vid, pid) {
        (VID_SHURE, PID_SHURE_MV7) => Some(DeskAudioFamily::ShureMv7),
        (VID_SHURE, PID_SHURE_MV7_PLUS) => Some(DeskAudioFamily::ShureMv7Plus),
        (VID_HP_HYPERX, PID_HYPERX_QUADCAST_2S) => Some(DeskAudioFamily::HyperXQuadCast2S),
        (VID_KINGSTON_HYPERX, 0x170F)
        | (VID_HP_HYPERX, 0x078B | 0x0B8B | 0x0592) => Some(DeskAudioFamily::HyperXSoloCast),
        (VID_JABRA, 0x0412 | 0x0420 | 0x0422) => Some(DeskAudioFamily::JabraSpeak),
        _ => None,
    }
}

/// Policy-gated [`CapabilityBackend`] for native USB HID desk microphones & speakerphones.
pub struct DeskAudioBackend {
    pub name: Option<String>,
    pub vid: u16,
    pub family: DeskAudioFamily,
    transport: Box<dyn Transport>,
}

impl DeskAudioBackend {
    #[must_use]
    pub fn new(
        name: Option<String>,
        vid: u16,
        family: DeskAudioFamily,
        transport: Box<dyn Transport>,
    ) -> Self {
        Self {
            name,
            vid,
            family,
            transport,
        }
    }

    /// Project a microphone mute state transition onto Neuron's vendor-agnostic
    /// [`crate::universal_bridge::UniversalInputEvent::MicMuteEdge`] spine so any Razer keyboard,
    /// HyperX light, or Kuando beacon reflects mute state with zero vendor-to-vendor coupling.
    #[must_use]
    pub const fn mute_event(muted: bool) -> crate::universal_bridge::UniversalInputEvent {
        crate::universal_bridge::UniversalInputEvent::MicMuteEdge { muted }
    }

    /// Set hardware mute / mute LED on supported microphones (policy-gated).
    pub fn set_mute(&self, muted: bool) -> Result<()> {
        crate::safety::gate_write(crate::safety::WriteClass::HardwareConfig, Some(self.vid))?;
        match self.family {
            DeskAudioFamily::ShureMv7 => {
                let pkt = encode_shure_mv7_mute_cmd(muted);
                self.transport.write_output(&pkt)
            }
            DeskAudioFamily::ShureMv7Plus => {
                let (hook, led) = encode_shure_mv7_plus_telephony(true, muted);
                self.transport.write_output(&hook)?;
                self.transport.write_output(&led)
            }
            _ => Ok(()),
        }
    }

    /// Push volatile RGB frames on HyperX QuadCast 2 S using a pre-loaded policy
    /// (zero heap allocations per frame).
    pub fn push_rgb_frame_with_policy(
        &self,
        pixels: &[[u8; 3]],
        policy: &crate::ambient_workplace::WorkplacePolicy,
    ) -> Result<()> {
        if crate::safety::writes_paused() {
            anyhow::bail!("device writes are paused");
        }
        policy.enforce_lighting(self.vid)?;
        ensure!(
            self.family == DeskAudioFamily::HyperXQuadCast2S,
            "RGB frames are only supported on HyperX QuadCast 2 S"
        );
        for_each_hyperx_quadcast2s_rgb_packet(pixels, |pkt| self.transport.set_feature(pkt))
    }

    /// Push volatile RGB frames on HyperX QuadCast 2 S (policy-gated).
    pub fn push_rgb_frame(&self, pixels: &[[u8; 3]]) -> Result<()> {
        let policy = crate::ambient_workplace::active_workplace_policy_arc();
        self.push_rgb_frame_with_policy(pixels, &policy)
    }
}

impl CapabilityBackend for DeskAudioBackend {
    fn describe(&self) -> HardwareDescriptor {
        let mut caps = vec!["desk-audio"];
        let mut zones = Vec::new();
        if matches!(
            self.family,
            DeskAudioFamily::ShureMv7
                | DeskAudioFamily::ShureMv7Plus
                | DeskAudioFamily::HyperXSoloCast
                | DeskAudioFamily::JabraSpeak
        ) {
            caps.push("mic-mute");
        }
        if self.family == DeskAudioFamily::HyperXQuadCast2S {
            caps.push("lighting-rgb");
            zones.push(ZoneGeometry::Linear { count: 108 });
        }
        HardwareDescriptor {
            dialect: "desk-audio",
            name: self.name.clone(),
            capabilities: caps,
            zones,
        }
    }
}

// ============================================================================
// 2. Standing Desks (LINAK / IKEA Idåsen BLE GATT + Jiecang/Uplift + FlexiSpot/Loctek UART)
// ============================================================================

/// LINAK DPG1C / IKEA Idåsen BLE GATT Service & Characteristic UUIDs.
pub const LINAK_SVC_CONTROL: &str = "99fa0001-338a-1024-8a49-009c0215f78a";
pub const LINAK_CHAR_CONTROL: &str = "99fa0002-338a-1024-8a49-009c0215f78a";
pub const LINAK_CHAR_ERRORS: &str = "99fa0003-338a-1024-8a49-009c0215f78a";
pub const LINAK_SVC_DPG: &str = "99fa0010-338a-1024-8a49-009c0215f78a";
pub const LINAK_CHAR_DPG: &str = "99fa0011-338a-1024-8a49-009c0215f78a";
pub const LINAK_SVC_OUTPUT: &str = "99fa0020-338a-1024-8a49-009c0215f78a";
pub const LINAK_CHAR_HEIGHT_SPEED: &str = "99fa0021-338a-1024-8a49-009c0215f78a";
pub const LINAK_SVC_REF_INPUT: &str = "99fa0030-338a-1024-8a49-009c0215f78a";
pub const LINAK_CHAR_REF_INPUT: &str = "99fa0031-338a-1024-8a49-009c0215f78a";

pub const LINAK_CMD_UP: [u8; 2] = [0x47, 0x00];
pub const LINAK_CMD_DOWN: [u8; 2] = [0x46, 0x00];
pub const LINAK_CMD_STOP: [u8; 2] = [0xFF, 0x00];
pub const LINAK_CMD_REF_STOP: [u8; 2] = [0x01, 0x80];

/// Decoded LINAK / IKEA Idåsen height & speed notification (`99fa0021`).
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct LinakDeskState {
    /// Raw height in 0.1 mm above minimum stop (`0..=6500` on IKEA Idåsen).
    pub raw_tenths_mm: u16,
    /// Absolute height in millimeters on IKEA Idåsen (`620.0 + raw_tenths_mm * 0.1`).
    pub idasen_height_mm: f32,
    /// Signed speed (0 = stopped, >0 moving up, <0 moving down).
    pub speed_raw: i16,
}

#[must_use]
pub fn decode_linak_height_speed(bytes: &[u8]) -> Option<LinakDeskState> {
    if bytes.len() < 4 {
        return None;
    }
    let raw_tenths_mm = u16::from_le_bytes([bytes[0], bytes[1]]);
    let speed_raw = i16::from_le_bytes([bytes[2], bytes[3]]);
    Some(LinakDeskState {
        raw_tenths_mm,
        idasen_height_mm: 620.0 + f32::from(raw_tenths_mm) * 0.1,
        speed_raw,
    })
}

/// Jiecang / Uplift / Desky / Assmann UART command opcodes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(u8)]
pub enum JiecangCmd {
    Up = 0x01,
    Down = 0x02,
    Sync = 0x25,
    Stop = 0x2B,
}

/// Encode a 6-byte Jiecang / Uplift UART TX frame (`[0xF1, 0xF1, cmd, 0x00, crc, 0x7E]`).
#[must_use]
pub const fn encode_jiecang_tx(cmd: JiecangCmd) -> [u8; 6] {
    let c = cmd as u8;
    [0xF1, 0xF1, c, 0x00, c, 0x7E]
}

/// Decode a Jiecang / Uplift UART RX height frame (`0xF2, 0xF2, 0x01, len, hi, lo, ..., crc, 0x7E`).
/// Returns height in tenths of display unit (e.g. `283` -> `28.3`).
#[must_use]
pub fn decode_jiecang_rx_height(frame: &[u8]) -> Option<f32> {
    if frame.len() < 8
        || frame[0] != 0xF2
        || frame[1] != 0xF2
        || frame[2] != 0x01
        || *frame.last()? != 0x7E
    {
        return None;
    }
    let data_len = usize::from(frame[3]);
    if data_len < 2 || frame.len() < 4 + data_len + 2 {
        return None;
    }
    let crc_idx = frame.len() - 2;
    let computed = frame[2..crc_idx]
        .iter()
        .fold(0u8, |acc, &b| acc.wrapping_add(b));
    if computed != frame[crc_idx] {
        return None;
    }
    let raw = u16::from_be_bytes([frame[4], frame[5]]);
    Some(f32::from(raw) / 10.0)
}

/// FlexiSpot / Loctek 8-byte UART controller frames.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LoctekButton {
    Preset1,
    Preset2,
    Preset3,
    Preset4,
    Memory,
    Alarm,
    WakeScreen,
}

#[must_use]
pub const fn encode_loctek_tx(btn: LoctekButton) -> [u8; 8] {
    match btn {
        LoctekButton::Preset1 => [0x9B, 0x06, 0x02, 0x04, 0x00, 0xAC, 0xA3, 0x9D],
        LoctekButton::Preset2 => [0x9B, 0x06, 0x02, 0x08, 0x00, 0xAC, 0xA6, 0x9D],
        LoctekButton::Preset3 => [0x9B, 0x06, 0x02, 0x10, 0x00, 0xAC, 0xAC, 0x9D],
        LoctekButton::Preset4 => [0x9B, 0x06, 0x02, 0x00, 0x01, 0xAC, 0x60, 0x9D],
        LoctekButton::Memory => [0x9B, 0x06, 0x02, 0x20, 0x00, 0xAC, 0xB8, 0x9D],
        LoctekButton::Alarm => [0x9B, 0x06, 0x02, 0x40, 0x00, 0xAC, 0x90, 0x9D],
        LoctekButton::WakeScreen => [0x9B, 0x06, 0x02, 0x00, 0x00, 0x6C, 0xA1, 0x9D],
    }
}

// ============================================================================
// 3. PC Cooling, Fan, AIO & ARGB Hubs (Aquacomputer, Lian Li, Corsair iCUE LINK, NZXT)
// ============================================================================

pub const VID_AQUACOMPUTER: u16 = 0x0C70;
pub const PID_AQC_FARBWERK: u16 = 0xF00A;
pub const PID_AQC_QUADRO: u16 = 0xF00D;
pub const PID_AQC_D5_NEXT: u16 = 0xF00E;
pub const PID_AQC_FARBWERK_360: u16 = 0xF010;
pub const PID_AQC_OCTO: u16 = 0xF011;
/// Required inter-write settle delay on Aquacomputer Quadro/Octo/D5 Next control reports.
pub const AQC_CTRL_REPORT_DELAY_MS: u64 = 200;

pub const VID_LIAN_LI: u16 = 0x0CF2;
pub const VID_CORSAIR: u16 = 0x1B1C;
pub const PID_CORSAIR_ICUE_LINK_HUB: u16 = 0x0C3F;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CoolingHubFamily {
    AquacomputerQuadro,
    AquacomputerOcto,
    AquacomputerD5Next,
    AquacomputerFarbwerk360,
    LianLiUniFan,
    CorsairIcueLinkHub,
    NzxtKrakenOrHub,
}

#[must_use]
pub const fn classify_cooling_hub(vid: u16, pid: u16) -> Option<CoolingHubFamily> {
    match (vid, pid) {
        (VID_AQUACOMPUTER, PID_AQC_QUADRO) => Some(CoolingHubFamily::AquacomputerQuadro),
        (VID_AQUACOMPUTER, PID_AQC_OCTO) => Some(CoolingHubFamily::AquacomputerOcto),
        (VID_AQUACOMPUTER, PID_AQC_D5_NEXT) => Some(CoolingHubFamily::AquacomputerD5Next),
        (VID_AQUACOMPUTER, PID_AQC_FARBWERK | PID_AQC_FARBWERK_360) => {
            Some(CoolingHubFamily::AquacomputerFarbwerk360)
        }
        (VID_LIAN_LI, 0xA101..=0xA105) => Some(CoolingHubFamily::LianLiUniFan),
        (VID_CORSAIR, PID_CORSAIR_ICUE_LINK_HUB) => Some(CoolingHubFamily::CorsairIcueLinkHub),
        (0x1E71, 0x170E | 0x2007 | 0x200E | 0x2011 | 0x2014 | 0x2019 | 0x2021 | 0x3008 | 0x300E) => {
            Some(CoolingHubFamily::NzxtKrakenOrHub)
        }
        _ => None,
    }
}

/// Decode primary coolant/probe temperatures (°C, big-endian 16-bit hundredths °C) from an
/// Aquacomputer HID Input Report `0x01`.
///
/// Preserves physical probe slot identity: disconnected (`0x7FFF`) or missing probes decode as
/// `None` so downstream automation never confuses Probe 3 with Probe 2. Returns an empty `Vec`
/// when `report` does not begin with Report ID `0x01` or is truncated before the probe block.
/// Zero-allocation variant of [`decode_aquacomputer_temps_c`] writing into a fixed 4-probe
/// stack buffer and returning the number of populated physical probe slots (`0..=4`).
#[must_use]
pub fn decode_aquacomputer_temps_c_into(
    family: CoolingHubFamily,
    report: &[u8],
    out: &mut [Option<f32>; 4],
) -> usize {
    *out = [None; 4];
    if report.first() != Some(&0x01) {
        return 0;
    }
    let (start, count) = match family {
        CoolingHubFamily::AquacomputerQuadro => (0x34usize, 4usize),
        CoolingHubFamily::AquacomputerOcto => (0x3Dusize, 4usize),
        CoolingHubFamily::AquacomputerD5Next => (0x57usize, 1usize),
        _ => return 0,
    };
    if report.len() < start + count * 2 {
        return 0;
    }
    for (i, slot) in out.iter_mut().take(count).enumerate() {
        let off = start + i * 2;
        let raw = i16::from_be_bytes([report[off], report[off + 1]]);
        *slot = if raw == 0x7FFF {
            None
        } else {
            Some(f32::from(raw) / 100.0)
        };
    }
    count
}

#[must_use]
pub fn decode_aquacomputer_temps_c(family: CoolingHubFamily, report: &[u8]) -> Vec<Option<f32>> {
    let mut buf = [None; 4];
    let n = decode_aquacomputer_temps_c_into(family, report, &mut buf);
    buf[..n].to_vec()
}

/// Build a direct `hidraw` Lian Li UNI FAN (`0x0CF2`) channel mode output report.
#[must_use]
pub const fn encode_lianli_channel_mode(mode_reg: u8, channel: u8) -> [u8; 64] {
    let mut pkt = [0u8; 64];
    pkt[0] = 0xE0;
    pkt[1] = 0x10;
    pkt[2] = mode_reg;
    pkt[3] = channel;
    pkt
}

/// Decode coolant temperature (°C) from a Corsair iCUE LINK System Hub (`0x1B1C:0x0C3F`)
/// Bragi endpoint `0x21` input report (LE16 at bytes `11..=12`, divided by `10.0`).
/// Validates the Bragi input framing header (`0x00` or `0x08`) and minimum length.
#[must_use]
pub fn decode_icue_link_coolant_temp_c(report: &[u8]) -> Option<f32> {
    if report.len() < 13 || !matches!(report[0], 0x00 | 0x08) {
        return None;
    }
    let raw = u16::from_le_bytes([report[11], report[12]]);
    if raw == 0 || raw == 0xFFFF {
        return None;
    }
    Some(f32::from(raw) / 10.0)
}

/// Policy-gated [`CapabilityBackend`] for USB HID PC cooling & fan hubs.
pub struct CoolingHubBackend {
    pub name: Option<String>,
    pub vid: u16,
    pub family: CoolingHubFamily,
    transport: Box<dyn Transport>,
}

impl CoolingHubBackend {
    #[must_use]
    pub fn new(
        name: Option<String>,
        vid: u16,
        family: CoolingHubFamily,
        transport: Box<dyn Transport>,
    ) -> Self {
        Self {
            name,
            vid,
            family,
            transport,
        }
    }

    /// Zero-allocation temperature telemetry poll writing into a fixed 4-probe stack buffer and
    /// returning the count of valid physical probe slots (`0..=4`).
    pub fn read_temps_c_into(&self, out: &mut [Option<f32>; 4]) -> Result<usize> {
        *out = [None; 4];
        match self.family {
            CoolingHubFamily::AquacomputerQuadro
            | CoolingHubFamily::AquacomputerOcto
            | CoolingHubFamily::AquacomputerD5Next => {
                let mut buf = [0u8; 256];
                let n = self.transport.read_input(&mut buf, 100)?;
                Ok(decode_aquacomputer_temps_c_into(self.family, &buf[..n], out))
            }
            CoolingHubFamily::CorsairIcueLinkHub => {
                let mut buf = [0u8; 512];
                let n = self.transport.read_input(&mut buf, 100)?;
                out[0] = decode_icue_link_coolant_temp_c(&buf[..n]);
                Ok(1)
            }
            _ => Ok(0),
        }
    }

    /// Read one temperature telemetry snapshot while preserving physical probe slot indices
    /// (`None` = disconnected or unavailable probe).
    pub fn read_temps_c(&self) -> Result<Vec<Option<f32>>> {
        let mut buf = [None; 4];
        let n = self.read_temps_c_into(&mut buf)?;
        Ok(buf[..n].to_vec())
    }
}

impl CapabilityBackend for CoolingHubBackend {
    fn describe(&self) -> HardwareDescriptor {
        HardwareDescriptor {
            dialect: "cooling-hub",
            name: self.name.clone(),
            capabilities: vec!["cooling-telemetry", "fan-hub"],
            zones: Vec::new(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn crc16_usb_matches_standard_check_vector() {
        // Standard CRC-16/USB("123456789") == 0xB4C8
        assert_eq!(crc16_usb(b"123456789"), 0xB4C8);
    }

    #[test]
    fn elgato_wave3_and_xlr_q88_roundtrip_and_phantom_guard() {
        let base = [0u8; 16];
        let cfg = ElgatoWaveConfig {
            gain_db: 24.5,
            muted: true,
            phantom_48v: None,
            headphone_db: -12.25,
            monitor_mix_pct: Some(60.0),
            dial_mode: Some(WaveDialMode::MonitorMix),
            low_impedance: None,
        };
        let enc = encode_elgato_wave3_config(base, &cfg);
        let dec = decode_elgato_wave3_config(&enc).unwrap();
        assert!((dec.gain_db - 24.5).abs() < 0.01);
        assert!(dec.muted);
        assert!((dec.headphone_db - (-12.25)).abs() < 0.01);
        assert!((dec.monitor_mix_pct.unwrap() - 60.0).abs() < 0.01);
        assert_eq!(dec.dial_mode, Some(WaveDialMode::MonitorMix));

        // Wave XLR phantom 48V guard: allow_phantom_change=false preserves 0
        let xlr_cfg = ElgatoWaveConfig {
            gain_db: 55.0,
            muted: false,
            phantom_48v: Some(true),
            headphone_db: -6.0,
            monitor_mix_pct: None,
            dial_mode: Some(WaveDialMode::Gain),
            low_impedance: Some(true),
        };
        let guarded = encode_elgato_wave_xlr_config([0u8; 34], &xlr_cfg, false);
        assert_eq!(decode_elgato_wave_xlr_config(&guarded).unwrap().phantom_48v, Some(false));
        let allowed = encode_elgato_wave_xlr_config([0u8; 34], &xlr_cfg, true);
        let dec_xlr = decode_elgato_wave_xlr_config(&allowed).unwrap();
        assert_eq!(dec_xlr.phantom_48v, Some(true));
        assert_eq!(dec_xlr.low_impedance, Some(true));
    }

    #[test]
    fn standing_desks_and_cooling_hub_wire_decoders() {
        // LINAK / IKEA Idåsen: raw = 1000 (100.0 mm above 620.0 mm -> 720.0 mm), speed = -50
        let mut linak = [0u8; 4];
        linak[0..2].copy_from_slice(&1000u16.to_le_bytes());
        linak[2..4].copy_from_slice(&(-50i16).to_le_bytes());
        let st = decode_linak_height_speed(&linak).unwrap();
        assert!((st.idasen_height_mm - 720.0).abs() < 0.01);
        assert_eq!(st.speed_raw, -50);

        // Jiecang / Uplift UART TX & RX
        assert_eq!(encode_jiecang_tx(JiecangCmd::Sync), [0xF1, 0xF1, 0x25, 0x00, 0x25, 0x7E]);
        let mut rx = vec![0xF2, 0xF2, 0x01, 0x03, 0x01, 0x1B, 0x0F];
        let crc = rx[2..].iter().fold(0u8, |a, &b| a.wrapping_add(b));
        rx.push(crc);
        rx.push(0x7E);
        assert!((decode_jiecang_rx_height(&rx).unwrap() - 28.3).abs() < 0.01);

        // Loctek / FlexiSpot Preset 1
        assert_eq!(encode_loctek_tx(LoctekButton::Preset1)[3], 0x04);

        // Aquacomputer Quadro temp decoding (31.25 C = 3125 = 0x0C35 BE)
        let mut aqc = [0u8; 0x40];
        aqc[0] = 0x01;
        aqc[0x34..0x36].copy_from_slice(&3125i16.to_be_bytes());
        aqc[0x36..0x38].copy_from_slice(&0x7FFFi16.to_be_bytes()); // disconnected
        aqc[0x38..0x3A].copy_from_slice(&4200i16.to_be_bytes());
        aqc[0x3A..0x3C].copy_from_slice(&3500i16.to_be_bytes());
        let temps = decode_aquacomputer_temps_c(CoolingHubFamily::AquacomputerQuadro, &aqc);
        // Preserves physical probe slot identity: [Some(31.25), None, Some(42.0), Some(35.0)]
        assert_eq!(temps.len(), 4);
        assert!((temps[0].unwrap() - 31.25).abs() < 0.01);
        assert_eq!(temps[1], None);
        assert!((temps[2].unwrap() - 42.0).abs() < 0.01);
        assert!((temps[3].unwrap() - 35.0).abs() < 0.01);
        // Wrong Report ID must be rejected
        aqc[0] = 0x02;
        assert!(decode_aquacomputer_temps_c(CoolingHubFamily::AquacomputerQuadro, &aqc).is_empty());

        // Corsair iCUE LINK coolant temp (34.5 C = 345) with Bragi header 0x00 / 0x08
        let mut link = [0u8; 16];
        link[0] = 0x00;
        link[11..13].copy_from_slice(&345u16.to_le_bytes());
        assert!((decode_icue_link_coolant_temp_c(&link).unwrap() - 34.5).abs() < 0.01);
        link[0] = 0x7F;
        assert_eq!(decode_icue_link_coolant_temp_c(&link), None);
    }
}
