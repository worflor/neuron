// SPDX-FileCopyrightText: 2026 Woflo Labs
// SPDX-License-Identifier: GPL-3.0-or-later
// Additional permission: Neuron-Woflo exception; see repository-root LICENSE.md.

//! Fringe and niche USB/BLE HID 1.11 peripheral quirks and decoders.
//!
//! Covers self-describing and quirk-patched HID hardware that rides directly on Neuron's
//! existing `CompiledReportMap` / raw HID spine with zero new dependencies:
//! - **HID Descriptor Quirk Patcher**:
//!   - 3Dconnexion SpaceMouse (`0x046D:0xC623` / `0xC626`) pattern-based `Rel` (`0x81 0x06`) →
//!     `Abs` (`0x81 0x02`) fixup (patches all occurrences lazily, covering both legacy 32/49 and
//!     newer 36/53 firmware offsets).
//!   - ELECOM multi-button trackballs (`VID 0x056E`) `hid-elecom.c` button-count and padding fixup
//!     with pre-patch `count + padding == 8` validation so unknown firmware is never corrupted.
//! - **3Dconnexion SpaceMouse 6-DoF Decoder**: split (`ID 1` 7B + `ID 2` 7B) and combined
//!   (`ID 1` 13B) input reports, button bitfield (`ID 3`), LED output report (`ID 4`), deadzone &
//!   normalization. Axis sign convention matches PySpaceMouse (`X: +1, Y: -1, Z: -1, Rx: -1,
//!   Ry: -1, Rz: +1`).
//! - **Plover HID Steno (`0xFF50 / 0x4C56`, Report ID `0x50`)**: big-endian (MSB-first) 64-bit
//!   chord tracker with live key transitions, stroke-release chord emission, and `reset()`.
//! - **HID Sensors Page `0x20`**: Ambient Light (`0x41` / `0x04D1` illuminance, unsigned-safe +
//!   `unit_exponent` + `null_state`) and Human Presence (`0x11` / `0x04B1` presence flag).
//! - **HID Radial Controller / Surface Dial (`0x01/0x0E`, HUTRR 72)**: button + signed dial delta
//!   with `null_state` filtering.

use std::borrow::Cow;

use crate::transport::hid_schema::{CompiledReportMap, ReportKind};

pub use crate::hidpp::HIDPP_VID as VID_LOGITECH_3DCONNEXION;
pub const VID_3DCONNEXION: u16 = 0x256F;
pub const VID_ELECOM: u16 = 0x056E;

pub const USAGE_PAGE_GENERIC_DESKTOP: u16 = 0x0001;
pub const USAGE_MULTI_AXIS_CONTROLLER: u16 = 0x0008;
pub const USAGE_RADIAL_CONTROLLER: u16 = 0x000E;
pub const USAGE_DIAL: u16 = 0x0037;

pub const USAGE_PAGE_BUTTON: u16 = 0x0009;

pub const USAGE_PAGE_SENSORS: u16 = 0x0020;
pub const USAGE_SENSOR_HUMAN_PRESENCE: u16 = 0x0011;
pub const USAGE_SENSOR_AMBIENT_LIGHT: u16 = 0x0041;
pub const USAGE_SENSOR_DATA_HUMAN_PRESENCE: u16 = 0x04B1;
pub const USAGE_SENSOR_DATA_ILLUMINANCE: u16 = 0x04D1;

pub const USAGE_PAGE_PLOVER_STENO: u16 = 0xFF50;
pub const USAGE_PLOVER_STENO: u16 = 0x4C56;
pub const PLOVER_REPORT_ID: u8 = 0x50;

/// Legacy SpaceNavigator / SpaceTraveller descriptor byte patterns where `Input (Data,Var,Rel)`
/// (`0x81 0x06`) should be `Input (Data,Var,Abs)` (`0x81 0x02`).
const SPACEMOUSE_XYZ_REL_PATTERN: [u8; 12] = [
    0x09, 0x30, 0x09, 0x31, 0x09, 0x32, 0x75, 0x10, 0x95, 0x03, 0x81, 0x06,
];
const SPACEMOUSE_ROT_REL_PATTERN: [u8; 12] = [
    0x09, 0x33, 0x09, 0x34, 0x09, 0x35, 0x75, 0x10, 0x95, 0x03, 0x81, 0x06,
];

