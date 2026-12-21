// SPDX-FileCopyrightText: 2026 Woflo Labs
// SPDX-License-Identifier: GPL-3.0-or-later
// Additional permission: Neuron-Woflo exception; see repository-root LICENSE.md.

//! Universal USB-IF HID Power Device Class (`Usage Page 0x84` Power + `0x85` Battery System).
//!
//! Replaces vendor UPS daemons (APC PowerChute, CyberPower PowerPanel, Eaton UPS Companion,
//! Tripp Lite) with zero VID/PID tables by pre-resolving standard HUT 1.6 `BitField`s directly
//! from any UPS's compiled HID Report Descriptor (`CompiledReportMap`).

use crate::facet::{BatteryInfo, CapabilityBackend, HardwareDescriptor};
use crate::transport::hid_schema::{BitField, CompiledReportMap, ReportKind};
use crate::transport::Transport;

/// USB-IF HUT 1.6 Usage Pages & IDs for Power / Battery Systems.
pub const PAGE_POWER: u16 = 0x0084;
pub const PAGE_BATTERY: u16 = 0x0085;

pub const USAGE_POWER_UPS: u16 = 0x0004;
pub const USAGE_POWER_VOLTAGE: u16 = 0x0030;
pub const USAGE_POWER_PERCENT_LOAD: u16 = 0x0035;

pub const USAGE_BATT_BELOW_CAPACITY_LIMIT: u16 = 0x0042;
pub const USAGE_BATT_CHARGING: u16 = 0x0044;
pub const USAGE_BATT_DISCHARGING: u16 = 0x0045;
pub const USAGE_BATT_REMAINING_CAPACITY: u16 = 0x0066;
pub const USAGE_BATT_RUNTIME_TO_EMPTY: u16 = 0x0068;
pub const USAGE_BATT_AC_PRESENT: u16 = 0x00D0;

/// Live snapshot decoded from a USB HID Power/Battery UPS report.
#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub struct UpsSnapshot {
    pub ac_present: Option<bool>,
    pub charging: Option<bool>,
    pub discharging: Option<bool>,
    pub below_capacity_limit: Option<bool>,
    pub remaining_capacity_pct: Option<u8>,
    pub runtime_to_empty_raw: Option<u32>,
    pub percent_load: Option<u8>,
    pub voltage_volts: Option<f64>,
}

/// Edge-triggered UPS power transitions suitable for Neuron's `Trigger -> Action` spine.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum UpsPowerEdge {
    /// Utility AC lost — UPS switched to battery power.
    OnBattery,
    /// Utility AC restored.
    OnAcPower,
    /// UPS entered below-remaining-capacity-limit alarm.
    LowBattery,
    /// UPS cleared low-battery alarm.
    BatteryRestored,
}

/// Pre-resolved HUT 1.6 UPS field table (cold-path discovery, O(1) hot-path decoding).
#[derive(Debug, Clone)]
pub struct HidUpsParser {
    ac_present: Option<BitField>,
    charging: Option<BitField>,
    discharging: Option<BitField>,
    below_limit: Option<BitField>,
    remaining_capacity: Option<BitField>,
    runtime_to_empty: Option<BitField>,
    percent_load: Option<BitField>,
    voltage: Option<BitField>,
}

impl HidUpsParser {
    /// Discover a USB HID UPS (`0x84`/`0x85`) from any [`CompiledReportMap`].
    /// Returns `None` if no Power/Battery usages exist in the descriptor.
    #[must_use]
    pub fn discover(map: &CompiledReportMap) -> Option<Self> {
        let find = |page: u16, usage: u16| -> Option<BitField> {
            // Prefer Input reports (live interrupt updates), falling back to Feature reports.
            for kind in [ReportKind::Input, ReportKind::Feature] {
                for (&(k, _), fields) in &map.fields {
                    if k != kind {
                        continue;
                    }
                    if let Some(&f) = fields.iter().find(|f| f.usage_page == page && f.usage == usage) {
                        return Some(f);
                    }
                }
            }
            None
        };

        let parser = Self {
            ac_present: find(PAGE_BATTERY, USAGE_BATT_AC_PRESENT),
            charging: find(PAGE_BATTERY, USAGE_BATT_CHARGING),
            discharging: find(PAGE_BATTERY, USAGE_BATT_DISCHARGING),
            below_limit: find(PAGE_BATTERY, USAGE_BATT_BELOW_CAPACITY_LIMIT),
            remaining_capacity: find(PAGE_BATTERY, USAGE_BATT_REMAINING_CAPACITY),
            runtime_to_empty: find(PAGE_BATTERY, USAGE_BATT_RUNTIME_TO_EMPTY),
            percent_load: find(PAGE_POWER, USAGE_POWER_PERCENT_LOAD),
            voltage: find(PAGE_POWER, USAGE_POWER_VOLTAGE),
        };
        if parser.ac_present.is_none()
            && parser.remaining_capacity.is_none()
            && parser.charging.is_none()
            && parser.discharging.is_none()
            && parser.percent_load.is_none()
        {
            return None;
        }
        Some(parser)
    }

