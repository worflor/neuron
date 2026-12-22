// SPDX-FileCopyrightText: 2026 Woflo Labs
// SPDX-License-Identifier: GPL-3.0-or-later
// Additional permission: Neuron-Woflo exception; see repository-root LICENSE.md.

//! Zero-bloatware HID drivers for 6-DOF CAD pucks, abandoned creative jog wheels,
//! and the Valve Steam Controller.
//!
//! Supported families (all pure userspace HID, zero kernel drivers):
//! - **3DConnexion SpaceMouse / SpaceNavigator**: legacy Logitech (`0x046D`) and
//!   modern (`0x256F`) models, automatically handling both split 6-byte (`0x01`/`0x02`)
//!   and combined 12-byte (`0x01`) 6-DOF reports, button bitmasks (`0x03`), and
//!   indicator LED control (`0x04`).
//! - **Griffin PowerMate** (`0x077D:0x0410` / `0x04AA`): 6-byte button + relative
//!   dial input report and Interrupt OUT static LED brightness control.
//! - **Contour ShuttlePRO v1/v2 & ShuttleXpress** (`0x0B33:0x0010`/`0x0020`/`0x0030`):
//!   5-byte spring shuttle ring (`-7..=+7`), wrapping jog wheel with signed delta
//!   tracking, and model-verified button bitmasks.
//! - **Valve Steam Controller** (`0x28DE:0x1102` wired, `0x1142` dongle): 64-byte
//!   state + battery decoder, lizard-mode disable/restore feature reports (`0x81`,
//!   `0x85`, `0x87`, `0x8E`), IMU mode enable, and dual LRA haptic pulse (`0x8F`).

use std::sync::Arc;

use anyhow::{bail, Result};

use crate::facet::{BatteryInfo, CapabilityBackend, HardwareDescriptor};
use crate::transport::Transport;

// ============================================================================
// 1. 3DConnexion SpaceMouse / SpaceNavigator (6-DOF CAD Pucks)
// ============================================================================

pub const VID_LOGITECH_3DCONNEXION: u16 = 0x046D;
pub const VID_3DCONNEXION: u16 = 0x256F;

pub const PID_SPACENAVIGATOR: u16 = 0xC626;
pub const PID_SPACENAVIGATOR_NOTEBOOK: u16 = 0xC628;
pub const PID_SPACEMOUSE_PRO_LEGACY: u16 = 0xC62B;
pub const PID_SPACEMOUSE_WIRELESS_CABLE: u16 = 0xC62E;
pub const PID_SPACEMOUSE_WIRELESS_DONGLE: u16 = 0xC62F;
pub const PID_SPACEMOUSE_PRO_WIRELESS_CABLE: u16 = 0xC631;
pub const PID_SPACEMOUSE_PRO_WIRELESS_DONGLE: u16 = 0xC632;
pub const PID_SPACEMOUSE_ENTERPRISE: u16 = 0xC633;
pub const PID_SPACEMOUSE_COMPACT: u16 = 0xC635;
pub const PID_SPACEMOUSE_UNIVERSAL_RECEIVER: u16 = 0xC652;

pub fn is_known_spacemouse(vid: u16, pid: u16) -> bool {
    match vid {
        VID_LOGITECH_3DCONNEXION => matches!(
            pid,
            PID_SPACENAVIGATOR | PID_SPACENAVIGATOR_NOTEBOOK | PID_SPACEMOUSE_PRO_LEGACY
        ),
        VID_3DCONNEXION => matches!(
            pid,
            PID_SPACEMOUSE_WIRELESS_CABLE
                | PID_SPACEMOUSE_WIRELESS_DONGLE
                | PID_SPACEMOUSE_PRO_WIRELESS_CABLE
                | PID_SPACEMOUSE_PRO_WIRELESS_DONGLE
                | PID_SPACEMOUSE_ENTERPRISE
                | PID_SPACEMOUSE_COMPACT
                | PID_SPACEMOUSE_UNIVERSAL_RECEIVER
        ),
        _ => false,
    }
}

