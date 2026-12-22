// SPDX-FileCopyrightText: 2026 Woflo Labs
// SPDX-License-Identifier: GPL-3.0-or-later
// Additional permission: Neuron-Woflo exception; see repository-root LICENSE.md.

//! Physical-world nervous system: beyond traditional desk peripherals.
//!
//! Connects zero-cloud kitchen, home, workshop, vehicle, and off-grid telemetry
//! straight into Neuron's deterministic trigger and ambient-lighting spine:
//! - **`ThresholdRuleEngine` & `AmbientColorRamp`**: hysteresis-guarded threshold
//!   and target-window triggers plus smooth physical-value-to-RGB gradients (e.g.
//!   kitchen scale approaching 250 g shifts WLED/Govee/LIFX from blue → amber → green).
//! - **Kitchen & Passive BLE Beacons**: Decent Coffee Scale (`0xFFF0`/`0xFFF4`/`0x36F5`),
//!   BTHome v2 (`0xFCD2`), RuuviTag RAWv2 (`0x0499`, format `0x05`), and Bluetooth SIG
//!   Environmental Sensing (`0x181A`: `0x2A6E`/`0x2A6F`/`0x2A6D`).
//! - **Vehicle, Workshop & Off-Grid**: OBD-II ELM327 Mode `01` PIDs, GRBL v1.1 CNC/laser
//!   real-time status reports, and Victron VE.Direct text protocol blocks.

use std::collections::HashMap;

// ============================================================================
// 1. Universal Hysteresis Threshold Engine & Physical-to-RGB Gradient
// ============================================================================

#[derive(Debug, Clone, Copy, PartialEq)]
pub enum ThresholdKind {
    /// Fires when value >= `threshold`; rearms once value <= `threshold - hysteresis`.
    CrossedAbove { threshold: f64, hysteresis: f64 },
    /// Fires when value <= `threshold`; rearms once value >= `threshold + hysteresis`.
    CrossedBelow { threshold: f64, hysteresis: f64 },
    /// Fires when `|value - target| <= tolerance`; rearms once outside `tolerance + hysteresis`.
    TargetWindow { target: f64, tolerance: f64, hysteresis: f64 },
}

#[derive(Debug, Clone, PartialEq)]
pub struct ThresholdRule {
    pub id: String,
    pub metric: String,
    pub kind: ThresholdKind,
}

/// Explicit state of a threshold rule ("Unknown / Stale is a state, not zero").
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ThresholdState {
    Unknown,
    Inactive,
    Active,
    Stale,
}

#[derive(Debug, Clone, PartialEq)]
pub struct ThresholdEvent {
    pub rule_id: String,
    pub metric: String,
    pub value: Option<f64>,
    pub active: bool,
    pub state: ThresholdState,
}

/// Stateful hysteresis rule evaluator for any physical-world scalar metric.
///
/// Tracks explicit `Unknown` / `Stale` freshness states so disconnected sensors
/// never masquerade as `0.0` (e.g. a disconnected scale is `Stale`, not `0 g`).
#[derive(Debug, Default)]
pub struct ThresholdRuleEngine {
    rules: Vec<ThresholdRule>,
    states: HashMap<String, ThresholdState>,
    last_seen_ms: HashMap<String, u64>,
}

impl ThresholdRuleEngine {
    pub fn new(rules: Vec<ThresholdRule>) -> Self {
        Self {
            rules,
            states: HashMap::new(),
            last_seen_ms: HashMap::new(),
        }
    }

    pub fn state(&self, rule_id: &str) -> ThresholdState {
        self.states.get(rule_id).copied().unwrap_or(ThresholdState::Unknown)
    }

    /// Feed a new reading for `metric` without timestamp tracking.
    pub fn evaluate(&mut self, metric: &str, value: f64) -> Vec<ThresholdEvent> {
        self.evaluate_inner(metric, value, None)
    }

    /// Feed a new reading for `metric` recorded at monotonic `now_ms`.
    pub fn evaluate_at(&mut self, metric: &str, value: f64, now_ms: u64) -> Vec<ThresholdEvent> {
        self.evaluate_inner(metric, value, Some(now_ms))
    }

    /// Transition any rules whose metric has not reported within `stale_after_ms` into `Stale`.
    pub fn expire_stale(&mut self, now_ms: u64, stale_after_ms: u64) -> Vec<ThresholdEvent> {
        let mut events = Vec::new();
        for rule in &self.rules {
            let Some(&last) = self.last_seen_ms.get(&rule.metric) else {
                continue;
            };
            if now_ms.saturating_sub(last) > stale_after_ms {
                let prev = self.state(&rule.id);
                if matches!(prev, ThresholdState::Active | ThresholdState::Inactive) {
                    self.states.insert(rule.id.clone(), ThresholdState::Stale);
                    events.push(ThresholdEvent {
                        rule_id: rule.id.clone(),
                        metric: rule.metric.clone(),
                        value: None,
                        active: false,
                        state: ThresholdState::Stale,
                    });
                }
            }
        }
        events
    }

