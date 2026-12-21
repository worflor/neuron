// SPDX-FileCopyrightText: 2026 Woflo Labs
// SPDX-License-Identifier: GPL-3.0-or-later
// Additional permission: Neuron-Woflo exception; see repository-root LICENSE.md.

//! Protocol-agnostic universal device router (`UniversalDeviceRouter`) and stateful hotplug
//! reconciler (`UniversalSession`).
//!
//! Unifies descriptor-driven protocol classification (`CompiledReportMap` on Linux, `HIDP_CAPS`
//! fallback on Windows), multi-transport physical unit deduplication (`PhysicalUnitResolver`:
//! `WiredUsb > ProprietaryDongle > Bluetooth`), live `CapabilityBackend` attachment
//! (`OwnedHidppBackend`, `ViaBackend`, `LampArrayBackend`, `SimpleHapticsController`,
//! `RazerBackend`, `GenericHidBackend`), multi-slot Bolt/Unifying receiver expansion
//! (`SharedTransport`), and automatic OS/BLE battery fallback composition (`FallbackBatteryBackend`).

use std::collections::BTreeMap;
use std::rc::Rc;
use std::sync::Arc;

use anyhow::Result;

use crate::ble_hid::{PhysicalUnitResolver, ResolvedUnit, TransportLink, TransportLinkKind};
use crate::capability::{self, Store};
use crate::device::Device;
use crate::dpi_origin::Cause;
use crate::facet::{
    BatteryInfo, CapabilityBackend, DpiInfo, FallbackBatteryBackend, HardwareDescriptor,
    ZoneGeometry,
};
use crate::haptics_universal::SimpleHapticsController;
use crate::hidpp::{self, OwnedHidppBackend};
use crate::lamparray::LampArrayBackend;
use crate::transport::hid_schema::{CompiledReportMap, ReportKind};
use crate::transport::{FeatureLayout, Transport, WireLock};
use crate::via::ViaBackend;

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