/// Decoded 3DConnexion HID input event.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SpaceMouseEvent {
    /// Legacy split translation packet (Report ID `0x01`, 7 bytes).
    Translation { tx: i16, ty: i16, tz: i16 },
    /// Legacy split rotation packet (Report ID `0x02`, 7 bytes).
    Rotation { rx: i16, ry: i16, rz: i16 },
    /// Combined 6-DOF packet (Report ID `0x01`, 13 bytes on newer/wireless models).
    SixDof {
        tx: i16,
        ty: i16,
        tz: i16,
        rx: i16,
        ry: i16,
        rz: i16,
    },
    /// Button state bitmask (Report ID `0x03`, up to 32 buttons).
    Buttons(u32),
}

/// Parse a raw 3DConnexion HID report (auto-detecting 7-byte split vs 13-byte combined `0x01`).
pub fn parse_spacemouse_report(report: &[u8]) -> Option<SpaceMouseEvent> {
    let &id = report.first()?;
    match id {
        0x01 if report.len() >= 13 => Some(SpaceMouseEvent::SixDof {
            tx: i16::from_le_bytes([report[1], report[2]]),
            ty: i16::from_le_bytes([report[3], report[4]]),
            tz: i16::from_le_bytes([report[5], report[6]]),
            rx: i16::from_le_bytes([report[7], report[8]]),
            ry: i16::from_le_bytes([report[9], report[10]]),
            rz: i16::from_le_bytes([report[11], report[12]]),
        }),
        0x01 if report.len() >= 7 => Some(SpaceMouseEvent::Translation {
            tx: i16::from_le_bytes([report[1], report[2]]),
            ty: i16::from_le_bytes([report[3], report[4]]),
            tz: i16::from_le_bytes([report[5], report[6]]),
        }),
        0x02 if report.len() >= 7 => Some(SpaceMouseEvent::Rotation {
            rx: i16::from_le_bytes([report[1], report[2]]),
            ry: i16::from_le_bytes([report[3], report[4]]),
            rz: i16::from_le_bytes([report[5], report[6]]),
        }),
        0x03 if report.len() >= 2 => {
            let mut mask = 0u32;
            for (i, &b) in report[1..].iter().take(4).enumerate() {
                mask |= u32::from(b) << (i * 8);
            }
            Some(SpaceMouseEvent::Buttons(mask))
        }
        _ => None,
    }
}

/// Build Report ID `0x04` LED control packet for wired SpaceNavigator / SpaceMouse models.
pub fn spacemouse_led_report(on: bool) -> [u8; 2] {
    [0x04, u8::from(on)]
}

pub struct SpaceMouseBackend {
    transport: Arc<dyn Transport>,
    vid: u16,
    name: String,
}

impl SpaceMouseBackend {
    pub fn new(transport: Arc<dyn Transport>, vid: u16, name: impl Into<String>) -> Self {
        Self {
            transport,
            vid,
            name: name.into(),
        }
    }

    pub fn set_led(&self, on: bool) -> Result<()> {
        crate::ambient_workplace::active_workplace_policy_arc().enforce_lighting(self.vid)?;
        let wire = self.transport.wire_lock();
        let _wire = wire.as_ref().map(|w| w.acquire());
        self.transport.write_output(&spacemouse_led_report(on))
    }

    pub fn poll_event(&self, timeout_ms: u32) -> Result<Option<SpaceMouseEvent>> {
        let wire = self.transport.wire_lock();
        let _wire = wire.as_ref().map(|w| w.acquire());
        let mut buf = [0u8; 16];
        let n = self.transport.read_input(&mut buf, timeout_ms)?;
        Ok(parse_spacemouse_report(&buf[..n]))
    }
}