    fn evaluate_inner(&mut self, metric: &str, value: f64, now_ms: Option<u64>) -> Vec<ThresholdEvent> {
        if !value.is_finite() {
            return Vec::new();
        }
        if let Some(ts) = now_ms {
            if let Some(prev) = self.last_seen_ms.get_mut(metric) {
                *prev = (*prev).max(ts);
            } else {
                self.last_seen_ms.insert(metric.to_string(), ts);
            }
        }
        let mut events = Vec::new();
        for rule in &self.rules {
            if rule.metric != metric {
                continue;
            }
            let prev = self.state(&rule.id);
            let was_active = prev == ThresholdState::Active;
            let now_active = match rule.kind {
                ThresholdKind::CrossedAbove { threshold, hysteresis } => {
                    if !threshold.is_finite() || !hysteresis.is_finite() || hysteresis < 0.0 {
                        continue;
                    }
                    if was_active {
                        value >= threshold || (hysteresis > 0.0 && (threshold - value) < hysteresis)
                    } else {
                        value >= threshold
                    }
                }
                ThresholdKind::CrossedBelow { threshold, hysteresis } => {
                    if !threshold.is_finite() || !hysteresis.is_finite() || hysteresis < 0.0 {
                        continue;
                    }
                    if was_active {
                        value <= threshold || (hysteresis > 0.0 && (value - threshold) < hysteresis)
                    } else {
                        value <= threshold
                    }
                }
                ThresholdKind::TargetWindow { target, tolerance, hysteresis } => {
                    if !target.is_finite()
                        || !tolerance.is_finite()
                        || !hysteresis.is_finite()
                        || tolerance < 0.0
                        || hysteresis < 0.0
                    {
                        continue;
                    }
                    let dist = (value - target).abs();
                    if !dist.is_finite() {
                        false
                    } else if was_active {
                        let bound = tolerance + hysteresis;
                        if bound.is_finite() {
                            dist <= bound
                        } else {
                            dist <= tolerance || (dist - tolerance) <= hysteresis
                        }
                    } else {
                        dist <= tolerance
                    }
                }
            };
            let next_state = if now_active {
                ThresholdState::Active
            } else {
                ThresholdState::Inactive
            };
            // On first reading (`Unknown -> Inactive`) do not emit a spurious deactivation edge;
            // emit whenever active toggles OR when recovering from `Stale` (`Stale -> Active/Inactive`).
            self.states.insert(rule.id.clone(), next_state);
            if now_active != was_active || prev == ThresholdState::Stale {
                events.push(ThresholdEvent {
                    rule_id: rule.id.clone(),
                    metric: rule.metric.clone(),
                    value: Some(value),
                    active: now_active,
                    state: next_state,
                });
            }
        }
        events
    }
}

/// Map a physical reading onto a smooth 4-stop RGB gradient:
/// `[0..target)` cools blue → amber, `[target - tol ..= target + tol]` locks to green,
/// and `> target + tol` shifts to red (ideal for kitchen scales, espresso yields, or shift lights).
pub fn target_progress_rgb(value: f64, target: f64, tolerance: f64) -> [u8; 3] {
    if !value.is_finite()
        || !target.is_finite()
        || !tolerance.is_finite()
        || target <= 0.0
        || tolerance < 0.0
    {
        return [0, 0, 0];
    }
    let delta = value - target;
    if delta.is_finite() && delta.abs() <= tolerance {
        return [0, 255, 64]; // Locked on target: vibrant green
    }
    if value > target {
        return [255, 32, 0]; // Over target: alert red
    }
    let ratio = (value / target).clamp(0.0, 1.0);
    // Smooth blue (0, 120, 255) -> amber (255, 160, 0)
    let r = (ratio * 255.0).round().clamp(0.0, 255.0) as u8;
    let g = (120.0 + ratio * 40.0).round().clamp(0.0, 255.0) as u8;
    let b = ((1.0 - ratio) * 255.0).round().clamp(0.0, 255.0) as u8;
    [r, g, b]
}

// ============================================================================
// 2. Decent Coffee Scale Open BLE Protocol (0xFFF0 / 0xFFF4 / 0x36F5)
// ============================================================================

pub const DECENT_SCALE_SVC: u16 = 0xFFF0;
pub const DECENT_SCALE_CHAR_NOTIFY: u16 = 0xFFF4;
pub const DECENT_SCALE_CHAR_WRITE: u16 = 0x36F5;

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct DecentScaleReading {
    pub grams: f64,
    pub stable: bool,
    pub timer_tenths: Option<u32>,
}

fn xor_checksum(bytes: &[u8]) -> u8 {
    bytes.iter().fold(0u8, |acc, &b| acc ^ b)
}

