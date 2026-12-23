// SPDX-FileCopyrightText: 2026 Woflo Labs
// SPDX-License-Identifier: GPL-3.0-or-later
// Additional permission: Neuron-Woflo exception; see repository-root LICENSE.md.

//! Universal USB-IF HID Digitizer / Pen Tablet (`Usage Page 0x0D`).
//!
//! Replaces Wacom Center, Huion Tablet Driver, and XP-Pen Pentablet for pen input, barrel/eraser
//! buttons, tilt, pressure curves, and active-area affine mapping using zero VID/PID tables over
//! Neuron's compiled HID 1.11 [`CompiledReportMap`].

use crate::transport::hid_schema::{BitField, CompiledReportMap, ReportKind};

pub const PAGE_GENERIC_DESKTOP: u16 = 0x0001;
pub const PAGE_DIGITIZER: u16 = 0x000D;

pub const USAGE_GD_X: u16 = 0x0030;
pub const USAGE_GD_Y: u16 = 0x0031;

pub const USAGE_DIG_DIGITIZER: u16 = 0x0001;
pub const USAGE_DIG_PEN: u16 = 0x0002;
pub const USAGE_DIG_TOUCH_SCREEN: u16 = 0x0004;
pub const USAGE_DIG_STYLUS: u16 = 0x0020;
pub const USAGE_DIG_TIP_PRESSURE: u16 = 0x0030;
pub const USAGE_DIG_IN_RANGE: u16 = 0x0032;
pub const USAGE_DIG_INVERT: u16 = 0x003C;
pub const USAGE_DIG_X_TILT: u16 = 0x003D;
pub const USAGE_DIG_Y_TILT: u16 = 0x003E;
pub const USAGE_DIG_TWIST: u16 = 0x0041;
pub const USAGE_DIG_TIP_SWITCH: u16 = 0x0042;
pub const USAGE_DIG_BARREL_SWITCH: u16 = 0x0044;
pub const USAGE_DIG_ERASER: u16 = 0x0045;
pub const USAGE_DIG_SECONDARY_BARREL: u16 = 0x005A;

/// Pre-resolved O(1) bitfield offsets for a USB HID Digitizer / Pen Tablet report.
#[derive(Debug, Clone)]
pub struct DigitizerFieldMap {
    pub report_id: u8,
    pub x: Option<BitField>,
    pub y: Option<BitField>,
    pub tip_pressure: Option<BitField>,
    pub x_tilt: Option<BitField>,
    pub y_tilt: Option<BitField>,
    pub twist: Option<BitField>,
    pub in_range: Option<BitField>,
    pub tip_switch: Option<BitField>,
    pub barrel_switch: Option<BitField>,
    pub secondary_barrel: Option<BitField>,
    pub eraser: Option<BitField>,
    pub invert: Option<BitField>,
}

impl DigitizerFieldMap {
    /// Discover a pen/digitizer Input report from any compiled HID 1.11 report map.
    #[must_use]
    pub fn from_report_map(map: &CompiledReportMap) -> Option<Self> {
        for (&(kind, report_id), fields) in &map.fields {
            if kind != ReportKind::Input {
                continue;
            }
            let is_dig = fields.iter().any(|f| {
                f.top_usage.0 == PAGE_DIGITIZER
                    && matches!(f.top_usage.1, USAGE_DIG_DIGITIZER | USAGE_DIG_PEN | USAGE_DIG_STYLUS)
            });
            if !is_dig {
                continue;
            }
            let find = |page: u16, usage: u16| -> Option<BitField> {
                fields.iter().find(|f| f.usage_page == page && f.usage == usage).cloned()
            };
            return Some(Self {
                report_id,
                x: find(PAGE_GENERIC_DESKTOP, USAGE_GD_X),
                y: find(PAGE_GENERIC_DESKTOP, USAGE_GD_Y),
                tip_pressure: find(PAGE_DIGITIZER, USAGE_DIG_TIP_PRESSURE),
                x_tilt: find(PAGE_DIGITIZER, USAGE_DIG_X_TILT),
                y_tilt: find(PAGE_DIGITIZER, USAGE_DIG_Y_TILT),
                twist: find(PAGE_DIGITIZER, USAGE_DIG_TWIST),
                in_range: find(PAGE_DIGITIZER, USAGE_DIG_IN_RANGE),
                tip_switch: find(PAGE_DIGITIZER, USAGE_DIG_TIP_SWITCH),
                barrel_switch: find(PAGE_DIGITIZER, USAGE_DIG_BARREL_SWITCH),
                secondary_barrel: find(PAGE_DIGITIZER, USAGE_DIG_SECONDARY_BARREL),
                eraser: find(PAGE_DIGITIZER, USAGE_DIG_ERASER),
                invert: find(PAGE_DIGITIZER, USAGE_DIG_INVERT),
            });
        }
        None
    }