impl CapabilityBackend for SpaceMouseBackend {
    fn describe(&self) -> HardwareDescriptor {
        HardwareDescriptor {
            dialect: "3dconnexion-spacemouse",
            name: Some(self.name.clone()),
            capabilities: vec!["hid-input", "6dof-puck", "indicator-led"],
            zones: Vec::new(),
        }
    }

    fn dialect(&self) -> &'static str {
        "3dconnexion-spacemouse"
    }
}

// ============================================================================
// 2. Griffin PowerMate (0x077D:0x0410 / 0x04AA)
// ============================================================================

pub const VID_GRIFFIN: u16 = 0x077D;
pub const PID_POWERMATE: u16 = 0x0410;
pub const PID_SOUNDKNOB: u16 = 0x04AA;

pub fn is_known_powermate(vid: u16, pid: u16) -> bool {
    vid == VID_GRIFFIN && matches!(pid, PID_POWERMATE | PID_SOUNDKNOB)
}

/// Decoded Griffin PowerMate HID input event.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PowerMateEvent {
    pub pressed: bool,
    pub dial_delta: i8,
}

pub fn parse_powermate_report(report: &[u8]) -> Option<PowerMateEvent> {
    if report.len() < 2 {
        return None;
    }
    Some(PowerMateEvent {
        pressed: (report[0] & 0x01) != 0,
        dial_delta: report[1] as i8,
    })
}

/// Vendor control transfer parameters (`bmRequestType=0x41, bRequest=0x01`) for PowerMate LED pulse.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PowerMatePulseControl {
    pub w_value: u16,
    pub w_index: u16,
}

/// Encode PowerMate pulse speed (`0..=510`, where `255` = normal) and pulse table (`0..=2`).
pub fn encode_powermate_pulse(pulse_speed: u16, pulse_table: u8) -> PowerMatePulseControl {
    let speed = pulse_speed.min(510);
    let table = pulse_table.min(2);
    let (op, arg): (u8, u8) = if speed < 255 {
        (0, (255 - speed) as u8)
    } else if speed == 255 {
        (1, 0)
    } else {
        (2, (speed - 255) as u8)
    };
    PowerMatePulseControl {
        w_value: (u16::from(table) << 8) | 0x04,
        w_index: (u16::from(arg) << 8) | u16::from(op),
    }
}

pub struct PowerMateBackend {
    transport: Arc<dyn Transport>,
}

impl PowerMateBackend {
    pub fn new(transport: Arc<dyn Transport>) -> Self {
        Self { transport }
    }

    /// Set static LED brightness (`0..=255`) via Interrupt OUT (safe on Windows & Linux).
    pub fn set_brightness(&self, brightness: u8) -> Result<()> {
        crate::ambient_workplace::active_workplace_policy_arc().enforce_lighting(VID_GRIFFIN)?;
        let wire = self.transport.wire_lock();
        let _wire = wire.as_ref().map(|w| w.acquire());
        if crate::transport::hid_schema::prefix_zero_for_unnumbered_platform() {
            self.transport.write_output(&[0x00, brightness])
        } else {
            self.transport.write_output(&[brightness])
        }
    }

    pub fn poll_event(&self, timeout_ms: u32) -> Result<Option<PowerMateEvent>> {
        let wire = self.transport.wire_lock();
        let _wire = wire.as_ref().map(|w| w.acquire());
        let mut buf = [0u8; 8];
        let n = self.transport.read_input(&mut buf, timeout_ms)?;
        let payload = if crate::transport::hid_schema::prefix_zero_for_unnumbered_platform()
            && n >= 3
            && buf[0] == 0x00
        {
            &buf[1..n]
        } else {
            &buf[..n]
        };
        Ok(parse_powermate_report(payload))
    }
}

impl CapabilityBackend for PowerMateBackend {
    fn describe(&self) -> HardwareDescriptor {
        HardwareDescriptor {
            dialect: "griffin-powermate",
            name: Some("Griffin PowerMate".to_string()),
            capabilities: vec!["hid-input", "rotary-dial", "indicator-led"],
            zones: Vec::new(),
        }
    }

