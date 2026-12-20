// SPDX-FileCopyrightText: 2026 Woflo Labs
// SPDX-License-Identifier: GPL-3.0-or-later
// Additional permission: Neuron-Woflo exception; see repository-root LICENSE.md.

//! Protocol-agnostic universal device router (`UniversalDeviceRouter`).
//!
//! Unifies descriptor-driven protocol classification (`CompiledReportMap`), multi-transport
//! physical unit deduplication (`PhysicalUnitResolver`: `WiredUsb > ProprietaryDongle > Bluetooth`),
//! live `CapabilityBackend` attachment (`OwnedHidppBackend`, `ViaBackend`, `LampArrayBackend`,
//! `RazerBackend`, `GenericHidBackend`), and automatic OS/BLE battery fallback composition
//! (`FallbackBatteryBackend`) without hardcoded PID tables.

use std::collections::BTreeMap;

use anyhow::Result;

use crate::ble_hid::{PhysicalUnitResolver, ResolvedUnit, TransportLink};
use crate::capability;
use crate::device::Device;
use crate::dpi_origin::Cause;
use crate::facet::{
    BatteryInfo, CapabilityBackend, DpiInfo, FallbackBatteryBackend, HardwareDescriptor,
    ZoneGeometry,
};
use crate::capability::Store;
use crate::transport::hid_schema::{CompiledReportMap, ReportKind};

const VID_LOGITECH: u16 = 0x046D;
const VID_RAZER: u16 = 0x1532;
const RAZER_FEATURE_LEN: u16 = 91;

/// Pure descriptor + transport-shape classification hints (zero PID tables).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum DescriptorProbeHint {
    /// USB-IF HUTRR 84 LampArray (`Usage Page 0x59, Usage 0x01`).
    LampArray,
    /// QMK VIA / Vial Raw HID (`Usage Page 0xFF60`, 32-byte Input + 32-byte Output).
    ViaVial,
    /// Logitech HID++ 2.0 (`VID 0x046D` + `Usage Page 0xFF00` with report IDs `0x10`/`0x11`).
    Hidpp20,
    /// Razer 90-byte feature report (`VID 0x1532`, `feature_len == 91`).
    Razer,
    /// USB-IF HUTRR 63 Haptics (`Page 0x0E`, `ManualTrigger 0x21`) or PID Rumble (`Page 0x0F`, `0x70`).
    HidHaptics,
    /// Standard self-describing USB HID 1.11 / BLE HOGP peripheral.
    GenericHid,
}

/// Classify a HID interface from its compiled USB HID 1.11 report descriptor and basic
/// transport envelope (`vid`, `feature_len`) with zero hardcoded PID tables.
///
/// Safety invariant: Razer `0xFF00` pipes (`VID 0x1532`) are NEVER classified as `Hidpp20`,
/// preventing cross-protocol frame leakage.
#[must_use]
pub fn classify_descriptor(
    vid: u16,
    map: Option<&CompiledReportMap>,
    feature_len: u16,
) -> Vec<DescriptorProbeHint> {
    let mut hints = Vec::new();
    if let Some(m) = map {
        let has_lamparray = m
            .fields
            .values()
            .flatten()
            .any(|f| f.top_usage == (0x59, 0x01));
        if has_lamparray {
            hints.push(DescriptorProbeHint::LampArray);
        }

        let has_via = m
            .vendor_pipes
            .iter()
            .any(|p| p.usage_page == 0xFF60 && p.input_bytes == 32 && p.output_bytes == 32);
        if has_via {
            hints.push(DescriptorProbeHint::ViaVial);
        }

        // Guard HID++ 2.0 with Logitech VID so Razer 0xFF00 vendor pipes never receive HID++ pings.
        let has_hidpp = vid == VID_LOGITECH
            && m.vendor_pipes.iter().any(|p| {
                p.usage_page == 0xFF00
                    && matches!(p.report_id, 0x10 | 0x11)
                    && p.output_bytes >= 6
                    && p.input_bytes >= 6
            });
        if has_hidpp {
            hints.push(DescriptorProbeHint::Hidpp20);
        }

        let has_haptics = m
            .fields
            .iter()
            .filter(|((kind, _), _)| *kind == ReportKind::Output)
            .flat_map(|(_, fields)| fields.iter())
            .any(|f| {
                !f.constant
                    && ((f.usage_page == 0x0E && f.usage == 0x21)
                        || (f.usage_page == 0x0F && f.usage == 0x70))
            });
        if has_haptics {
            hints.push(DescriptorProbeHint::HidHaptics);
        }
    }

    if vid == VID_RAZER && feature_len == RAZER_FEATURE_LEN {
        hints.push(DescriptorProbeHint::Razer);
    }

    if hints.is_empty() {
        hints.push(DescriptorProbeHint::GenericHid);
    }
    hints
}