    /// Decode a raw HID Input report into a normalized [`DigitizerSample`].
    #[must_use]
    pub fn decode(&self, raw: &[u8]) -> Option<DigitizerSample> {
        if self.report_id != 0 && raw.first().copied() != Some(self.report_id) {
            return None;
        }
        let payload = raw;

        let norm_field = |bf: &Option<BitField>| -> Option<f32> {
            let f = bf.as_ref()?;
            let v = if f.signed {
                f64::from(f.extract(payload)?)
            } else {
                f64::from(f.extract_u32(payload)?)
            };
            let lo = f.logical_min as f64;
            let span = (f.logical_max as f64) - lo;
            if span <= 0.0 {
                return Some(0.0);
            }
            Some((((v - lo) / span).clamp(0.0, 1.0)) as f32)
        };
        let bool_field = |bf: &Option<BitField>| -> bool {
            bf.as_ref()
                .and_then(|f| f.extract_u32(payload))
                .is_some_and(|v| v != 0)
        };

        Some(DigitizerSample {
            x_norm: norm_field(&self.x).unwrap_or(0.0),
            y_norm: norm_field(&self.y).unwrap_or(0.0),
            pressure_norm: norm_field(&self.tip_pressure).unwrap_or(0.0),
            x_tilt_deg: self.x_tilt.as_ref().and_then(|f| f.extract(payload)),
            y_tilt_deg: self.y_tilt.as_ref().and_then(|f| f.extract(payload)),
            in_range: bool_field(&self.in_range),
            tip: bool_field(&self.tip_switch),
            barrel: bool_field(&self.barrel_switch),
            secondary_barrel: bool_field(&self.secondary_barrel),
            eraser: bool_field(&self.eraser),
            invert: bool_field(&self.invert),
        })
    }
}

/// Decoded single-frame pen tablet state.
#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub struct DigitizerSample {
    pub x_norm: f32,
    pub y_norm: f32,
    pub pressure_norm: f32,
    pub x_tilt_deg: Option<i32>,
    pub y_tilt_deg: Option<i32>,
    pub in_range: bool,
    pub tip: bool,
    pub barrel: bool,
    pub secondary_barrel: bool,
    pub eraser: bool,
    pub invert: bool,
}

/// Tablet rotation in 90-degree clockwise steps (supports left-handed mode).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum TabletRotation {
    #[default]
    Deg0,
    Deg90,
    Deg180,
    Deg270,
}

/// Active-area affine transform mapping a normalized tablet crop onto a normalized screen region.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct ActiveAreaMap {
    pub tablet_x_min: f32,
    pub tablet_x_max: f32,
    pub tablet_y_min: f32,
    pub tablet_y_max: f32,
    pub screen_x_min: f32,
    pub screen_x_max: f32,
    pub screen_y_min: f32,
    pub screen_y_max: f32,
    pub rotation: TabletRotation,
}

impl Default for ActiveAreaMap {
    fn default() -> Self {
        Self {
            tablet_x_min: 0.0,
            tablet_x_max: 1.0,
            tablet_y_min: 0.0,
            tablet_y_max: 1.0,
            screen_x_min: 0.0,
            screen_x_max: 1.0,
            screen_y_min: 0.0,
            screen_y_max: 1.0,
            rotation: TabletRotation::Deg0,
        }
    }
}