/// ELECOM descriptor fixup table mirroring Linux `drivers/hid/hid-elecom.c` (`mouse_button_fixup`).
#[derive(Debug, Clone, Copy)]
struct ElecomFixup {
    pid: u16,
    button_bit_count: usize,
    padding_bit: usize,
    button_report_size: usize,
    button_usage_maximum: usize,
    nbuttons: u8,
}

const ELECOM_FIXUPS: &[ElecomFixup] = &[
    ElecomFixup { pid: 0x00E6, button_bit_count: 20, padding_bit: 28, button_report_size: 22, button_usage_maximum: 14, nbuttons: 8 },
    ElecomFixup { pid: 0x00FB, button_bit_count: 12, padding_bit: 30, button_report_size: 14, button_usage_maximum: 20, nbuttons: 6 },
    ElecomFixup { pid: 0x018F, button_bit_count: 12, padding_bit: 30, button_report_size: 14, button_usage_maximum: 20, nbuttons: 6 },
    ElecomFixup { pid: 0x00FC, button_bit_count: 12, padding_bit: 30, button_report_size: 14, button_usage_maximum: 20, nbuttons: 6 },
    ElecomFixup { pid: 0x00FD, button_bit_count: 12, padding_bit: 30, button_report_size: 14, button_usage_maximum: 20, nbuttons: 6 },
    ElecomFixup { pid: 0x018C, button_bit_count: 22, padding_bit: 30, button_report_size: 24, button_usage_maximum: 16, nbuttons: 6 },
    ElecomFixup { pid: 0x018E, button_bit_count: 22, padding_bit: 30, button_report_size: 24, button_usage_maximum: 16, nbuttons: 6 },
    ElecomFixup { pid: 0x00FE, button_bit_count: 12, padding_bit: 30, button_report_size: 14, button_usage_maximum: 20, nbuttons: 8 },
    ElecomFixup { pid: 0x00FF, button_bit_count: 12, padding_bit: 30, button_report_size: 14, button_usage_maximum: 20, nbuttons: 8 },
    ElecomFixup { pid: 0x018D, button_bit_count: 22, padding_bit: 30, button_report_size: 24, button_usage_maximum: 16, nbuttons: 8 },
    ElecomFixup { pid: 0x010C, button_bit_count: 12, padding_bit: 30, button_report_size: 14, button_usage_maximum: 20, nbuttons: 8 },
    ElecomFixup { pid: 0x019B, button_bit_count: 12, padding_bit: 30, button_report_size: 14, button_usage_maximum: 20, nbuttons: 8 },
    ElecomFixup { pid: 0x010D, button_bit_count: 12, padding_bit: 30, button_report_size: 14, button_usage_maximum: 20, nbuttons: 8 },
    ElecomFixup { pid: 0x011C, button_bit_count: 22, padding_bit: 30, button_report_size: 24, button_usage_maximum: 16, nbuttons: 8 },
    ElecomFixup { pid: 0x01AA, button_bit_count: 24, padding_bit: 28, button_report_size: 22, button_usage_maximum: 16, nbuttons: 8 },
    ElecomFixup { pid: 0x01AB, button_bit_count: 24, padding_bit: 28, button_report_size: 22, button_usage_maximum: 16, nbuttons: 8 },
    ElecomFixup { pid: 0x01AC, button_bit_count: 24, padding_bit: 28, button_report_size: 22, button_usage_maximum: 16, nbuttons: 8 },
];

/// Apply verified descriptor fixups for known buggy HID firmware before compiling into a
/// [`CompiledReportMap`]. Returns `Cow::Borrowed` when no quirk applies (zero allocation).
#[must_use]
pub fn apply_descriptor_quirks(vid: u16, pid: u16, raw: &[u8]) -> Cow<'_, [u8]> {
    // Only legacy Logitech-branded SpaceTraveller (0xC623) and SpaceNavigator (0xC626) ship the
    // Rel-instead-of-Abs descriptor bug; newer 0x256F 3Dconnexion models already declare Abs.
    if vid == VID_LOGITECH_3DCONNEXION && matches!(pid, 0xC623 | 0xC626) {
        if let Some(patched) = patch_spacemouse_rel_to_abs(raw) {
            return Cow::Owned(patched);
        }
    }

    if vid == VID_ELECOM {
        if let Some(fixup) = ELECOM_FIXUPS.iter().find(|f| f.pid == pid) {
            if let Some(patched) = patch_elecom_buttons(raw, *fixup) {
                return Cow::Owned(patched);
            }
        }
    }

    Cow::Borrowed(raw)
}