impl DescriptorProbeHint {
    /// Higher score wins when selecting the primary control collection among sibling TLCs
    /// on the same physical device (prevents Mouse `0x01/0x02` from shadowing vendor control).
    #[must_use]
    pub const fn priority(self) -> u8 {
        match self {
            Self::LampArray => 60,
            Self::ViaVial => 50,
            Self::Hidpp20 => 45,
            Self::Razer => 40,
            Self::HidHaptics => 30,
            Self::GenericHid => 10,
        }
    }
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

/// Cross-platform classifier that uses [`classify_descriptor`] when a compiled HID 1.11 report
/// map is available (Linux `hidraw`), and falls back cleanly to Windows `HIDP_CAPS` shape
/// classification (`usage_page`, `usage`, `input_len`, `output_len`, `feature_len`) when
/// `report_map` is `None`.
#[must_use]
pub fn classify_candidate(candidate: &CandidateEndpoint) -> Vec<DescriptorProbeHint> {
    if candidate.report_map.is_some() {
        return classify_descriptor(
            candidate.link.vid,
            candidate.report_map.as_ref(),
            candidate.feature_len,
        );
    }
    let mut hints = Vec::new();
    let vid = candidate.link.vid;
    if candidate.usage_page == 0x0059 && candidate.usage == 0x01 && candidate.feature_len > 1 {
        hints.push(DescriptorProbeHint::LampArray);
    }
    if candidate.usage_page == 0xFF60
        && candidate.usage == 0x61
        && candidate.input_len == 33
        && candidate.output_len == 33
    {
        hints.push(DescriptorProbeHint::ViaVial);
    }
    if vid == VID_LOGITECH
        && candidate.usage_page == 0xFF00
        && (matches!(candidate.output_len, 7 | 20) || (64..=256).contains(&candidate.output_len))
        && matches!(candidate.input_len, 7 | 20 | 64)
    {
        hints.push(DescriptorProbeHint::Hidpp20);
    }
    if vid == VID_RAZER && candidate.feature_len == RAZER_FEATURE_LEN {
        hints.push(DescriptorProbeHint::Razer);
    }
    if candidate.usage_page == 0x000E
        && matches!(candidate.usage, 0x01 | 0x21)
        && candidate.output_len > 0
    {
        hints.push(DescriptorProbeHint::HidHaptics);
    }
    if hints.is_empty() {
        hints.push(DescriptorProbeHint::GenericHid);
    }
    hints
}

/// Single-threaded reference-counted [`Transport`] wrapper matching Neuron's `!Send` transport
/// ownership model, allowing one Bolt/Unifying receiver handle to back paired slots `1..=6`.
#[derive(Clone)]
pub struct SharedTransport(Rc<dyn Transport>);

impl SharedTransport {
    #[must_use]
    pub fn new(t: Box<dyn Transport>) -> Self {
        Self(Rc::from(t))
    }
}

impl Transport for SharedTransport {
    fn set_feature(&self, buf: &[u8]) -> Result<()> {
        self.0.set_feature(buf)
    }
    fn get_feature(&self, buf: &mut [u8]) -> Result<usize> {
        self.0.get_feature(buf)
    }
    fn write_output(&self, buf: &[u8]) -> Result<()> {
        self.0.write_output(buf)
    }
    fn read_input(&self, buf: &mut [u8], timeout_ms: u32) -> Result<usize> {
        self.0.read_input(buf, timeout_ms)
    }
    fn padded_input_reports(&self) -> bool {
        self.0.padded_input_reports()
    }
    fn input_report_max_len(&self) -> usize {
        self.0.input_report_max_len()
    }
    fn input_report_len(&self, report_id: u8) -> Option<usize> {
        self.0.input_report_len(report_id)
    }
    fn output_report_len(&self, report_id: u8) -> Option<usize> {
        self.0.output_report_len(report_id)
    }
    fn wire_lock(&self) -> Option<Arc<WireLock>> {
        self.0.wire_lock()
    }
    fn feature_layout(&self) -> Result<FeatureLayout> {
        self.0.feature_layout()
    }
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
        let actual = if self.0.def.has_command("polling2") {
            capability::set_polling_hz_hires(&self.0, u32::from(hz))?
        } else {
            capability::set_polling_hz(&self.0, u32::from(hz))?
        };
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

/// One candidate OS HID endpoint supplied to [`UniversalDeviceRouter::route`] or
/// [`UniversalSession::reconcile`].
#[derive(Debug, Clone)]
pub struct CandidateEndpoint {
    pub link: TransportLink,
    pub name: Option<String>,
    pub report_map: Option<CompiledReportMap>,
    pub usage_page: u16,
    pub usage: u16,
    pub input_len: u16,
    pub output_len: u16,
    pub feature_len: u16,
}

/// One deduplicated, probed physical peripheral owned by the universal spine.
pub struct ProbedDevice {
    pub unit: ResolvedUnit,
    pub hints: Vec<DescriptorProbeHint>,
    pub backend: Box<dyn CapabilityBackend>,
}

fn candidate_rank(c: &CandidateEndpoint) -> (u8, u16, u16) {
    let best_hint = classify_candidate(c)
        .into_iter()
        .map(DescriptorProbeHint::priority)
        .max()
        .unwrap_or(0);
    (best_hint, c.feature_len, c.output_len)
}

fn index_best_candidates(candidates: &[CandidateEndpoint]) -> BTreeMap<(u8, &str), &CandidateEndpoint> {
    let mut by_key: BTreeMap<(u8, &str), &CandidateEndpoint> = BTreeMap::new();
    for c in candidates {
        let key = (c.link.kind as u8, c.link.os_unit_key.as_str());
        match by_key.get(&key) {
            Some(prev) if candidate_rank(prev) >= candidate_rank(c) => {}
            _ => {
                by_key.insert(key, c);
            }
        }
    }
    by_key
}

/// Stateless orchestrator that deduplicates multi-transport endpoints via [`PhysicalUnitResolver`],
/// selects the highest-priority control collection per unit, classifies it via
/// [`classify_candidate`], invokes a protocol opener, falls back to [`GenericHidBackend`], and
/// automatically layers [`FallbackBatteryBackend`].
pub struct UniversalDeviceRouter;

impl UniversalDeviceRouter {
    pub fn route<F>(candidates: &[CandidateEndpoint], open_backend: F) -> Vec<ProbedDevice>
    where
        F: Fn(&CandidateEndpoint, &[DescriptorProbeHint]) -> Option<Box<dyn CapabilityBackend>>,
    {
        let by_key = index_best_candidates(candidates);
        let links: Vec<TransportLink> = by_key
            .iter()
            .map(|(&(kind_u8, unit_key), best)| {
                let mut link = best.link.clone();
                if link.os_battery.is_none() {
                    link.os_battery = candidates
                        .iter()
                        .filter(|c| c.link.kind as u8 == kind_u8 && c.link.os_unit_key == unit_key)
                        .find_map(|c| c.link.os_battery);
                }
                link
            })
            .collect();
        let resolved = PhysicalUnitResolver::resolve(&links);

        let mut out = Vec::with_capacity(resolved.len());
        for unit in resolved {
            let active_candidate = by_key
                .get(&(unit.active_link.kind as u8, unit.active_link.os_unit_key.as_str()))
                .copied();
            let hints = match active_candidate {
                Some(c) => classify_candidate(c),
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

    /// Standard live protocol opener for `route` / `UniversalSession::reconcile`.
    /// Probes LampArray, VIA/Vial, direct HID++ 2.0 (`0xFF`), or HUTRR 63 Haptics based on
    /// `hints` using caller-supplied transport opening.
    pub fn open_live_backend<O>(
        candidate: &CandidateEndpoint,
        hints: &[DescriptorProbeHint],
        open_transport: O,
    ) -> Option<Box<dyn CapabilityBackend>>
    where
        O: FnOnce(&CandidateEndpoint) -> Option<Box<dyn Transport>>,
    {
        if hints.contains(&DescriptorProbeHint::HidHaptics) {
            if let Some(map) = &candidate.report_map {
                if let Some(ctrl) = SimpleHapticsController::discover(map, candidate.name.clone()) {
                    return Some(Box::new(ctrl));
                }
            }
        }
        let needs_wire = hints.iter().any(|h| {
            matches!(
                h,
                DescriptorProbeHint::LampArray
                    | DescriptorProbeHint::ViaVial
                    | DescriptorProbeHint::Hidpp20
            )
        });
        if !needs_wire {
            return None;
        }
        let transport = open_transport(candidate)?;
        if hints.contains(&DescriptorProbeHint::LampArray) {
            if let Ok(b) = LampArrayBackend::from_transport(transport.as_ref(), candidate.name.clone())
            {
                return Some(Box::new(b));
            }
        }
        if hints.contains(&DescriptorProbeHint::ViaVial) {
            if let Some(b) = ViaBackend::from_transport(transport.as_ref(), candidate.name.clone())
            {
                return Some(Box::new(b));
            }
        }
        if hints.contains(&DescriptorProbeHint::Hidpp20) && !hidpp::is_receiver_pid(candidate.link.pid) {
            if let Some(features) = hidpp::enumerate_features(transport.as_ref(), 0xFF) {
                return Some(Box::new(OwnedHidppBackend {
                    transport,
                    index: 0xFF,
                    name: candidate.name.clone(),
                    features,
                    sensor: 0,
                }));
            }
        }
        None
    }

    /// Expand a single Bolt/Unifying/Lightspeed receiver transport into one [`ProbedDevice`] per
    /// active paired slot (`1..=6`), sharing the receiver handle safely via [`SharedTransport`].
    #[must_use]
    pub fn expand_hidpp_receiver(
        transport: Box<dyn Transport>,
        receiver_unit: &ResolvedUnit,
    ) -> Vec<ProbedDevice> {
        let shared = SharedTransport::new(transport);
        let slots = hidpp::enumerate_receiver_slots(&shared);
        let mut out = Vec::with_capacity(slots.len());
        for paired in slots {
            let Some(features) = paired.features else {
                continue;
            };
            let mut slot_unit = receiver_unit.clone();
            slot_unit.canonical_key =
                format!("hidpp-slot:{}:{}", receiver_unit.canonical_key, paired.slot);
            slot_unit.active_link.kind = TransportLinkKind::ProprietaryDongle;
            let raw: Box<dyn CapabilityBackend> = Box::new(OwnedHidppBackend {
                transport: Box::new(shared.clone()),
                index: paired.slot,
                name: paired.name,
                features,
                sensor: 0,
            });
            let backend = compose_with_os_battery(raw, &slot_unit);
            out.push(ProbedDevice {
                unit: slot_unit,
                hints: vec![DescriptorProbeHint::Hidpp20],
                backend,
            });
        }
        out
    }
}

/// Transport promotion/demotion event emitted by [`UniversalSession::reconcile`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PromotedDevice {
    pub canonical_key: String,
    pub previous_kind: TransportLinkKind,
    pub previous_os_unit_key: String,
    pub active_kind: TransportLinkKind,
    pub active_os_unit_key: String,
}

/// Deterministic delta returned by [`UniversalSession::reconcile`].
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct SessionDiff {
    pub added: Vec<String>,
    pub removed: Vec<String>,
    pub promoted: Vec<PromotedDevice>,
}

struct SessionEntry {
    unit: ResolvedUnit,
    hints: Vec<DescriptorProbeHint>,
    raw_backend: Box<dyn CapabilityBackend>,
}

/// Stateful hotplug session tracking deduplicated physical units across unplug/replug cycles.
///
/// - Unchanged active links keep their live backend open without re-probing hardware, while
///   refreshing `standby_links` and OS/BLE fallback battery readings.
/// - Changing the winning active link (e.g. USB unplug `WiredUsb -> ProprietaryDongle -> Bluetooth`,
///   or USB re-plug `Bluetooth -> WiredUsb`) re-opens cleanly and emits a [`PromotedDevice`] diff.
#[derive(Default)]
pub struct UniversalSession {
    entries: BTreeMap<String, SessionEntry>,
}

impl UniversalSession {
    pub fn reconcile<F>(&mut self, candidates: &[CandidateEndpoint], open_backend: F) -> SessionDiff
    where
        F: Fn(&CandidateEndpoint, &[DescriptorProbeHint]) -> Option<Box<dyn CapabilityBackend>>,
    {
        let by_key = index_best_candidates(candidates);
        let links: Vec<TransportLink> = by_key
            .iter()
            .map(|(&(kind_u8, unit_key), best)| {
                let mut link = best.link.clone();
                if link.os_battery.is_none() {
                    link.os_battery = candidates
                        .iter()
                        .filter(|c| c.link.kind as u8 == kind_u8 && c.link.os_unit_key == unit_key)
                        .find_map(|c| c.link.os_battery);
                }
                link
            })
            .collect();
        let resolved: BTreeMap<String, ResolvedUnit> = PhysicalUnitResolver::resolve(&links)
            .into_iter()
            .map(|u| (u.canonical_key.clone(), u))
            .collect();

        let mut diff = SessionDiff::default();

        // 1. Remove departed units
        let stale: Vec<String> = self
            .entries
            .keys()
            .filter(|k| !resolved.contains_key(*k))
            .cloned()
            .collect();
        for key in stale {
            self.entries.remove(&key);
            diff.removed.push(key);
        }

        // 2. Add new units or reconcile/promote existing units
        for (key, unit) in resolved {
            let active_candidate = by_key
                .get(&(unit.active_link.kind as u8, unit.active_link.os_unit_key.as_str()))
                .copied();

            if let Some(existing) = self.entries.get_mut(&key) {
                let hints = match active_candidate {
                    Some(c) => classify_candidate(c),
                    None => vec![DescriptorProbeHint::GenericHid],
                };
                let same_active = existing.unit.active_link.kind == unit.active_link.kind
                    && existing.unit.active_link.os_unit_key == unit.active_link.os_unit_key;
                if same_active && existing.hints == hints {
                    existing.unit = unit;
                    continue;
                }
                if !same_active {
                    diff.promoted.push(PromotedDevice {
                        canonical_key: key.clone(),
                        previous_kind: existing.unit.active_link.kind,
                        previous_os_unit_key: existing.unit.active_link.os_unit_key.clone(),
                        active_kind: unit.active_link.kind,
                        active_os_unit_key: unit.active_link.os_unit_key.clone(),
                    });
                }
                let raw_backend = active_candidate
                    .and_then(|c| open_backend(c, &hints))
                    .unwrap_or_else(|| {
                        Box::new(GenericHidBackend {
                            name: active_candidate.and_then(|c| c.name.clone()),
                            report_map: active_candidate.and_then(|c| c.report_map.clone()),
                            has_haptics: hints.contains(&DescriptorProbeHint::HidHaptics),
                        })
                    });
                existing.unit = unit;
                existing.hints = hints;
                existing.raw_backend = raw_backend;
            } else {
                let hints = match active_candidate {
                    Some(c) => classify_candidate(c),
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
                self.entries.insert(
                    key.clone(),
                    SessionEntry {
                        unit,
                        hints,
                        raw_backend,
                    },
                );
                diff.added.push(key);
            }
        }

        diff
    }

    #[must_use]
    pub fn len(&self) -> usize {
        self.entries.len()
    }

    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    #[must_use]
    pub fn unit(&self, canonical_key: &str) -> Option<&ResolvedUnit> {
        self.entries.get(canonical_key).map(|e| &e.unit)
    }

    #[must_use]
    pub fn hints(&self, canonical_key: &str) -> Option<&[DescriptorProbeHint]> {
        self.entries.get(canonical_key).map(|e| e.hints.as_slice())
    }

    /// Read battery for a managed unit: primary protocol battery first, then live OS/BLE fallback
    /// from the unit's current `active_link` or `standby_links`.
    #[must_use]
    pub fn read_battery(&self, canonical_key: &str) -> Option<BatteryInfo> {
        let entry = self.entries.get(canonical_key)?;
        entry
            .raw_backend
            .read_battery()
            .or_else(|| best_os_battery(&entry.unit))
    }

    #[must_use]
    pub fn backend(&self, canonical_key: &str) -> Option<&dyn CapabilityBackend> {
        self.entries.get(canonical_key).map(|e| e.raw_backend.as_ref())
    }
}