    /// Decode any matching fields present in `report` (Input or Feature) into `snap`.
    /// Enforces exact `f.report_id` matching so multiplexed UPS reports never cross-corrupt.
    pub fn apply_report(&self, kind: ReportKind, report: &[u8], snap: &mut UpsSnapshot) {
        let matches_report = |f: &BitField| -> bool {
            f.kind == kind && (f.report_id == 0 || report.first().copied() == Some(f.report_id))
        };
        let extract_bool = |opt: Option<BitField>| -> Option<bool> {
            let f = opt?;
            if !matches_report(&f) {
                return None;
            }
            Some(f.extract_u32(report)? != 0)
        };
        if let Some(v) = extract_bool(self.ac_present) {
            snap.ac_present = Some(v);
        }
        if let Some(v) = extract_bool(self.charging) {
            snap.charging = Some(v);
        }
        if let Some(v) = extract_bool(self.discharging) {
            snap.discharging = Some(v);
        }
        if let Some(v) = extract_bool(self.below_limit) {
            snap.below_capacity_limit = Some(v);
        }
        if let Some(f) = self.remaining_capacity.filter(matches_report) {
            if let Some(v) = f.extract_u32(report) {
                let pct = if f.logical_max > 100 && f.logical_max > f.logical_min {
                    let lo = f.logical_min.max(0) as u64;
                    let span = (f.logical_max as u64).saturating_sub(lo).max(1);
                    let scaled = (u64::from(v).saturating_sub(lo) * 100 + span / 2) / span;
                    scaled.min(100) as u8
                } else {
                    v.min(100) as u8
                };
                snap.remaining_capacity_pct = Some(pct);
            }
        }
        if let Some(f) = self.runtime_to_empty.filter(matches_report) {
            if let Some(v) = f.extract_u32(report) {
                snap.runtime_to_empty_raw = Some(v);
            }
        }
        if let Some(f) = self.percent_load.filter(matches_report) {
            if let Some(v) = f.extract_u32(report) {
                snap.percent_load = Some(v.min(100) as u8);
            }
        }
        if let Some(f) = self.voltage.filter(matches_report) {
            if let Some(raw) = f.extract(report) {
                snap.voltage_volts = f.to_physical(raw).or(Some(f64::from(raw)));
            }
        }
    }

    /// Report ID of the `RemainingCapacity` Feature report (if present) for on-demand polling.
    #[must_use]
    pub fn capacity_feature_report_id(&self) -> Option<u8> {
        self.remaining_capacity
            .filter(|f| f.kind == ReportKind::Feature)
            .map(|f| f.report_id)
    }

    /// Distinct `(report_id, min_wire_len)` pairs across all Feature-report fields
    /// (`remaining_capacity`, `charging`, `discharging`, `ac_present`, `voltage`) so APC/CyberPower/Eaton
    /// UPS units that split battery status across multiple Feature Report IDs are queried completely.
    #[must_use]
    pub fn distinct_feature_reports(&self) -> Vec<(u8, usize)> {
        let mut out: Vec<(u8, usize)> = Vec::new();
        for f in [
            self.remaining_capacity,
            self.charging,
            self.discharging,
            self.ac_present,
            self.voltage,
            self.below_limit,
            self.runtime_to_empty,
            self.percent_load,
        ]
        .into_iter()
        .flatten()
        {
            if f.kind != ReportKind::Feature {
                continue;
            }
            let min_bytes = ((f.bit_offset as usize) + (f.bit_size as usize)).div_ceil(8);
            let wire_len = min_bytes + usize::from(f.report_id != 0);
            if let Some(existing) = out.iter_mut().find(|(rid, _)| *rid == f.report_id) {
                existing.1 = existing.1.max(wire_len);
            } else {
                out.push((f.report_id, wire_len));
            }
        }
        out
    }
}

/// Edge-triggered UPS power state tracker (zero allocations).
#[derive(Debug, Clone, Default)]
pub struct UpsStateTracker {
    on_battery: Option<bool>,
    low_battery: Option<bool>,
}