fn patch_spacemouse_rel_to_abs(raw: &[u8]) -> Option<Vec<u8>> {
    let mut out: Option<Vec<u8>> = None;

    for pattern in [&SPACEMOUSE_XYZ_REL_PATTERN, &SPACEMOUSE_ROT_REL_PATTERN] {
        let mut cursor = 0usize;
        while cursor + pattern.len() <= raw.len() {
            let slice = match &out {
                Some(buf) => &buf[cursor..],
                None => &raw[cursor..],
            };
            let Some(rel_pos) = slice.windows(pattern.len()).position(|w| w == pattern) else {
                break;
            };
            let abs_pos = cursor + rel_pos;
            let flag_idx = abs_pos + pattern.len() - 1;
            let buf = out.get_or_insert_with(|| raw.to_vec());
            buf[flag_idx] = 0x02;
            cursor = abs_pos + pattern.len();
        }
    }

    out
}

fn patch_elecom_buttons(raw: &[u8], fixup: ElecomFixup) -> Option<Vec<u8>> {
    if fixup.nbuttons > 8 {
        return None;
    }
    let max_idx = fixup
        .button_bit_count
        .max(fixup.padding_bit)
        .max(fixup.button_report_size)
        .max(fixup.button_usage_maximum)
        + 1;
    if max_idx >= raw.len() {
        return None;
    }

    // Validate all four opcode markers AND pre-patch invariants (count + padding == 8 and
    // count/usage_max <= nbuttons) so unknown firmware revisions are never silently corrupted.
    if raw[fixup.button_bit_count] != 0x95
        || raw[fixup.button_usage_maximum] != 0x29
        || raw[fixup.button_report_size] != 0x75
        || raw[fixup.button_report_size + 1] != 0x01
        || raw[fixup.padding_bit] != 0x75
    {
        return None;
    }
    let orig_count = raw[fixup.button_bit_count + 1];
    let orig_usage_max = raw[fixup.button_usage_maximum + 1];
    let orig_pad = raw[fixup.padding_bit + 1];
    if orig_count > fixup.nbuttons
        || orig_usage_max > fixup.nbuttons
        || orig_count.saturating_add(orig_pad) != 8
    {
        return None;
    }

    let mut out = raw.to_vec();
    out[fixup.button_bit_count + 1] = fixup.nbuttons;
    out[fixup.button_usage_maximum + 1] = fixup.nbuttons;
    out[fixup.padding_bit + 1] = 8 - fixup.nbuttons;
    Some(out)
}

// ============================================================================
// 3Dconnexion SpaceMouse 6-DoF Decoder
// ============================================================================

/// Configuration for SpaceMouse axis deadzone and full-scale normalization.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct SpaceMouseConfig {
    /// Raw counts within `[-deadzone, +deadzone]` snap to `0`. `i16::MAX` mutes full range.
    pub deadzone: i16,
    /// Full-scale raw deflection count (3Dconnexion standard is `350`).
    pub axis_scale: f32,
}

impl Default for SpaceMouseConfig {
    fn default() -> Self {
        Self {
            deadzone: 8,
            axis_scale: 350.0,
        }
    }
}

/// Decoded 6-DoF SpaceMouse state (normalized axes in `[-1.0, 1.0]` plus 32-bit button mask).
///
/// Sign convention follows PySpaceMouse (`X: +1, Y: -1, Z: -1, Rx: -1, Ry: -1, Rz: +1`).
#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub struct SpaceMouseState {
    pub tx: f32,
    pub ty: f32,
    pub tz: f32,
    pub rx: f32,
    pub ry: f32,
    pub rz: f32,
    pub buttons: u32,
}

/// Event kind emitted when a SpaceMouse input report updates state.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SpaceMouseReportKind {
    Translation,
    Rotation,
    Combined6Dof,
    Buttons,
}

