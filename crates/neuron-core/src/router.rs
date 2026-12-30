// SPDX-FileCopyrightText: 2026 Woflo Labs
// SPDX-License-Identifier: GPL-3.0-or-later
// Additional permission: Neuron-Woflo exception; see repository-root LICENSE.md.

//! Protocol-agnostic universal device router (`UniversalDeviceRouter`) and stateful hotplug
//! reconciler (`UniversalSession`).
//!
//! *"As it is, there are many parts, yet one body."* — 1 Corinthians 12:20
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
    /// Mirabox / HotSpot / Stream Dock `"CRT"` LCD macro deck (`Usage Page 0xFFA0`, 512B/1024B).
    StreamDock,
    /// VEC Infinity (`0x05F3:0x00FF`) & 3-pedal USB HID foot switches.
    FootPedal,
    /// Nintendo Wii Remote / Wii U Pro / Balance Board (`VID 0x057E`, `PID 0x0306`/`0x0330`).
    NintendoWii,
    /// Nintendo Switch Pro / Joy-Con / NSO controllers (`VID 0x057E`, `PID 0x2006..=0x201E`).
    NintendoSwitch,
    /// 3DConnexion SpaceMouse / SpaceNavigator 6-DOF CAD pucks (`VID 0x046D`/`0x256F`).
    SpaceMouse,
    /// Griffin PowerMate rotary USB dial (`0x077D:0x0410`/`0x04AA`).
    PowerMate,
    /// Contour ShuttlePRO v1/v2 & ShuttleXpress jog/shuttle decks (`VID 0x0B33`).
    ContourShuttle,
    /// Valve Steam Controller (`0x28DE:0x1102`/`0x1142`) raw HID + haptics.
    SteamController,
    /// FNIRSI USB-C PD inline power meters (`FNB48`/`C1`/`FNB58`/`FNB48S`).
    FnirsiPowerMeter,
    /// Classic USB HID trackballs (Kensington Expert/SlimBlade/Orbit, Elecom EX-G/DEFT/HUGE).
    ClassicTrackball,
    /// Apple IR USB receiver (`0x05AC:0x8240..=0x8243`/`0x1440`).
    AppleIr,
    /// Flirc USB IR receiver & Logitech R400/R500/R800/Spotlight wireless presenters.
    MediaRemote,
    /// Nintendo GameCube 4-Port USB Adapter (`0x057E:0x0337`).
    GameCubeAdapter,
    /// Sony PlayStation 3 DualShock 3 / SIXAXIS (`0x054C:0x0268`).
    DualShock3,
    /// Guitar Hero Live PS3/Wii U (`0x12BA:0x074B`) & PS4 (`0x1430:0x07BB`) 6-fret dongles.
    GhlGuitar,
    /// HORI Taiko no Tatsujin Switch Tatacon Drum (`0x0F0D:0x00F0`).
    TaikoDrum,
    /// USB-IF HID Weighing Scales (Usage Page `0x8D`: DYMO/Stamps.com/Mettler Toledo).
    UsbScale,
    /// PCsensor / RDing programmable USB foot switches (`0x0C45:0x7403`/`7404`, `0x413D:0x2107`, `0x1A86:0xE026`).
    PcSensorFootSwitch,
    /// OEM / budget Amazon keyboard RGB controller (AlienFX, Legion, EVision/Redragon, HyperX Alloy, Royal Kludge).
    OemRgb,
    /// Native USB HID desk audio & broadcast microphones (Shure MV7/MV7+, HyperX QuadCast 2 S/SoloCast, Jabra Speak).
    DeskAudio,
    /// Native USB HID PC cooling, fan, AIO & ARGB hubs (Aquacomputer, Lian Li UNI FAN, Corsair iCUE LINK, NZXT).
    CoolingHub,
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
            Self::OemRgb => 39,
            Self::DeskAudio => 38,
            Self::CoolingHub => 38,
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
            Self::StreamDock => 38,
            Self::FootPedal => 31,
            Self::NintendoWii => 36,
            Self::NintendoSwitch => 36,
            Self::SteamController => 36,
            Self::SpaceMouse => 35,
            Self::ContourShuttle => 34,
            Self::PowerMate => 34,
            Self::FnirsiPowerMeter => 34,
            Self::GameCubeAdapter => 36,
            Self::DualShock3 => 36,
            Self::ClassicTrackball => 34,
            Self::AppleIr => 33,
            Self::MediaRemote => 32,
            Self::GhlGuitar => 35,
            Self::TaikoDrum => 34,
            Self::UsbScale => 34,
            Self::PcSensorFootSwitch => 33,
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
        let mut has_lamparray = false;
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

        // Single fused pass over all compiled fields (replaces 10 separate BTreeMap scans).
        for (&(kind, _), fields) in &m.fields {
            let is_output = kind == ReportKind::Output;
            for f in fields {
                if f.top_usage == (0x59, 0x01) {
                    has_lamparray = true;
                }
                if is_output
                    && !f.constant
                    && ((f.usage_page == 0x0E && f.usage == 0x21)
                        || (f.usage_page == 0x0F && f.usage == 0x70))
                {
                    has_haptics = true;
                }
                if f.top_usage == (USAGE_PAGE_PLOVER_STENO, USAGE_PLOVER_STENO)
                    || f.parent_usage == (USAGE_PAGE_PLOVER_STENO, USAGE_PLOVER_STENO)
                {
                    has_plover = true;
                }
                if f.top_usage == (USAGE_PAGE_GENERIC_DESKTOP, USAGE_MULTI_AXIS_CONTROLLER) {
                    has_multiaxis = true;
                }
                if f.top_usage == (USAGE_PAGE_GENERIC_DESKTOP, USAGE_RADIAL_CONTROLLER) {
                    has_radial = true;
                }
                if f.top_usage == (USAGE_PAGE_SENSORS, USAGE_SENSOR_AMBIENT_LIGHT)
                    || f.top_usage == (USAGE_PAGE_SENSORS, USAGE_SENSOR_HUMAN_PRESENCE)
                {
                    has_sensor = true;
                }
                if f.top_usage == (crate::hid_ups::PAGE_POWER, crate::hid_ups::USAGE_POWER_UPS)
                    || f.usage_page == crate::hid_ups::PAGE_POWER
                    || f.usage_page == crate::hid_ups::PAGE_BATTERY
                {
                    has_ups = true;
                }
                if f.top_usage.0 == crate::hid_telephony::PAGE_TELEPHONY
                    && matches!(
                        f.top_usage.1,
                        crate::hid_telephony::USAGE_TEL_PHONE
                            | crate::hid_telephony::USAGE_TEL_HEADSET
                    )
                {
                    has_telephony = true;
                }
                if f.top_usage.0 == crate::hid_digitizer::PAGE_DIGITIZER
                    && matches!(
                        f.top_usage.1,
                        crate::hid_digitizer::USAGE_DIG_DIGITIZER
                            | crate::hid_digitizer::USAGE_DIG_PEN
                            | crate::hid_digitizer::USAGE_DIG_STYLUS
                    )
                {
                    has_digitizer = true;
                }
                if f.top_usage
                    == (
                        crate::corp_desk::PAGE_BRAILLE,
                        crate::corp_desk::USAGE_BRAILLE_DISPLAY,
                    )
                    || f.usage_page == crate::corp_desk::PAGE_BRAILLE
                {
                    has_braille = true;
                }
                if f.top_usage
                    == (
                        crate::hid_pos_scanner::PAGE_POS_SCANNER,
                        crate::hid_pos_scanner::USAGE_POS_BARCODE_SCANNER,
                    )
                    || f.usage_page == crate::hid_pos_scanner::PAGE_POS_SCANNER
                {
                    has_pos_scanner = true;
                }
            }
        }

        // Single fused pass over vendor pipes (replaces 5 separate scans).
        let mut has_via = false;
        let mut has_wooting_he = false;
        let mut has_hidpp = false;
        let mut has_stream_dock = false;
        for p in &m.vendor_pipes {
            if p.usage_page == 0xFF60 && p.input_bytes == 32 && p.output_bytes == 32 {
                has_via = true;
            }
            if matches!(
                p.usage_page,
                USAGE_PAGE_WOOTING_ANALOG_V2
                    | USAGE_PAGE_WOOTING_ANALOG_V1
                    | USAGE_PAGE_WOOTING_ARM_CFG
            ) {
                has_wooting_he = true;
            }
            // Guard HID++ 2.0 with Logitech VID so Razer 0xFF00 vendor pipes never receive HID++ pings.
            if vid == VID_LOGITECH
                && p.usage_page == 0xFF00
                && matches!(p.report_id, 0x10 | 0x11)
                && p.output_bytes >= 6
                && p.input_bytes >= 6
            {
                has_hidpp = true;
            }
            if p.usage_page == USAGE_PAGE_PLOVER_STENO {
                has_plover = true;
            }
            if p.usage_page == crate::desk_rescue::USAGE_PAGE_STREAM_DOCK && p.output_bytes >= 512 {
                has_stream_dock = true;
            }
        }

        if has_lamparray {
            hints.push(DescriptorProbeHint::LampArray);
        }
        if has_via {
            hints.push(DescriptorProbeHint::ViaVial);
        }
        if has_wooting_he {
            hints.push(DescriptorProbeHint::HallEffect);
        }
        if has_hidpp {
            hints.push(DescriptorProbeHint::Hidpp20);
        }
        if has_haptics {
            hints.push(DescriptorProbeHint::HidHaptics);
        }
        if has_plover {
            hints.push(DescriptorProbeHint::PloverSteno);
        }
        if has_multiaxis {
            hints.push(DescriptorProbeHint::MultiAxis);
        }
        if has_radial {
            hints.push(DescriptorProbeHint::RadialController);
        }
        if has_sensor {
            hints.push(DescriptorProbeHint::HidSensor);
        }
        if has_stream_dock {
            hints.push(DescriptorProbeHint::StreamDock);
        }
        if has_ups {
            hints.push(DescriptorProbeHint::HidUps);
        }
        if has_telephony {
            hints.push(DescriptorProbeHint::HidTelephony);
        }
        if has_digitizer {
            hints.push(DescriptorProbeHint::HidDigitizer);
        }
        if has_braille {
            hints.push(DescriptorProbeHint::HidBraille);
        }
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
    let mut hints = if let Some(map) = candidate.report_map() {
        classify_descriptor(vid, Some(map), candidate.feature_len)
    } else if let Some(meta) = candidate.hid_meta() {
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

    if dualsense::is_dualsense(vid, pid) && !hints.contains(&DescriptorProbeHint::DualSense) {
        let dualsense_shape = candidate.output_len >= 48
            || (candidate.usage_page == USAGE_PAGE_GENERIC_DESKTOP && candidate.usage == 0x05)
            || candidate.report_map().is_some_and(|m| {
                m.fields
                    .values()
                    .flatten()
                    .any(|f| f.top_usage == (USAGE_PAGE_GENERIC_DESKTOP, 0x05))
                    || m.fields.contains_key(&(ReportKind::Output, dualsense::DUALSENSE_USB_REPORT_ID))
                    || m.fields.contains_key(&(ReportKind::Output, dualsense::DUALSENSE_BT_REPORT_ID))
            })
            || candidate.hid_meta().is_some_and(|m| {
                m.fields.iter().any(|f| {
                    hid_meta_top_usage(m, f.link_collection) == (USAGE_PAGE_GENERIC_DESKTOP, 0x05)
                        || (f.kind == MetaReportKind::Output
                            && matches!(
                                f.report_id,
                                dualsense::DUALSENSE_USB_REPORT_ID | dualsense::DUALSENSE_BT_REPORT_ID
                            ))
                })
            });
        if dualsense_shape {
            hints.push(DescriptorProbeHint::DualSense);
        }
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
    if crate::oem_rgb::match_oem_rgb_shape(
        vid,
        pid,
        candidate.usage_page,
        candidate.usage,
        candidate.feature_len,
        |id, min_len| candidate.supports_feature_report(id, min_len),
        |id, min_len| candidate.supports_output_report(id, min_len),
    )
    .is_some()
        && !hints.contains(&DescriptorProbeHint::OemRgb)
    {
        hints.push(DescriptorProbeHint::OemRgb);
    }
    if crate::desk_hardware::classify_desk_audio(vid, pid).is_some()
        && (candidate.usage_page >= 0xFF00 || candidate.usage_page == 0x0B)
        && !hints.contains(&DescriptorProbeHint::DeskAudio)
    {
        hints.push(DescriptorProbeHint::DeskAudio);
    }
    if crate::desk_hardware::classify_cooling_hub(vid, pid).is_some()
        && candidate.usage_page >= 0xFF00
        && !hints.contains(&DescriptorProbeHint::CoolingHub)
    {
        hints.push(DescriptorProbeHint::CoolingHub);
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
        && candidate.usage_page != 0xFF31
        && ((candidate.output_len >= 64
            && (candidate.supports_output_report(0x03, 64)
                || candidate.supports_output_report(0x00, 64)))
            || (candidate.output_len == 0 && candidate.input_len >= 64))
        && !hints.contains(&DescriptorProbeHint::OemRgb)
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

    if (crate::desk_rescue::is_known_stream_dock(vid, pid)
        || (candidate.usage_page == crate::desk_rescue::USAGE_PAGE_STREAM_DOCK
            && candidate.output_len >= 512))
        && (candidate.usage_page == crate::desk_rescue::USAGE_PAGE_STREAM_DOCK
            || candidate.output_len >= 512)
        && !hints.contains(&DescriptorProbeHint::StreamDock)
    {
        hints.push(DescriptorProbeHint::StreamDock);
    }

    if vid == crate::desk_rescue::VID_VEC_INFINITY
        && pid == crate::desk_rescue::PID_VEC_INFINITY_FOOT_PEDAL
        && !hints.contains(&DescriptorProbeHint::FootPedal)
    {
        hints.push(DescriptorProbeHint::FootPedal);
    }

    if crate::nintendo::is_known_wiimote_family(vid, pid)
        && ((candidate.usage_page == 0x0001 && matches!(candidate.usage, 0x0004 | 0x0005))
            || candidate.usage_page >= 0xFF00)
        && !hints.contains(&DescriptorProbeHint::NintendoWii)
    {
        hints.push(DescriptorProbeHint::NintendoWii);
    }

    if crate::nintendo::is_known_switch_family(vid, pid)
        && ((candidate.usage_page == 0x0001 && matches!(candidate.usage, 0x0004 | 0x0005))
            || candidate.usage_page >= 0xFF00)
        && !hints.contains(&DescriptorProbeHint::NintendoSwitch)
    {
        hints.push(DescriptorProbeHint::NintendoSwitch);
    }

    if crate::legacy_surfaces::is_known_spacemouse(vid, pid)
        && ((candidate.usage_page == 0x0001 && candidate.usage == 0x0008)
            || candidate.usage_page >= 0xFF00)
        && !hints.contains(&DescriptorProbeHint::SpaceMouse)
    {
        hints.push(DescriptorProbeHint::SpaceMouse);
    }

    if crate::legacy_surfaces::is_known_powermate(vid, pid)
        && (matches!(candidate.usage_page, 0x0001 | 0x000C) || candidate.usage_page >= 0xFF00)
        && (candidate.input_len >= 2 || candidate.output_len >= 1)
        && !hints.contains(&DescriptorProbeHint::PowerMate)
    {
        hints.push(DescriptorProbeHint::PowerMate);
    }

    if crate::legacy_surfaces::is_known_contour_shuttle(vid, pid)
        && (matches!(candidate.usage_page, 0x0001 | 0x000C) || candidate.usage_page >= 0xFF00)
        && candidate.input_len >= 5
        && !hints.contains(&DescriptorProbeHint::ContourShuttle)
    {
        hints.push(DescriptorProbeHint::ContourShuttle);
    }

    if crate::legacy_surfaces::is_known_steam_controller(vid, pid)
        && (candidate.feature_len >= 64 || candidate.input_len >= 64)
        && !hints.contains(&DescriptorProbeHint::SteamController)
    {
        hints.push(DescriptorProbeHint::SteamController);
    }

    if crate::bench_assistive::is_known_fnirsi_meter(vid, pid)
        && candidate.usage_page >= 0xFF00
        && (candidate.input_len >= 64 || candidate.output_len >= 64)
        && !hints.contains(&DescriptorProbeHint::FnirsiPowerMeter)
    {
        hints.push(DescriptorProbeHint::FnirsiPowerMeter);
    }

    if crate::retro_bus::is_known_classic_trackball(vid, pid)
        && ((candidate.usage_page == 0x0001 && candidate.usage == 0x0002)
            || candidate.usage_page >= 0xFF00)
        && !hints.contains(&DescriptorProbeHint::ClassicTrackball)
    {
        hints.push(DescriptorProbeHint::ClassicTrackball);
    }

    if crate::remote_control::is_known_apple_ir(vid, pid)
        && ((candidate.usage_page == 0x000C && candidate.usage == 0x0001)
            || candidate.usage_page >= 0xFF00)
        && !hints.contains(&DescriptorProbeHint::AppleIr)
    {
        hints.push(DescriptorProbeHint::AppleIr);
    }

    if crate::remote_control::is_known_media_remote(vid, pid)
        && !(vid == VID_LOGITECH && candidate.usage_page == 0xFF00)
        && ((candidate.usage_page == 0x000C && candidate.usage == 0x0001)
            || (vid == VID_LOGITECH
                && candidate.usage_page == 0x0001
                && candidate.usage == 0x0006))
        && !hints.contains(&DescriptorProbeHint::MediaRemote)
    {
        hints.push(DescriptorProbeHint::MediaRemote);
    }

    if crate::retro_adapters::is_known_gamecube_adapter(vid, pid)
        && (candidate.usage_page >= 0xFF00 || candidate.input_len >= 37)
        && !hints.contains(&DescriptorProbeHint::GameCubeAdapter)
    {
        hints.push(DescriptorProbeHint::GameCubeAdapter);
    }

    if crate::retro_adapters::is_known_dualshock3(vid, pid)
        && ((candidate.usage_page == 0x0001 && matches!(candidate.usage, 0x0004 | 0x0005))
            || candidate.input_len >= 49)
        && !hints.contains(&DescriptorProbeHint::DualShock3)
    {
        hints.push(DescriptorProbeHint::DualShock3);
    }

    if crate::pos_rhythm_scales::is_known_ghl_dongle(vid, pid)
        && ((candidate.usage_page == 0x0001 && matches!(candidate.usage, 0x0004 | 0x0005))
            || candidate.usage_page >= 0xFF00)
        && !hints.contains(&DescriptorProbeHint::GhlGuitar)
    {
        hints.push(DescriptorProbeHint::GhlGuitar);
    }

    if crate::pos_rhythm_scales::is_known_taiko_drum(vid, pid)
        && ((candidate.usage_page == 0x0001 && matches!(candidate.usage, 0x0004 | 0x0005))
            || candidate.usage_page >= 0xFF00)
        && !hints.contains(&DescriptorProbeHint::TaikoDrum)
    {
        hints.push(DescriptorProbeHint::TaikoDrum);
    }

    if (candidate.usage_page == crate::pos_rhythm_scales::USAGE_PAGE_WEIGHING_SCALE
        || (crate::pos_rhythm_scales::is_known_usb_scale(vid, pid)
            && (candidate.usage_page >= 0xFF00 || candidate.input_len >= 6)))
        && !hints.contains(&DescriptorProbeHint::UsbScale)
    {
        hints.push(DescriptorProbeHint::UsbScale);
    }

    if crate::pos_rhythm_scales::is_known_pcsensor_footswitch(vid, pid)
        && candidate.usage_page >= 0xFF00
        && !hints.contains(&DescriptorProbeHint::PcSensorFootSwitch)
    {
        hints.push(DescriptorProbeHint::PcSensorFootSwitch);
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

    if candidate.report_map().is_some() {
        if hints.len() > 1 {
            hints.retain(|h| *h != DescriptorProbeHint::GenericHid);
        }
        hints.sort_by_key(|h| std::cmp::Reverse(h.priority()));
        hints.dedup();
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
    } else if hints.len() > 1 {
        hints.retain(|h| *h != DescriptorProbeHint::GenericHid);
    }
    hints.sort_by_key(|h| std::cmp::Reverse(h.priority()));
    hints.dedup();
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
    pub report_map: Option<std::sync::Arc<CompiledReportMap>>,
    pub hid_meta: Option<std::sync::Arc<research::Metadata>>,
    pub has_haptics: bool,
}

fn generic_backend(
    active_candidate: Option<&CandidateEndpoint>,
    hints: &[DescriptorProbeHint],
) -> Box<dyn CapabilityBackend> {
    Box::new(GenericHidBackend {
        name: active_candidate.and_then(|c| c.name.clone()),
        report_map: active_candidate.and_then(CandidateEndpoint::report_map_arc),
        hid_meta: active_candidate.and_then(CandidateEndpoint::hid_meta_arc),
        has_haptics: hints.contains(&DescriptorProbeHint::HidHaptics),
    })
}

impl CapabilityBackend for GenericHidBackend {
    fn dialect(&self) -> &'static str {
        "hid-generic"
    }
    fn describe(&self) -> HardwareDescriptor {
        let mut has_input = false;
        let mut has_output = false;
        let mut has_feature = false;
        if let Some(m) = &self.report_map {
            has_input |= m.fields.keys().any(|(k, _)| *k == ReportKind::Input);
            has_output |= m.fields.keys().any(|(k, _)| *k == ReportKind::Output);
            has_feature |= m.fields.keys().any(|(k, _)| *k == ReportKind::Feature);
        }
        // Union HidP_* metadata when present so caps that HidP_SetData cannot place still surface.
        if let Some(meta) = &self.hid_meta {
            has_input |= meta.fields.iter().any(|f| f.kind == MetaReportKind::Input);
            has_output |= meta.fields.iter().any(|f| f.kind == MetaReportKind::Output);
            has_feature |= meta.fields.iter().any(|f| f.kind == MetaReportKind::Feature);
        }
        let mut capabilities = Vec::new();
        if has_input {
            capabilities.push("hid-input");
        }
        if has_output {
            capabilities.push("hid-output");
        }
        if has_feature {
            capabilities.push("hid-feature");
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
    fn dialect(&self) -> &'static str {
        "razer"
    }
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
        crate::safety::gate_write(crate::safety::WriteClass::HardwareConfig, Some(0x1532))?;
        capability::set_dpi(&self.0, x, y, Store::Volatile, Cause::Momentary)?;
        let (rx, ry) = capability::dpi(&self.0)?;
        let stages = crate::writes::read_persisted_dpi_stages(&self.0)
            .into_iter()
            .map(|s| (s, s))
            .collect();
        Ok(DpiInfo {
            x: rx,
            y: ry,
            default_x: None,
            default_y: None,
            stages,
        })
    }

    fn read_polling_hz(&self) -> Option<u16> {
        let hz = capability::polling_rate_hz_hires(&self.0)
            .or_else(|| capability::polling_rate_hz(&self.0).ok())?;
        u16::try_from(hz).ok()
    }

    fn write_polling_hz(&self, hz: u16) -> Result<u16> {
        crate::safety::gate_write(crate::safety::WriteClass::HardwareConfig, Some(0x1532))?;
        let actual = if hz > 1000 && capability::polling_rate_hz_hires(&self.0).is_some() {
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
        crate::safety::gate_write(crate::safety::WriteClass::Lighting, Some(0x1532))?;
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
        crate::safety::gate_write(crate::safety::WriteClass::HardwareConfig, Some(0x1532))?;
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

/// Cold/shared per-endpoint descriptor, OS path, and Report-ID length metadata stored behind an
/// `Arc` on [`CandidateEndpoint`] so the hot routing record stays compact (`<= 168B` on 64-bit)
/// and cloning into `sibling_endpoints` is a refcount bump.
#[derive(Debug, Clone, Default)]
pub struct CandidateEndpointMeta {
    /// Exact OS HID path for this specific top-level collection (distinct across sibling TLCs
    /// even when `link.os_unit_key` is a shared Windows ContainerId or Linux `path_instance`).
    pub device_path: Option<crate::transport::DevicePath>,
    pub report_map: Option<Arc<CompiledReportMap>>,
    /// Normalized Windows `HidP_*` preparsed metadata (no raw bit offsets; zero kernel driver).
    pub hid_meta: Option<Arc<research::Metadata>>,
    /// Per-Report-ID Feature report lengths (wire bytes, Report ID included) when known.
    pub feature_reports: BTreeMap<u8, u16>,
    /// Per-Report-ID Output report lengths (wire bytes, Report ID included) when known.
    pub output_reports: BTreeMap<u8, u16>,
}

impl CandidateEndpointMeta {
    /// True when no optional path, descriptor, metadata, or per-ID report length is populated.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.device_path.is_none()
            && self.report_map.is_none()
            && self.hid_meta.is_none()
            && self.feature_reports.is_empty()
            && self.output_reports.is_empty()
    }

    /// Wrap non-empty metadata in `Some(Arc::new(self))`; returns `None` without allocating when empty.
    #[must_use]
    pub fn into_opt_arc(self) -> Option<Arc<Self>> {
        (!self.is_empty()).then(|| Arc::new(self))
    }
}

/// One candidate OS HID endpoint supplied to [`UniversalDeviceRouter::route`] or
/// [`UniversalSession::reconcile`].
#[derive(Debug, Clone)]
pub struct CandidateEndpoint {
    pub link: TransportLink,
    pub name: Option<String>,
    pub usage_page: u16,
    pub usage: u16,
    pub input_len: u16,
    pub output_len: u16,
    pub feature_len: u16,
    pub extra: Option<Arc<CandidateEndpointMeta>>,
}

impl CandidateEndpoint {
    #[must_use]
    pub fn device_path(&self) -> Option<&crate::transport::DevicePath> {
        self.extra.as_deref().and_then(|m| m.device_path.as_ref())
    }

    #[must_use]
    pub fn report_map(&self) -> Option<&CompiledReportMap> {
        self.extra.as_deref().and_then(|m| m.report_map.as_deref())
    }

    #[must_use]
    pub fn report_map_arc(&self) -> Option<Arc<CompiledReportMap>> {
        self.extra.as_deref().and_then(|m| m.report_map.clone())
    }

    #[must_use]
    pub fn hid_meta(&self) -> Option<&research::Metadata> {
        self.extra.as_deref().and_then(|m| m.hid_meta.as_deref())
    }

    #[must_use]
    pub fn hid_meta_arc(&self) -> Option<Arc<research::Metadata>> {
        self.extra.as_deref().and_then(|m| m.hid_meta.clone())
    }

    #[must_use]
    pub fn feature_reports(&self) -> Option<&BTreeMap<u8, u16>> {
        self.extra
            .as_deref()
            .map(|m| &m.feature_reports)
            .filter(|m| !m.is_empty())
    }

    #[must_use]
    pub fn output_reports(&self) -> Option<&BTreeMap<u8, u16>> {
        self.extra
            .as_deref()
            .map(|m| &m.output_reports)
            .filter(|m| !m.is_empty())
    }

    /// True if this collection declares a Feature report for `report_id` of at least `min_len`
    /// wire bytes. Falls back to `feature_len >= min_len` only when no per-ID descriptor map
    /// (`feature_reports`, `report_map`, or `hid_meta`) is available.
    #[must_use]
    pub fn supports_feature_report(&self, report_id: u8, min_len: u16) -> bool {
        if let Some(reports) = self.feature_reports() {
            return reports.get(&report_id).copied().unwrap_or(0) >= min_len;
        }
        if let Some(map) = self.report_map() {
            if let Some(pipe) = map
                .vendor_pipes
                .iter()
                .find(|p| p.report_id == report_id && p.feature_bytes > 0)
            {
                let wire = pipe.feature_bytes.saturating_add(1);
                return wire >= min_len;
            }
            let has_any_feature = map
                .fields
                .keys()
                .any(|(k, _)| *k == ReportKind::Feature);
            if has_any_feature {
                return map.fields.contains_key(&(ReportKind::Feature, report_id))
                    && self.feature_len >= min_len;
            }
        }
        if let Some(meta) = self.hid_meta() {
            let has_any_feature = meta.fields.iter().any(|f| f.kind == MetaReportKind::Feature);
            if has_any_feature {
                return meta
                    .fields
                    .iter()
                    .any(|f| f.kind == MetaReportKind::Feature && f.report_id == report_id)
                    && self.feature_len >= min_len;
            }
        }
        self.feature_len >= min_len
    }

    /// True if this collection declares an Output report for `report_id` of at least `min_len`
    /// wire bytes. Falls back to `output_len >= min_len` only when no per-ID descriptor map
    /// (`output_reports`, `report_map`, or `hid_meta`) is available.
    #[must_use]
    pub fn supports_output_report(&self, report_id: u8, min_len: u16) -> bool {
        if let Some(reports) = self.output_reports() {
            return reports.get(&report_id).copied().unwrap_or(0) >= min_len;
        }
        if let Some(map) = self.report_map() {
            if let Some(pipe) = map
                .vendor_pipes
                .iter()
                .find(|p| p.report_id == report_id && p.output_bytes > 0)
            {
                let wire = pipe.output_bytes.saturating_add(1);
                return wire >= min_len;
            }
            let has_any_output = map
                .fields
                .keys()
                .any(|(k, _)| *k == ReportKind::Output);
            if has_any_output {
                return map.fields.contains_key(&(ReportKind::Output, report_id))
                    && self.output_len >= min_len;
            }
        }
        if let Some(meta) = self.hid_meta() {
            let has_any_output = meta.fields.iter().any(|f| f.kind == MetaReportKind::Output);
            if has_any_output {
                return meta
                    .fields
                    .iter()
                    .any(|f| f.kind == MetaReportKind::Output && f.report_id == report_id)
                    && self.output_len >= min_len;
            }
        }
        self.output_len >= min_len
    }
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

type CandidateRank<'a> = (
    u8,
    u8,
    bool,
    u16,
    u16,
    u16,
    u16,
    u16,
    std::cmp::Reverse<&'a str>,
    std::cmp::Reverse<Option<&'a std::ffi::OsStr>>,
);

type EndpointGroupKey = (u8, u16, String);

fn endpoint_group_key(link: &TransportLink) -> EndpointGroupKey {
    (link.kind as u8, link.vid, PhysicalUnitResolver::canonical_key(link))
}

fn rank_with_hints<'a>(c: &'a CandidateEndpoint, hints: &[DescriptorProbeHint]) -> CandidateRank<'a> {
    let best_hint = hints.iter().map(|h| h.priority()).max().unwrap_or(0);
    (
        best_hint,
        wooting_collection_tiebreak(c.usage_page),
        c.report_map().is_some(),
        c.feature_len,
        c.output_len,
        c.input_len,
        c.usage_page,
        c.usage,
        std::cmp::Reverse(c.link.os_unit_key.as_str()),
        std::cmp::Reverse(c.device_path().map(|p| p.as_os_str())),
    )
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
        .max_by_key(|c| {
            let hints = classify_candidate(c);
            rank_with_hints(c, &hints)
        })
}

struct EndpointGroup<'a> {
    best_idx: usize,
    best_rank: CandidateRank<'a>,
    fallback_os_battery: Option<(&'a str, BatteryInfo)>,
    members: Vec<usize>,
}

struct GroupIndex<'a> {
    permitted: Vec<&'a CandidateEndpoint>,
    hints_by_idx: Vec<Vec<DescriptorProbeHint>>,
    groups: BTreeMap<EndpointGroupKey, EndpointGroup<'a>>,
}

impl<'a> GroupIndex<'a> {
    fn build(candidates: &'a [CandidateEndpoint]) -> Self {
        let policy = crate::ambient_workplace::active_workplace_policy();
        let permitted: Vec<&'a CandidateEndpoint> = candidates
            .iter()
            .filter(|c| policy.permits_vid(c.link.vid))
            .collect();
        let mut hints_by_idx = Vec::with_capacity(permitted.len());
        let mut groups: BTreeMap<EndpointGroupKey, EndpointGroup<'a>> = BTreeMap::new();
        for (idx, c) in permitted.iter().enumerate() {
            let hints = classify_candidate(c);
            let rank = rank_with_hints(c, &hints);
            hints_by_idx.push(hints);
            let key = endpoint_group_key(&c.link);
            match groups.get_mut(&key) {
                Some(g) => {
                    if let Some(bat) = c.link.os_battery {
                        let cand_key = c.link.os_unit_key.as_str();
                        let replace = match g.fallback_os_battery {
                            None => true,
                            Some((prev_key, prev_bat)) => {
                                cand_key < prev_key
                                    || (cand_key == prev_key && bat.percent > prev_bat.percent)
                            }
                        };
                        if replace {
                            g.fallback_os_battery = Some((cand_key, bat));
                        }
                    }
                    if rank > g.best_rank {
                        g.best_idx = idx;
                        g.best_rank = rank;
                    }
                    g.members.push(idx);
                }
                None => {
                    groups.insert(
                        key,
                        EndpointGroup {
                            best_idx: idx,
                            best_rank: rank,
                            fallback_os_battery: c
                                .link
                                .os_battery
                                .map(|b| (c.link.os_unit_key.as_str(), b)),
                            members: vec![idx],
                        },
                    );
                }
            }
        }
        Self {
            permitted,
            hints_by_idx,
            groups,
        }
    }

    fn resolved_links(&self) -> Vec<TransportLink> {
        self.groups
            .values()
            .map(|g| {
                let mut link = self.permitted[g.best_idx].link.clone();
                if link.os_battery.is_none() {
                    link.os_battery = g.fallback_os_battery.map(|(_, b)| b);
                }
                link
            })
            .collect()
    }

    fn ranked_members(&self, group_key: &EndpointGroupKey) -> Vec<usize> {
        let Some(g) = self.groups.get(group_key) else {
            return Vec::new();
        };
        let mut idxs = g.members.clone();
        idxs.sort_by(|&a, &b| {
            let ra = rank_with_hints(self.permitted[a], &self.hints_by_idx[a]);
            let rb = rank_with_hints(self.permitted[b], &self.hints_by_idx[b]);
            rb.cmp(&ra)
        });
        idxs
    }

    /// Try opening the primary backend in descending rank order across `group_key`'s candidates
    /// that carry a specialized (non-`GenericHid`) hint, plus `best_idx`. Prevents a failed or
    /// locked sibling collection from degrading a multi-collection device to `hid-generic` when
    /// another ranked sibling opens cleanly.
    fn open_group_primary<F>(
        &self,
        group_key: &EndpointGroupKey,
        open_backend: &F,
    ) -> (Option<usize>, Vec<DescriptorProbeHint>, Box<dyn CapabilityBackend>)
    where
        F: Fn(&CandidateEndpoint, &[DescriptorProbeHint]) -> Option<Box<dyn CapabilityBackend>>,
    {
        let Some(g) = self.groups.get(group_key) else {
            let hints = vec![DescriptorProbeHint::GenericHid];
            let backend = generic_backend(None, &hints);
            return (None, hints, backend);
        };
        let ranked = self.ranked_members(group_key);
        for &idx in &ranked {
            let hints = &self.hints_by_idx[idx];
            let has_specialized = hints.iter().any(|h| *h != DescriptorProbeHint::GenericHid);
            if idx != g.best_idx && !has_specialized {
                continue;
            }
            if let Some(backend) = open_backend(self.permitted[idx], hints) {
                return (Some(idx), hints.clone(), backend);
            }
        }
        let best_idx = g.best_idx;
        let best_candidate = Some(self.permitted[best_idx]);
        let best_hints = self.hints_by_idx[best_idx].clone();
        let backend = generic_backend(best_candidate, &best_hints);
        (Some(best_idx), best_hints, backend)
    }

    fn sibling_indices_for(
        &self,
        group_key: &EndpointGroupKey,
        exclude_idx: Option<usize>,
    ) -> Vec<usize> {
        let Some(g) = self.groups.get(group_key) else {
            return Vec::new();
        };
        let primary_idx = exclude_idx.unwrap_or(g.best_idx);
        let mut sibling_idxs: Vec<usize> = g
            .members
            .iter()
            .copied()
            .filter(|&idx| idx != primary_idx)
            .filter(|&idx| {
                let c = self.permitted[idx];
                c.usage_page >= 0xFF00
                    || self.hints_by_idx[idx]
                        .iter()
                        .any(|h| *h != DescriptorProbeHint::GenericHid)
            })
            .collect();
        sibling_idxs.sort_by(|&a, &b| {
            let ca = self.permitted[a];
            let cb = self.permitted[b];
            let ha = self.hints_by_idx[a].iter().map(|h| h.priority()).max().unwrap_or(0);
            let hb = self.hints_by_idx[b].iter().map(|h| h.priority()).max().unwrap_or(0);
            (
                std::cmp::Reverse(ha),
                ca.usage_page,
                ca.usage,
                ca.link.os_unit_key.as_str(),
                ca.device_path().map(|p| p.as_os_str()),
            )
                .cmp(&(
                    std::cmp::Reverse(hb),
                    cb.usage_page,
                    cb.usage,
                    cb.link.os_unit_key.as_str(),
                    cb.device_path().map(|p| p.as_os_str()),
                ))
        });
        sibling_idxs
    }

    fn siblings_for_indices(&self, sibling_idxs: &[usize]) -> Vec<CandidateEndpoint> {
        sibling_idxs
            .iter()
            .map(|&idx| self.permitted[idx].clone())
            .collect()
    }
}

/// Stateless orchestrator that deduplicates multi-transport endpoints via [`PhysicalUnitResolver`],
/// selects the highest-priority control collection per unit, classifies it via
/// [`classify_candidate`], invokes a protocol opener, falls back to [`GenericHidBackend`], and
/// automatically layers [`FallbackBatteryBackend`].
pub struct UniversalDeviceRouter;

/// Derive the honest [`SchemaSource`] for `candidate` from its compiled report map provenance
/// or Windows `HidP_*` fallback metadata.
#[must_use]
pub fn schema_source_for(candidate: Option<&CandidateEndpoint>) -> SchemaSource {
    let Some(c) = candidate else {
        return SchemaSource::CapsOnly;
    };
    if let Some(map) = c.report_map() {
        return match map.origin {
            crate::transport::hid_schema::ReportMapOrigin::RawDescriptor => {
                SchemaSource::RawDescriptorMap
            }
            crate::transport::hid_schema::ReportMapOrigin::WindowsHidParser => {
                SchemaSource::WindowsHidParser
            }
        };
    }
    if c.hid_meta().is_some() {
        SchemaSource::WindowsHidParser
    } else {
        SchemaSource::CapsOnly
    }
}

impl UniversalDeviceRouter {
    pub fn route<F>(candidates: &[CandidateEndpoint], open_backend: F) -> Vec<ProbedDevice>
    where
        F: Fn(&CandidateEndpoint, &[DescriptorProbeHint]) -> Option<Box<dyn CapabilityBackend>>,
    {
        let index = GroupIndex::build(candidates);
        let links = index.resolved_links();
        let resolved = PhysicalUnitResolver::resolve(&links);

        let mut out = Vec::with_capacity(resolved.len());
        for unit in resolved {
            let group_key = endpoint_group_key(&unit.active_link);
            let (active_idx, hints, raw_backend) =
                index.open_group_primary(&group_key, &open_backend);
            let active_candidate = active_idx.map(|i| index.permitted[i]);
            let schema_source = schema_source_for(active_candidate);
            let sibling_idxs = index.sibling_indices_for(&group_key, active_idx);
            let auxiliary_backends = collect_auxiliary_backends_indexed(
                raw_backend.dialect(),
                hints.first().copied(),
                &index,
                &sibling_idxs,
                &open_backend,
            );
            let sibling_endpoints = index.siblings_for_indices(&sibling_idxs);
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
            | DescriptorProbeHint::OemRgb
            | DescriptorProbeHint::DeskAudio
            | DescriptorProbeHint::CoolingHub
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
            | DescriptorProbeHint::PosScanner
            | DescriptorProbeHint::StreamDock
            | DescriptorProbeHint::NintendoWii
            | DescriptorProbeHint::NintendoSwitch
            | DescriptorProbeHint::SpaceMouse
            | DescriptorProbeHint::PowerMate
            | DescriptorProbeHint::ContourShuttle
            | DescriptorProbeHint::SteamController
            | DescriptorProbeHint::FnirsiPowerMeter
            | DescriptorProbeHint::HidBraille
            | DescriptorProbeHint::ClassicTrackball
            | DescriptorProbeHint::AppleIr
            | DescriptorProbeHint::MediaRemote
            | DescriptorProbeHint::GameCubeAdapter
            | DescriptorProbeHint::DualShock3
            | DescriptorProbeHint::GhlGuitar
            | DescriptorProbeHint::TaikoDrum
            | DescriptorProbeHint::UsbScale
            | DescriptorProbeHint::PcSensorFootSwitch => true,
            DescriptorProbeHint::HidUps
            | DescriptorProbeHint::HidTelephony => candidate.report_map().is_some(),
            // Explicitly classified non-wire / descriptor-only / passive hints (no wildcard arm so
            // any new `DescriptorProbeHint` fails to compile until wired here):
            DescriptorProbeHint::Razer
            | DescriptorProbeHint::RazerAudio
            | DescriptorProbeHint::HidHaptics
            | DescriptorProbeHint::PloverSteno
            | DescriptorProbeHint::MultiAxis
            | DescriptorProbeHint::RadialController
            | DescriptorProbeHint::HidSensor
            | DescriptorProbeHint::HidDigitizer
            | DescriptorProbeHint::FootPedal
            | DescriptorProbeHint::GenericHid => false,
        });
        if needs_wire {
            if let Some(transport) = open_transport(candidate) {
                // Zero-alloc stack sort for the common case (<= 8 hints per endpoint).
                let mut stack_buf = [DescriptorProbeHint::GenericHid; 8];
                let mut heap_buf = Vec::new();
                let sorted_slice: &mut [DescriptorProbeHint] = if hints.len() <= stack_buf.len() {
                    stack_buf[..hints.len()].copy_from_slice(hints);
                    &mut stack_buf[..hints.len()]
                } else {
                    heap_buf.extend_from_slice(hints);
                    &mut heap_buf[..]
                };
                sorted_slice.sort_unstable_by_key(|h| std::cmp::Reverse(h.priority()));
                let mut prev_hint: Option<DescriptorProbeHint> = None;
                for &hint in sorted_slice.iter() {
                    if prev_hint == Some(hint) {
                        continue;
                    }
                    prev_hint = Some(hint);
                    match hint {
                        DescriptorProbeHint::LampArray => {
                            if let Ok(b) = LampArrayBackend::from_transport(
                                transport.as_ref(),
                                candidate.name.clone(),
                            ) {
                                return Some(Box::new(b));
                            }
                        }
                        DescriptorProbeHint::HallEffect => {
                            let wooting_proto = match candidate.usage_page {
                                USAGE_PAGE_WOOTING_ANALOG_V2 => Some(HallEffectProtocol::WootingV2),
                                USAGE_PAGE_WOOTING_ANALOG_V1 => Some(HallEffectProtocol::WootingV1),
                                USAGE_PAGE_WOOTING_ARM_CFG => Some(HallEffectProtocol::WootingArmCfg),
                                _ => candidate.report_map().and_then(|m| {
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
                        DescriptorProbeHint::ViaVial => {
                            if let Some(b) = ViaBackend::from_transport(
                                transport.as_ref(),
                                candidate.name.clone(),
                            ) {
                                return Some(Box::new(b));
                            }
                        }
                        DescriptorProbeHint::Hidpp20 => {
                            if !hidpp::is_receiver_pid(candidate.link.pid) {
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
                        }
                        DescriptorProbeHint::CompxMouse => {
                            if candidate.output_len > 0 || candidate.feature_len > 0 {
                                return Some(Box::new(crate::budget_peripherals::CompxMouseBackend::new(
                                    candidate.name.clone(),
                                    transport,
                                )));
                            }
                        }
                        DescriptorProbeHint::CorsairBragi => {
                            if candidate.output_len == 0 {
                                continue;
                            }
                            let uses_ids = transport.output_report_len(0x01).is_some()
                                || candidate
                                    .report_map()
                                    .is_some_and(|m| m.kind_uses_report_ids(ReportKind::Output));
                            let report_id = if uses_ids { 0x01 } else { 0x00 };
                            return Some(Box::new(crate::budget_peripherals::BragiBackend::new(
                                candidate.name.clone(),
                                report_id,
                                crate::budget_peripherals::BRAGI_TARGET_DIRECT,
                                transport,
                            )));
                        }
                        DescriptorProbeHint::Ch57xMacroPad => {
                            if candidate.output_len > 0 {
                                return Some(Box::new(crate::budget_peripherals::Ch57xMacroPadBackend::with_vid(
                                    candidate.name.clone(),
                                    candidate.link.vid,
                                    transport,
                                )));
                            }
                        }
                        DescriptorProbeHint::OemRgb => {
                            if let Some(family) = crate::oem_rgb::match_oem_rgb_shape(
                                candidate.link.vid,
                                candidate.link.pid,
                                candidate.usage_page,
                                candidate.usage,
                                candidate.feature_len,
                                |id, min_len| candidate.supports_feature_report(id, min_len),
                                |id, min_len| candidate.supports_output_report(id, min_len),
                            ) {
                                return Some(Box::new(crate::oem_rgb::OemKeyboardRgbBackend::new(
                                    candidate.name.clone(),
                                    candidate.link.vid,
                                    family,
                                    transport,
                                )));
                            }
                        }
                        DescriptorProbeHint::DeskAudio => {
                            if candidate.output_len > 0 || candidate.feature_len > 0 {
                                if let Some(family) = crate::desk_hardware::classify_desk_audio(
                                    candidate.link.vid,
                                    candidate.link.pid,
                                ) {
                                    return Some(Box::new(crate::desk_hardware::DeskAudioBackend::new(
                                        candidate.name.clone(),
                                        candidate.link.vid,
                                        family,
                                        transport,
                                    )));
                                }
                            }
                        }
                        DescriptorProbeHint::CoolingHub => {
                            if candidate.input_len > 0 {
                                if let Some(family) = crate::desk_hardware::classify_cooling_hub(
                                    candidate.link.vid,
                                    candidate.link.pid,
                                ) {
                                    return Some(Box::new(crate::desk_hardware::CoolingHubBackend::new(
                                        candidate.name.clone(),
                                        candidate.link.vid,
                                        family,
                                        transport,
                                    )));
                                }
                            }
                        }
                        DescriptorProbeHint::SteelSeries => {
                            if candidate.feature_len > 0 {
                                let wireless = candidate.link.kind != TransportLinkKind::WiredUsb;
                                return Some(Box::new(crate::budget_peripherals::SteelSeriesBackend::new(
                                    candidate.name.clone(),
                                    wireless,
                                    transport,
                                )));
                            }
                        }
                        DescriptorProbeHint::AsusRogWireless => {
                            if candidate.output_len == 0 {
                                continue;
                            }
                            let uses_ids = transport.output_report_len(0x03).is_some()
                                || candidate
                                    .report_map()
                                    .is_some_and(|m| m.kind_uses_report_ids(ReportKind::Output));
                            let report_id = if uses_ids { 0x03 } else { 0x00 };
                            return Some(Box::new(crate::argb_ecosystem::AsusRogWirelessBackend::new(
                                candidate.name.clone(),
                                report_id,
                                transport,
                            )));
                        }
                        DescriptorProbeHint::StreamDeck => {
                            if candidate.output_len > 0 || candidate.feature_len > 0 {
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
                        }
                        DescriptorProbeHint::SpeedEditor => {
                            if candidate.input_len > 0 || candidate.output_len > 0 {
                                return Some(Box::new(crate::studio_control::SpeedEditorBackend::new(
                                    candidate.name.clone(),
                                    transport,
                                )));
                            }
                        }
                        DescriptorProbeHint::StreamDock => {
                            if let Some(proto) = crate::desk_rescue::StreamDockProtocol::detect(
                                candidate.link.vid,
                                candidate.link.pid,
                                candidate.output_len,
                            ) {
                                return Some(Box::new(crate::desk_rescue::StreamDockBackend::new(
                                    candidate.name.clone().unwrap_or_else(|| "Stream Dock".to_string()),
                                    candidate.link.vid,
                                    proto,
                                    transport,
                                )));
                            }
                        }
                        DescriptorProbeHint::XKeys => {
                            if candidate.output_len > 0 {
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
                        }
                        DescriptorProbeHint::NzxtHue2 => {
                            if candidate.output_len >= 64 {
                                return Some(Box::new(crate::argb_ecosystem::NzxtHue2Backend::new(
                                    candidate.name.clone().unwrap_or_else(|| "NZXT Hue 2".to_string()),
                                    0,
                                    24,
                                    transport,
                                )));
                            }
                        }
                        DescriptorProbeHint::HyperXWireless => {
                            if candidate.output_len > 0 || candidate.feature_len > 0 {
                                return Some(Box::new(crate::argb_ecosystem::HyperXWirelessBackend::new(
                                    candidate.name.clone(),
                                    transport,
                                )));
                            }
                        }
                        DescriptorProbeHint::DualSense => {
                            if candidate.output_len > 0 {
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
                        }
                        DescriptorProbeHint::NintendoWii => {
                            if candidate.output_len > 0 || candidate.input_len > 0 {
                                if let Some(model) = crate::nintendo::NintendoModel::detect(
                                    candidate.link.vid,
                                    candidate.link.pid,
                                    candidate.name.as_deref(),
                                ) {
                                    return Some(Box::new(crate::nintendo::WiimoteBackend::new(
                                        transport.into(),
                                        model,
                                    )));
                                }
                            }
                        }
                        DescriptorProbeHint::NintendoSwitch => {
                            if candidate.output_len > 0 || candidate.input_len > 0 {
                                if let Some(model) = crate::nintendo::NintendoModel::detect(
                                    candidate.link.vid,
                                    candidate.link.pid,
                                    candidate.name.as_deref(),
                                ) {
                                    return Some(Box::new(crate::nintendo::SwitchControllerBackend::new(
                                        transport.into(),
                                        model,
                                    )));
                                }
                            }
                        }
                        DescriptorProbeHint::SteamController => {
                            if candidate.feature_len > 0 || candidate.input_len > 0 {
                                let wireless =
                                    candidate.link.pid == crate::legacy_surfaces::PID_STEAM_CONTROLLER_DONGLE;
                                return Some(Box::new(crate::legacy_surfaces::SteamControllerBackend::new(
                                    transport.into(),
                                    wireless,
                                )));
                            }
                        }
                        DescriptorProbeHint::GameCubeAdapter => {
                            if candidate.input_len > 0 {
                                return Some(Box::new(
                                    crate::retro_adapters::GameCubeAdapterBackend::new(transport.into()),
                                ));
                            }
                        }
                        DescriptorProbeHint::DualShock3 => {
                            if candidate.output_len > 0 || candidate.input_len > 0 {
                                return Some(Box::new(crate::retro_adapters::DualShock3Backend::new(
                                    transport.into(),
                                )));
                            }
                        }
                        DescriptorProbeHint::FlightPanel => {
                            if candidate.feature_len > 0 {
                                if let Some(model) = crate::flight_panels::FlightPanelModel::from_vid_pid(
                                    candidate.link.vid,
                                    candidate.link.pid,
                                ) {
                                    return Some(Box::new(crate::flight_panels::FlightPanelBackend::new(
                                        model,
                                        candidate.name.clone(),
                                        transport,
                                    )));
                                }
                            }
                        }
                        DescriptorProbeHint::SpaceMouse => {
                            if candidate.input_len > 0 {
                                return Some(Box::new(crate::legacy_surfaces::SpaceMouseBackend::new(
                                    transport.into(),
                                    candidate.link.vid,
                                    candidate
                                        .name
                                        .clone()
                                        .unwrap_or_else(|| "3DConnexion SpaceMouse".to_string()),
                                )));
                            }
                        }
                        DescriptorProbeHint::GhlGuitar => {
                            if candidate.output_len > 0 || candidate.input_len > 0 {
                                let is_ps4 = candidate.link.vid == crate::pos_rhythm_scales::VID_GHL_REDOCTANE
                                    && candidate.link.pid == crate::pos_rhythm_scales::PID_GHL_PS4;
                                return Some(Box::new(
                                    crate::pos_rhythm_scales::GhlGuitarBackend::new(
                                        transport.into(),
                                        is_ps4,
                                    )
                                    .with_vid(candidate.link.vid),
                                ));
                            }
                        }
                        DescriptorProbeHint::StatusBeacon => {
                            if candidate.feature_len > 0 || candidate.output_len > 0 {
                                if let Some(kind) = BeaconKind::from_vid_pid(candidate.link.vid, candidate.link.pid) {
                                    return Some(Box::new(StatusBeaconBackend::new(
                                        kind,
                                        candidate.name.clone(),
                                        transport,
                                    )));
                                }
                            }
                        }
                        DescriptorProbeHint::PowerMate => {
                            if candidate.input_len > 0 || candidate.output_len > 0 {
                                return Some(Box::new(crate::legacy_surfaces::PowerMateBackend::new(
                                    transport.into(),
                                )));
                            }
                        }
                        DescriptorProbeHint::ContourShuttle => {
                            if candidate.input_len > 0 {
                                if let Some(model) = crate::legacy_surfaces::ContourShuttleModel::detect(
                                    candidate.link.vid,
                                    candidate.link.pid,
                                ) {
                                    return Some(Box::new(crate::legacy_surfaces::ContourShuttleBackend::new(
                                        transport.into(),
                                        model,
                                    )));
                                }
                            }
                        }
                        DescriptorProbeHint::FnirsiPowerMeter => {
                            if candidate.output_len >= 64 && candidate.input_len >= 64 {
                                if let Some(model) = crate::bench_assistive::FnirsiModel::detect(
                                    candidate.link.vid,
                                    candidate.link.pid,
                                ) {
                                    return Some(Box::new(
                                        crate::bench_assistive::FnirsiPowerMeterBackend::new(
                                            transport.into(),
                                            model,
                                        ),
                                    ));
                                }
                            }
                        }
                        DescriptorProbeHint::ClassicTrackball => {
                            if candidate.input_len > 0 {
                                if let Some(model) = crate::retro_bus::ClassicTrackballModel::detect(
                                    candidate.link.vid,
                                    candidate.link.pid,
                                ) {
                                    return Some(Box::new(crate::retro_bus::TrackballBackend::new(
                                        transport.into(),
                                        model,
                                    )));
                                }
                            }
                        }
                        DescriptorProbeHint::TaikoDrum => {
                            if candidate.input_len > 0 {
                                return Some(Box::new(crate::pos_rhythm_scales::TaikoDrumBackend::new(
                                    transport.into(),
                                )));
                            }
                        }
                        DescriptorProbeHint::UsbScale => {
                            if candidate.input_len > 0 {
                                return Some(Box::new(
                                    crate::pos_rhythm_scales::UsbScaleBackend::new(
                                        transport.into(),
                                        candidate
                                            .name
                                            .clone()
                                            .unwrap_or_else(|| "USB HID Weighing Scale".to_string()),
                                    )
                                    .with_vid(candidate.link.vid),
                                ));
                            }
                        }
                        DescriptorProbeHint::Co2Mini => {
                            if candidate.feature_len >= 8 && candidate.input_len >= 8 {
                                return Some(Box::new(crate::env_desk::Co2MiniBackend::new(
                                    candidate.name.clone(),
                                    false,
                                    transport,
                                )));
                            }
                        }
                        DescriptorProbeHint::DctRelay => {
                            // 0x16C0:0x05DF is the shared Obdev V-USB generic ID: require both an
                            // explicit relay product-name prefix and an 8+ byte feature report.
                            if candidate.feature_len >= 8 {
                                if let Some(flavor) = crate::bench_assistive::HidRelayFlavor::detect(
                                    candidate.link.vid,
                                    candidate.link.pid,
                                    candidate.name.as_deref(),
                                ) {
                                    return Some(Box::new(crate::bench_assistive::UsbHidRelayBackend::new(
                                        transport.into(),
                                        flavor,
                                        8,
                                    )));
                                }
                            }
                        }
                        DescriptorProbeHint::DelcomIndicator => {
                            if candidate.feature_len >= 8 {
                                return Some(Box::new(crate::eink_industrial::DelcomIndicatorBackend::new(
                                    candidate.name.clone(),
                                    transport,
                                )));
                            }
                        }
                        DescriptorProbeHint::AppleIr => {
                            if candidate.input_len > 0 {
                                return Some(Box::new(crate::remote_control::AppleIrBackend::new(
                                    transport.into(),
                                )));
                            }
                        }
                        DescriptorProbeHint::PcSensorFootSwitch => {
                            if candidate.input_len > 0 || candidate.output_len > 0 {
                                return Some(Box::new(
                                    crate::pos_rhythm_scales::PcSensorFootSwitchBackend::new(
                                        transport.into(),
                                    ),
                                ));
                            }
                        }
                        DescriptorProbeHint::MediaRemote => {
                            if candidate.input_len > 0 {
                                if let Some(kind) = crate::remote_control::MediaRemoteKind::detect(
                                    candidate.link.vid,
                                    candidate.link.pid,
                                ) {
                                    return Some(Box::new(crate::remote_control::MediaRemoteBackend::new(
                                        transport.into(),
                                        kind,
                                    )));
                                }
                            }
                        }
                        DescriptorProbeHint::HidHaptics => {
                            if let Some(map) = candidate.report_map() {
                                if let Some(ctrl) =
                                    SimpleHapticsController::discover(map, candidate.name.clone())
            .map(|c| c.with_vid(Some(candidate.link.vid)))
                                {
                                    return Some(Box::new(ctrl));
                                }
                            }
                        }
                        DescriptorProbeHint::PosScanner => {
                            if candidate.input_len > 0 {
                                return Some(Box::new(crate::hid_pos_scanner::PosScannerBackend::new(
                                    candidate.name.clone(),
                                    transport,
                                )));
                            }
                        }
                        DescriptorProbeHint::HidBraille => {
                            if candidate.output_len == 0 {
                                continue;
                            }
                            let uses_ids = candidate
                                .report_map()
                                .is_some_and(|m| m.kind_uses_report_ids(ReportKind::Output));
                            let report_id = if uses_ids { 0x01 } else { 0x00 };
                            let cells = if uses_ids {
                                candidate.output_len.saturating_sub(1)
                            } else {
                                candidate.output_len
                            }
                            .clamp(1, 128);
                            return Some(Box::new(
                                crate::bench_assistive::BrailleDisplayBackend::new(
                                    transport.into(),
                                    usize::from(cells),
                                    report_id,
                                    candidate
                                        .name
                                        .clone()
                                        .unwrap_or_else(|| "HID Braille Display".to_string()),
                                )
                                .with_vid(candidate.link.vid),
                            ));
                        }
                        DescriptorProbeHint::HidUps => {
                            if let Some(map) = candidate.report_map() {
                                if let Some(parser) = crate::hid_ups::HidUpsParser::discover(map) {
                                    return Some(Box::new(crate::hid_ups::HidUpsBackend::new(
                                        candidate.name.clone(),
                                        parser,
                                        transport,
                                    )));
                                }
                            }
                        }
                        DescriptorProbeHint::HidTelephony => {
                            if let Some(map) = candidate.report_map() {
                                if let Some(ctrl) =
                                    crate::hid_telephony::HidTelephonyController::discover(map)
                                {
                                    return Some(Box::new(
                                        crate::hid_telephony::HidTelephonyBackend::new(
                                            candidate.name.clone(),
                                            ctrl,
                                            transport,
                                        )
                                        .with_vid(candidate.link.vid),
                                    ));
                                }
                            }
                        }
                        // Exhaustive no-wire / passive hints (no `_ =>` wildcard):
                        DescriptorProbeHint::Razer
                        | DescriptorProbeHint::RazerAudio
                        | DescriptorProbeHint::PloverSteno
                        | DescriptorProbeHint::MultiAxis
                        | DescriptorProbeHint::RadialController
                        | DescriptorProbeHint::HidSensor
                        | DescriptorProbeHint::HidDigitizer
                        | DescriptorProbeHint::FootPedal
                        | DescriptorProbeHint::GenericHid => {}
                    }
                }
            }
        }
        // Fallback when only HidHaptics matched (needs_wire == false).
        if hints.contains(&DescriptorProbeHint::HidHaptics) {
            if let Some(map) = candidate.report_map() {
                if let Some(ctrl) = SimpleHapticsController::discover(map, candidate.name.clone()) {
            let ctrl = ctrl.with_vid(Some(candidate.link.vid));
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
            slot_unit.active_link.os_battery = None;
            slot_unit.standby_links.clear();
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
    best_hints: Vec<DescriptorProbeHint>,
    active_device_path: Option<crate::transport::DevicePath>,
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

fn collect_auxiliary_backends_indexed<F>(
    primary_dialect: &'static str,
    primary_top_hint: Option<DescriptorProbeHint>,
    index: &GroupIndex<'_>,
    sibling_idxs: &[usize],
    open_backend: &F,
) -> Vec<Box<dyn CapabilityBackend>>
where
    F: Fn(&CandidateEndpoint, &[DescriptorProbeHint]) -> Option<Box<dyn CapabilityBackend>>,
{
    let mut auxiliary_backends: Vec<Box<dyn CapabilityBackend>> = Vec::new();
    for &idx in sibling_idxs {
        let sib = index.permitted[idx];
        let sib_hints = &index.hints_by_idx[idx];
        if primary_dialect != "hid-generic" && sib_hints.first().copied() == primary_top_hint {
            continue;
        }
        if let Some(sb) = open_backend(sib, sib_hints) {
            let sd = sb.dialect();
            if sd != primary_dialect && !auxiliary_backends.iter().any(|b| b.dialect() == sd) {
                auxiliary_backends.push(sb);
            }
        }
    }
    auxiliary_backends
}

impl UniversalSession {
    pub fn reconcile<F>(&mut self, candidates: &[CandidateEndpoint], open_backend: F) -> SessionDiff
    where
        F: Fn(&CandidateEndpoint, &[DescriptorProbeHint]) -> Option<Box<dyn CapabilityBackend>>,
    {
        const FALLBACK_GENERIC_HINTS: &[DescriptorProbeHint] = &[DescriptorProbeHint::GenericHid];

        let index = GroupIndex::build(candidates);
        let links = index.resolved_links();
        let resolved: BTreeMap<String, ResolvedUnit> = PhysicalUnitResolver::resolve(&links)
            .into_iter()
            .map(|u| (u.canonical_key.clone(), u))
            .collect();

        let mut diff = SessionDiff::default();

        // 1. Remove departed units (zero allocation when no units departed)
        self.entries.retain(|k, _| {
            if resolved.contains_key(k) {
                true
            } else {
                diff.removed.push(k.clone());
                false
            }
        });

        // 2. Add new units or reconcile/promote existing units
        for (key, unit) in resolved {
            let group_key = endpoint_group_key(&unit.active_link);
            let best_idx = index.groups.get(&group_key).map(|g| g.best_idx);
            let best_hints_slice = best_idx
                .map_or(FALLBACK_GENERIC_HINTS, |i| index.hints_by_idx[i].as_slice());

            if let Some(existing) = self.entries.get_mut(&key) {
                let same_active = existing.unit.active_link.kind == unit.active_link.kind
                    && existing.unit.active_link.os_unit_key == unit.active_link.os_unit_key;
                if same_active && existing.best_hints.as_slice() == best_hints_slice {
                    let current_primary_idx = existing
                        .active_device_path
                        .as_ref()
                        .and_then(|p| {
                            index.groups.get(&group_key).and_then(|g| {
                                g.members
                                    .iter()
                                    .copied()
                                    .find(|&idx| index.permitted[idx].device_path() == Some(p))
                            })
                        })
                        .or(best_idx);
                    let sibling_idxs = index.sibling_indices_for(&group_key, current_primary_idx);
                    let siblings_changed = existing.sibling_endpoints.len() != sibling_idxs.len()
                        || existing.sibling_endpoints.iter().zip(&sibling_idxs).any(|(a, &idx)| {
                            let b = index.permitted[idx];
                            a.link.os_unit_key != b.link.os_unit_key
                                || a.device_path() != b.device_path()
                                || a.usage_page != b.usage_page
                                || a.usage != b.usage
                                || a.input_len != b.input_len
                                || a.output_len != b.output_len
                                || a.feature_len != b.feature_len
                        });
                    existing.unit = unit;
                    if siblings_changed {
                        existing.auxiliary_backends = collect_auxiliary_backends_indexed(
                            existing.raw_backend.dialect(),
                            existing.hints.first().copied(),
                            &index,
                            &sibling_idxs,
                            &open_backend,
                        );
                        existing.sibling_endpoints = index.siblings_for_indices(&sibling_idxs);
                    }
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
                let (opened_idx, hints, raw_backend) =
                    index.open_group_primary(&group_key, &open_backend);
                let sibling_idxs = index.sibling_indices_for(&group_key, opened_idx);
                let auxiliary_backends = collect_auxiliary_backends_indexed(
                    raw_backend.dialect(),
                    hints.first().copied(),
                    &index,
                    &sibling_idxs,
                    &open_backend,
                );
                existing.unit = unit;
                existing.hints = hints;
                existing.best_hints = best_hints_slice.to_vec();
                existing.active_device_path =
                    opened_idx.and_then(|i| index.permitted[i].device_path().cloned());
                existing.raw_backend = raw_backend;
                existing.sibling_endpoints = index.siblings_for_indices(&sibling_idxs);
                existing.auxiliary_backends = auxiliary_backends;
            } else {
                let (opened_idx, hints, raw_backend) =
                    index.open_group_primary(&group_key, &open_backend);
                let sibling_idxs = index.sibling_indices_for(&group_key, opened_idx);
                let auxiliary_backends = collect_auxiliary_backends_indexed(
                    raw_backend.dialect(),
                    hints.first().copied(),
                    &index,
                    &sibling_idxs,
                    &open_backend,
                );
                let sibling_endpoints = index.siblings_for_indices(&sibling_idxs);
                self.entries.insert(
                    key.clone(),
                    SessionEntry {
                        unit,
                        hints,
                        best_hints: best_hints_slice.to_vec(),
                        active_device_path: opened_idx
                            .and_then(|i| index.permitted[i].device_path().cloned()),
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
            usage_page,
            usage,
            input_len: 0,
            output_len: 0,
            feature_len,
            extra: None,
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
    ep.extra = CandidateEndpointMeta {
        hid_meta: Some(std::sync::Arc::new(meta)),
        ..CandidateEndpointMeta::default()
    }
    .into_opt_arc();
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