impl UpsStateTracker {
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Update from a [`UpsSnapshot`] and invoke `emit` on any power/low-battery edge.
    pub fn update(&mut self, snap: &UpsSnapshot, mut emit: impl FnMut(UpsPowerEdge)) {
        let now_on_batt = match (snap.ac_present, snap.discharging) {
            (Some(ac), _) => Some(!ac),
            (None, Some(dis)) => Some(dis),
            (None, None) => None,
        };
        if let Some(now) = now_on_batt {
            if self.on_battery != Some(now) {
                self.on_battery = Some(now);
                emit(if now {
                    UpsPowerEdge::OnBattery
                } else {
                    UpsPowerEdge::OnAcPower
                });
            }
        }
        if let Some(low) = snap.below_capacity_limit {
            if self.low_battery != Some(low) {
                self.low_battery = Some(low);
                emit(if low {
                    UpsPowerEdge::LowBattery
                } else {
                    UpsPowerEdge::BatteryRestored
                });
            }
        }
    }
}

/// Live [`CapabilityBackend`] for any USB-IF HID Power/Battery UPS.
pub struct HidUpsBackend {
    pub name: Option<String>,
    parser: HidUpsParser,
    transport: Box<dyn Transport>,
}

impl HidUpsBackend {
    #[must_use]
    pub fn new(name: Option<String>, parser: HidUpsParser, transport: Box<dyn Transport>) -> Self {
        Self {
            name,
            parser,
            transport,
        }
    }
}

impl CapabilityBackend for HidUpsBackend {
    fn describe(&self) -> HardwareDescriptor {
        HardwareDescriptor {
            dialect: "hid-ups",
            name: self.name.clone(),
            capabilities: vec!["battery", "ups-power"],
            zones: Vec::new(),
        }
    }

    fn read_battery(&self) -> Option<BatteryInfo> {
        let reports = self.parser.distinct_feature_reports();
        if reports.is_empty() {
            return None;
        }
        let mut snap = UpsSnapshot::default();
        for (rid, min_len) in reports {
            let mut buf = vec![0u8; min_len.clamp(2, 64)];
            buf[0] = rid;
            if let Ok(n) = self.transport.get_feature(&mut buf) {
                if n > 0 {
                    self.parser.apply_report(ReportKind::Feature, &buf[..n], &mut snap);
                }
            }
        }
        let percent = snap.remaining_capacity_pct?;
        Some(BatteryInfo {
            percent,
            charging: snap.charging.unwrap_or(false),
            voltage_mv: snap
                .voltage_volts
                .filter(|v| *v > 0.0 && *v < 65.0)
                .map(|v| (v * 1000.0).round() as u16),
            source: "hid-ups",
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hid_ups_discovers_decodes_and_emits_power_edges() {
        // Minimal standard HID Power/Battery UPS descriptor (Report ID 1: AC/Charging/Discharging/Low + Capacity %)
        let desc: &[u8] = &[
            0x05, 0x84, // Usage Page (Power)
            0x09, 0x04, // Usage (UPS)
            0xA1, 0x01, // Collection (Application)
            0x85, 0x01, // Report ID 1
            0x05, 0x85, // Usage Page (Battery System)
            0x09, 0xD0, // AC Present
            0x09, 0x44, // Charging
            0x09, 0x45, // Discharging
            0x09, 0x42, // Below Remaining Capacity Limit
            0x15, 0x00, 0x25, 0x01, 0x75, 0x01, 0x95, 0x04, 0x81, 0x02,
            0x75, 0x04, 0x95, 0x01, 0x81, 0x03, // 4 bits padding
            0x09, 0x66, // Remaining Capacity (%)
            0x15, 0x00, 0x25, 0x64, 0x75, 0x08, 0x95, 0x01, 0x81, 0x02,
            0xC0,
        ];
        let map = CompiledReportMap::from_descriptor(desc);
        let parser = HidUpsParser::discover(&map).expect("ups parser");
        let mut snap = UpsSnapshot::default();
        let mut tracker = UpsStateTracker::new();

        // On AC + charging, 98%
        parser.apply_report(ReportKind::Input, &[0x01, 0b0000_0011, 98], &mut snap);
        assert_eq!(snap.ac_present, Some(true));
        assert_eq!(snap.charging, Some(true));
        assert_eq!(snap.remaining_capacity_pct, Some(98));
        let mut edges = Vec::new();
        tracker.update(&snap, |e| edges.push(e));
        assert_eq!(edges, vec![UpsPowerEdge::OnAcPower, UpsPowerEdge::BatteryRestored]);

        // Power outage: AC lost, discharging, low battery!
        edges.clear();
        parser.apply_report(ReportKind::Input, &[0x01, 0b0000_1100, 12], &mut snap);
        tracker.update(&snap, |e| edges.push(e));
        assert_eq!(edges, vec![UpsPowerEdge::OnBattery, UpsPowerEdge::LowBattery]);
    }
}