    fn dialect(&self) -> &'static str {
        "griffin-powermate"
    }
}

// ============================================================================
// 3. Contour ShuttlePRO v1/v2 & ShuttleXpress (0x0B33)
// ============================================================================

pub const VID_CONTOUR: u16 = 0x0B33;
pub const PID_SHUTTLE_PRO_V1: u16 = 0x0010;
pub const PID_SHUTTLE_XPRESS: u16 = 0x0020;
pub const PID_SHUTTLE_PRO_V2: u16 = 0x0030;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ContourShuttleModel {
    ShuttleProV1,
    ShuttleXpress,
    ShuttleProV2,
}

impl ContourShuttleModel {
    pub fn detect(vid: u16, pid: u16) -> Option<Self> {
        if vid != VID_CONTOUR {
            return None;
        }
        match pid {
            PID_SHUTTLE_PRO_V1 => Some(Self::ShuttleProV1),
            PID_SHUTTLE_XPRESS => Some(Self::ShuttleXpress),
            PID_SHUTTLE_PRO_V2 => Some(Self::ShuttleProV2),
            _ => None,
        }
    }

    pub const fn valid_button_mask(self) -> u16 {
        match self {
            Self::ShuttleXpress => 0x01F0, // bits 4..=8 (5 buttons)
            Self::ShuttleProV2 => 0x7FFF,  // bits 0..=14 (15 buttons)
            Self::ShuttleProV1 => 0x1FFF,  // 13 buttons
        }
    }

    pub const fn name(self) -> &'static str {
        match self {
            Self::ShuttleProV1 => "Contour ShuttlePRO v1",
            Self::ShuttleXpress => "Contour ShuttleXpress",
            Self::ShuttleProV2 => "Contour ShuttlePRO v2",
        }
    }
}

pub fn is_known_contour_shuttle(vid: u16, pid: u16) -> bool {
    ContourShuttleModel::detect(vid, pid).is_some()
}

/// Decoded 5-byte Contour Shuttle HID report.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ContourShuttleState {
    /// Spring-centered outer shuttle ring (`-7..=+7`).
    pub shuttle_ring: i8,
    /// Raw wrapping jog wheel counter (`0..=255`).
    pub jog_counter: u8,
    /// Active button bitmask (model-masked).
    pub buttons: u16,
}

pub fn parse_contour_shuttle_report(
    model: ContourShuttleModel,
    report: &[u8],
) -> Option<ContourShuttleState> {
    if report.len() < 5 {
        return None;
    }
    let shuttle_ring = (report[0] as i8).clamp(-7, 7);
    let jog_counter = report[1];
    let raw_buttons = u16::from_le_bytes([report[3], report[4]]);
    Some(ContourShuttleState {
        shuttle_ring,
        jog_counter,
        buttons: raw_buttons & model.valid_button_mask(),
    })
}

/// Compute signed wrapping delta between consecutive 8-bit jog counters.
pub fn contour_jog_delta(prev: u8, curr: u8) -> i8 {
    curr.wrapping_sub(prev) as i8
}

pub struct ContourShuttleBackend {
    transport: Arc<dyn Transport>,
    model: ContourShuttleModel,
}

impl ContourShuttleBackend {
    pub fn new(transport: Arc<dyn Transport>, model: ContourShuttleModel) -> Self {
        Self { transport, model }
    }

    pub fn poll_state(&self, timeout_ms: u32) -> Result<Option<ContourShuttleState>> {
        let wire = self.transport.wire_lock();
        let _wire = wire.as_ref().map(|w| w.acquire());
        let mut buf = [0u8; 8];
        let n = self.transport.read_input(&mut buf, timeout_ms)?;
        let payload = if crate::transport::hid_schema::prefix_zero_for_unnumbered_platform()
            && n >= 6
            && buf[0] == 0x00
        {
            &buf[1..n]
        } else {
            &buf[..n]
        };
        Ok(parse_contour_shuttle_report(self.model, payload))
    }
}