impl SpaceMouseState {
    /// Apply a raw SpaceMouse HID Input Report (with Report ID at `report[0]`).
    ///
    /// Supports both legacy split reports (`0x01` exact 7B translation + `0x02` >=7B rotation) and
    /// newer combined reports (`0x01` >=13B all 6 axes), rejecting truncated combined `0x01` frames
    /// (`8..=12` bytes), plus button bitfield reports (`0x03`).
    pub fn apply_report(
        &mut self,
        report: &[u8],
        cfg: SpaceMouseConfig,
    ) -> Option<SpaceMouseReportKind> {
        let &report_id = report.first()?;
        let muted = cfg.deadzone == i16::MAX;
        let dz = i32::from(cfg.deadzone.max(0));
        let inv_scale = if cfg.axis_scale.is_finite() && cfg.axis_scale > 0.0 {
            cfg.axis_scale.recip()
        } else {
            1.0 / 350.0
        };
        match report_id {
            0x01 if report.len() >= 13 => {
                if muted {
                    self.tx = 0.0;
                    self.ty = 0.0;
                    self.tz = 0.0;
                    self.rx = 0.0;
                    self.ry = 0.0;
                    self.rz = 0.0;
                } else {
                    self.tx = normalize_axis_fast(read_i16_le(report, 1), dz, inv_scale);
                    self.ty = normalize_axis_fast(read_i16_le(report, 3), dz, -inv_scale);
                    self.tz = normalize_axis_fast(read_i16_le(report, 5), dz, -inv_scale);
                    self.rx = normalize_axis_fast(read_i16_le(report, 7), dz, -inv_scale);
                    self.ry = normalize_axis_fast(read_i16_le(report, 9), dz, -inv_scale);
                    self.rz = normalize_axis_fast(read_i16_le(report, 11), dz, inv_scale);
                }
                Some(SpaceMouseReportKind::Combined6Dof)
            }
            0x01 if report.len() == 7 => {
                if muted {
                    self.tx = 0.0;
                    self.ty = 0.0;
                    self.tz = 0.0;
                } else {
                    self.tx = normalize_axis_fast(read_i16_le(report, 1), dz, inv_scale);
                    self.ty = normalize_axis_fast(read_i16_le(report, 3), dz, -inv_scale);
                    self.tz = normalize_axis_fast(read_i16_le(report, 5), dz, -inv_scale);
                }
                Some(SpaceMouseReportKind::Translation)
            }
            0x02 if report.len() >= 7 => {
                if muted {
                    self.rx = 0.0;
                    self.ry = 0.0;
                    self.rz = 0.0;
                } else {
                    self.rx = normalize_axis_fast(read_i16_le(report, 1), dz, -inv_scale);
                    self.ry = normalize_axis_fast(read_i16_le(report, 3), dz, -inv_scale);
                    self.rz = normalize_axis_fast(read_i16_le(report, 5), dz, inv_scale);
                }
                Some(SpaceMouseReportKind::Rotation)
            }
            0x03 if report.len() >= 2 => {
                let mut mask = 0u32;
                for (i, &b) in report[1..].iter().take(4).enumerate() {
                    mask |= u32::from(b) << (i * 8);
                }
                self.buttons = mask;
                Some(SpaceMouseReportKind::Buttons)
            }
            _ => None,
        }
    }
}

/// Build the SpaceNavigator blue LED Output Report (`[0x04, 0x01/0x00]`).
#[must_use]
pub const fn spacemouse_led_report(on: bool) -> [u8; 2] {
    [0x04, if on { 0x01 } else { 0x00 }]
}

#[inline]
fn read_i16_le(buf: &[u8], offset: usize) -> i16 {
    i16::from_le_bytes([buf[offset], buf[offset + 1]])
}

#[inline]
fn normalize_axis_fast(raw: i16, dz: i32, signed_inv_scale: f32) -> f32 {
    let val = i32::from(raw);
    if val.abs() <= dz {
        return 0.0;
    }
    ((val as f32) * signed_inv_scale).clamp(-1.0, 1.0)
}

// ============================================================================
// Plover HID Steno Decoder (Usage Page 0xFF50, Usage 0x4C56, Report ID 0x50)
// ============================================================================

/// Standard 64-key Plover HID steno key chart in big-endian (MSB-first) bit order (`bit 63` = `S1-`).
pub const PLOVER_STENO_KEY_CHART: [&str; 64] = [
    "S1-", "T-", "K-", "P-", "W-", "H-", "R-", "A-",
    "O-", "*1", "-E", "-U", "-F", "-R", "-P", "-B",
    "-L", "-G", "-T", "-S", "-D", "-Z", "#1", "S2-",
    "*2", "*3", "*4", "#2", "#3", "#4", "#5", "#6",
    "#7", "#8", "#9", "#A", "#B", "#C", "X1", "X2",
    "X3", "X4", "X5", "X6", "X7", "X8", "X9", "X10",
    "X11", "X12", "X13", "X14", "X15", "X16", "X17", "X18",
    "X19", "X20", "X21", "X22", "X23", "X24", "X25", "X26",
];