/// Parse a 7-byte (v1.0/v1.1) or 10-byte (v1.2+) Decent Scale weight notification from `0xFFF4`.
pub fn parse_decent_scale_weight(pkt: &[u8]) -> Option<DecentScaleReading> {
    if pkt.len() < 7 || pkt[0] != 0x03 || !matches!(pkt[1], 0xCE | 0xCA) {
        return None;
    }
    match pkt.len() {
        7 | 10 => {
            if xor_checksum(&pkt[..pkt.len() - 1]) != pkt[pkt.len() - 1] {
                return None;
            }
        }
        _ => return None,
    }
    let raw = i16::from_be_bytes([pkt[2], pkt[3]]);
    let timer_tenths = if pkt.len() >= 10 {
        let mins = u32::from(pkt[4]);
        let secs = u32::from(pkt[5]);
        let decis = u32::from(pkt[6]);
        Some(mins * 600 + secs * 10 + decis)
    } else {
        None
    };
    Some(DecentScaleReading {
        grams: f64::from(raw) / 10.0,
        stable: pkt[1] == 0xCE,
        timer_tenths,
    })
}

/// Build a 7-byte Decent Scale Tare command (`0x03 0x0F ... XOR`).
pub fn build_decent_scale_tare(counter: u8, require_heartbeat: bool) -> [u8; 7] {
    let mut pkt = [0x03, 0x0F, counter, 0x00, 0x00, u8::from(require_heartbeat), 0x00];
    pkt[6] = xor_checksum(&pkt[..6]);
    pkt
}

// ============================================================================
// 3. BTHome v2 (0xFCD2), RuuviTag RAWv2 (0x0499) & BLE ESS (0x181A)
// ============================================================================

pub const BTHOME_SVC_UUID: u16 = 0xFCD2;
pub const RUUVI_MANUFACTURER_ID: u16 = 0x0499;
pub const BLE_ESS_SVC_UUID: u16 = 0x181A;
pub const BLE_ESS_CHAR_TEMP: u16 = 0x2A6E;
pub const BLE_ESS_CHAR_HUMIDITY: u16 = 0x2A6F;
pub const BLE_ESS_CHAR_PRESSURE: u16 = 0x2A6D;

#[derive(Debug, Clone, PartialEq)]
pub enum BthomeValue {
    BatteryPct(u8),
    TemperatureC(f64),
    HumidityPct(f64),
    PressureHpa(f64),
    IlluminanceLux(f64),
    MassKg(f64),
    MassLb(f64),
    MoisturePct(f64),
    DoorOpen(bool),
    WindowOpen(bool),
    MotionDetected(bool),
    MoistureWet(bool),
    ButtonEvent(u8),
}