impl CapabilityBackend for ContourShuttleBackend {
    fn describe(&self) -> HardwareDescriptor {
        HardwareDescriptor {
            dialect: "contour-shuttle",
            name: Some(self.model.name().to_string()),
            capabilities: vec!["hid-input", "jog-wheel", "shuttle-ring"],
            zones: Vec::new(),
        }
    }

    fn dialect(&self) -> &'static str {
        "contour-shuttle"
    }
}

// ============================================================================
// 4. Valve Steam Controller (0x28DE:0x1102 Wired / 0x1142 Wireless Dongle)
// ============================================================================

pub const VID_VALVE: u16 = 0x28DE;
pub const PID_STEAM_CONTROLLER_WIRED: u16 = 0x1102;
pub const PID_STEAM_CONTROLLER_DONGLE: u16 = 0x1142;

pub const STEAM_MSG_CONTROLLER_STATE: u8 = 0x01;
pub const STEAM_MSG_WIRELESS: u8 = 0x03;
pub const STEAM_MSG_STATUS: u8 = 0x04;

pub const STEAM_CMD_CLEAR_DIGITAL_MAPPINGS: u8 = 0x81;
pub const STEAM_CMD_SET_DEFAULT_DIGITAL_MAPPINGS: u8 = 0x85;
pub const STEAM_CMD_SET_SETTINGS: u8 = 0x87;
pub const STEAM_CMD_LOAD_DEFAULT_SETTINGS: u8 = 0x8E;
pub const STEAM_CMD_TRIGGER_HAPTIC_PULSE: u8 = 0x8F;

pub const STEAM_SETTING_LEFT_TRACKPAD_MODE: u8 = 7;
pub const STEAM_SETTING_RIGHT_TRACKPAD_MODE: u8 = 8;
pub const STEAM_SETTING_IMU_MODE: u8 = 48;
pub const STEAM_TRACKPAD_NONE: u16 = 7;

pub fn is_known_steam_controller(vid: u16, pid: u16) -> bool {
    vid == VID_VALVE && matches!(pid, PID_STEAM_CONTROLLER_WIRED | PID_STEAM_CONTROLLER_DONGLE)
}

/// Decoded Steam Controller 64-byte `ID_CONTROLLER_STATE` (`0x01`) report.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SteamControllerState {
    pub seq: u32,
    pub buttons: u32,
    pub left_trigger: u8,
    pub right_trigger: u8,
    pub left_x: i16,
    pub left_y: i16,
    pub right_x: i16,
    pub right_y: i16,
    pub lpad_touched: bool,
    pub rpad_touched: bool,
    pub accel: [i16; 3],
    pub gyro: [i16; 3],
    pub quat_wxyz: [i16; 4],
    pub battery_mv: u16,
}

/// Decoded Steam Controller `ID_STATUS` (`0x04`) battery telemetry report.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SteamControllerStatus {
    pub voltage_mv: u16,
    pub battery_percent: u8,
}