/// Owned [`CapabilityBackend`] adapter wrapping a standard [`CompiledReportMap`] for any
/// descriptor-driven USB HID 1.11 or BLE HOGP device that does not speak a vendor control dialect.
pub struct GenericHidBackend {
    pub name: Option<String>,
    pub report_map: Option<CompiledReportMap>,
    pub has_haptics: bool,
}

impl CapabilityBackend for GenericHidBackend {
    fn describe(&self) -> HardwareDescriptor {
        let mut capabilities = Vec::new();
        if let Some(m) = &self.report_map {
            if m.fields.keys().any(|(k, _)| *k == ReportKind::Input) {
                capabilities.push("hid-input");
            }
            if m.fields.keys().any(|(k, _)| *k == ReportKind::Output) {
                capabilities.push("hid-output");
            }
            if m.fields.keys().any(|(k, _)| *k == ReportKind::Feature) {
                capabilities.push("hid-feature");
            }
        }
        if self.has_haptics {
            capabilities.push("hid-haptics");
        }
        HardwareDescriptor {
            dialect: "hid-generic",
            name: self.name.clone(),
            capabilities,
            zones: Vec::new(),
        }
    }
}

/// Thin [`CapabilityBackend`] adapter over Neuron's existing Razer [`Device`] handle.
pub struct RazerBackend(pub Device);

impl CapabilityBackend for RazerBackend {
    fn describe(&self) -> HardwareDescriptor {
        let mut capabilities = Vec::new();
        if self.0.def.has_command("battery") {
            capabilities.push("battery");
        }
        if self.0.def.has_command("dpi") {
            capabilities.push("dpi");
        }
        if self.0.def.has_command("polling") || self.0.def.has_command("polling2") {
            capabilities.push("polling");
        }
        let mut zones = Vec::new();
        if let Some(light) = &self.0.def.lighting {
            capabilities.push("lighting");
            if light.rows > 0 && light.cols > 0 {
                zones.push(ZoneGeometry::Matrix {
                    rows: u16::from(light.rows),
                    cols: u16::from(light.cols),
                });
            }
        }
        HardwareDescriptor {
            dialect: "razer",
            name: Some(self.0.def.name.clone()),
            capabilities,
            zones,
        }
    }

    fn read_battery(&self) -> Option<BatteryInfo> {
        let percent = capability::battery_percent(&self.0).ok()?;
        let charging = capability::charging(&self.0).unwrap_or(false);
        Some(BatteryInfo {
            percent,
            charging,
            voltage_mv: None,
            source: "razer_report",
        })
    }

    fn read_dpi(&self) -> Option<DpiInfo> {
        let (x, y) = capability::dpi(&self.0).ok()?;
        Some(DpiInfo {
            x,
            y,
            default_x: None,
            default_y: None,
            stages: Vec::new(),
        })
    }

    fn write_dpi(&self, x: u16, y: u16) -> Result<DpiInfo> {
        capability::set_dpi(&self.0, x, y, Store::Volatile, Cause::Momentary)?;
        let (rx, ry) = capability::dpi(&self.0)?;
        Ok(DpiInfo {
            x: rx,
            y: ry,
            default_x: None,
            default_y: None,
            stages: Vec::new(),
        })
    }

    fn read_polling_hz(&self) -> Option<u16> {
        let hz = capability::polling_rate_hz_hires(&self.0)
            .or_else(|| capability::polling_rate_hz(&self.0).ok())?;
        u16::try_from(hz).ok()
    }

    fn write_polling_hz(&self, hz: u16) -> Result<u16> {
        let actual = capability::set_polling_hz(&self.0, u32::from(hz))?;
        Ok(u16::try_from(actual).unwrap_or(hz))
    }
}

/// Boxed `CapabilityBackend` wrapper so `FallbackBatteryBackend<Box<dyn CapabilityBackend>>`
/// composes over any dynamic backend without monomorphization explosion.
struct BoxedBackend(Box<dyn CapabilityBackend>);