/// Delta emitted on each valid Plover HID Report `0x50`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PloverStenoUpdate {
    /// Currently held keys (big-endian bitmask: bit 63 = `S1-`, bit 0 = `X26`).
    pub held_mask: u64,
    /// Keys newly pressed in this report.
    pub pressed_mask: u64,
    /// Keys newly released in this report.
    pub released_mask: u64,
    /// Completed chord mask emitted when all keys return to 0 after a non-empty stroke.
    pub completed_chord: Option<u64>,
}

/// Stateful Plover HID steno chord tracker.
#[derive(Debug, Clone, Default)]
pub struct PloverStenoTracker {
    held_mask: u64,
    stroke_union: u64,
}

impl PloverStenoTracker {
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Clear held keys and partial stroke union (call on USB/BLE disconnect or dropped release).
    pub fn reset(&mut self) {
        self.held_mask = 0;
        self.stroke_union = 0;
    }

    /// Decode a raw Plover HID report (`report[0] == 0x50`, `len >= 9`).
    pub fn apply_report(&mut self, report: &[u8]) -> Option<PloverStenoUpdate> {
        if report.len() < 9 || report[0] != PLOVER_REPORT_ID {
            return None;
        }
        let next = u64::from_be_bytes([
            report[1], report[2], report[3], report[4], report[5], report[6], report[7], report[8],
        ]);
        let pressed_mask = next & !self.held_mask;
        let released_mask = self.held_mask & !next;
        self.held_mask = next;
        self.stroke_union |= next;

        let completed_chord = if next == 0 && self.stroke_union != 0 {
            let chord = self.stroke_union;
            self.stroke_union = 0;
            Some(chord)
        } else {
            None
        };

        Some(PloverStenoUpdate {
            held_mask: next,
            pressed_mask,
            released_mask,
            completed_chord,
        })
    }

    /// Convert a big-endian Plover HID bitmask into its ordered key names.
    #[must_use]
    pub fn keys_for_mask(mask: u64) -> Vec<&'static str> {
        let mut out = Vec::new();
        for (i, &name) in PLOVER_STENO_KEY_CHART.iter().enumerate() {
            if (mask >> (63 - i)) & 1 != 0 {
                out.push(name);
            }
        }
        out
    }
}

// ============================================================================
// USB HID Sensors Page 0x20 (Ambient Light 0x41 & Human Presence 0x11)
// ============================================================================

/// Decoded reading from a USB HID Sensors Page `0x20` Input Report.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum HidSensorReading {
    /// Ambient Light Sensor (`0x20/0x41`) Illuminance (`0x04D1`), in lux (physical-scaled).
    IlluminanceLux(f64),
    /// Biometric Human Presence (`0x20/0x11`) Presence flag (`0x04B1`).
    HumanPresence(bool),
}

/// Quantized ambient illuminance band emitted by [`HidSensorTracker`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AmbientBand {
    Dark,
    Dim,
    Bright,
}

/// Debounced edge transition emitted by [`HidSensorTracker`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HidSensorEdge {
    HumanPresence(bool),
    AmbientBand(AmbientBand),
}

/// Threshold & hysteresis configuration for [`HidSensorTracker`].
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct HidSensorConfig {
    /// Lux boundary between `Dark` and `Dim` (default `20.0`).
    pub dark_lux: f64,
    /// Lux boundary between `Dim` and `Bright` (default `150.0`).
    pub bright_lux: f64,
    /// Half-width Schmitt hysteresis deadband in lux (default `5.0`).
    pub hysteresis_lux: f64,
}

impl Default for HidSensorConfig {
    fn default() -> Self {
        Self {
            dark_lux: 20.0,
            bright_lux: 150.0,
            hysteresis_lux: 5.0,
        }
    }
}

impl HidSensorConfig {
    #[must_use]
    pub fn is_valid(&self) -> bool {
        self.dark_lux.is_finite()
            && self.bright_lux.is_finite()
            && self.hysteresis_lux.is_finite()
            && self.dark_lux >= 0.0
            && self.hysteresis_lux > 0.0
            && (self.dark_lux + self.hysteresis_lux) < (self.bright_lux - self.hysteresis_lux)
    }
}