pub fn parse_steam_controller_state(report: &[u8]) -> Option<SteamControllerState> {
    if report.len() < 64 || report[0] != 0x01 || report[1] != 0x00 || report[2] != STEAM_MSG_CONTROLLER_STATE {
        return None;
    }
    let seq = u32::from_le_bytes([report[4], report[5], report[6], report[7]]);
    let buttons = u32::from(report[8]) | (u32::from(report[9]) << 8) | (u32::from(report[10]) << 16);
    Some(SteamControllerState {
        seq,
        buttons,
        left_trigger: report[11],
        right_trigger: report[12],
        left_x: i16::from_le_bytes([report[16], report[17]]),
        left_y: i16::from_le_bytes([report[18], report[19]]),
        right_x: i16::from_le_bytes([report[20], report[21]]),
        right_y: i16::from_le_bytes([report[22], report[23]]),
        lpad_touched: (report[10] & 0x08) != 0,
        rpad_touched: (report[10] & 0x10) != 0,
        accel: [
            i16::from_le_bytes([report[28], report[29]]),
            i16::from_le_bytes([report[30], report[31]]),
            i16::from_le_bytes([report[32], report[33]]),
        ],
        gyro: [
            i16::from_le_bytes([report[34], report[35]]),
            i16::from_le_bytes([report[36], report[37]]),
            i16::from_le_bytes([report[38], report[39]]),
        ],
        quat_wxyz: [
            i16::from_le_bytes([report[40], report[41]]),
            i16::from_le_bytes([report[42], report[43]]),
            i16::from_le_bytes([report[44], report[45]]),
            i16::from_le_bytes([report[46], report[47]]),
        ],
        battery_mv: u16::from_le_bytes([report[62], report[63]]),
    })
}

pub fn parse_steam_controller_status(report: &[u8]) -> Option<SteamControllerStatus> {
    if report.len() < 15 || report[0] != 0x01 || report[1] != 0x00 || report[2] != STEAM_MSG_STATUS {
        return None;
    }
    Some(SteamControllerStatus {
        voltage_mv: u16::from_le_bytes([report[12], report[13]]),
        battery_percent: report[14].min(100),
    })
}

/// Build a 65-byte Steam Controller feature report (`0x00` Report ID + 64-byte payload).
pub fn build_steam_feature(payload: &[u8]) -> [u8; 65] {
    let mut pkt = [0u8; 65];
    let n = payload.len().min(64);
    pkt[1..1 + n].copy_from_slice(&payload[..n]);
    pkt
}

/// Build the `0x8F` dual/single LRA haptic pulse feature report.
/// `actuator`: `0` = left, `1` = right, `2` = both (wired with legacy `pad ^= 1` swap for `< 2`).
pub fn build_steam_haptic_pulse(
    actuator: u8,
    duration_us: u16,
    interval_us: u16,
    count: u16,
    gain_db: i8,
) -> Result<[u8; 65]> {
    if actuator > 2 {
        bail!("Steam Controller actuator must be 0 (left), 1 (right), or 2 (both)");
    }
    let wire_pad = if actuator < 2 { actuator ^ 1 } else { 2 };
    let d = duration_us.to_le_bytes();
    let iv = interval_us.to_le_bytes();
    let c = count.to_le_bytes();
    Ok(build_steam_feature(&[
        STEAM_CMD_TRIGGER_HAPTIC_PULSE,
        0x08,
        wire_pad,
        d[0],
        d[1],
        iv[0],
        iv[1],
        c[0],
        c[1],
        gain_db.clamp(-24, 6) as u8,
    ]))
}

pub struct SteamControllerBackend {
    transport: Arc<dyn Transport>,
    wireless: bool,
}

impl SteamControllerBackend {
    pub fn new(transport: Arc<dyn Transport>, wireless: bool) -> Self {
        Self { transport, wireless }
    }

    /// Disable built-in mouse/keyboard ("lizard") emulation so Neuron owns raw inputs cleanly.
    fn send_feature_framed(&self, pkt65: &[u8; 65]) -> Result<()> {
        let slice = if crate::transport::hid_schema::prefix_zero_for_unnumbered_platform() {
            &pkt65[..]
        } else {
            &pkt65[1..]
        };
        let mut last_err = None;
        for attempt in 0..3 {
            match self.transport.set_feature(slice) {
                Ok(()) => return Ok(()),
                Err(e) => {
                    last_err = Some(e);
                    if attempt < 2 {
                        std::thread::sleep(std::time::Duration::from_millis(20));
                    }
                }
            }
        }
        Err(last_err.unwrap_or_else(|| anyhow::anyhow!("Steam Controller feature write failed")))
    }

