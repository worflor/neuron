// SPDX-FileCopyrightText: 2026 Woflo Labs
// SPDX-License-Identifier: GPL-3.0-or-later
// Additional permission: Neuron-Woflo exception; see repository-root LICENSE.md.

//! Protocol-agnostic universal device router (`UniversalDeviceRouter`) and stateful hotplug
//! reconciler (`UniversalSession`).
//!
//! Unifies descriptor-driven protocol classification (`CompiledReportMap` on Linux, `HIDP_CAPS`
//! fallback on Windows), multi-transport physical unit deduplication (`PhysicalUnitResolver`:
//! `WiredUsb > ProprietaryDongle > Bluetooth`), live `CapabilityBackend` attachment
//! (`OwnedHidppBackend`, `ViaBackend`, `LampArrayBackend`, `HallEffectBackend`,
//! `StreamDeckBackend`, `DualSenseBackend`, `StatusBeaconBackend`, `SimpleHapticsController`,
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
};
use crate::dualsense::{self, DualSenseBackend, DualSenseBus};
use crate::fringe_hid::{
    USAGE_MULTI_AXIS_CONTROLLER, USAGE_PAGE_GENERIC_DESKTOP, USAGE_PAGE_PLOVER_STENO,
    USAGE_PAGE_SENSORS, USAGE_PLOVER_STENO, USAGE_RADIAL_CONTROLLER, USAGE_SENSOR_AMBIENT_LIGHT,
    USAGE_SENSOR_HUMAN_PRESENCE,
};
use crate::hall_effect::{
    self, HallEffectBackend, HallEffectProtocol, USAGE_PAGE_WOOTING_ANALOG_V1,
    USAGE_PAGE_WOOTING_ANALOG_V2, USAGE_PAGE_WOOTING_ARM_CFG,
};
use crate::haptics_universal::SimpleHapticsController;
use crate::hidpp::{self, OwnedHidppBackend};
use crate::lamparray::LampArrayBackend;
use crate::status_beacon::{BeaconKind, StatusBeaconBackend};
use crate::streamdeck::{StreamDeckBackend, StreamDeckModel};
use crate::transport::hid_schema::{CompiledReportMap, ReportKind};
use crate::transport::research::{self, ReportKind as MetaReportKind};
use crate::transport::{FeatureLayout, Transport, WireLock};
use crate::via::ViaBackend;

use crate::dialect::{
    AUDIO_FEATURE_LEN, AUDIO_USAGE, AUDIO_USAGE_PAGE, RAZER_FEATURE_LEN, RAZER_VID as VID_RAZER,
};
use crate::hidpp::HIDPP_VID as VID_LOGITECH;

/// Pure descriptor + transport-shape classification hints (zero PID tables).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum DescriptorProbeHint {
    /// USB-IF HUTRR 84 LampArray (`Usage Page 0x59, Usage 0x01`).
    LampArray,
    /// QMK VIA / Vial Raw HID (`Usage Page 0xFF60`, 32-byte Input + 32-byte Output).
    ViaVial,
    /// Logitech HID++ 2.0 (`VID 0x046D` + `Usage Page 0xFF00` with report IDs `0x10`/`0x11`).
    Hidpp20,
    /// Hall-Effect analog keyboard (Wooting `0xFF53`/`0xFF54`/`0xFF55` or Keychron HE `0xFF60`).
    HallEffect,
    /// Razer 90-byte feature report (`VID 0x1532`, `feature_len == 91`).
    Razer,
    /// Razer audio-peripheral Consumer-Control feature pipe (`VID 0x1532`, `0x000C/0x0001`, 64B).
    RazerAudio,
    /// USB-IF HUTRR 63 Haptics (`Page 0x0E`, `ManualTrigger 0x21`) or PID Rumble (`Page 0x0F`, `0x70`).
    HidHaptics,
    /// Sony DualSense / DualSense Edge (`0x054C:0x0CE6` / `0x0DF2`) adaptive triggers & lightbar.
    DualSense,
    /// Elgato Stream Deck family (`VID 0x0FD9`: Mini, Original/V2, MK.2, XL, Plus, Neo, Pedal).
    StreamDeck,
    /// USB HID desk status beacons (`blink(1)`, Luxafor Flag, Kuando Busylight).
    StatusBeacon,
    /// Plover HID Steno (`Usage Page 0xFF50, Usage 0x4C56`, Report ID `0x50`).
    PloverSteno,
    /// 6-DoF Multi-Axis Controller (`0x01/0x08`, e.g. 3Dconnexion SpaceMouse).
    MultiAxis,
    /// HID Radial Controller / Surface Dial (`0x01/0x0E`, HUTRR 72).
    RadialController,
    /// USB HID Sensors Page `0x20` (Ambient Light `0x41`, Human Presence `0x11`).
    HidSensor,
    /// USB-IF HID Power Device / UPS (`Usage Page 0x84` Power + `0x85` Battery System).
    HidUps,
    /// USB-IF HID Telephony (`Usage Page 0x0B`) & LED (`0x08`) headset / speakerphone.
    HidTelephony,
    /// USB-IF HID Digitizer / Pen Tablet (`Usage Page 0x0D`: Pen, Stylus, Digitizer).
    HidDigitizer,
    /// USB-IF HID Braille Display (`Usage Page 0x41` / HUTRR 78).
    HidBraille,
    /// Logitech / Saitek Pro Flight Panel (`0x06A3:0x0D67`/`0x0D06`/`0x0D05`).
    FlightPanel,
    SpeedEditor,
    NzxtHue2,
    HyperXWireless,
    AsusRogWireless,
    Co2Mini,
    DctRelay,
    DelcomIndicator,
    /// P.I. Engineering X-keys programmable keypad (`VID 0x05F3`).
    XKeys,
    /// USB-IF HID POS Barcode / QR Scanner (`Usage Page 0x8C`, `Usage 0x02`).
    PosScanner,
    /// CH57x / WCH budget programmable macro pads (`VID 0x1189` / `0x514C`, `0xFF00` Report ID `0x03`).
    Ch57xMacroPad,
    /// Compx 17-byte `0x08` wireless gaming mice (`VID 0x3554`/`0x3710`/`0x373B`, `0xFF02:0x0002`).
    CompxMouse,
    /// Corsair Bragi unified Slipstream/USB protocol (`VID 0x1B1C`, `0xFF42:0x0001`).
    CorsairBragi,
    /// SteelSeries Aerox/Prime/Rival vendor HID (`VID 0x1038`, `0xFFC0:0x0001`).
    SteelSeries,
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
            Self::HallEffect => 52,
            Self::ViaVial => 50,
            Self::Hidpp20 => 45,
            Self::Razer => 40,
            Self::RazerAudio => 39,
            Self::CorsairBragi => 39,
            Self::SteelSeries => 39,
            Self::CompxMouse => 39,
            Self::Ch57xMacroPad => 39,
            Self::StreamDeck => 38,
            Self::DualSense => 36,
            Self::StatusBeacon => 34,
            Self::HidHaptics => 30,
            Self::PloverSteno => 28,
            Self::MultiAxis => 26,
            Self::RadialController => 24,
            Self::HidSensor => 22,
            Self::HidUps => 25,
            Self::HidTelephony => 25,
            Self::HidDigitizer => 27,
            Self::HidBraille => 27,
            Self::FlightPanel => 35,
            Self::SpeedEditor => 38,
            Self::NzxtHue2 => 39,
            Self::HyperXWireless => 39,
            Self::AsusRogWireless => 39,
            Self::Co2Mini => 33,
            Self::DctRelay => 33,
            Self::DelcomIndicator => 33,
            Self::XKeys => 37,
            Self::PosScanner => 29,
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

        let has_wooting_he = m.vendor_pipes.iter().any(|p| {
            matches!(
                p.usage_page,
                USAGE_PAGE_WOOTING_ANALOG_V2 | USAGE_PAGE_WOOTING_ANALOG_V1 | USAGE_PAGE_WOOTING_ARM_CFG
            )
        });
        if has_wooting_he {
            hints.push(DescriptorProbeHint::HallEffect);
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

        let has_plover = m
            .fields
            .values()
            .flatten()
            .any(|f| f.top_usage == (USAGE_PAGE_PLOVER_STENO, USAGE_PLOVER_STENO)
                || f.parent_usage == (USAGE_PAGE_PLOVER_STENO, USAGE_PLOVER_STENO))
            || m.vendor_pipes
                .iter()
                .any(|p| p.usage_page == USAGE_PAGE_PLOVER_STENO);
        if has_plover {
            hints.push(DescriptorProbeHint::PloverSteno);
        }

        let has_multiaxis = m
            .fields
            .values()
            .flatten()
            .any(|f| f.top_usage == (USAGE_PAGE_GENERIC_DESKTOP, USAGE_MULTI_AXIS_CONTROLLER));
        if has_multiaxis {
            hints.push(DescriptorProbeHint::MultiAxis);
        }

        let has_radial = m
            .fields
            .values()
            .flatten()
            .any(|f| f.top_usage == (USAGE_PAGE_GENERIC_DESKTOP, USAGE_RADIAL_CONTROLLER));
        if has_radial {
            hints.push(DescriptorProbeHint::RadialController);
        }

        let has_sensor = m.fields.values().flatten().any(|f| {
            f.top_usage == (USAGE_PAGE_SENSORS, USAGE_SENSOR_AMBIENT_LIGHT)
                || f.top_usage == (USAGE_PAGE_SENSORS, USAGE_SENSOR_HUMAN_PRESENCE)
        });
        if has_sensor {
            hints.push(DescriptorProbeHint::HidSensor);
        }

        let has_ups = m.fields.values().flatten().any(|f| {
            f.top_usage == (crate::hid_ups::PAGE_POWER, crate::hid_ups::USAGE_POWER_UPS)
                || f.usage_page == crate::hid_ups::PAGE_POWER
                || f.usage_page == crate::hid_ups::PAGE_BATTERY
        });
        if has_ups {
            hints.push(DescriptorProbeHint::HidUps);
        }

        let has_telephony = m.fields.values().flatten().any(|f| {
            f.top_usage.0 == crate::hid_telephony::PAGE_TELEPHONY
                && matches!(
                    f.top_usage.1,
                    crate::hid_telephony::USAGE_TEL_PHONE
                        | crate::hid_telephony::USAGE_TEL_HEADSET
                )
        });
        if has_telephony {
            hints.push(DescriptorProbeHint::HidTelephony);
        }

        let has_digitizer = m.fields.values().flatten().any(|f| {
            f.top_usage.0 == crate::hid_digitizer::PAGE_DIGITIZER
                && matches!(
                    f.top_usage.1,
                    crate::hid_digitizer::USAGE_DIG_DIGITIZER
                        | crate::hid_digitizer::USAGE_DIG_PEN
                        | crate::hid_digitizer::USAGE_DIG_STYLUS
                )
        });
        if has_digitizer {
            hints.push(DescriptorProbeHint::HidDigitizer);
        }

        let has_braille = m.fields.values().flatten().any(|f| {
            f.top_usage == (crate::corp_desk::PAGE_BRAILLE, crate::corp_desk::USAGE_BRAILLE_DISPLAY)
                || f.usage_page == crate::corp_desk::PAGE_BRAILLE
        });
        if has_braille {
            hints.push(DescriptorProbeHint::HidBraille);
        }

        let has_pos_scanner = m.fields.values().flatten().any(|f| {
            f.top_usage == (crate::hid_pos_scanner::PAGE_POS_SCANNER, crate::hid_pos_scanner::USAGE_POS_BARCODE_SCANNER)
                || f.usage_page == crate::hid_pos_scanner::PAGE_POS_SCANNER
        });
        if has_pos_scanner {
            hints.push(DescriptorProbeHint::PosScanner);
        }
    }

    if vid == VID_RAZER && feature_len == RAZER_FEATURE_LEN {
        hints.push(DescriptorProbeHint::Razer);
    } else if vid == VID_RAZER
        && feature_len == AUDIO_FEATURE_LEN
        && map.is_some_and(|m| {
            m.fields
                .values()
                .flatten()
                .any(|f| f.top_usage == (AUDIO_USAGE_PAGE, AUDIO_USAGE))
        })
    {
        hints.push(DescriptorProbeHint::RazerAudio);
    }

    if hints.is_empty() {
        hints.push(DescriptorProbeHint::GenericHid);
    }
    hints
}