/// Stateful hysteresis tracker for USB HID Sensor Page `0x20` streams so ambient lux jitter
/// near 20 lux or 150 lux never chatters on Neuron's `Trigger -> Action` spine.
#[derive(Debug, Clone)]
pub struct HidSensorTracker {
    cfg: HidSensorConfig,
    last_presence: Option<bool>,
    last_band: Option<AmbientBand>,
}

impl HidSensorTracker {
    #[must_use]
    pub fn new(cfg: HidSensorConfig) -> Self {
        let cfg = if cfg.is_valid() {
            cfg
        } else {
            HidSensorConfig::default()
        };
        Self {
            cfg,
            last_presence: None,
            last_band: None,
        }
    }

    pub fn update(&mut self, reading: HidSensorReading) -> Option<HidSensorEdge> {
        match reading {
            HidSensorReading::HumanPresence(present) => {
                if self.last_presence == Some(present) {
                    None
                } else {
                    self.last_presence = Some(present);
                    Some(HidSensorEdge::HumanPresence(present))
                }
            }
            HidSensorReading::IlluminanceLux(lux) => {
                if !lux.is_finite() || lux < 0.0 {
                    return None;
                }
                let h = self.cfg.hysteresis_lux;
                let next = match self.last_band {
                    None => {
                        if lux < self.cfg.dark_lux || (self.cfg.dark_lux == 0.0 && lux == 0.0) {
                            AmbientBand::Dark
                        } else if lux < self.cfg.bright_lux {
                            AmbientBand::Dim
                        } else {
                            AmbientBand::Bright
                        }
                    }
                    Some(AmbientBand::Dark) => {
                        if lux >= self.cfg.bright_lux + h {
                            AmbientBand::Bright
                        } else if lux >= self.cfg.dark_lux + h {
                            AmbientBand::Dim
                        } else {
                            AmbientBand::Dark
                        }
                    }
                    Some(AmbientBand::Dim) => {
                        let dark_enter = (self.cfg.dark_lux - h).max(0.0);
                        if lux < dark_enter || (dark_enter == 0.0 && lux == 0.0) {
                            AmbientBand::Dark
                        } else if lux >= self.cfg.bright_lux + h {
                            AmbientBand::Bright
                        } else {
                            AmbientBand::Dim
                        }
                    }
                    Some(AmbientBand::Bright) => {
                        let dark_enter = (self.cfg.dark_lux - h).max(0.0);
                        if lux < dark_enter || (dark_enter == 0.0 && lux == 0.0) {
                            AmbientBand::Dark
                        } else if lux < (self.cfg.bright_lux - h).max(0.0) {
                            AmbientBand::Dim
                        } else {
                            AmbientBand::Bright
                        }
                    }
                };
                if self.last_band == Some(next) {
                    None
                } else {
                    self.last_band = Some(next);
                    Some(HidSensorEdge::AmbientBand(next))
                }
            }
        }
    }
}

/// Extract supported HID Sensor Page `0x20` readings from an Input Report using its compiled map.
#[must_use]
pub fn decode_hid_sensor_report(
    map: &CompiledReportMap,
    report: &[u8],
) -> Vec<HidSensorReading> {
    let mut out = Vec::new();
    let report_id = if map.kind_uses_report_ids(ReportKind::Input) {
        match report.first() {
            Some(&id) => id,
            None => return out,
        }
    } else {
        0
    };
    let Some(fields) = map.fields.get(&(ReportKind::Input, report_id)) else {
        return out;
    };
    for field in fields {
        if field.constant || field.usage_page != USAGE_PAGE_SENSORS {
            continue;
        }
        match field.usage {
            USAGE_SENSOR_DATA_ILLUMINANCE => {
                let Some(raw_i32) = field.extract(report) else {
                    continue;
                };
                if field.null_state && field.is_null(raw_i32) {
                    continue;
                }
                let lux = if let Some(phys) = field.to_physical(raw_i32) {
                    phys
                } else {
                    let base = if field.signed {
                        f64::from(raw_i32)
                    } else {
                        let Some(raw_u32) = field.extract_u32(report) else {
                            continue;
                        };
                        f64::from(raw_u32)
                    };
                    base * 10.0_f64.powi(i32::from(field.unit_exponent))
                };
                if lux.is_finite() {
                    out.push(HidSensorReading::IlluminanceLux(lux));
                }
            }
            USAGE_SENSOR_DATA_HUMAN_PRESENCE => {
                if let Some(raw) = field.extract(report) {
                    if field.null_state && field.is_null(raw) {
                        continue;
                    }
                    out.push(HidSensorReading::HumanPresence(raw != 0));
                }
            }
            _ => {}
        }
    }
    out
}