    pub fn disable_lizard_mode(&self) -> Result<()> {
        let wire = self.transport.wire_lock();
        let _wire = wire.as_ref().map(|w| w.acquire());
        let clear = build_steam_feature(&[STEAM_CMD_CLEAR_DIGITAL_MAPPINGS]);
        let trackpads_off = build_steam_feature(&[
            STEAM_CMD_SET_SETTINGS,
            0x06,
            STEAM_SETTING_LEFT_TRACKPAD_MODE,
            (STEAM_TRACKPAD_NONE & 0xFF) as u8,
            (STEAM_TRACKPAD_NONE >> 8) as u8,
            STEAM_SETTING_RIGHT_TRACKPAD_MODE,
            (STEAM_TRACKPAD_NONE & 0xFF) as u8,
            (STEAM_TRACKPAD_NONE >> 8) as u8,
        ]);
        self.send_feature_framed(&clear)?;
        std::thread::sleep(std::time::Duration::from_millis(10));
        self.send_feature_framed(&trackpads_off)
    }

    /// Restore default lizard mode on clean shutdown.
    pub fn restore_lizard_mode(&self) -> Result<()> {
        let wire = self.transport.wire_lock();
        let _wire = wire.as_ref().map(|w| w.acquire());
        self.send_feature_framed(&build_steam_feature(&[STEAM_CMD_SET_DEFAULT_DIGITAL_MAPPINGS]))?;
        std::thread::sleep(std::time::Duration::from_millis(10));
        self.send_feature_framed(&build_steam_feature(&[STEAM_CMD_LOAD_DEFAULT_SETTINGS]))
    }

    /// Enable IMU streaming (`mask`: bit 2 = quaternion, bit 3 = accel, bit 4 = gyro).
    pub fn set_imu_mode(&self, mask: u16) -> Result<()> {
        let wire = self.transport.wire_lock();
        let _wire = wire.as_ref().map(|w| w.acquire());
        let m = mask.to_le_bytes();
        let pkt = build_steam_feature(&[STEAM_CMD_SET_SETTINGS, 0x03, STEAM_SETTING_IMU_MODE, m[0], m[1]]);
        self.send_feature_framed(&pkt)
    }

    pub fn trigger_haptic(
        &self,
        actuator: u8,
        duration_us: u16,
        interval_us: u16,
        count: u16,
        gain_db: i8,
    ) -> Result<()> {
        let pkt = build_steam_haptic_pulse(actuator, duration_us, interval_us, count, gain_db)?;
        let wire = self.transport.wire_lock();
        let _wire = wire.as_ref().map(|w| w.acquire());
        self.send_feature_framed(&pkt)
    }
}

impl CapabilityBackend for SteamControllerBackend {
    fn describe(&self) -> HardwareDescriptor {
        HardwareDescriptor {
            dialect: "valve-steam-controller",
            name: Some(if self.wireless {
                "Valve Steam Controller (Wireless)".to_string()
            } else {
                "Valve Steam Controller (Wired)".to_string()
            }),
            capabilities: vec![
                "hid-input",
                "dual-trackpads",
                "imu-6dof",
                "dual-lra-haptics",
                "grip-paddles",
            ],
            zones: Vec::new(),
        }
    }