/// Parse an unencrypted BTHome v2 Service Data payload (starting at the Device Info byte).
pub fn parse_bthome_v2(data: &[u8]) -> Option<Vec<BthomeValue>> {
    let &info = data.first()?;
    let version = (info >> 5) & 0x07;
    let encrypted = (info & 0x01) != 0;
    if version != 2 || encrypted {
        return None;
    }
    let mut out = Vec::new();
    let mut i = 1usize;
    while i < data.len() {
        let obj = data[i];
        i += 1;
        match obj {
            0x01 => {
                out.push(BthomeValue::BatteryPct(*data.get(i)?));
                i += 1;
            }
            0x02 => {
                let raw = i16::from_le_bytes([*data.get(i)?, *data.get(i + 1)?]);
                out.push(BthomeValue::TemperatureC(f64::from(raw) * 0.01));
                i += 2;
            }
            0x03 => {
                let raw = u16::from_le_bytes([*data.get(i)?, *data.get(i + 1)?]);
                out.push(BthomeValue::HumidityPct(f64::from(raw) * 0.01));
                i += 2;
            }
            0x04 => {
                let raw = u32::from(*data.get(i)?)
                    | (u32::from(*data.get(i + 1)?) << 8)
                    | (u32::from(*data.get(i + 2)?) << 16);
                out.push(BthomeValue::PressureHpa(f64::from(raw) * 0.01));
                i += 3;
            }
            0x05 => {
                let raw = u32::from(*data.get(i)?)
                    | (u32::from(*data.get(i + 1)?) << 8)
                    | (u32::from(*data.get(i + 2)?) << 16);
                out.push(BthomeValue::IlluminanceLux(f64::from(raw) * 0.01));
                i += 3;
            }
            0x06 => {
                let raw = u16::from_le_bytes([*data.get(i)?, *data.get(i + 1)?]);
                out.push(BthomeValue::MassKg(f64::from(raw) * 0.01));
                i += 2;
            }
            0x07 => {
                let raw = u16::from_le_bytes([*data.get(i)?, *data.get(i + 1)?]);
                out.push(BthomeValue::MassLb(f64::from(raw) * 0.01));
                i += 2;
            }
            0x14 => {
                let raw = u16::from_le_bytes([*data.get(i)?, *data.get(i + 1)?]);
                out.push(BthomeValue::MoisturePct(f64::from(raw) * 0.01));
                i += 2;
            }
            0x1A => {
                out.push(BthomeValue::DoorOpen(*data.get(i)? != 0));
                i += 1;
            }
            0x20 => {
                out.push(BthomeValue::MoistureWet(*data.get(i)? != 0));
                i += 1;
            }
            0x21 => {
                out.push(BthomeValue::MotionDetected(*data.get(i)? != 0));
                i += 1;
            }
            0x2D => {
                out.push(BthomeValue::WindowOpen(*data.get(i)? != 0));
                i += 1;
            }
            0x2F => {
                out.push(BthomeValue::MoisturePct(f64::from(*data.get(i)?)));
                i += 1;
            }
            0x3A => {
                out.push(BthomeValue::ButtonEvent(*data.get(i)?));
                i += 1;
            }
            // Per BTHome v2 spec, stop parsing on unknown object ID.
            _ => break,
        }
    }
    Some(out)
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct RuuviRawV2 {
    pub temp_c: Option<f64>,
    pub humidity_pct: Option<f64>,
    pub pressure_pa: Option<u32>,
    pub accel_mg: [Option<i16>; 3],
    pub battery_mv: Option<u16>,
    pub tx_power_dbm: Option<i8>,
    pub movement_counter: Option<u8>,
    pub seq: Option<u16>,
    pub mac: [u8; 6],
}

/// Parse a 24-byte RuuviTag Data Format 5 (RAWv2) manufacturer payload.
pub fn parse_ruuvi_raw_v2(pkt: &[u8]) -> Option<RuuviRawV2> {
    if pkt.len() < 24 || pkt[0] != 0x05 {
        return None;
    }
    let t_raw = i16::from_be_bytes([pkt[1], pkt[2]]);
    let h_raw = u16::from_be_bytes([pkt[3], pkt[4]]);
    let p_raw = u16::from_be_bytes([pkt[5], pkt[6]]);
    let ax = i16::from_be_bytes([pkt[7], pkt[8]]);
    let ay = i16::from_be_bytes([pkt[9], pkt[10]]);
    let az = i16::from_be_bytes([pkt[11], pkt[12]]);
    let pwr = u16::from_be_bytes([pkt[13], pkt[14]]);
    let batt_bits = pwr >> 5;
    let tx_bits = (pwr & 0x1F) as i8;
    let mov = pkt[15];
    let seq = u16::from_be_bytes([pkt[16], pkt[17]]);
    let mut mac = [0u8; 6];
    mac.copy_from_slice(&pkt[18..24]);

    Some(RuuviRawV2 {
        temp_c: (t_raw != i16::MIN).then(|| f64::from(t_raw) * 0.005),
        humidity_pct: (h_raw != u16::MAX).then(|| f64::from(h_raw) * 0.0025),
        pressure_pa: (p_raw != u16::MAX).then(|| u32::from(p_raw) + 50_000),
        accel_mg: [
            (ax != i16::MIN).then_some(ax),
            (ay != i16::MIN).then_some(ay),
            (az != i16::MIN).then_some(az),
        ],
        battery_mv: (batt_bits != 0x7FF).then(|| batt_bits + 1600),
        tx_power_dbm: (tx_bits != 0x1F).then(|| tx_bits * 2 - 40),
        movement_counter: (mov != 0xFF).then_some(mov),
        seq: (seq != u16::MAX).then_some(seq),
        mac,
    })
}

/// Decode Bluetooth SIG Environmental Sensing characteristics (`0x2A6E`, `0x2A6F`, `0x2A6D`).
pub fn parse_ble_ess_temp_c(data: &[u8]) -> Option<f64> {
    if data.len() < 2 { return None; }
    let raw = i16::from_le_bytes([data[0], data[1]]);
    (raw != i16::MIN).then(|| f64::from(raw) * 0.01)
}

pub fn parse_ble_ess_humidity_pct(data: &[u8]) -> Option<f64> {
    if data.len() < 2 { return None; }
    let raw = u16::from_le_bytes([data[0], data[1]]);
    (raw != u16::MAX).then(|| f64::from(raw) * 0.01)
}

pub fn parse_ble_ess_pressure_pa(data: &[u8]) -> Option<f64> {
    if data.len() < 4 { return None; }
    let raw = u32::from_le_bytes([data[0], data[1], data[2], data[3]]);
    Some(f64::from(raw) * 0.1)
}

// ============================================================================
// 4. Vehicle OBD-II (ELM327), GRBL v1.1 CNC/Laser & Victron VE.Direct Solar
// ============================================================================

#[derive(Debug, Clone, Copy, PartialEq)]
pub enum Obd2Reading {
    CoolantTempC(i16),
    EngineRpm(f64),
    VehicleSpeedKmh(u8),
    ThrottlePct(f64),
    FuelLevelPct(f64),
    ControlModuleVolts(f64),
}

fn hex_nibble(b: u8) -> Option<u8> {
    match b {
        b'0'..=b'9' => Some(b - b'0'),
        b'a'..=b'f' => Some(b - b'a' + 10),
        b'A'..=b'F' => Some(b - b'A' + 10),
        _ => None,
    }
}

/// Parse an ELM327 Mode `01` ASCII hex response (e.g. `"41 0C 1A F8"` or `"410C1AF8"`)
/// with zero heap allocations.
pub fn parse_elm327_mode01_response(raw: &str) -> Option<Obd2Reading> {
    let mut bytes_buf = [0u8; 16];
    let mut bytes_len = 0usize;
    for seg in raw.split(['\r', '\n']) {
        let trimmed = seg.trim().trim_matches('>').trim();
        if trimmed.is_empty() || !trimmed.bytes().all(|b| b.is_ascii_hexdigit() || b == b' ') {
            continue;
        }
        bytes_len = 0;
        let mut hi: Option<u8> = None;
        let mut overflow = false;
        for b in trimmed.bytes() {
            if let Some(n) = hex_nibble(b) {
                if let Some(h) = hi.take() {
                    if bytes_len < bytes_buf.len() {
                        bytes_buf[bytes_len] = (h << 4) | n;
                        bytes_len += 1;
                    } else {
                        overflow = true;
                        break;
                    }
                } else {
                    hi = Some(n);
                }
            }
        }
        if hi.is_none() && !overflow && bytes_len >= 3 && bytes_buf[0] == 0x41 {
            break;
        }
        bytes_len = 0;
    }
    let bytes = &bytes_buf[..bytes_len];
    if bytes.len() < 3 || bytes[0] != 0x41 {
        return None;
    }
    let pid = bytes[1];
    let a = *bytes.get(2)?;
    match pid {
        0x05 => Some(Obd2Reading::CoolantTempC(i16::from(a) - 40)),
        0x0C => {
            let b = *bytes.get(3)?;
            Some(Obd2Reading::EngineRpm(f64::from(u16::from_be_bytes([a, b])) / 4.0))
        }
        0x0D => Some(Obd2Reading::VehicleSpeedKmh(a)),
        0x11 => Some(Obd2Reading::ThrottlePct(f64::from(a) * 100.0 / 255.0)),
        0x2F => Some(Obd2Reading::FuelLevelPct(f64::from(a) * 100.0 / 255.0)),
        0x42 => {
            let b = *bytes.get(3)?;
            Some(Obd2Reading::ControlModuleVolts(f64::from(u16::from_be_bytes([a, b])) / 1000.0))
        }
        _ => None,
    }
}

// ── GRBL v1.1 Real-Time Status Parser ────────────────────────────────────────
pub const GRBL_CMD_STATUS: u8 = b'?';
pub const GRBL_CMD_FEED_HOLD: u8 = b'!';
pub const GRBL_CMD_CYCLE_START: u8 = b'~';
pub const GRBL_CMD_SOFT_RESET: u8 = 0x18;

/// Guaranteed finite `f64` scalar (never `NaN` or `±Inf`), making non-finite physical readings
/// unrepresentable at compile time once parsed.
#[derive(Debug, Clone, Copy, PartialEq, PartialOrd)]
pub struct FiniteF64(f64);

impl FiniteF64 {
    #[must_use]
    pub fn new(v: f64) -> Option<Self> {
        v.is_finite().then_some(Self(v))
    }

    #[must_use]
    pub const fn get(self) -> f64 {
        self.0
    }
}

/// Guaranteed finite non-negative `f64` scalar (`>= 0.0`, never `NaN`/`Inf`), for hysteresis & tolerance.
#[derive(Debug, Clone, Copy, PartialEq, PartialOrd)]
pub struct NonNegFiniteF64(f64);

impl NonNegFiniteF64 {
    #[must_use]
    pub fn new(v: f64) -> Option<Self> {
        (v.is_finite() && v >= 0.0).then_some(Self(v))
    }

    #[must_use]
    pub const fn get(self) -> f64 {
        self.0
    }
}

/// Unforgeable (non-`Default`) capability token granting permission to issue motion/control
/// commands to machinery. Only minted via [`MachineryControlPolicy::grant_motion_permit`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[must_use]
pub struct MotionControlPermit(());

/// Observational-by-default safety gate for CNC / laser / machinery control commands.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct MachineryControlPolicy {
    pub allow_motion_control: bool,
}