/// Origin of the normalized HID schema inspected for a peripheral.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SchemaSource {
    /// Full USB HID 1.11 raw report descriptor compiled into bit-exact offsets.
    RawDescriptorMap,
    /// Windows userspace `HidP_*` preparsed caps, usages, report IDs, and link collections
    /// (zero kernel driver; exact bit offsets are omitted unless probed separately).
    WindowsHidParser,
    /// Top-level `HIDP_CAPS` usage pair and report byte lengths only.
    CapsOnly,
}

impl SchemaSource {
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::RawDescriptorMap => "raw-map",
            Self::WindowsHidParser => "windows-hidp",
            Self::CapsOnly => "caps-only",
        }
    }
}

/// Walk `meta.links` up to the enclosing top-level Application collection (bounded against cycles).
fn hid_meta_top_usage(meta: &research::Metadata, link_idx: u16) -> (u16, u16) {
    let mut cur = usize::from(link_idx);
    for _ in 0..32 {
        let Some(node) = meta.links.get(cur) else {
            return (0, 0);
        };
        let parent = usize::from(node.parent);
        if parent == cur || parent >= meta.links.len() || cur == 0 {
            return (node.usage_page, node.usage);
        }
        cur = parent;
    }
    (0, 0)
}

/// Classify a Windows `HidP_*` preparsed capability snapshot (`HidP_GetButtonCaps`,
/// `HidP_GetValueCaps`, `HidP_GetLinkCollectionNodes`) without raw descriptor bytes or kernel I/O.
fn classify_windows_metadata(
    vid: u16,
    meta: &research::Metadata,
    input_len: u16,
    output_len: u16,
    feature_len: u16,
) -> Vec<DescriptorProbeHint> {
    let mut hints = Vec::new();
    let mut has_lamparray = false;
    let mut has_via = false;
    let mut has_wooting_he = false;
    let mut has_hidpp = false;
    let mut has_haptics = false;
    let mut has_plover = false;
    let mut has_multiaxis = false;
    let mut has_radial = false;
    let mut has_sensor = false;
    let mut has_ups = false;
    let mut has_telephony = false;
    let mut has_digitizer = false;
    let mut has_braille = false;
    let mut has_pos_scanner = false;
    let mut has_razer_audio = false;

    for f in &meta.fields {
        let top = hid_meta_top_usage(meta, f.link_collection);
        let parent = meta
            .links
            .get(usize::from(f.link_collection))
            .map_or((0, 0), |l| (l.usage_page, l.usage));
        let is_const = (f.bit_field & 0x01) != 0;

        if top == (0x59, 0x01) {
            has_lamparray = true;
        }
        if f.usage_page == 0xFF60 && input_len == 33 && output_len == 33 {
            has_via = true;
        }
        if matches!(
            f.usage_page,
            USAGE_PAGE_WOOTING_ANALOG_V2 | USAGE_PAGE_WOOTING_ANALOG_V1 | USAGE_PAGE_WOOTING_ARM_CFG
        ) {
            has_wooting_he = true;
        }
        // Keep HID++ 2.0 gated on Logitech VID so Razer 0xFF00 pipes never receive HID++ pings.
        if vid == VID_LOGITECH
            && f.usage_page == 0xFF00
            && matches!(f.report_id, 0x10 | 0x11)
            && output_len >= 7
            && input_len >= 7
        {
            has_hidpp = true;
        }
        if f.kind == MetaReportKind::Output
            && !is_const
            && ((f.usage_page == 0x0E && f.usage_min <= 0x21 && 0x21 <= f.usage_max)
                || (f.usage_page == 0x0F && f.usage_min <= 0x70 && 0x70 <= f.usage_max))
        {
            has_haptics = true;
        }
        if top == (USAGE_PAGE_PLOVER_STENO, USAGE_PLOVER_STENO)
            || parent == (USAGE_PAGE_PLOVER_STENO, USAGE_PLOVER_STENO)
            || f.usage_page == USAGE_PAGE_PLOVER_STENO
        {
            has_plover = true;
        }
        if top == (USAGE_PAGE_GENERIC_DESKTOP, USAGE_MULTI_AXIS_CONTROLLER) {
            has_multiaxis = true;
        }
        if top == (USAGE_PAGE_GENERIC_DESKTOP, USAGE_RADIAL_CONTROLLER) {
            has_radial = true;
        }
        if top == (USAGE_PAGE_SENSORS, USAGE_SENSOR_AMBIENT_LIGHT)
            || top == (USAGE_PAGE_SENSORS, USAGE_SENSOR_HUMAN_PRESENCE)
        {
            has_sensor = true;
        }
        if top == (crate::hid_ups::PAGE_POWER, crate::hid_ups::USAGE_POWER_UPS)
            || f.usage_page == crate::hid_ups::PAGE_POWER
            || f.usage_page == crate::hid_ups::PAGE_BATTERY
        {
            has_ups = true;
        }
        if top.0 == crate::hid_telephony::PAGE_TELEPHONY
            && matches!(
                top.1,
                crate::hid_telephony::USAGE_TEL_PHONE | crate::hid_telephony::USAGE_TEL_HEADSET
            )
        {
            has_telephony = true;
        }
        if top.0 == crate::hid_digitizer::PAGE_DIGITIZER
            && matches!(
                top.1,
                crate::hid_digitizer::USAGE_DIG_DIGITIZER
                    | crate::hid_digitizer::USAGE_DIG_PEN
                    | crate::hid_digitizer::USAGE_DIG_STYLUS
            )
        {
            has_digitizer = true;
        }
        if top == (crate::corp_desk::PAGE_BRAILLE, crate::corp_desk::USAGE_BRAILLE_DISPLAY)
            || f.usage_page == crate::corp_desk::PAGE_BRAILLE
        {
            has_braille = true;
        }
        if top == (crate::hid_pos_scanner::PAGE_POS_SCANNER, crate::hid_pos_scanner::USAGE_POS_BARCODE_SCANNER)
            || f.usage_page == crate::hid_pos_scanner::PAGE_POS_SCANNER
        {
            has_pos_scanner = true;
        }
        if top == (AUDIO_USAGE_PAGE, AUDIO_USAGE) {
            has_razer_audio = true;
        }
    }

    // Even when a collection exposes no button/value caps, check root link nodes for top usage.
    for node in &meta.links {
        if node.usage_page == 0x59 && node.usage == 0x01 {
            has_lamparray = true;
        }
        if node.usage_page == AUDIO_USAGE_PAGE && node.usage == AUDIO_USAGE {
            has_razer_audio = true;
        }
    }

    for (present, hint) in [
        (has_lamparray, DescriptorProbeHint::LampArray),
        (has_via, DescriptorProbeHint::ViaVial),
        (has_wooting_he, DescriptorProbeHint::HallEffect),
        (has_hidpp, DescriptorProbeHint::Hidpp20),
        (has_haptics, DescriptorProbeHint::HidHaptics),
        (has_plover, DescriptorProbeHint::PloverSteno),
        (has_multiaxis, DescriptorProbeHint::MultiAxis),
        (has_radial, DescriptorProbeHint::RadialController),
        (has_sensor, DescriptorProbeHint::HidSensor),
        (has_ups, DescriptorProbeHint::HidUps),
        (has_telephony, DescriptorProbeHint::HidTelephony),
        (has_digitizer, DescriptorProbeHint::HidDigitizer),
        (has_braille, DescriptorProbeHint::HidBraille),
        (has_pos_scanner, DescriptorProbeHint::PosScanner),
    ] {
        if present {
            hints.push(hint);
        }
    }
    if vid == VID_RAZER && feature_len == RAZER_FEATURE_LEN {
        hints.push(DescriptorProbeHint::Razer);
    } else if vid == VID_RAZER && feature_len == AUDIO_FEATURE_LEN && has_razer_audio {
        hints.push(DescriptorProbeHint::RazerAudio);
    }
    hints
}