    fn dialect(&self) -> &'static str {
        "valve-steam-controller"
    }

    fn read_battery(&self) -> Option<BatteryInfo> {
        let wire = self.transport.wire_lock();
        let _wire = wire.as_ref().map(|w| w.acquire());
        let mut buf = [0u8; 65];
        let mut fallback: Option<BatteryInfo> = None;
        for _ in 0..8 {
            let Ok(n) = self.transport.read_input(&mut buf, 25) else {
                continue;
            };
            let payload = if n == 65 && buf[0] == 0x00 {
                &buf[1..n]
            } else {
                &buf[..n]
            };
            if let Some(st) = parse_steam_controller_status(payload) {
                return Some(BatteryInfo {
                    percent: st.battery_percent,
                    charging: false,
                    voltage_mv: Some(st.voltage_mv),
                    source: "steam-controller-status",
                });
            }
            if fallback.is_none() {
                if let Some(state) = parse_steam_controller_state(payload) {
                    if state.battery_mv > 0 {
                        let pct = ((state.battery_mv.saturating_sub(2000)) / 10).min(100) as u8;
                        fallback = Some(BatteryInfo {
                            percent: pct,
                            charging: false,
                            voltage_mv: Some(state.battery_mv),
                            source: "steam-controller-state",
                        });
                    }
                }
            }
        }
        fallback
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn spacemouse_split_and_combined_reports_parse_cleanly() {
        let mut split_t = [0u8; 7];
        split_t[0] = 0x01;
        split_t[1..3].copy_from_slice(&(-120i16).to_le_bytes());
        split_t[3..5].copy_from_slice(&350i16.to_le_bytes());
        split_t[5..7].copy_from_slice(&42i16.to_le_bytes());
        assert_eq!(
            parse_spacemouse_report(&split_t),
            Some(SpaceMouseEvent::Translation { tx: -120, ty: 350, tz: 42 })
        );

        let mut combined = [0u8; 13];
        combined[0] = 0x01;
        combined[1..3].copy_from_slice(&10i16.to_le_bytes());
        combined[7..9].copy_from_slice(&(-25i16).to_le_bytes());
        assert_eq!(
            parse_spacemouse_report(&combined),
            Some(SpaceMouseEvent::SixDof { tx: 10, ty: 0, tz: 0, rx: -25, ry: 0, rz: 0 })
        );
        assert_eq!(parse_spacemouse_report(&[0x03, 0x03, 0x00]), Some(SpaceMouseEvent::Buttons(3)));
    }

    #[test]
    fn powermate_and_contour_shuttle_codecs_work() {
        let pm = parse_powermate_report(&[0x01, (-3i8) as u8, 0, 128, 0, 0]).unwrap();
        assert!(pm.pressed && pm.dial_delta == -3);
        let pulse = encode_powermate_pulse(255, 1);
        assert_eq!((pulse.w_value, pulse.w_index), (0x0104, 0x0001));

        let xpress = parse_contour_shuttle_report(
            ContourShuttleModel::ShuttleXpress,
            &[(-5i8) as u8, 0xFE, 0x00, 0xF0, 0xFF],
        )
        .unwrap();
        assert_eq!(xpress.shuttle_ring, -5);
        assert_eq!(xpress.buttons, 0x01F0);
        assert_eq!(contour_jog_delta(0xFE, 0x01), 3);
        assert_eq!(contour_jog_delta(0x01, 0xFE), -3);
    }

    #[test]
    fn steam_controller_state_and_haptics_match_kernel_layout() {
        let mut pkt = [0u8; 64];
        pkt[0] = 0x01;
        pkt[1] = 0x00;
        pkt[2] = STEAM_MSG_CONTROLLER_STATE;
        pkt[4..8].copy_from_slice(&77u32.to_le_bytes());
        pkt[8] = 0x80; // A
        pkt[10] = 0x18; // both pads touched
        pkt[11] = 200;
        pkt[16..18].copy_from_slice(&(-1024i16).to_le_bytes());
        let st = parse_steam_controller_state(&pkt).unwrap();
        assert_eq!(st.seq, 77);
        assert_eq!(st.left_trigger, 200);
        assert_eq!(st.left_x, -1024);
        assert!(st.lpad_touched && st.rpad_touched);

        let hap = build_steam_haptic_pulse(0, 500, 1000, 3, 0).unwrap();
        assert_eq!(hap[1], STEAM_CMD_TRIGGER_HAPTIC_PULSE);
        assert_eq!(hap[3], 1); // left actuator (0) XOR 1 = 1 on wire
    }
}