impl CapabilityBackend for BoxedBackend {
    fn describe(&self) -> HardwareDescriptor {
        self.0.describe()
    }
    fn read_battery(&self) -> Option<BatteryInfo> {
        self.0.read_battery()
    }
    fn read_dpi(&self) -> Option<DpiInfo> {
        self.0.read_dpi()
    }
    fn write_dpi(&self, x: u16, y: u16) -> Result<DpiInfo> {
        self.0.write_dpi(x, y)
    }
    fn read_polling_hz(&self) -> Option<u16> {
        self.0.read_polling_hz()
    }
    fn write_polling_hz(&self, hz: u16) -> Result<u16> {
        self.0.write_polling_hz(hz)
    }
}

/// Select the best OS/BLE fallback battery reading across a resolved physical unit:
/// active link first, then any standby link (e.g., dual-mode mouse plugged into USB/dongle
/// while BlueZ/sysfs still reports battery on its Bluetooth link).
#[must_use]
pub fn best_os_battery(unit: &ResolvedUnit) -> Option<BatteryInfo> {
    unit.active_link
        .os_battery
        .or_else(|| unit.standby_links.iter().find_map(|l| l.os_battery))
}

/// Wrap any dynamic [`CapabilityBackend`] in [`FallbackBatteryBackend`] using the best OS/BLE
/// battery available on `unit`. Primary protocol battery always takes precedence.
#[must_use]
pub fn compose_with_os_battery(
    inner: Box<dyn CapabilityBackend>,
    unit: &ResolvedUnit,
) -> Box<dyn CapabilityBackend> {
    Box::new(FallbackBatteryBackend {
        inner: BoxedBackend(inner),
        fallback_battery: best_os_battery(unit),
    })
}

/// One candidate OS HID endpoint supplied to [`UniversalDeviceRouter::route`].
#[derive(Debug, Clone)]
pub struct CandidateEndpoint {
    pub link: TransportLink,
    pub name: Option<String>,
    pub report_map: Option<CompiledReportMap>,
    pub feature_len: u16,
}

/// One deduplicated, probed physical peripheral owned by the universal spine.
pub struct ProbedDevice {
    pub unit: ResolvedUnit,
    pub hints: Vec<DescriptorProbeHint>,
    pub backend: Box<dyn CapabilityBackend>,
}

/// Stateless orchestrator that deduplicates multi-transport endpoints via [`PhysicalUnitResolver`],
/// classifies each elected active link via [`classify_descriptor`], invokes a protocol opener,
/// falls back to [`GenericHidBackend`], and automatically layers [`FallbackBatteryBackend`].
pub struct UniversalDeviceRouter;

impl UniversalDeviceRouter {
    pub fn route<F>(candidates: &[CandidateEndpoint], open_backend: F) -> Vec<ProbedDevice>
    where
        F: Fn(&CandidateEndpoint, &[DescriptorProbeHint]) -> Option<Box<dyn CapabilityBackend>>,
    {
        let links: Vec<TransportLink> = candidates.iter().map(|c| c.link.clone()).collect();
        let resolved = PhysicalUnitResolver::resolve(&links);

        // Index candidates by (kind, os_unit_key) so we retrieve the exact winning endpoint metadata.
        let mut by_key: BTreeMap<(u8, &str), &CandidateEndpoint> = BTreeMap::new();
        for c in candidates {
            by_key.entry((c.link.kind as u8, c.link.os_unit_key.as_str())).or_insert(c);
        }

        let mut out = Vec::with_capacity(resolved.len());
        for unit in resolved {
            let active_candidate = by_key
                .get(&(unit.active_link.kind as u8, unit.active_link.os_unit_key.as_str()))
                .copied();
            let hints = match active_candidate {
                Some(c) => classify_descriptor(c.link.vid, c.report_map.as_ref(), c.feature_len),
                None => vec![DescriptorProbeHint::GenericHid],
            };
            let raw_backend = active_candidate
                .and_then(|c| open_backend(c, &hints))
                .unwrap_or_else(|| {
                    Box::new(GenericHidBackend {
                        name: active_candidate.and_then(|c| c.name.clone()),
                        report_map: active_candidate.and_then(|c| c.report_map.clone()),
                        has_haptics: hints.contains(&DescriptorProbeHint::HidHaptics),
                    })
                });
            let backend = compose_with_os_battery(raw_backend, &unit);
            out.push(ProbedDevice {
                unit,
                hints,
                backend,
            });
        }
        out
    }
}