impl MachineryControlPolicy {
    /// Mint a [`MotionControlPermit`] capability token only when motion control is explicitly enabled.
    #[must_use]
    pub const fn grant_motion_permit(self) -> Option<MotionControlPermit> {
        if self.allow_motion_control {
            Some(MotionControlPermit(()))
        } else {
            None
        }
    }

    /// Authorize a GRBL real-time byte: `?` (status query) is always allowed;
    /// motion/reset commands (`!`, `~`, `0x18`) require explicit opt-in.
    pub const fn allows_grbl_realtime(self, cmd: u8) -> bool {
        match cmd {
            GRBL_CMD_STATUS => true,
            GRBL_CMD_FEED_HOLD | GRBL_CMD_CYCLE_START | GRBL_CMD_SOFT_RESET => {
                self.allow_motion_control
            }
            _ => false,
        }
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct GrblStatus {
    pub state: String,
    pub substate: Option<u8>,
    pub pos_is_machine: bool,
    pub pos: Option<[f64; 3]>,
    pub feed_rate: Option<f64>,
    pub spindle_rpm: Option<f64>,
    pub pins: String,
}

/// Parse a GRBL v1.1 `<State|MPos:x,y,z|FS:feed,spindle|...>` status line.
pub fn parse_grbl_status(line: &str) -> Option<GrblStatus> {
    let trimmed = line.trim();
    let inner = trimmed.strip_prefix('<')?.strip_suffix('>')?;
    let mut parts = inner.split('|');
    let state_part = parts.next()?;
    let (state, substate) = match state_part.split_once(':') {
        Some((s, sub)) => (s.to_string(), sub.parse::<u8>().ok()),
        None => (state_part.to_string(), None),
    };
    let mut pos_is_machine = true;
    let mut pos: Option<[f64; 3]> = None;
    let mut feed_rate = None;
    let mut spindle_rpm = None;
    let mut pins = String::new();

    for field in parts {
        let coord_field = field
            .strip_prefix("MPos:")
            .map(|r| (true, r))
            .or_else(|| field.strip_prefix("WPos:").map(|r| (false, r)));
        if let Some((is_machine, rest)) = coord_field {
            let mut it = rest.split(',');
            let mut parse_next = || it.next().and_then(|v| v.parse::<f64>().ok().filter(|n| n.is_finite()));
            if let (Some(x), Some(y), Some(z)) = (parse_next(), parse_next(), parse_next()) {
                if it.all(|v| v.parse::<f64>().ok().is_some_and(f64::is_finite)) {
                    pos_is_machine = is_machine;
                    pos = Some([x, y, z]);
                }
            }
        } else if let Some(rest) = field.strip_prefix("FS:") {
            let mut it = rest.split(',');
            feed_rate = it.next().and_then(|v| v.parse::<f64>().ok().filter(|n| n.is_finite()));
            spindle_rpm = it.next().and_then(|v| v.parse::<f64>().ok().filter(|n| n.is_finite()));
        } else if let Some(rest) = field.strip_prefix("F:") {
            feed_rate = rest.parse::<f64>().ok().filter(|n| n.is_finite());
        } else if let Some(rest) = field.strip_prefix("Pn:") {
            pins = rest.to_string();
        }
    }

    Some(GrblStatus {
        state,
        substate,
        pos_is_machine,
        pos,
        feed_rate,
        spindle_rpm,
        pins,
    })
}

// ── Victron VE.Direct Text Protocol ──────────────────────────────────────────

#[derive(Debug, Clone, Default, PartialEq)]
pub struct VictronVeDirectBlock {
    pub battery_mv: Option<i32>,
    pub battery_ma: Option<i32>,
    pub panel_mv: Option<i32>,
    pub panel_w: Option<i32>,
    pub soc_tenths_pct: Option<u16>,
    pub charge_state: Option<u8>,
}

/// Verify `(sum of all bytes) mod 256 == 0` and decode a Victron VE.Direct text block.
pub fn parse_victron_vedirect_block(raw_block: &[u8]) -> Option<VictronVeDirectBlock> {
    const CHK_MARKER: &[u8] = b"\r\nChecksum\t";
    if raw_block.len() < CHK_MARKER.len() + 1 {
        return None;
    }
    let marker_start = raw_block.len() - (CHK_MARKER.len() + 1);
    if &raw_block[marker_start..marker_start + CHK_MARKER.len()] != CHK_MARKER {
        return None;
    }
    // Reject concatenated multi-block buffers that would otherwise overwrite fields.
    if raw_block[..marker_start]
        .windows(CHK_MARKER.len())
        .any(|w| w == CHK_MARKER)
    {
        return None;
    }
    let sum = raw_block.iter().fold(0u8, |acc, &b| acc.wrapping_add(b));
    if sum != 0 {
        return None;
    }
    let mut out = VictronVeDirectBlock::default();
    let text = String::from_utf8_lossy(raw_block);
    for line in text.split("\r\n") {
        let Some((label, val)) = line.split_once('\t') else {
            continue;
        };
        match label {
            "V" => out.battery_mv = val.parse().ok(),
            "I" => out.battery_ma = val.parse().ok(),
            "VPV" => out.panel_mv = val.parse().ok(),
            "PPV" => out.panel_w = val.parse().ok(),
            "SOC" => out.soc_tenths_pct = val.parse().ok(),
            "CS" => out.charge_state = val.parse().ok(),
            _ => {}
        }
    }
    Some(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn kitchen_scale_threshold_engine_and_rgb_ramp_work() {
        let mut eng = ThresholdRuleEngine::new(vec![ThresholdRule {
            id: "flour_250g".into(),
            metric: "kitchen.scale.grams".into(),
            kind: ThresholdKind::TargetWindow {
                target: 250.0,
                tolerance: 2.0,
                hysteresis: 3.0,
            },
        }]);
        assert!(eng.evaluate("kitchen.scale.grams", 120.0).is_empty());
        let hit = eng.evaluate("kitchen.scale.grams", 249.5);
        assert_eq!(hit.len(), 1);
        assert!(hit[0].active);
        // Within tolerance+hysteresis (246.0 -> dist 4.0 <= 5.0): stays active, no chatter
        assert!(eng.evaluate("kitchen.scale.grams", 246.0).is_empty());
        // Outside tolerance+hysteresis (240.0 -> dist 10.0 > 5.0): deactivates cleanly
        let left = eng.evaluate("kitchen.scale.grams", 240.0);
        assert_eq!(left.len(), 1);
        assert!(!left[0].active);

        assert_eq!(target_progress_rgb(250.0, 250.0, 2.0), [0, 255, 64]);
        assert_eq!(target_progress_rgb(260.0, 250.0, 2.0), [255, 32, 0]);
    }

    #[test]
    fn decent_scale_bthome_and_ruuvi_match_official_test_vectors() {
        // Decent Scale: 194.0 g = 03 CE 07 94 00 00 5E
        let d = parse_decent_scale_weight(&[0x03, 0xCE, 0x07, 0x94, 0x00, 0x00, 0x5E]).unwrap();
        assert!(d.stable && (d.grams - 194.0).abs() < 1e-6);
        assert_eq!(build_decent_scale_tare(0, true), [0x03, 0x0F, 0x00, 0x00, 0x00, 0x01, 0x0D]);

        // BTHome v2: 0x40 + temp 25.06 C (02 CA 09) + humidity 50.55% (03 BF 13) + door open (1A 01)
        let bt = parse_bthome_v2(&[0x40, 0x02, 0xCA, 0x09, 0x03, 0xBF, 0x13, 0x1A, 0x01]).unwrap();
        assert_eq!(bt.len(), 3);
        assert_eq!(bt[2], BthomeValue::DoorOpen(true));

        // Official RuuviTag RAWv2 test vector
        let ruuvi_bytes: [u8; 24] = [
            0x05, 0x12, 0xFC, 0x53, 0x94, 0xC3, 0x7C, 0x00, 0x04, 0xFF, 0xFC, 0x04,
            0x0C, 0xAC, 0x36, 0x42, 0x00, 0xCD, 0xCB, 0xB8, 0x33, 0x4C, 0x88, 0x4F,
        ];
        let r = parse_ruuvi_raw_v2(&ruuvi_bytes).unwrap();
        assert!((r.temp_c.unwrap() - 24.3).abs() < 1e-4);
        assert!((r.humidity_pct.unwrap() - 53.49).abs() < 1e-3);
        assert_eq!(r.pressure_pa, Some(100_044));
        assert_eq!(r.battery_mv, Some(2977));
        assert_eq!(r.tx_power_dbm, Some(4));
        assert_eq!(r.movement_counter, Some(66));
        assert_eq!(r.seq, Some(205));
    }

    #[test]
    fn obd2_grbl_and_victron_vedirect_decode_cleanly() {
        assert_eq!(parse_elm327_mode01_response("41 0C 1A F8"), Some(Obd2Reading::EngineRpm(1726.0)));
        assert_eq!(parse_elm327_mode01_response("41 05 7B"), Some(Obd2Reading::CoolantTempC(83)));
        assert_eq!(parse_elm327_mode01_response("41 42 36 B0"), Some(Obd2Reading::ControlModuleVolts(14.0)));

        let g = parse_grbl_status("<Run|MPos:12.500,-3.250,0.000|FS:800,12000|Pn:P>").unwrap();
        assert_eq!(g.state, "Run");
        assert_eq!(g.pos, Some([12.5, -3.25, 0.0]));
        assert_eq!((g.feed_rate, g.spindle_rpm), (Some(800.0), Some(12000.0)));
        assert_eq!(g.pins, "P");

        let mut ve = b"\r\nV\t13420\r\nI\t4500\r\nPPV\t185\r\nSOC\t945\r\nCS\t3\r\nChecksum\t".to_vec();
        let partial_sum = ve.iter().fold(0u8, |a, &b| a.wrapping_add(b));
        ve.push(0u8.wrapping_sub(partial_sum));
        let blk = parse_victron_vedirect_block(&ve).unwrap();
        assert_eq!(blk.battery_mv, Some(13420));
        assert_eq!(blk.panel_w, Some(185));
        assert_eq!(blk.soc_tenths_pct, Some(945));
        assert_eq!(blk.charge_state, Some(3));
    }

    #[test]
    fn adversarial_zero_hysteresis_stale_checksums_and_malformed_frames() {
        // Zero hysteresis must not oscillate on repeated boundary readings; NaN is ignored; stale expires.
        let mut eng = ThresholdRuleEngine::new(vec![
            ThresholdRule {
                id: "exact_100".into(),
                metric: "temp".into(),
                kind: ThresholdKind::CrossedAbove { threshold: 100.0, hysteresis: 0.0 },
            },
            ThresholdRule {
                id: "bad_nan".into(),
                metric: "temp".into(),
                kind: ThresholdKind::CrossedAbove { threshold: f64::NAN, hysteresis: 1.0 },
            },
        ]);
        assert_eq!(eng.state("exact_100"), ThresholdState::Unknown);
        assert_eq!(eng.evaluate_at("temp", 100.0, 1000).len(), 1);
        assert!(eng.evaluate_at("temp", 100.0, 1100).is_empty(), "must not oscillate at boundary");
        assert!(eng.evaluate_at("temp", f64::NAN, 1200).is_empty());
        let stale = eng.expire_stale(5000, 2000);
        assert_eq!(stale.len(), 1);
        assert_eq!(stale[0].state, ThresholdState::Stale);
        assert_eq!(eng.state("exact_100"), ThresholdState::Stale);

        // Observational-by-default machinery policy
        let pol = MachineryControlPolicy::default();
        assert!(pol.allows_grbl_realtime(GRBL_CMD_STATUS));
        assert!(!pol.allows_grbl_realtime(GRBL_CMD_CYCLE_START));
        assert!(!pol.allows_grbl_realtime(GRBL_CMD_SOFT_RESET));

        // Decent Scale 10-byte packet rejects corrupted XOR
        let mut p10 = [0x03, 0xCE, 0x01, 0x68, 0x00, 0x1E, 0x05, 0x00, 0x00, 0x00];
        p10[9] = xor_checksum(&p10[..9]);
        assert!(parse_decent_scale_weight(&p10).is_some());
        p10[9] ^= 0x01;
        assert!(parse_decent_scale_weight(&p10).is_none());

        // ELM327 handles echo + NO DATA + prompt cleanly
        assert_eq!(
            parse_elm327_mode01_response("010C\r\nNO DATA\r\n41 0C 1A F8\r\n>"),
            Some(Obd2Reading::EngineRpm(1726.0))
        );

        // GRBL malformed WPos leaves pos as None (unknown, never silent zero)
        let bad_g = parse_grbl_status("<Run|WPos:err,10.0,20.0>").unwrap();
        assert!(bad_g.pos_is_machine);
        assert_eq!(bad_g.pos, None);

        // Victron VE.Direct rejects concatenated double-blocks even when total sum == 0
        let mut b1 = b"\r\nV\t13000\r\nChecksum\t".to_vec();
        let s1 = b1.iter().fold(0u8, |a, &b| a.wrapping_add(b));
        b1.push(0u8.wrapping_sub(s1));
        let mut dbl = b1.clone();
        dbl.extend_from_slice(&b1);
        assert!(parse_victron_vedirect_block(&dbl).is_none());
    }

    #[test]
    fn threshold_engine_mathematical_and_monotonic_invariants() {
        let mut eng = ThresholdRuleEngine::new(vec![ThresholdRule {
            id: "bad-hyst".into(),
            metric: "m".into(),
            kind: ThresholdKind::CrossedAbove { threshold: 10.0, hysteresis: -5.0 },
        }]);
        assert!(eng.evaluate("m", 20.0).is_empty());

        // Extreme f64::MAX TargetWindow distance / tolerance+hysteresis overflow must not latch (+inf <= +inf)
        let mut ext = ThresholdRuleEngine::new(vec![ThresholdRule {
            id: "max-win".into(),
            metric: "x".into(),
            kind: ThresholdKind::TargetWindow { target: -1.0e308, tolerance: 1.0e308, hysteresis: 1.0e308 },
        }]);
        assert_eq!(ext.evaluate("x", -1.0e308).len(), 1);
        assert_eq!(ext.state("max-win"), ThresholdState::Active);
        assert_eq!(ext.evaluate("x", 1.0e308).len(), 1);
        assert_eq!(ext.state("max-win"), ThresholdState::Inactive);

        // Monotonic timestamp & Stale -> Inactive recovery event
        let mut stale_eng = ThresholdRuleEngine::new(vec![ThresholdRule {
            id: "scale".into(),
            metric: "g".into(),
            kind: ThresholdKind::CrossedAbove { threshold: 100.0, hysteresis: 5.0 },
        }]);
        assert!(stale_eng.evaluate_at("g", 50.0, 2_000).is_empty());
        // Out-of-order older timestamp must NOT regress last_seen_ms
        assert!(stale_eng.evaluate_at("g", 50.0, 500).is_empty());
        assert!(stale_eng.expire_stale(2_500, 1_000).is_empty());
        let stale_ev = stale_eng.expire_stale(3_500, 1_000);
        assert_eq!(stale_ev.len(), 1);
        assert_eq!(stale_ev[0].state, ThresholdState::Stale);
        // Recovering from Stale -> Inactive must emit a recovery event
        let rec_ev = stale_eng.evaluate_at("g", 50.0, 4_000);
        assert_eq!(rec_ev.len(), 1);
        assert_eq!(rec_ev[0].state, ThresholdState::Inactive);

        // target_progress_rgb rejects NaN/negative tolerance and handles huge targets safely
        assert_eq!(target_progress_rgb(100.0, 100.0, f64::NAN), [0, 0, 0]);
        assert_eq!(target_progress_rgb(100.0, 100.0, -1.0), [0, 0, 0]);
        assert_eq!(target_progress_rgb(f64::MAX, f64::MAX, 1.0), [0, 255, 64]);

        // GRBL rejects non-finite FS:/F:
        let grbl = parse_grbl_status("<Run|MPos:1.0,2.0,3.0|FS:NaN,inf>").unwrap();
        assert_eq!(grbl.feed_rate, None);
        assert_eq!(grbl.spindle_rpm, None);
    }
}