impl ActiveAreaMap {
    /// Map raw normalized tablet `(x, y)` through rotation and active-area crop into screen `(x, y)`.
    #[must_use]
    pub fn map_point(&self, raw_x: f32, raw_y: f32) -> (f32, f32) {
        let rx = raw_x.clamp(0.0, 1.0);
        let ry = raw_y.clamp(0.0, 1.0);
        let (x, y) = match self.rotation {
            TabletRotation::Deg0 => (rx, ry),
            TabletRotation::Deg90 => (1.0 - ry, rx),
            TabletRotation::Deg180 => (1.0 - rx, 1.0 - ry),
            TabletRotation::Deg270 => (ry, 1.0 - rx),
        };
        let tx_span = (self.tablet_x_max - self.tablet_x_min).max(1e-6);
        let ty_span = (self.tablet_y_max - self.tablet_y_min).max(1e-6);
        let ux = ((x - self.tablet_x_min) / tx_span).clamp(0.0, 1.0);
        let uy = ((y - self.tablet_y_min) / ty_span).clamp(0.0, 1.0);
        (
            self.screen_x_min + ux * (self.screen_x_max - self.screen_x_min),
            self.screen_y_min + uy * (self.screen_y_max - self.screen_y_min),
        )
    }
}

/// Monotonic tip-pressure deadzone + gamma transfer curve.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct PressureCurve {
    pub deadzone: f32,
    pub gamma: f32,
}

impl Default for PressureCurve {
    fn default() -> Self {
        Self { deadzone: 0.02, gamma: 1.0 }
    }
}

impl PressureCurve {
    #[must_use]
    pub fn apply(&self, raw_pressure: f32) -> f32 {
        let dz = self.deadzone.clamp(0.0, 0.95);
        let p = raw_pressure.clamp(0.0, 1.0);
        if p <= dz {
            return 0.0;
        }
        let rescaled = (p - dz) / (1.0 - dz);
        let g = if self.gamma.is_finite() && self.gamma > 0.05 { self.gamma } else { 1.0 };
        rescaled.powf(g).clamp(0.0, 1.0)
    }
}

/// Edge-triggered pen tablet events for Neuron's `Trigger -> Action` spine.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DigitizerEdge {
    PenEnter,
    PenLeave,
    TipDown,
    TipUp,
    BarrelDown,
    BarrelUp,
    SecondaryBarrelDown,
    SecondaryBarrelUp,
    EraserDown,
    EraserUp,
}

/// Stateful edge detector for pen proximity, tip, barrel, and eraser switches.
#[derive(Debug, Default, Clone, Copy)]
pub struct DigitizerStateTracker {
    prev: DigitizerSample,
}