/// Cross-platform classifier that uses [`classify_descriptor`] when a compiled HID 1.11 report
/// map is available (Linux `hidraw`), [`classify_windows_metadata`] when Windows `HidP_*`
/// preparsed data is available, and `HIDP_CAPS` shape fallback otherwise.
#[must_use]
pub fn classify_candidate(candidate: &CandidateEndpoint) -> Vec<DescriptorProbeHint> {
    let vid = candidate.link.vid;
    let pid = candidate.link.pid;
    let mut hints = if candidate.report_map.is_some() {
        classify_descriptor(vid, candidate.report_map.as_ref(), candidate.feature_len)
    } else if let Some(meta) = candidate.hid_meta.as_ref() {
        classify_windows_metadata(
            vid,
            meta,
            candidate.input_len,
            candidate.output_len,
            candidate.feature_len,
        )
    } else {
        Vec::new()
    };

    // Gate VID/PID-based hints on interface/descriptor shape so sibling audio/consumer
    // interfaces on composite USB devices are never misclassified as control pipes.
    let dualsense_shape = candidate.output_len >= 48
        || (candidate.usage_page == USAGE_PAGE_GENERIC_DESKTOP && candidate.usage == 0x05)
        || candidate.report_map.as_ref().is_some_and(|m| {
            m.fields
                .values()
                .flatten()
                .any(|f| f.top_usage == (USAGE_PAGE_GENERIC_DESKTOP, 0x05))
                || m.fields.contains_key(&(ReportKind::Output, dualsense::DUALSENSE_USB_REPORT_ID))
                || m.fields.contains_key(&(ReportKind::Output, dualsense::DUALSENSE_BT_REPORT_ID))
        })
        || candidate.hid_meta.as_ref().is_some_and(|m| {
            m.fields.iter().any(|f| {
                hid_meta_top_usage(m, f.link_collection) == (USAGE_PAGE_GENERIC_DESKTOP, 0x05)
                    || (f.kind == MetaReportKind::Output
                        && matches!(
                            f.report_id,
                            dualsense::DUALSENSE_USB_REPORT_ID | dualsense::DUALSENSE_BT_REPORT_ID
                        ))
            })
        });
    if (((vid == hall_effect::VID_WOOTING || hall_effect::is_wooting(vid, pid))
        && matches!(
            candidate.usage_page,
            USAGE_PAGE_WOOTING_ANALOG_V2 | USAGE_PAGE_WOOTING_ANALOG_V1 | USAGE_PAGE_WOOTING_ARM_CFG
        ))
        || (matches!(vid, hall_effect::VID_KEYCHRON | hall_effect::VID_LEMOKEY)
            && candidate.usage_page == 0xFF60)
        || (hall_effect::is_razer_analog(vid, pid)
            && candidate.usage_page == USAGE_PAGE_GENERIC_DESKTOP
            && candidate.usage == 0x0000))
        && !hints.contains(&DescriptorProbeHint::HallEffect)
    {
        hints.push(DescriptorProbeHint::HallEffect);
    }

    if dualsense::is_dualsense(vid, pid)
        && dualsense_shape
        && !hints.contains(&DescriptorProbeHint::DualSense)
    {
        hints.push(DescriptorProbeHint::DualSense);
    }

    if let Some(model) = StreamDeckModel::from_vid_pid(vid, pid) {
        let sd_shape = candidate.usage_page == 0x000C
            || candidate.usage_page >= 0xFF00
            || candidate.output_len >= 1024
            || candidate.feature_len >= 17
            || (matches!(model, StreamDeckModel::Pedal) && candidate.input_len >= 7);
        if sd_shape && !hints.contains(&DescriptorProbeHint::StreamDeck) {
            hints.push(DescriptorProbeHint::StreamDeck);
        }
    }

    if crate::budget_peripherals::is_ch57x_macropad(vid, pid)
        && candidate.usage_page == 0xFF00
        && !hints.contains(&DescriptorProbeHint::Ch57xMacroPad)
    {
        hints.push(DescriptorProbeHint::Ch57xMacroPad);
    }

    if crate::budget_peripherals::is_compx_mouse_vid(vid)
        && candidate.usage_page == 0xFF02
        && !hints.contains(&DescriptorProbeHint::CompxMouse)
    {
        hints.push(DescriptorProbeHint::CompxMouse);
    }

    if vid == crate::budget_peripherals::VID_CORSAIR
        && candidate.usage_page == crate::budget_peripherals::BRAGI_USAGE_PAGE
        && !hints.contains(&DescriptorProbeHint::CorsairBragi)
    {
        hints.push(DescriptorProbeHint::CorsairBragi);
    }

    if crate::xkeys::XKeysModelInfo::from_vid_pid(vid, pid).is_some()
        && (candidate.usage_page >= 0xFF00 || candidate.output_len >= 32 || candidate.input_len >= 32)
        && !hints.contains(&DescriptorProbeHint::XKeys)
    {
        hints.push(DescriptorProbeHint::XKeys);
    }

    if crate::flight_panels::FlightPanelModel::from_vid_pid(vid, pid).is_some()
        && (candidate.usage_page >= 0xFF00 || candidate.feature_len > 0 || candidate.input_len > 0)
        && !hints.contains(&DescriptorProbeHint::FlightPanel)
    {
        hints.push(DescriptorProbeHint::FlightPanel);
    }

    if vid == crate::studio_control::VID_BLACKMAGIC
        && pid == crate::studio_control::PID_SPEED_EDITOR
        && (candidate.usage_page >= 0xFF00 || candidate.feature_len >= 10 || candidate.input_len >= 7)
        && !hints.contains(&DescriptorProbeHint::SpeedEditor)
    {
        hints.push(DescriptorProbeHint::SpeedEditor);
    }

    if crate::argb_ecosystem::is_nzxt_hue2_controller(vid, pid)
        && (candidate.usage_page >= 0xFF00 || candidate.output_len >= 64)
        && !hints.contains(&DescriptorProbeHint::NzxtHue2)
    {
        hints.push(DescriptorProbeHint::NzxtHue2);
    }

    if crate::argb_ecosystem::is_hyperx_haste2_wireless(vid, pid)
        && candidate.usage_page >= 0xFF00
        && !hints.contains(&DescriptorProbeHint::HyperXWireless)
    {
        hints.push(DescriptorProbeHint::HyperXWireless);
    }

    if vid == crate::argb_ecosystem::VID_ASUS
        && candidate.usage_page >= 0xFF00
        && (candidate.output_len >= 64 || candidate.input_len >= 64)
        && !hints.contains(&DescriptorProbeHint::AsusRogWireless)
    {
        hints.push(DescriptorProbeHint::AsusRogWireless);
    }

    if vid == crate::env_desk::VID_HOLTEK
        && pid == crate::env_desk::PID_CO2MINI
        && (candidate.usage_page >= 0xFF00 || candidate.feature_len >= 8 || candidate.input_len >= 8)
        && !hints.contains(&DescriptorProbeHint::Co2Mini)
    {
        hints.push(DescriptorProbeHint::Co2Mini);
    }

    if vid == crate::eink_industrial::VID_DCT_RELAY
        && pid == crate::eink_industrial::PID_DCT_RELAY
        && (candidate.usage_page >= 0xFF00 || candidate.feature_len >= 8)
        && !hints.contains(&DescriptorProbeHint::DctRelay)
    {
        hints.push(DescriptorProbeHint::DctRelay);
    }

    if vid == crate::eink_industrial::VID_DELCOM
        && pid == crate::eink_industrial::PID_DELCOM_INDICATOR
        && (candidate.usage_page >= 0xFF00 || candidate.feature_len >= 8)
        && !hints.contains(&DescriptorProbeHint::DelcomIndicator)
    {
        hints.push(DescriptorProbeHint::DelcomIndicator);
    }

    if vid == crate::budget_peripherals::VID_STEELSERIES
        && candidate.usage_page == crate::budget_peripherals::STEELSERIES_USAGE_PAGE
        && !hints.contains(&DescriptorProbeHint::SteelSeries)
    {
        hints.push(DescriptorProbeHint::SteelSeries);
    }

    if let Some(beacon) = BeaconKind::from_vid_pid(vid, pid) {
        let beacon_shape = match beacon {
            BeaconKind::Blink1 => candidate.usage_page >= 0xFF00 || candidate.feature_len >= 8,
            BeaconKind::LuxaforFlag => candidate.usage_page >= 0xFF00 || candidate.output_len >= 8,
            BeaconKind::KuandoBusylight => {
                candidate.usage_page >= 0xFF00 || candidate.output_len >= 64
            }
        };
        if beacon_shape && !hints.contains(&DescriptorProbeHint::StatusBeacon) {
            hints.push(DescriptorProbeHint::StatusBeacon);
        }
    }

    if candidate.report_map.is_some() {
        if hints.len() > 1 {
            hints.retain(|h| *h != DescriptorProbeHint::GenericHid);
        }
        return hints;
    }
    let mut push_hint = |h: DescriptorProbeHint| {
        if !hints.contains(&h) {
            hints.push(h);
        }
    };
    if candidate.usage_page == 0x0059 && candidate.usage == 0x01 && candidate.feature_len > 1 {
        push_hint(DescriptorProbeHint::LampArray);
    }
    if candidate.usage_page == 0xFF60
        && candidate.usage == 0x61
        && candidate.input_len == 33
        && candidate.output_len == 33
    {
        push_hint(DescriptorProbeHint::ViaVial);
    }
    if vid == VID_LOGITECH
        && candidate.usage_page == 0xFF00
        && (matches!(candidate.output_len, 7 | 20) || (64..=256).contains(&candidate.output_len))
        && (matches!(candidate.input_len, 7 | 20) || (64..=256).contains(&candidate.input_len))
    {
        push_hint(DescriptorProbeHint::Hidpp20);
    }
    if vid == VID_RAZER && candidate.feature_len == RAZER_FEATURE_LEN {
        push_hint(DescriptorProbeHint::Razer);
    } else if vid == VID_RAZER
        && candidate.usage_page == AUDIO_USAGE_PAGE
        && candidate.usage == AUDIO_USAGE
        && candidate.feature_len == AUDIO_FEATURE_LEN
    {
        push_hint(DescriptorProbeHint::RazerAudio);
    }
    if candidate.usage_page == 0x000E
        && matches!(candidate.usage, 0x01 | 0x21)
        && candidate.output_len > 0
    {
        push_hint(DescriptorProbeHint::HidHaptics);
    }
    if candidate.usage_page == USAGE_PAGE_PLOVER_STENO && candidate.usage == USAGE_PLOVER_STENO {
        push_hint(DescriptorProbeHint::PloverSteno);
    }
    if candidate.usage_page == USAGE_PAGE_GENERIC_DESKTOP
        && candidate.usage == USAGE_MULTI_AXIS_CONTROLLER
    {
        push_hint(DescriptorProbeHint::MultiAxis);
    }
    if candidate.usage_page == USAGE_PAGE_GENERIC_DESKTOP
        && candidate.usage == USAGE_RADIAL_CONTROLLER
    {
        push_hint(DescriptorProbeHint::RadialController);
    }
    if candidate.usage_page == USAGE_PAGE_SENSORS
        && matches!(
            candidate.usage,
            USAGE_SENSOR_AMBIENT_LIGHT | USAGE_SENSOR_HUMAN_PRESENCE
        )
    {
        push_hint(DescriptorProbeHint::HidSensor);
    }
    if (candidate.usage_page == crate::hid_ups::PAGE_POWER
        && candidate.usage == crate::hid_ups::USAGE_POWER_UPS)
        || candidate.usage_page == crate::hid_ups::PAGE_BATTERY
    {
        push_hint(DescriptorProbeHint::HidUps);
    }
    if candidate.usage_page == crate::hid_telephony::PAGE_TELEPHONY
        && matches!(
            candidate.usage,
            crate::hid_telephony::USAGE_TEL_PHONE | crate::hid_telephony::USAGE_TEL_HEADSET
        )
    {
        push_hint(DescriptorProbeHint::HidTelephony);
    }
    if candidate.usage_page == crate::hid_digitizer::PAGE_DIGITIZER
        && matches!(
            candidate.usage,
            crate::hid_digitizer::USAGE_DIG_DIGITIZER
                | crate::hid_digitizer::USAGE_DIG_PEN
                | crate::hid_digitizer::USAGE_DIG_STYLUS
        )
    {
        push_hint(DescriptorProbeHint::HidDigitizer);
    }
    if candidate.usage_page == crate::corp_desk::PAGE_BRAILLE
        && candidate.usage == crate::corp_desk::USAGE_BRAILLE_DISPLAY
    {
        push_hint(DescriptorProbeHint::HidBraille);
    }
    if candidate.usage_page == crate::hid_pos_scanner::PAGE_POS_SCANNER
        && candidate.usage == crate::hid_pos_scanner::USAGE_POS_BARCODE_SCANNER
    {
        push_hint(DescriptorProbeHint::PosScanner);
    }
    if hints.len() > 1 {
        hints.retain(|h| *h != DescriptorProbeHint::GenericHid);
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

/// Owned [`CapabilityBackend`] adapter wrapping a raw [`CompiledReportMap`] (Linux/BLE) or
/// normalized Windows `HidP_*` [`research::Metadata`] for descriptor-driven HID peripherals.
pub struct GenericHidBackend {
    pub name: Option<String>,
    pub report_map: Option<CompiledReportMap>,
    pub hid_meta: Option<research::Metadata>,
    pub has_haptics: bool,
}

fn generic_backend(
    active_candidate: Option<&CandidateEndpoint>,
    hints: &[DescriptorProbeHint],
) -> Box<dyn CapabilityBackend> {
    Box::new(GenericHidBackend {
        name: active_candidate.and_then(|c| c.name.clone()),
        report_map: active_candidate.and_then(|c| c.report_map.clone()),
        hid_meta: active_candidate.and_then(|c| c.hid_meta.clone()),
        has_haptics: hints.contains(&DescriptorProbeHint::HidHaptics),
    })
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
        } else if let Some(meta) = &self.hid_meta {
            if meta.fields.iter().any(|f| f.kind == MetaReportKind::Input) {
                capabilities.push("hid-input");
            }
            if meta.fields.iter().any(|f| f.kind == MetaReportKind::Output) {
                capabilities.push("hid-output");
            }
            if meta.fields.iter().any(|f| f.kind == MetaReportKind::Feature) {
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

impl RazerBackend {
    /// Read active HyperScroll stage (1-based) on supported Razer mice.
    #[must_use]
    pub fn read_scroll_stage(&self) -> Option<u8> {
        crate::writes::scroll_stage(&self.0, Store::Volatile).ok()
    }

    /// Read sensor lift-off distance (mm-step code) on supported Razer mice.
    #[must_use]
    pub fn read_lift_off_distance(&self) -> Option<u8> {
        crate::writes::lift_off_distance(&self.0).ok()
    }

    /// Read firmware version string (`major.minor.patch`) when supported.
    #[must_use]
    pub fn read_firmware(&self) -> Option<String> {
        capability::firmware(&self.0).ok()
    }
}

impl CapabilityBackend for RazerBackend {
    fn describe(&self) -> HardwareDescriptor {
        let mut capabilities = Vec::new();
        if self.0.def.has_command("battery") || self.0.def.has_command("battery_level") {
            capabilities.push("battery");
        }
        if self.0.def.has_command("dpi") {
            capabilities.push("dpi");
        }
        if self.0.def.has_command("dpi_stages") {
            capabilities.push("dpi-stages");
        }
        if self.0.def.has_command("polling_rate") || self.0.def.has_command("polling2") {
            capabilities.push("polling");
        }
        if self.0.def.has_command("brightness") {
            capabilities.push("brightness");
        }
        if self.0.def.has_command("game_mode") {
            capabilities.push("game-mode");
        }
        if self.0.def.has_command("idle") {
            capabilities.push("idle-timeout");
        }
        if self.0.def.has_command("scroll_stage") {
            capabilities.push("scroll-stage");
        }
        if self.0.def.has_command("lod") {
            capabilities.push("lod");
        }
        if self.0.def.has_command("snap_tap") {
            capabilities.push("snap-tap");
        }
        let mut zones = Vec::new();
        if let Some(light) = &self.0.def.lighting {
            capabilities.push("lighting");
            if light.rows > 0 && light.cols > 0 {
                zones.push(light.zone_geometry());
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
        let stages = crate::writes::read_persisted_dpi_stages(&self.0)
            .into_iter()
            .map(|s| (s, s))
            .collect();
        Some(DpiInfo {
            x,
            y,
            default_x: None,
            default_y: None,
            stages,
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
        u16::try_from(actual).map_err(|_| anyhow::anyhow!("polling rate read-back {actual} Hz exceeds u16"))
    }

    fn read_brightness_percent(&self) -> Option<u8> {
        capability::brightness_percent(&self.0).ok()
    }

    fn write_brightness_percent(&self, percent: u8) -> Result<u8> {
        capability::set_brightness(&self.0, percent, Store::Volatile)?;
        capability::brightness_percent(&self.0)
    }

    fn read_idle_timeout_secs(&self) -> Option<u16> {
        capability::idle_timeout_secs(&self.0).ok()
    }

    fn read_game_mode(&self) -> Option<bool> {
        capability::game_mode(&self.0).ok()
    }

    fn write_game_mode(&self, on: bool) -> Result<bool> {
        capability::set_game_mode(&self.0, on)?;
        capability::game_mode(&self.0)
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
        inner,
        fallback_battery: best_os_battery(unit),
    })
}

/// Deterministically hash a sensitive hardware identifier (serial, Bluetooth MAC, OS unit path)
/// into a short `sha256:<16-hex>` token for zero-PII hardware capture fixtures.
#[must_use]
pub fn redact_identifier_sha256(prefix: &str, value: &str) -> String {
    use sha2::{Digest as _, Sha256};
    let mut h = Sha256::new();
    h.update(prefix.as_bytes());
    h.update(b":");
    h.update(value.trim().to_ascii_lowercase().as_bytes());
    let digest = h.finalize();
    let mut hex = String::with_capacity(7 + 16);
    hex.push_str("sha256:");
    for b in &digest[..8] {
        use core::fmt::Write as _;
        let _ = write!(hex, "{b:02x}");
    }
    hex
}

/// One candidate OS HID endpoint supplied to [`UniversalDeviceRouter::route`] or
/// [`UniversalSession::reconcile`].
#[derive(Debug, Clone)]
pub struct CandidateEndpoint {
    pub link: TransportLink,
    pub name: Option<String>,
    pub report_map: Option<CompiledReportMap>,
    /// Normalized Windows `HidP_*` preparsed metadata (no raw bit offsets; zero kernel driver).
    pub hid_meta: Option<research::Metadata>,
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
    pub schema_source: SchemaSource,
    /// Raw HID feature-report transport byte length (`0` if absent). Distinct from structured
    /// `hid-feature` capabilities in [`HardwareDescriptor::capabilities`], because vendor pipes
    /// (such as Razer 91-byte reports) may omit structured `HidP_*` button/value caps on Windows.
    pub feature_report_bytes: u16,
    pub backend: Box<dyn CapabilityBackend>,
    /// Additional specialized sibling HID collections on the same physical unit (e.g., Wooting
    /// `0xFF55` ARM config alongside `0xFF53` V2 analog stream, or Razer Huntsman Analog IF2
    /// control pipe alongside IF1 analog stream) so multi-collection peripherals are never
    /// silently collapsed into a single mutually-exclusive personality.
    pub sibling_endpoints: Vec<CandidateEndpoint>,
    /// Composed live backends opened for distinct compatible sibling collections on the same
    /// physical device (e.g. `RazerBackend` alongside `HallEffectBackend` on Huntsman Analog).
    pub auxiliary_backends: Vec<Box<dyn CapabilityBackend>>,
}

impl ProbedDevice {
    /// Locate a preserved sibling collection by HID Usage Page (e.g., `0xFF55` on Wooting).
    #[must_use]
    pub fn find_sibling_by_usage_page(&self, usage_page: u16) -> Option<&CandidateEndpoint> {
        self.sibling_endpoints
            .iter()
            .find(|c| c.usage_page == usage_page)
    }

    /// Iterate over the primary backend followed by every composed auxiliary sibling backend.
    pub fn all_backends(&self) -> impl Iterator<Item = &dyn CapabilityBackend> {
        std::iter::once(self.backend.as_ref())
            .chain(self.auxiliary_backends.iter().map(Box::as_ref))
    }

    /// True if either the primary backend or any composed sibling backend advertises `capability`.
    #[must_use]
    pub fn has_capability(&self, capability: &str) -> bool {
        self.all_backends()
            .any(|b| b.describe().capabilities.contains(&capability))
    }
}

fn wooting_collection_tiebreak(usage_page: u16) -> u8 {
    match usage_page {
        USAGE_PAGE_WOOTING_ANALOG_V2 => 3,
        USAGE_PAGE_WOOTING_ARM_CFG => 2,
        USAGE_PAGE_WOOTING_ANALOG_V1 => 1,
        _ => 0,
    }
}

type CandidateRank = (u8, u8, u16, u16, u16, u16, u16);

fn candidate_rank(c: &CandidateEndpoint) -> CandidateRank {
    let best_hint = classify_candidate(c)
        .into_iter()
        .map(DescriptorProbeHint::priority)
        .max()
        .unwrap_or(0);
    (
        best_hint,
        wooting_collection_tiebreak(c.usage_page),
        c.feature_len,
        c.output_len,
        c.input_len,
        c.usage_page,
        c.usage,
    )
}

type EndpointGroupKey = (u8, String);

fn endpoint_group_key(link: &TransportLink) -> EndpointGroupKey {
    (link.kind as u8, PhysicalUnitResolver::canonical_key(link))
}

/// Select the highest-ranked candidate matching `link` using the exact ranking order of
/// [`UniversalDeviceRouter::route`], so callers inspecting a routed unit's primary endpoint
/// (e.g. `neuron universal capture`) pick the right collection on multi-collection devices.
#[must_use]
pub fn select_best_candidate_for<'a>(
    candidates: &'a [CandidateEndpoint],
    link: &TransportLink,
) -> Option<&'a CandidateEndpoint> {
    let target_key = endpoint_group_key(link);
    candidates
        .iter()
        .filter(|c| endpoint_group_key(&c.link) == target_key)
        .max_by_key(|c| candidate_rank(c))
}

fn index_best_candidates(candidates: &[CandidateEndpoint]) -> BTreeMap<EndpointGroupKey, usize> {
    let mut by_key: BTreeMap<EndpointGroupKey, (usize, CandidateRank)> = BTreeMap::new();
    for (idx, c) in candidates.iter().enumerate() {
        let key = endpoint_group_key(&c.link);
        let rank = candidate_rank(c);
        match by_key.get(&key) {
            Some(&(_, prev_rank)) if prev_rank >= rank => {}
            _ => {
                by_key.insert(key, (idx, rank));
            }
        }
    }
    by_key.into_iter().map(|(k, (idx, _))| (k, idx)).collect()
}

fn collect_sibling_endpoints(
    candidates: &[CandidateEndpoint],
    active_link: &TransportLink,
    active_idx: Option<usize>,
) -> Vec<CandidateEndpoint> {
    let target_key = endpoint_group_key(active_link);
    candidates
        .iter()
        .enumerate()
        .filter(|(idx, c)| endpoint_group_key(&c.link) == target_key && Some(*idx) != active_idx)
        .filter(|(_, c)| {
            c.usage_page >= 0xFF00
                || classify_candidate(c)
                    .iter()
                    .any(|h| *h != DescriptorProbeHint::GenericHid)
        })
        .map(|(_, c)| c.clone())
        .collect()
}

/// Stateless orchestrator that deduplicates multi-transport endpoints via [`PhysicalUnitResolver`],
/// selects the highest-priority control collection per unit, classifies it via
/// [`classify_candidate`], invokes a protocol opener, falls back to [`GenericHidBackend`], and
/// automatically layers [`FallbackBatteryBackend`].
pub struct UniversalDeviceRouter;

fn open_auxiliary_backends<F>(
    sibling_endpoints: &[CandidateEndpoint],
    primary_dialect: &str,
    primary_top_hint: Option<DescriptorProbeHint>,
    open_backend: &F,
) -> Vec<Box<dyn CapabilityBackend>>
where
    F: Fn(&CandidateEndpoint, &[DescriptorProbeHint]) -> Option<Box<dyn CapabilityBackend>>,
{
    let mut auxiliary_backends: Vec<Box<dyn CapabilityBackend>> = Vec::new();
    for sib in sibling_endpoints {
        let sib_hints = classify_candidate(sib);
        if sib_hints.first().copied() == primary_top_hint {
            continue;
        }
        if let Some(sib_backend) = open_backend(sib, &sib_hints) {
            let sib_dialect = sib_backend.describe().dialect;
            if sib_dialect != primary_dialect
                && !auxiliary_backends
                    .iter()
                    .any(|b| b.describe().dialect == sib_dialect)
            {
                auxiliary_backends.push(sib_backend);
            }
        }
    }
    auxiliary_backends
}

impl UniversalDeviceRouter {
    pub fn route<F>(candidates: &[CandidateEndpoint], open_backend: F) -> Vec<ProbedDevice>
    where
        F: Fn(&CandidateEndpoint, &[DescriptorProbeHint]) -> Option<Box<dyn CapabilityBackend>>,
    {
        let policy = crate::ambient_workplace::active_workplace_policy();
        let permitted: Vec<CandidateEndpoint> = candidates
            .iter()
            .filter(|c| policy.permits_vid(c.link.vid))
            .cloned()
            .collect();
        let candidates = permitted.as_slice();
        let by_key = index_best_candidates(candidates);
        let links: Vec<TransportLink> = by_key
            .iter()
            .map(|(key, &best_idx)| {
                let mut link = candidates[best_idx].link.clone();
                if link.os_battery.is_none() {
                    link.os_battery = candidates
                        .iter()
                        .filter(|c| endpoint_group_key(&c.link) == *key)
                        .find_map(|c| c.link.os_battery);
                }
                link
            })
            .collect();
        let resolved = PhysicalUnitResolver::resolve(&links);

        let mut out = Vec::with_capacity(resolved.len());
        for unit in resolved {
            let active_idx = by_key.get(&endpoint_group_key(&unit.active_link)).copied();
            let active_candidate = active_idx.map(|i| &candidates[i]);
            let hints = match active_candidate {
                Some(c) => classify_candidate(c),
                None => vec![DescriptorProbeHint::GenericHid],
            };
            let schema_source = match active_candidate {
                Some(c) if c.report_map.is_some() => SchemaSource::RawDescriptorMap,
                Some(c) if c.hid_meta.is_some() => SchemaSource::WindowsHidParser,
                _ => SchemaSource::CapsOnly,
            };
            let raw_backend = active_candidate
                .and_then(|c| open_backend(c, &hints))
                .unwrap_or_else(|| generic_backend(active_candidate, &hints));
            let sibling_endpoints = collect_sibling_endpoints(candidates, &unit.active_link, active_idx);
            let primary_dialect = raw_backend.describe().dialect;
            let auxiliary_backends = open_auxiliary_backends(
                &sibling_endpoints,
                primary_dialect,
                hints.first().copied(),
                &open_backend,
            );
            let backend = compose_with_os_battery(raw_backend, &unit);
            out.push(ProbedDevice {
                unit,
                hints,
                schema_source,
                feature_report_bytes: active_candidate.map_or(0, |c| c.feature_len),
                backend,
                sibling_endpoints,
                auxiliary_backends,
            });
        }
        out
    }

    /// Standard live protocol opener for `route` / `UniversalSession::reconcile`.
    /// Probes LampArray, VIA/Vial, direct HID++ 2.0 (`0xFF`), or HUTRR 63 Haptics based on
    /// `hints` using caller-supplied transport opening.
    /// Extended live protocol opener that also bridges `DescriptorProbeHint::Razer` via a
    /// caller-supplied Razer `Device` opener (never sending `0x00/0x04` custody writes during
    /// discovery so Tartarus Pro `0x0244` and `Custody::Firmware` mice stay safe).
    pub fn open_live_backend_with_razer<O, R>(
        candidate: &CandidateEndpoint,
        hints: &[DescriptorProbeHint],
        open_transport: O,
        open_razer: R,
    ) -> Option<Box<dyn CapabilityBackend>>
    where
        O: FnOnce(&CandidateEndpoint) -> Option<Box<dyn Transport>>,
        R: FnOnce(&CandidateEndpoint) -> Option<Device>,
    {
        // On 91-byte Razer control pipes, prefer RazerBackend so an unprobed analog hint never
        // shadows battery/DPI/polling/brightness/lighting control; IF1 analog pipes (feature_len=0)
        // fall through cleanly to HallEffectBackend::RazerAnalog.
        if !crate::ambient_workplace::active_workplace_policy().permits_vid(candidate.link.vid) {
            return None;
        }
        if hints.contains(&DescriptorProbeHint::Razer) {
            if let Some(dev) = open_razer(candidate) {
                return Some(Box::new(RazerBackend(dev)));
            }
        }
        Self::open_live_backend(candidate, hints, open_transport)
    }

    pub fn open_live_backend<O>(
        candidate: &CandidateEndpoint,
        hints: &[DescriptorProbeHint],
        open_transport: O,
    ) -> Option<Box<dyn CapabilityBackend>>
    where
        O: FnOnce(&CandidateEndpoint) -> Option<Box<dyn Transport>>,
    {
        if !crate::ambient_workplace::active_workplace_policy().permits_vid(candidate.link.vid) {
            return None;
        }
        let needs_wire = hints.iter().any(|h| match h {
            DescriptorProbeHint::Hidpp20 => !hidpp::is_receiver_pid(candidate.link.pid),
            DescriptorProbeHint::LampArray
            | DescriptorProbeHint::HallEffect
            | DescriptorProbeHint::ViaVial
            | DescriptorProbeHint::StreamDeck
            | DescriptorProbeHint::DualSense
            | DescriptorProbeHint::StatusBeacon
            | DescriptorProbeHint::CompxMouse
            | DescriptorProbeHint::CorsairBragi
            | DescriptorProbeHint::Ch57xMacroPad
            | DescriptorProbeHint::SteelSeries
            | DescriptorProbeHint::XKeys
            | DescriptorProbeHint::FlightPanel
            | DescriptorProbeHint::SpeedEditor
            | DescriptorProbeHint::NzxtHue2
            | DescriptorProbeHint::HyperXWireless
            | DescriptorProbeHint::AsusRogWireless
            | DescriptorProbeHint::Co2Mini
            | DescriptorProbeHint::DctRelay
            | DescriptorProbeHint::DelcomIndicator
            | DescriptorProbeHint::PosScanner => true,
            DescriptorProbeHint::HidUps
            | DescriptorProbeHint::HidTelephony => candidate.report_map.is_some(),
            _ => false,
        });
        if needs_wire {
            if let Some(transport) = open_transport(candidate) {
        if hints.contains(&DescriptorProbeHint::LampArray) {
            if let Ok(b) = LampArrayBackend::from_transport(transport.as_ref(), candidate.name.clone())
            {
                return Some(Box::new(b));
            }
        }
        if hints.contains(&DescriptorProbeHint::HallEffect) {
            let wooting_proto = match candidate.usage_page {
                USAGE_PAGE_WOOTING_ANALOG_V2 => Some(HallEffectProtocol::WootingV2),
                USAGE_PAGE_WOOTING_ANALOG_V1 => Some(HallEffectProtocol::WootingV1),
                USAGE_PAGE_WOOTING_ARM_CFG => Some(HallEffectProtocol::WootingArmCfg),
                _ => candidate.report_map.as_ref().and_then(|m| {
                    if m.vendor_pipes.iter().any(|p| p.usage_page == USAGE_PAGE_WOOTING_ANALOG_V2) {
                        Some(HallEffectProtocol::WootingV2)
                    } else if m.vendor_pipes.iter().any(|p| p.usage_page == USAGE_PAGE_WOOTING_ARM_CFG) {
                        Some(HallEffectProtocol::WootingArmCfg)
                    } else if m.vendor_pipes.iter().any(|p| p.usage_page == USAGE_PAGE_WOOTING_ANALOG_V1) {
                        Some(HallEffectProtocol::WootingV1)
                    } else {
                        None
                    }
                }),
            };
            if let Some(proto) = wooting_proto {
                return Some(Box::new(HallEffectBackend::new_wooting(
                    proto,
                    candidate.name.clone(),
                    transport,
                )));
            }
            if hall_effect::is_razer_analog(candidate.link.vid, candidate.link.pid) {
                return Some(Box::new(HallEffectBackend::new_wooting(
                    HallEffectProtocol::RazerAnalog,
                    candidate.name.clone(),
                    transport,
                )));
            }
            if matches!(candidate.link.vid, hall_effect::VID_KEYCHRON | hall_effect::VID_LEMOKEY) {
                if let Some((am_version, supports_bulk_travel)) =
                    hall_effect::probe_keychron_he_version(transport.as_ref())
                {
                    return Some(Box::new(HallEffectBackend::new_keychron_he(
                        am_version,
                        supports_bulk_travel,
                        candidate.name.clone(),
                        transport,
                    )));
                }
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
        if hints.contains(&DescriptorProbeHint::StreamDeck) {
            if let Some(model) = StreamDeckModel::from_vid_pid(candidate.link.vid, candidate.link.pid) {
                let max_out = (candidate.output_len > 0).then_some(usize::from(candidate.output_len));
                return Some(Box::new(StreamDeckBackend::new(
                    model,
                    max_out,
                    candidate.name.clone(),
                    transport,
                )));
            }
        }
        if hints.contains(&DescriptorProbeHint::DualSense) {
            let bus = if candidate.link.kind == TransportLinkKind::Bluetooth {
                DualSenseBus::Bluetooth
            } else {
                DualSenseBus::Usb
            };
            return Some(Box::new(DualSenseBackend::new(
                candidate.name.clone(),
                bus,
                transport,
            )));
        }
        if hints.contains(&DescriptorProbeHint::StatusBeacon) {
            if let Some(kind) = BeaconKind::from_vid_pid(candidate.link.vid, candidate.link.pid) {
                return Some(Box::new(StatusBeaconBackend::new(
                    kind,
                    candidate.name.clone(),
                    transport,
                )));
            }
        }
        // Vendor-specific backends (priority 39..37) run BEFORE generic class backends
        // (Haptics 30, PosScanner 29, HidUps 25, HidTelephony 25) so composite devices never
        // get hijacked by a lower-priority class collection.
        if hints.contains(&DescriptorProbeHint::CompxMouse) {
            return Some(Box::new(crate::budget_peripherals::CompxMouseBackend::new(
                candidate.name.clone(),
                transport,
            )));
        }
        if hints.contains(&DescriptorProbeHint::CorsairBragi) {
            let uses_ids = transport.output_report_len(0x01).is_some()
                || candidate
                    .report_map
                    .as_ref()
                    .is_some_and(|m| m.kind_uses_report_ids(ReportKind::Output));
            let report_id = if uses_ids { 0x01 } else { 0x00 };
            return Some(Box::new(crate::budget_peripherals::BragiBackend::new(
                candidate.name.clone(),
                report_id,
                crate::budget_peripherals::BRAGI_TARGET_DIRECT,
                transport,
            )));
        }
        if hints.contains(&DescriptorProbeHint::Ch57xMacroPad) {
            return Some(Box::new(crate::budget_peripherals::Ch57xMacroPadBackend::new(
                candidate.name.clone(),
                transport,
            )));
        }
        if hints.contains(&DescriptorProbeHint::SteelSeries) {
            let wireless = candidate.link.kind != TransportLinkKind::WiredUsb;
            return Some(Box::new(crate::budget_peripherals::SteelSeriesBackend::new(
                candidate.name.clone(),
                wireless,
                transport,
            )));
        }
        if hints.contains(&DescriptorProbeHint::XKeys) {
            if let Some(model) =
                crate::xkeys::XKeysModelInfo::from_vid_pid(candidate.link.vid, candidate.link.pid)
            {
                return Some(Box::new(crate::xkeys::XKeysBackend::new(
                    model,
                    candidate.name.clone(),
                    transport,
                )));
            }
        }
        if hints.contains(&DescriptorProbeHint::FlightPanel) {
            if let Some(model) =
                crate::flight_panels::FlightPanelModel::from_vid_pid(candidate.link.vid, candidate.link.pid)
            {
                return Some(Box::new(crate::flight_panels::FlightPanelBackend::new(
                    model,
                    candidate.name.clone(),
                    transport,
                )));
            }
        }
        if hints.contains(&DescriptorProbeHint::SpeedEditor) {
            return Some(Box::new(crate::studio_control::SpeedEditorBackend::new(
                candidate.name.clone(),
                transport,
            )));
        }
        if hints.contains(&DescriptorProbeHint::NzxtHue2) {
            return Some(Box::new(crate::argb_ecosystem::NzxtHue2Backend::new(
                candidate.name.clone().unwrap_or_else(|| "NZXT Hue 2".to_string()),
                0,
                24,
                transport,
            )));
        }
        if hints.contains(&DescriptorProbeHint::HyperXWireless) {
            return Some(Box::new(crate::argb_ecosystem::HyperXWirelessBackend::new(
                candidate.name.clone(),
                transport,
            )));
        }
        if hints.contains(&DescriptorProbeHint::AsusRogWireless) {
            let uses_ids = transport.output_report_len(0x03).is_some()
                || candidate
                    .report_map
                    .as_ref()
                    .is_some_and(|m| m.kind_uses_report_ids(ReportKind::Output));
            let report_id = if uses_ids { 0x03 } else { 0x00 };
            return Some(Box::new(crate::argb_ecosystem::AsusRogWirelessBackend::new(
                candidate.name.clone(),
                report_id,
                transport,
            )));
        }
        if hints.contains(&DescriptorProbeHint::Co2Mini) {
            return Some(Box::new(crate::env_desk::Co2MiniBackend::new(
                candidate.name.clone(),
                false,
                transport,
            )));
        }
        if hints.contains(&DescriptorProbeHint::DctRelay) {
            return Some(Box::new(crate::eink_industrial::DctRelayBackend::new(
                candidate.name.clone(),
                transport,
            )));
        }
        if hints.contains(&DescriptorProbeHint::DelcomIndicator) {
            return Some(Box::new(crate::eink_industrial::DelcomIndicatorBackend::new(
                candidate.name.clone(),
                transport,
            )));
        }
        // Lower-priority HUTRR 63 Haptics (priority 30) runs before PosScanner (29) / UPS (25) / Telephony (25).
        if hints.contains(&DescriptorProbeHint::HidHaptics) {
            if let Some(map) = &candidate.report_map {
                if let Some(ctrl) = SimpleHapticsController::discover(map, candidate.name.clone()) {
                    return Some(Box::new(ctrl));
                }
            }
        }
        if hints.contains(&DescriptorProbeHint::PosScanner) {
            return Some(Box::new(crate::hid_pos_scanner::PosScannerBackend::new(
                candidate.name.clone(),
                transport,
            )));
        }
        if hints.contains(&DescriptorProbeHint::HidUps) {
            if let Some(map) = &candidate.report_map {
                if let Some(parser) = crate::hid_ups::HidUpsParser::discover(map) {
                    return Some(Box::new(crate::hid_ups::HidUpsBackend::new(
                        candidate.name.clone(),
                        parser,
                        transport,
                    )));
                }
            }
        }
        if hints.contains(&DescriptorProbeHint::HidTelephony) {
            if let Some(map) = &candidate.report_map {
                if let Some(ctrl) = crate::hid_telephony::HidTelephonyController::discover(map) {
                    return Some(Box::new(crate::hid_telephony::HidTelephonyBackend::new(
                        candidate.name.clone(),
                        ctrl,
                        transport,
                    )));
                }
            }
        }
            }
        }
        // Fallback when only HidHaptics matched (needs_wire == false).
        if hints.contains(&DescriptorProbeHint::HidHaptics) {
            if let Some(map) = &candidate.report_map {
                if let Some(ctrl) = SimpleHapticsController::discover(map, candidate.name.clone()) {
                    return Some(Box::new(ctrl));
                }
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
        if !crate::ambient_workplace::active_workplace_policy()
            .permits_vid(receiver_unit.active_link.vid)
        {
            return Vec::new();
        }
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
                schema_source: SchemaSource::CapsOnly,
                feature_report_bytes: 0,
                backend,
                sibling_endpoints: Vec::new(),
                auxiliary_backends: Vec::new(),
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
    sibling_endpoints: Vec<CandidateEndpoint>,
    auxiliary_backends: Vec<Box<dyn CapabilityBackend>>,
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
        let policy = crate::ambient_workplace::active_workplace_policy();
        let permitted: Vec<CandidateEndpoint> = candidates
            .iter()
            .filter(|c| policy.permits_vid(c.link.vid))
            .cloned()
            .collect();
        let candidates = permitted.as_slice();
        let by_key = index_best_candidates(candidates);
        let links: Vec<TransportLink> = by_key
            .iter()
            .map(|(key, &best_idx)| {
                let mut link = candidates[best_idx].link.clone();
                if link.os_battery.is_none() {
                    link.os_battery = candidates
                        .iter()
                        .filter(|c| endpoint_group_key(&c.link) == *key)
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
            let active_idx = by_key.get(&endpoint_group_key(&unit.active_link)).copied();
            let active_candidate = active_idx.map(|i| &candidates[i]);
            let sibling_endpoints =
                collect_sibling_endpoints(candidates, &unit.active_link, active_idx);

            if let Some(existing) = self.entries.get_mut(&key) {
                let hints = match active_candidate {
                    Some(c) => classify_candidate(c),
                    None => vec![DescriptorProbeHint::GenericHid],
                };
                let same_active = existing.unit.active_link.kind == unit.active_link.kind
                    && existing.unit.active_link.os_unit_key == unit.active_link.os_unit_key;
                if same_active && existing.hints == hints {
                    existing.unit = unit;
                    existing.sibling_endpoints = sibling_endpoints;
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
                    .unwrap_or_else(|| generic_backend(active_candidate, &hints));
                let primary_dialect = raw_backend.describe().dialect;
                let auxiliary_backends = open_auxiliary_backends(
                    &sibling_endpoints,
                    primary_dialect,
                    hints.first().copied(),
                    &open_backend,
                );
                existing.unit = unit;
                existing.hints = hints;
                existing.raw_backend = raw_backend;
                existing.sibling_endpoints = sibling_endpoints;
                existing.auxiliary_backends = auxiliary_backends;
            } else {
                let hints = match active_candidate {
                    Some(c) => classify_candidate(c),
                    None => vec![DescriptorProbeHint::GenericHid],
                };
                let raw_backend = active_candidate
                    .and_then(|c| open_backend(c, &hints))
                    .unwrap_or_else(|| generic_backend(active_candidate, &hints));
                let primary_dialect = raw_backend.describe().dialect;
                let auxiliary_backends = open_auxiliary_backends(
                    &sibling_endpoints,
                    primary_dialect,
                    hints.first().copied(),
                    &open_backend,
                );
                self.entries.insert(
                    key.clone(),
                    SessionEntry {
                        unit,
                        hints,
                        raw_backend,
                        sibling_endpoints,
                        auxiliary_backends,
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

    /// Composed auxiliary sibling backends opened for a multi-collection managed unit.
    #[must_use]
    pub fn auxiliary_backends(&self, canonical_key: &str) -> &[Box<dyn CapabilityBackend>] {
        self.entries
            .get(canonical_key)
            .map_or(&[], |e| e.auxiliary_backends.as_slice())
    }

    /// Iterate over the primary backend followed by all composed auxiliary backends for `canonical_key`.
    pub fn all_backends<'a>(
        &'a self,
        canonical_key: &str,
    ) -> impl Iterator<Item = &'a dyn CapabilityBackend> {
        self.entries.get(canonical_key).into_iter().flat_map(|e| {
            std::iter::once(e.raw_backend.as_ref())
                .chain(e.auxiliary_backends.iter().map(Box::as_ref))
        })
    }

    /// Preserved sibling HID collections on a managed hotplug unit (e.g., Wooting `0xFF55` ARM
    /// config alongside `0xFF53` V2 analog stream).
    #[must_use]
    pub fn sibling_endpoints(&self, canonical_key: &str) -> &[CandidateEndpoint] {
        self.entries
            .get(canonical_key)
            .map(|e| e.sibling_endpoints.as_slice())
            .unwrap_or(&[])
    }

    /// Locate a preserved sibling collection on a managed hotplug unit by HID Usage Page.
    #[must_use]
    pub fn find_sibling_by_usage_page(
        &self,
        canonical_key: &str,
        usage_page: u16,
    ) -> Option<&CandidateEndpoint> {
        self.sibling_endpoints(canonical_key)
            .iter()
            .find(|c| c.usage_page == usage_page)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn cap_candidate(vid: u16, usage_page: u16, usage: u16, feature_len: u16) -> CandidateEndpoint {
        CandidateEndpoint {
            link: TransportLink {
                kind: TransportLinkKind::WiredUsb,
                os_unit_key: "test://razer-audio".into(),
                vid,
                pid: 0x056A,
                serial: None,
                bt_mac: None,
                pnp_id: None,
                os_battery: None,
            },
        name: Some("Razer Audio".into()),
        report_map: None,
        hid_meta: None,
        usage_page,
        usage,
        input_len: 0,
        output_len: 0,
        feature_len,
    }
}

#[test]
fn windows_hid_meta_classifies_nested_usages_and_populates_generic_caps() {
    let mut meta = research::Metadata::unavailable();
    meta.source = research::DescriptorSource::WindowsHidParser;
    meta.complete = true;
    meta.links.push(research::LinkCollection {
        usage_page: crate::hid_ups::PAGE_POWER,
        usage: crate::hid_ups::USAGE_POWER_UPS,
        parent: 0,
        children: 0,
        first_child: 0,
        next_sibling: 0,
        collection_type: 1,
        alias: false,
    });
    meta.fields.push(research::Field {
        kind: MetaReportKind::Input,
        button: false,
        alias: false,
        is_range: false,
        report_id: 1,
        usage_page: crate::hid_ups::PAGE_BATTERY,
        usage_min: 0x66,
        usage_max: 0x66,
        link_collection: 0,
        data_index_min: 0,
        data_index_max: 0,
        bit_field: 0x02,
        absolute: true,
        bit_size: Some(8),
        report_count: 1,
        logical_min: Some(0),
        logical_max: Some(100),
        physical_min: None,
        physical_max: None,
        units: None,
        units_exponent: None,
        has_null: false,
    });
    meta.fields.push(research::Field {
        kind: MetaReportKind::Feature,
        button: false,
        alias: false,
        is_range: false,
        report_id: 2,
        usage_page: crate::hid_ups::PAGE_POWER,
        usage_min: 0x30,
        usage_max: 0x30,
        link_collection: 0,
        data_index_min: 1,
        data_index_max: 1,
        bit_field: 0x02,
        absolute: true,
        bit_size: Some(16),
        report_count: 1,
        logical_min: None,
        logical_max: None,
        physical_min: None,
        physical_max: None,
        units: None,
        units_exponent: None,
        has_null: false,
    });

    // Top-level HIDP_CAPS says generic vendor/desktop, but HidP_* metadata exposes UPS + battery.
    let mut ep = cap_candidate(0x051D, 0x0001, 0x0000, 0);
    ep.hid_meta = Some(meta);
    let routed = UniversalDeviceRouter::route(&[ep], |_, _| None);
    assert_eq!(routed.len(), 1);
    assert_eq!(routed[0].schema_source, SchemaSource::WindowsHidParser);
    assert!(routed[0].hints.contains(&DescriptorProbeHint::HidUps));
    assert!(!routed[0].hints.contains(&DescriptorProbeHint::Hidpp20));
    let caps = routed[0].backend.describe().capabilities;
    assert_eq!(caps, vec!["hid-input", "hid-feature"]);
}

    #[test]
    fn razer_audio_hint_is_scoped_and_does_not_alias_razer_or_hidpp() {
        let audio = cap_candidate(VID_RAZER, AUDIO_USAGE_PAGE, AUDIO_USAGE, AUDIO_FEATURE_LEN);
        let hints = classify_candidate(&audio);
        assert_eq!(hints, vec![DescriptorProbeHint::RazerAudio]);
        assert!(!hints.contains(&DescriptorProbeHint::Razer));
        assert!(!hints.contains(&DescriptorProbeHint::Hidpp20));
        assert!(DescriptorProbeHint::RazerAudio.priority() < DescriptorProbeHint::Razer.priority());
        assert!(DescriptorProbeHint::RazerAudio.priority() > DescriptorProbeHint::StreamDeck.priority());

        let non_razer = cap_candidate(0x1234, AUDIO_USAGE_PAGE, AUDIO_USAGE, AUDIO_FEATURE_LEN);
        assert_eq!(classify_candidate(&non_razer), vec![DescriptorProbeHint::GenericHid]);

        let wrong_len = cap_candidate(VID_RAZER, AUDIO_USAGE_PAGE, AUDIO_USAGE, 32);
        assert_eq!(classify_candidate(&wrong_len), vec![DescriptorProbeHint::GenericHid]);
    }
}