// ============================================================================
// USB HID Radial Controller / Surface Dial (0x01/0x0E, HUTRR 72)
// ============================================================================

/// Decoded input snapshot from a HID Radial Controller (`0x01/0x0E`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RadialDialEvent {
    pub button_pressed: bool,
    pub rotation_delta: i32,
}

/// Decode a HID Radial Controller (`0x01/0x0E`) Input Report via its compiled report map.
#[must_use]
pub fn decode_radial_controller_report(
    map: &CompiledReportMap,
    report: &[u8],
) -> Option<RadialDialEvent> {
    let report_id = if map.kind_uses_report_ids(ReportKind::Input) {
        *report.first()?
    } else {
        0
    };
    let fields = map.fields.get(&(ReportKind::Input, report_id))?;
    let mut found_radial = false;
    let mut button_pressed = false;
    let mut rotation_delta = 0i32;

    for field in fields {
        if field.constant || field.top_usage != (USAGE_PAGE_GENERIC_DESKTOP, USAGE_RADIAL_CONTROLLER)
        {
            continue;
        }
        found_radial = true;
        if field.usage_page == USAGE_PAGE_BUTTON && field.usage == 0x0001 {
            if let Some(v) = field.extract(report) {
                if !(field.null_state && field.is_null(v)) {
                    button_pressed = v != 0;
                }
            }
        } else if field.usage_page == USAGE_PAGE_GENERIC_DESKTOP && field.usage == USAGE_DIAL {
            if let Some(v) = field.extract(report) {
                if !(field.null_state && field.is_null(v)) {
                    rotation_delta = v;
                }
            }
        }
    }

    found_radial.then_some(RadialDialEvent {
        button_pressed,
        rotation_delta,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn spacemouse_rel_to_abs_patches_both_legacy_and_newer_offsets() {
        let desc: Vec<u8> = vec![
            0x05, 0x01, 0x09, 0x08, 0xA1, 0x01, 0xA1, 0x00, 0x85, 0x01,
            0x16, 0xA2, 0xFE, 0x26, 0x5E, 0x01, 0x36, 0x88, 0xFA, 0x46, 0x78, 0x05, 0x55, 0x0C, 0x65, 0x11,
            0x09, 0x30, 0x09, 0x31, 0x09, 0x32, 0x75, 0x10, 0x95, 0x03, 0x81, 0x06,
            0xC0, 0xA1, 0x00, 0x85, 0x02,
            0x09, 0x33, 0x09, 0x34, 0x09, 0x35, 0x75, 0x10, 0x95, 0x03, 0x81, 0x06,
            0xC0, 0xC0,
        ];
        let patched = apply_descriptor_quirks(VID_LOGITECH_3DCONNEXION, 0xC626, &desc);
        assert_eq!(patched[37], 0x02);
        assert_eq!(patched[54], 0x02);

        let compiled = CompiledReportMap::from_descriptor(&patched);
        let id1 = compiled.fields.get(&(ReportKind::Input, 1)).map_or(&[][..], Vec::as_slice);
        assert_eq!(id1.len(), 3);
        assert!(id1.iter().all(|f| !f.relative));
    }

    #[test]
    fn elecom_huge_fixup_validates_prepatch_invariants() {
        let mut desc = vec![0u8; 40];
        desc[12] = 0x95;
        desc[13] = 0x05;
        desc[14] = 0x75;
        desc[15] = 0x01;
        desc[20] = 0x29;
        desc[21] = 0x05;
        desc[30] = 0x75;
        desc[31] = 0x03; // 5 + 3 == 8

        let patched = apply_descriptor_quirks(VID_ELECOM, 0x010C, &desc);
        assert_eq!(patched[13], 8);
        assert_eq!(patched[21], 8);
        assert_eq!(patched[31], 0);

        // Corrupt padding (5 + 4 != 8) must NOT be patched
        desc[31] = 0x04;
        assert!(matches!(
            apply_descriptor_quirks(VID_ELECOM, 0x010C, &desc),
            Cow::Borrowed(_)
        ));
    }

    #[test]
    fn spacemouse_deadzone_max_mutes_i16_min_and_rejects_truncated_combined() {
        let cfg = SpaceMouseConfig {
            deadzone: i16::MAX,
            axis_scale: 350.0,
        };
        let mut st = SpaceMouseState::default();
        let mut r1 = [0u8; 7];
        r1[0] = 0x01;
        r1[1..3].copy_from_slice(&i16::MIN.to_le_bytes());
        assert_eq!(st.apply_report(&r1, cfg), Some(SpaceMouseReportKind::Translation));
        assert_eq!(st.tx, 0.0);

        // Truncated combined report (length 10) must be rejected
        let trunc = [0x01u8; 10];
        assert_eq!(st.apply_report(&trunc, SpaceMouseConfig::default()), None);
    }

    #[test]
    fn plover_steno_big_endian_chord_tracking_and_reset() {
        let mut tracker = PloverStenoTracker::new();
        let r1 = [PLOVER_REPORT_ID, 0xC0, 0, 0, 0, 0, 0, 0, 0];
        let u1 = tracker.apply_report(&r1);
        assert!(u1.is_some());
        let u1 = u1.unwrap_or(PloverStenoUpdate {
            held_mask: 0,
            pressed_mask: 0,
            released_mask: 0,
            completed_chord: None,
        });
        assert_eq!(PloverStenoTracker::keys_for_mask(u1.pressed_mask), vec!["S1-", "T-"]);

        // Simulate disconnect reset mid-stroke -> subsequent release should NOT emit stale chord
        tracker.reset();
        let r_zero = [PLOVER_REPORT_ID, 0, 0, 0, 0, 0, 0, 0, 0];
        let u_after = tracker.apply_report(&r_zero);
        assert_eq!(u_after.and_then(|u| u.completed_chord), None);
    }

    #[test]
    fn hid_sensor_unsigned_32bit_illuminance_and_unit_exponent_do_not_sign_extend() {
        // Usage Page Sensors (0x20), Ambient Light (0x41), Illuminance (0x04D1), 32-bit unsigned,
        // Logical Min 0, Logical Max 0xFFFFFFFF (no Physical Min/Max), Unit Exponent -2 (0x0E)
        let desc: [u8; 32] = [
            0x05, 0x20,       // Usage Page (Sensors)
            0x09, 0x41,       // Usage (Ambient Light)
            0xA1, 0x01,       // Collection (Application)
            0x0A, 0xD1, 0x04, // Usage (Data Field: Illuminance 0x04D1)
            0x15, 0x00,       // Logical Minimum (0)
            0x27, 0xFF, 0xFF, 0xFF, 0xFF, // Logical Maximum (u32::MAX)
            0x55, 0x0E,       // Unit Exponent (-2)
            0x75, 0x20,       // Report Size (32)
            0x95, 0x01,       // Report Count (1)
            0x81, 0x02,       // Input (Data,Var,Abs)
            0xC0,             // End Collection
            0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
        ];
        let map = CompiledReportMap::from_descriptor(&desc[..25]);
        let val: u32 = 0x8000_0000; // > i32::MAX
        let readings = decode_hid_sensor_report(&map, &val.to_le_bytes());
        assert_eq!(readings.len(), 1);
        let HidSensorReading::IlluminanceLux(lux) = readings[0] else {
            assert_eq!(true, false, "expected IlluminanceLux");
            return;
        };
        assert!(lux > 0.0, "unsigned 32-bit illuminance must not sign-extend: {lux}");
        assert!((lux - (f64::from(val) * 0.01)).abs() < 1.0);
    }

    #[test]
    fn hid_sensor_dark_band_reachable_when_dark_lux_is_zero() {
        let mut tracker = HidSensorTracker::new(HidSensorConfig {
            dark_lux: 0.0,
            bright_lux: 100.0,
            hysteresis_lux: 5.0,
        });
        assert_eq!(
            tracker.update(HidSensorReading::IlluminanceLux(50.0)),
            Some(HidSensorEdge::AmbientBand(AmbientBand::Dim))
        );
        assert_eq!(
            tracker.update(HidSensorReading::IlluminanceLux(0.0)),
            Some(HidSensorEdge::AmbientBand(AmbientBand::Dark))
        );
    }
}