impl DigitizerStateTracker {
    pub fn update(&mut self, next: DigitizerSample, out: &mut Vec<DigitizerEdge>) {
        out.clear();
        if !self.prev.in_range && next.in_range {
            out.push(DigitizerEdge::PenEnter);
        } else if self.prev.in_range && !next.in_range {
            out.push(DigitizerEdge::PenLeave);
        }
        if !self.prev.tip && next.tip {
            out.push(DigitizerEdge::TipDown);
        } else if self.prev.tip && !next.tip {
            out.push(DigitizerEdge::TipUp);
        }
        if !self.prev.barrel && next.barrel {
            out.push(DigitizerEdge::BarrelDown);
        } else if self.prev.barrel && !next.barrel {
            out.push(DigitizerEdge::BarrelUp);
        }
        if !self.prev.secondary_barrel && next.secondary_barrel {
            out.push(DigitizerEdge::SecondaryBarrelDown);
        } else if self.prev.secondary_barrel && !next.secondary_barrel {
            out.push(DigitizerEdge::SecondaryBarrelUp);
        }
        if !self.prev.eraser && next.eraser {
            out.push(DigitizerEdge::EraserDown);
        } else if self.prev.eraser && !next.eraser {
            out.push(DigitizerEdge::EraserUp);
        }
        self.prev = next;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hid_digitizer_decodes_pen_report_maps_active_area_and_emits_edges() {
        // Minimal standard USB-IF HUT 1.6 Pen Digitizer descriptor (Report ID 2):
        // Byte 0: Report ID (2)
        // Byte 1: Tip(0), Barrel(1), Eraser(2), Invert(3), InRange(4), 3b pad
        // Bytes 2..4: X (u16 LE, 0..=20000)
        // Bytes 4..6: Y (u16 LE, 0..=12000)
        // Bytes 6..8: TipPressure (u16 LE, 0..=8191)
        let desc: &[u8] = &[
            0x05, 0x0D, // Usage Page (Digitizer)
            0x09, 0x02, // Usage (Pen)
            0xA1, 0x01, // Collection (Application)
            0x85, 0x02, //   Report ID (2)
            0x09, 0x42, //   Usage (Tip Switch)
            0x09, 0x44, //   Usage (Barrel Switch)
            0x09, 0x45, //   Usage (Eraser)
            0x09, 0x3C, //   Usage (Invert)
            0x09, 0x32, //   Usage (In Range)
            0x15, 0x00, 0x25, 0x01, 0x75, 0x01, 0x95, 0x05, 0x81, 0x02,
            0x75, 0x03, 0x95, 0x01, 0x81, 0x03, // 3-bit padding
            0x05, 0x01, //   Usage Page (Generic Desktop)
            0x09, 0x30, //   Usage (X)
            0x15, 0x00, 0x26, 0x20, 0x4E, 0x75, 0x10, 0x95, 0x01, 0x81, 0x02, // 0..20000
            0x09, 0x31, //   Usage (Y)
            0x15, 0x00, 0x26, 0xE0, 0x2E, 0x75, 0x10, 0x95, 0x01, 0x81, 0x02, // 0..12000
            0x05, 0x0D, //   Usage Page (Digitizer)
            0x09, 0x30, //   Usage (Tip Pressure)
            0x15, 0x00, 0x26, 0xFF, 0x1F, 0x75, 0x10, 0x95, 0x01, 0x81, 0x02, // 0..8191
            0xC0,
        ];
        let map = CompiledReportMap::from_descriptor(desc);
        let dig = DigitizerFieldMap::from_report_map(&map).unwrap();

        // Pen enters with Tip + Barrel pressed at center (10000, 6000), half pressure (4096)
        let report = [0x02, 0b0001_0011, 0x10, 0x27, 0x70, 0x17, 0x00, 0x10];
        let sample = dig.decode(&report).unwrap();
        assert!(sample.in_range && sample.tip && sample.barrel && !sample.eraser);
        assert!((sample.x_norm - 0.5).abs() < 1e-3);
        assert!((sample.y_norm - 0.5).abs() < 1e-3);
        assert!((sample.pressure_norm - 0.5).abs() < 1e-3);

        // Active-area crop: map tablet center [0.25..0.75] onto right-half monitor [0.5..1.0]
        let area = ActiveAreaMap {
            tablet_x_min: 0.25,
            tablet_x_max: 0.75,
            tablet_y_min: 0.25,
            tablet_y_max: 0.75,
            screen_x_min: 0.5,
            screen_x_max: 1.0,
            screen_y_min: 0.0,
            screen_y_max: 1.0,
            rotation: TabletRotation::Deg180,
        };
        let (sx, sy) = area.map_point(sample.x_norm, sample.y_norm);
        assert!((sx - 0.75).abs() < 1e-3);
        assert!((sy - 0.5).abs() < 1e-3);

        let curve = PressureCurve { deadzone: 0.05, gamma: 2.0 };
        assert_eq!(curve.apply(0.04), 0.0);
        assert!(curve.apply(0.5) > 0.2 && curve.apply(0.5) < 0.25);

        let mut tracker = DigitizerStateTracker::default();
        let mut edges = Vec::new();
        tracker.update(sample, &mut edges);
        assert_eq!(edges, vec![DigitizerEdge::PenEnter, DigitizerEdge::TipDown, DigitizerEdge::BarrelDown]);
    }
}
