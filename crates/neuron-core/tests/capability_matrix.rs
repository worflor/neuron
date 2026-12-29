// SPDX-FileCopyrightText: 2026 Woflo Labs
// SPDX-License-Identifier: GPL-3.0-or-later
// Additional permission: Neuron-Woflo exception; see repository-root LICENSE.md.

//! Machine-readable capability coverage matrix & Round-2 adversarial regression suite.
//!
//! Keeps every protocol claim honest in CI by distinguishing `EndToEnd`, `BackendRouted`,
//! and `CodecLibrary` tiers, and locks down regression tests for every confirmed Round-2
//! hardware, framing, policy, and networking finding.

use std::net::{IpAddr, Ipv4Addr};

use neuron::ambient_lan_rgb::{is_valid_nanoleaf_token, nanoleaf_state_path};
use neuron::budget_peripherals::{
    build_steelseries_rival110_polling_hid, parse_steelseries_aerox_battery,
};
use neuron::hid_pos_scanner::PosScanAssembler;
use neuron::mqtt::{decode_varint, encode_subscribe, MqttQos};
use neuron::oem_rgb::{
    encode_alienfx_elc_finish_play, encode_alienfx_elc_start_new, encode_alienfx_elc_static,
};
use neuron::osc::decode_osc_packet;
use neuron::semantic_display::EnrolledLanDevice;
use neuron::transport::hid_schema::{frame_hid_write, strip_leading_zero_report_id};
use neuron::xkeys::{decode_xkeys_input, XKeysModelInfo};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum EvidenceTier {
    /// Wired through router/transport -> backend -> runtime/CLI.
    EndToEnd,
    /// Live `CapabilityBackend` wired into `UniversalDeviceRouter` (or `DeskLightingSink`).
    BackendRouted,
    /// Verified wire codec/encoder library awaiting transport/runtime wiring.
    CodecLibrary,
    /// Classified router hint awaiting a dedicated backend/sink/bridge.
    HintOnly,
}

use neuron::router::DescriptorProbeHint;

#[derive(Debug, Clone, Copy)]
struct CapabilityEvidenceRow {
    protocol: &'static str,
    tier: EvidenceTier,
    router_hint: bool,
    live_backend: bool,
    lighting_sink: bool,
    input_bridge: bool,
    cli_wired: bool,
}

/// Compiler-enforced exhaustive mapping from every [`DescriptorProbeHint`] variant to its
/// canonical `CAPABILITY_MATRIX` protocol key. Adding a new hint variant without registering it
/// here fails compilation (zero wildcard `_ =>` arm).
const fn matrix_protocol_for_hint(hint: DescriptorProbeHint) -> &'static str {
    match hint {
        DescriptorProbeHint::LampArray => "lamparray",
        DescriptorProbeHint::ViaVial => "via_vial",
        DescriptorProbeHint::Hidpp20 => "hidpp",
        DescriptorProbeHint::HallEffect => "hall_effect",
        DescriptorProbeHint::Razer => "razer",
        DescriptorProbeHint::RazerAudio => "razer_audio",
        DescriptorProbeHint::HidHaptics => "hid_haptics",
        DescriptorProbeHint::DualSense => "dualsense",
        DescriptorProbeHint::StreamDeck => "streamdeck",
        DescriptorProbeHint::StatusBeacon => "status_beacon",
        DescriptorProbeHint::PloverSteno => "plover_steno",
        DescriptorProbeHint::MultiAxis => "multi_axis",
        DescriptorProbeHint::RadialController => "radial_controller",
        DescriptorProbeHint::HidSensor => "hid_sensor",
        DescriptorProbeHint::HidUps => "hid_ups",
        DescriptorProbeHint::HidTelephony => "hid_telephony",
        DescriptorProbeHint::HidDigitizer => "hid_digitizer",
        DescriptorProbeHint::HidBraille => "hid_braille",
        DescriptorProbeHint::FlightPanel => "flight_panels",
        DescriptorProbeHint::SpeedEditor => "blackmagic_speed_editor",
        DescriptorProbeHint::NzxtHue2 => "nzxt_hue2",
        DescriptorProbeHint::HyperXWireless => "hyperx_wireless",
        DescriptorProbeHint::AsusRogWireless => "asus_rog_wireless",
        DescriptorProbeHint::Co2Mini => "co2mini",
        DescriptorProbeHint::DctRelay => "dct_usb_relay",
        DescriptorProbeHint::DelcomIndicator => "delcom_indicator",
        DescriptorProbeHint::XKeys => "xkeys",
        DescriptorProbeHint::PosScanner => "hid_pos_scanner",
        DescriptorProbeHint::Ch57xMacroPad => "ch57x_macropad",
        DescriptorProbeHint::CompxMouse => "compx_mouse",
        DescriptorProbeHint::CorsairBragi => "corsair_bragi",
        DescriptorProbeHint::SteelSeries => "steelseries",
        DescriptorProbeHint::StreamDock => "stream_dock",
        DescriptorProbeHint::FootPedal => "foot_pedal",
        DescriptorProbeHint::NintendoWii => "nintendo_wii",
        DescriptorProbeHint::NintendoSwitch => "nintendo_switch",
        DescriptorProbeHint::SpaceMouse => "spacemouse",
        DescriptorProbeHint::PowerMate => "powermate",
        DescriptorProbeHint::ContourShuttle => "contour_shuttle",
        DescriptorProbeHint::SteamController => "steam_controller",
        DescriptorProbeHint::FnirsiPowerMeter => "fnirsi_power_meter",
        DescriptorProbeHint::ClassicTrackball => "classic_trackball",
        DescriptorProbeHint::AppleIr => "apple_ir",
        DescriptorProbeHint::MediaRemote => "media_remote",
        DescriptorProbeHint::GameCubeAdapter => "gamecube_adapter",
        DescriptorProbeHint::DualShock3 => "dualshock3",
        DescriptorProbeHint::GhlGuitar => "ghl_guitar",
        DescriptorProbeHint::TaikoDrum => "taiko_drum",
        DescriptorProbeHint::UsbScale => "usb_scale",
        DescriptorProbeHint::PcSensorFootSwitch => "pcsensor_footswitch",
        DescriptorProbeHint::OemRgb => "oem_rgb",
        DescriptorProbeHint::DeskAudio => "desk_audio",
        DescriptorProbeHint::CoolingHub => "cooling_hub",
        DescriptorProbeHint::GenericHid => "generic_hid",
    }
}

const ALL_DESCRIPTOR_HINTS: &[DescriptorProbeHint] = &[
    DescriptorProbeHint::LampArray,
    DescriptorProbeHint::ViaVial,
    DescriptorProbeHint::Hidpp20,
    DescriptorProbeHint::HallEffect,
    DescriptorProbeHint::Razer,
    DescriptorProbeHint::RazerAudio,
    DescriptorProbeHint::HidHaptics,
    DescriptorProbeHint::DualSense,
    DescriptorProbeHint::StreamDeck,
    DescriptorProbeHint::StatusBeacon,
    DescriptorProbeHint::PloverSteno,
    DescriptorProbeHint::MultiAxis,
    DescriptorProbeHint::RadialController,
    DescriptorProbeHint::HidSensor,
    DescriptorProbeHint::HidUps,
    DescriptorProbeHint::HidTelephony,
    DescriptorProbeHint::HidDigitizer,
    DescriptorProbeHint::HidBraille,
    DescriptorProbeHint::FlightPanel,
    DescriptorProbeHint::SpeedEditor,
    DescriptorProbeHint::NzxtHue2,
    DescriptorProbeHint::HyperXWireless,
    DescriptorProbeHint::AsusRogWireless,
    DescriptorProbeHint::Co2Mini,
    DescriptorProbeHint::DctRelay,
    DescriptorProbeHint::DelcomIndicator,
    DescriptorProbeHint::XKeys,
    DescriptorProbeHint::PosScanner,
    DescriptorProbeHint::Ch57xMacroPad,
    DescriptorProbeHint::CompxMouse,
    DescriptorProbeHint::CorsairBragi,
    DescriptorProbeHint::SteelSeries,
    DescriptorProbeHint::StreamDock,
    DescriptorProbeHint::FootPedal,
    DescriptorProbeHint::NintendoWii,
    DescriptorProbeHint::NintendoSwitch,
    DescriptorProbeHint::SpaceMouse,
    DescriptorProbeHint::PowerMate,
    DescriptorProbeHint::ContourShuttle,
    DescriptorProbeHint::SteamController,
    DescriptorProbeHint::FnirsiPowerMeter,
    DescriptorProbeHint::ClassicTrackball,
    DescriptorProbeHint::AppleIr,
    DescriptorProbeHint::MediaRemote,
    DescriptorProbeHint::GameCubeAdapter,
    DescriptorProbeHint::DualShock3,
    DescriptorProbeHint::GhlGuitar,
    DescriptorProbeHint::TaikoDrum,
    DescriptorProbeHint::UsbScale,
    DescriptorProbeHint::PcSensorFootSwitch,
    DescriptorProbeHint::OemRgb,
    DescriptorProbeHint::DeskAudio,
    DescriptorProbeHint::CoolingHub,
    DescriptorProbeHint::GenericHid,
];

const CAPABILITY_MATRIX: &[CapabilityEvidenceRow] = &[
    CapabilityEvidenceRow { protocol: "opentrack", tier: EvidenceTier::BackendRouted, router_hint: false, live_backend: false, lighting_sink: false, input_bridge: true, cli_wired: true },
    CapabilityEvidenceRow { protocol: "razer", tier: EvidenceTier::EndToEnd, router_hint: true, live_backend: true, lighting_sink: true, input_bridge: true, cli_wired: true },
    CapabilityEvidenceRow { protocol: "razer_audio", tier: EvidenceTier::HintOnly, router_hint: true, live_backend: false, lighting_sink: false, input_bridge: false, cli_wired: false },
    CapabilityEvidenceRow { protocol: "dualsense", tier: EvidenceTier::BackendRouted, router_hint: true, live_backend: true, lighting_sink: true, input_bridge: true, cli_wired: false },
    CapabilityEvidenceRow { protocol: "status_beacon", tier: EvidenceTier::BackendRouted, router_hint: true, live_backend: true, lighting_sink: true, input_bridge: false, cli_wired: false },
    CapabilityEvidenceRow { protocol: "streamdeck", tier: EvidenceTier::BackendRouted, router_hint: true, live_backend: true, lighting_sink: false, input_bridge: true, cli_wired: false },
    CapabilityEvidenceRow { protocol: "hall_effect", tier: EvidenceTier::BackendRouted, router_hint: true, live_backend: true, lighting_sink: false, input_bridge: true, cli_wired: false },
    CapabilityEvidenceRow { protocol: "hidpp", tier: EvidenceTier::BackendRouted, router_hint: true, live_backend: true, lighting_sink: false, input_bridge: false, cli_wired: false },
    CapabilityEvidenceRow { protocol: "lamparray", tier: EvidenceTier::BackendRouted, router_hint: true, live_backend: true, lighting_sink: false, input_bridge: false, cli_wired: false },
    CapabilityEvidenceRow { protocol: "via_vial", tier: EvidenceTier::BackendRouted, router_hint: true, live_backend: true, lighting_sink: false, input_bridge: false, cli_wired: false },
    CapabilityEvidenceRow { protocol: "ch57x_macropad", tier: EvidenceTier::BackendRouted, router_hint: true, live_backend: true, lighting_sink: false, input_bridge: false, cli_wired: false },
    CapabilityEvidenceRow { protocol: "compx_mouse", tier: EvidenceTier::BackendRouted, router_hint: true, live_backend: true, lighting_sink: false, input_bridge: false, cli_wired: false },
    CapabilityEvidenceRow { protocol: "corsair_bragi", tier: EvidenceTier::BackendRouted, router_hint: true, live_backend: true, lighting_sink: false, input_bridge: false, cli_wired: false },
    CapabilityEvidenceRow { protocol: "steelseries", tier: EvidenceTier::BackendRouted, router_hint: true, live_backend: true, lighting_sink: false, input_bridge: false, cli_wired: false },
    CapabilityEvidenceRow { protocol: "xkeys", tier: EvidenceTier::BackendRouted, router_hint: true, live_backend: true, lighting_sink: false, input_bridge: true, cli_wired: false },
    CapabilityEvidenceRow { protocol: "flight_panels", tier: EvidenceTier::BackendRouted, router_hint: true, live_backend: true, lighting_sink: false, input_bridge: false, cli_wired: false },
    CapabilityEvidenceRow { protocol: "hid_pos_scanner", tier: EvidenceTier::BackendRouted, router_hint: true, live_backend: true, lighting_sink: false, input_bridge: true, cli_wired: false },
    CapabilityEvidenceRow { protocol: "hid_ups", tier: EvidenceTier::BackendRouted, router_hint: true, live_backend: true, lighting_sink: false, input_bridge: false, cli_wired: false },
    CapabilityEvidenceRow { protocol: "hid_telephony", tier: EvidenceTier::BackendRouted, router_hint: true, live_backend: true, lighting_sink: false, input_bridge: false, cli_wired: false },
    CapabilityEvidenceRow { protocol: "hid_haptics", tier: EvidenceTier::BackendRouted, router_hint: true, live_backend: true, lighting_sink: false, input_bridge: false, cli_wired: false },
    CapabilityEvidenceRow { protocol: "hid_braille", tier: EvidenceTier::BackendRouted, router_hint: true, live_backend: true, lighting_sink: false, input_bridge: false, cli_wired: false },
    CapabilityEvidenceRow { protocol: "plover_steno", tier: EvidenceTier::BackendRouted, router_hint: true, live_backend: false, lighting_sink: false, input_bridge: true, cli_wired: false },
    CapabilityEvidenceRow { protocol: "multi_axis", tier: EvidenceTier::BackendRouted, router_hint: true, live_backend: true, lighting_sink: false, input_bridge: false, cli_wired: false },
    CapabilityEvidenceRow { protocol: "radial_controller", tier: EvidenceTier::BackendRouted, router_hint: true, live_backend: false, lighting_sink: false, input_bridge: true, cli_wired: false },
    CapabilityEvidenceRow { protocol: "hid_sensor", tier: EvidenceTier::BackendRouted, router_hint: true, live_backend: false, lighting_sink: false, input_bridge: true, cli_wired: false },
    CapabilityEvidenceRow { protocol: "hid_digitizer", tier: EvidenceTier::BackendRouted, router_hint: true, live_backend: true, lighting_sink: false, input_bridge: false, cli_wired: false },
    CapabilityEvidenceRow { protocol: "stream_dock", tier: EvidenceTier::BackendRouted, router_hint: true, live_backend: true, lighting_sink: false, input_bridge: false, cli_wired: false },
    CapabilityEvidenceRow { protocol: "foot_pedal", tier: EvidenceTier::BackendRouted, router_hint: true, live_backend: false, lighting_sink: false, input_bridge: true, cli_wired: false },
    CapabilityEvidenceRow { protocol: "nintendo_wii", tier: EvidenceTier::BackendRouted, router_hint: true, live_backend: true, lighting_sink: false, input_bridge: true, cli_wired: true },
    CapabilityEvidenceRow { protocol: "nintendo_switch", tier: EvidenceTier::BackendRouted, router_hint: true, live_backend: true, lighting_sink: false, input_bridge: true, cli_wired: false },
    CapabilityEvidenceRow { protocol: "spacemouse", tier: EvidenceTier::BackendRouted, router_hint: true, live_backend: true, lighting_sink: false, input_bridge: true, cli_wired: false },
    CapabilityEvidenceRow { protocol: "powermate", tier: EvidenceTier::BackendRouted, router_hint: true, live_backend: true, lighting_sink: false, input_bridge: true, cli_wired: false },
    CapabilityEvidenceRow { protocol: "contour_shuttle", tier: EvidenceTier::BackendRouted, router_hint: true, live_backend: true, lighting_sink: false, input_bridge: true, cli_wired: false },
    CapabilityEvidenceRow { protocol: "steam_controller", tier: EvidenceTier::BackendRouted, router_hint: true, live_backend: true, lighting_sink: false, input_bridge: false, cli_wired: false },
    CapabilityEvidenceRow { protocol: "fnirsi_power_meter", tier: EvidenceTier::BackendRouted, router_hint: true, live_backend: true, lighting_sink: false, input_bridge: false, cli_wired: false },
    CapabilityEvidenceRow { protocol: "classic_trackball", tier: EvidenceTier::BackendRouted, router_hint: true, live_backend: true, lighting_sink: false, input_bridge: false, cli_wired: false },
    CapabilityEvidenceRow { protocol: "apple_ir", tier: EvidenceTier::BackendRouted, router_hint: true, live_backend: true, lighting_sink: false, input_bridge: true, cli_wired: false },
    CapabilityEvidenceRow { protocol: "media_remote", tier: EvidenceTier::BackendRouted, router_hint: true, live_backend: true, lighting_sink: false, input_bridge: true, cli_wired: false },
    CapabilityEvidenceRow { protocol: "gamecube_adapter", tier: EvidenceTier::BackendRouted, router_hint: true, live_backend: true, lighting_sink: false, input_bridge: false, cli_wired: false },
    CapabilityEvidenceRow { protocol: "dualshock3", tier: EvidenceTier::BackendRouted, router_hint: true, live_backend: true, lighting_sink: false, input_bridge: false, cli_wired: true },
    CapabilityEvidenceRow { protocol: "ghl_guitar", tier: EvidenceTier::BackendRouted, router_hint: true, live_backend: true, lighting_sink: false, input_bridge: true, cli_wired: false },
    CapabilityEvidenceRow { protocol: "taiko_drum", tier: EvidenceTier::BackendRouted, router_hint: true, live_backend: true, lighting_sink: false, input_bridge: true, cli_wired: false },
    CapabilityEvidenceRow { protocol: "usb_scale", tier: EvidenceTier::BackendRouted, router_hint: true, live_backend: true, lighting_sink: false, input_bridge: true, cli_wired: false },
    CapabilityEvidenceRow { protocol: "pcsensor_footswitch", tier: EvidenceTier::BackendRouted, router_hint: true, live_backend: true, lighting_sink: false, input_bridge: true, cli_wired: false },
    CapabilityEvidenceRow { protocol: "generic_hid", tier: EvidenceTier::BackendRouted, router_hint: true, live_backend: true, lighting_sink: false, input_bridge: false, cli_wired: false },
    CapabilityEvidenceRow { protocol: "wled", tier: EvidenceTier::BackendRouted, router_hint: false, live_backend: true, lighting_sink: true, input_bridge: false, cli_wired: false },
    CapabilityEvidenceRow { protocol: "artnet", tier: EvidenceTier::BackendRouted, router_hint: false, live_backend: true, lighting_sink: true, input_bridge: false, cli_wired: false },
    CapabilityEvidenceRow { protocol: "elgato_light", tier: EvidenceTier::BackendRouted, router_hint: false, live_backend: true, lighting_sink: true, input_bridge: false, cli_wired: false },
    CapabilityEvidenceRow { protocol: "lan_lights", tier: EvidenceTier::BackendRouted, router_hint: false, live_backend: true, lighting_sink: true, input_bridge: false, cli_wired: false },
    CapabilityEvidenceRow { protocol: "ddcci", tier: EvidenceTier::BackendRouted, router_hint: false, live_backend: true, lighting_sink: false, input_bridge: false, cli_wired: false },
    CapabilityEvidenceRow { protocol: "semantic_display", tier: EvidenceTier::CodecLibrary, router_hint: false, live_backend: false, lighting_sink: false, input_bridge: false, cli_wired: false },
    CapabilityEvidenceRow { protocol: "ambient_lan_rgb", tier: EvidenceTier::CodecLibrary, router_hint: false, live_backend: false, lighting_sink: false, input_bridge: false, cli_wired: false },
    CapabilityEvidenceRow { protocol: "oem_rgb", tier: EvidenceTier::BackendRouted, router_hint: true, live_backend: true, lighting_sink: true, input_bridge: false, cli_wired: true },
    CapabilityEvidenceRow { protocol: "fringe_corp_input", tier: EvidenceTier::CodecLibrary, router_hint: false, live_backend: false, lighting_sink: false, input_bridge: false, cli_wired: false },
    CapabilityEvidenceRow { protocol: "sim_telemetry", tier: EvidenceTier::CodecLibrary, router_hint: false, live_backend: false, lighting_sink: false, input_bridge: false, cli_wired: false },
    CapabilityEvidenceRow { protocol: "visca", tier: EvidenceTier::CodecLibrary, router_hint: false, live_backend: false, lighting_sink: false, input_bridge: false, cli_wired: false },
    CapabilityEvidenceRow { protocol: "mcu_surface", tier: EvidenceTier::CodecLibrary, router_hint: false, live_backend: false, lighting_sink: false, input_bridge: false, cli_wired: false },
    CapabilityEvidenceRow { protocol: "mqtt", tier: EvidenceTier::CodecLibrary, router_hint: false, live_backend: false, lighting_sink: false, input_bridge: false, cli_wired: false },
    CapabilityEvidenceRow { protocol: "osc", tier: EvidenceTier::CodecLibrary, router_hint: false, live_backend: false, lighting_sink: false, input_bridge: false, cli_wired: false },
    CapabilityEvidenceRow { protocol: "co2mini", tier: EvidenceTier::BackendRouted, router_hint: true, live_backend: true, lighting_sink: false, input_bridge: true, cli_wired: false },
    CapabilityEvidenceRow { protocol: "blackmagic_speed_editor", tier: EvidenceTier::BackendRouted, router_hint: true, live_backend: true, lighting_sink: false, input_bridge: true, cli_wired: false },
    CapabilityEvidenceRow { protocol: "nzxt_hue2", tier: EvidenceTier::BackendRouted, router_hint: true, live_backend: true, lighting_sink: true, input_bridge: false, cli_wired: false },
    CapabilityEvidenceRow { protocol: "hyperx_wireless", tier: EvidenceTier::BackendRouted, router_hint: true, live_backend: true, lighting_sink: false, input_bridge: false, cli_wired: false },
    CapabilityEvidenceRow { protocol: "asus_rog_wireless", tier: EvidenceTier::BackendRouted, router_hint: true, live_backend: true, lighting_sink: false, input_bridge: false, cli_wired: false },
    CapabilityEvidenceRow { protocol: "dct_usb_relay", tier: EvidenceTier::BackendRouted, router_hint: true, live_backend: true, lighting_sink: false, input_bridge: false, cli_wired: false },
    CapabilityEvidenceRow { protocol: "delcom_indicator", tier: EvidenceTier::BackendRouted, router_hint: true, live_backend: true, lighting_sink: false, input_bridge: false, cli_wired: false },
    CapabilityEvidenceRow { protocol: "patlite_lr6", tier: EvidenceTier::CodecLibrary, router_hint: false, live_backend: false, lighting_sink: false, input_bridge: false, cli_wired: false },
    CapabilityEvidenceRow { protocol: "trmnl_byos", tier: EvidenceTier::CodecLibrary, router_hint: false, live_backend: false, lighting_sink: false, input_bridge: false, cli_wired: false },
    CapabilityEvidenceRow { protocol: "openrgb_sdk", tier: EvidenceTier::CodecLibrary, router_hint: false, live_backend: false, lighting_sink: false, input_bridge: false, cli_wired: false },
    CapabilityEvidenceRow { protocol: "ha_mqtt_discovery", tier: EvidenceTier::BackendRouted, router_hint: false, live_backend: true, lighting_sink: false, input_bridge: false, cli_wired: false },
    CapabilityEvidenceRow { protocol: "hue_clip_v2", tier: EvidenceTier::CodecLibrary, router_hint: false, live_backend: false, lighting_sink: false, input_bridge: false, cli_wired: false },
    CapabilityEvidenceRow { protocol: "midi", tier: EvidenceTier::BackendRouted, router_hint: false, live_backend: false, lighting_sink: false, input_bridge: true, cli_wired: true },
    CapabilityEvidenceRow { protocol: "midi_transport", tier: EvidenceTier::BackendRouted, router_hint: false, live_backend: true, lighting_sink: false, input_bridge: true, cli_wired: true },
    CapabilityEvidenceRow { protocol: "physical_world", tier: EvidenceTier::CodecLibrary, router_hint: false, live_backend: false, lighting_sink: false, input_bridge: false, cli_wired: false },
    CapabilityEvidenceRow { protocol: "remote_control", tier: EvidenceTier::CodecLibrary, router_hint: false, live_backend: false, lighting_sink: false, input_bridge: false, cli_wired: false },
    CapabilityEvidenceRow { protocol: "env_desk", tier: EvidenceTier::BackendRouted, router_hint: false, live_backend: false, lighting_sink: false, input_bridge: true, cli_wired: false },
    CapabilityEvidenceRow { protocol: "uvc_camera", tier: EvidenceTier::CodecLibrary, router_hint: false, live_backend: false, lighting_sink: false, input_bridge: false, cli_wired: false },
    CapabilityEvidenceRow { protocol: "desk_audio", tier: EvidenceTier::BackendRouted, router_hint: true, live_backend: true, lighting_sink: false, input_bridge: false, cli_wired: false },
    CapabilityEvidenceRow { protocol: "cooling_hub", tier: EvidenceTier::BackendRouted, router_hint: true, live_backend: true, lighting_sink: false, input_bridge: false, cli_wired: false },
    CapabilityEvidenceRow { protocol: "signal_stub", tier: EvidenceTier::CodecLibrary, router_hint: false, live_backend: false, lighting_sink: false, input_bridge: false, cli_wired: false },
];

#[test]
fn capability_coverage_matrix_invariants_hold() {
    let mut seen = std::collections::BTreeSet::new();
    for row in CAPABILITY_MATRIX {
        assert!(!row.protocol.is_empty());
        assert!(
            seen.insert(row.protocol),
            "duplicate protocol '{}' in CAPABILITY_MATRIX",
            row.protocol
        );
        match row.tier {
            EvidenceTier::EndToEnd => {
                assert!(
                    row.live_backend && row.cli_wired && (row.lighting_sink || row.input_bridge),
                    "protocol '{}' claims EndToEnd without live_backend + cli_wired + sink/bridge",
                    row.protocol
                );
            }
            EvidenceTier::BackendRouted => {
                assert!(
                    row.live_backend || row.lighting_sink || row.input_bridge,
                    "protocol '{}' claims BackendRouted without a backend/sink/bridge",
                    row.protocol
                );
            }
            EvidenceTier::CodecLibrary => {
                assert!(
                    !row.router_hint
                        && !row.live_backend
                        && !row.lighting_sink
                        && !row.input_bridge
                        && !row.cli_wired,
                    "protocol '{}' claims CodecLibrary while advertising live wiring",
                    row.protocol
                );
            }
            EvidenceTier::HintOnly => {
                assert!(
                    row.router_hint
                        && !row.live_backend
                        && !row.lighting_sink
                        && !row.input_bridge
                        && !row.cli_wired,
                    "protocol '{}' claims HintOnly with mismatched wiring flags",
                    row.protocol
                );
            }
        }
    }
    // Every DescriptorProbeHint variant must map to a unique CAPABILITY_MATRIX row with router_hint=true.
    let mut mapped = std::collections::BTreeSet::new();
    for &hint in ALL_DESCRIPTOR_HINTS {
        let key = matrix_protocol_for_hint(hint);
        assert!(
            mapped.insert(key),
            "multiple DescriptorProbeHint variants share matrix key '{key}'"
        );
        let row = CAPABILITY_MATRIX
            .iter()
            .find(|r| r.protocol == key)
            .unwrap_or_else(|| panic!("DescriptorProbeHint::{hint:?} mapped to missing row '{key}'"));
        assert!(
            row.router_hint,
            "DescriptorProbeHint::{hint:?} row '{key}' must set router_hint = true"
        );
    }
}

#[test]
fn round2_shared_hid_framing_and_steelseries_zero_prefix() {
    let win_unnumbered = frame_hid_write(0, &[0xA1, 0xB2, 0xC3, 0xD4], 5, true);
    assert_eq!(win_unnumbered, vec![0x00, 0xA1, 0xB2, 0xC3, 0xD4]);
    let macos_iokit_unnumbered = frame_hid_write(0, &[0xA1, 0xB2, 0xC3, 0xD4], 4, false);
    assert_eq!(macos_iokit_unnumbered, vec![0xA1, 0xB2, 0xC3, 0xD4]);
    assert_eq!(strip_leading_zero_report_id(&[0x00, 0xD2, 0x95]), &[0xD2, 0x95]);

    let batt = parse_steelseries_aerox_battery(&[0x00, 0xD2, 0x80 | 11]).expect("0x00-prefixed");
    assert_eq!(batt.percent, 50);
    assert!(batt.charging);

    let r110 = build_steelseries_rival110_polling_hid(1000).expect("1000 Hz");
    assert_eq!(r110.len(), 33);
    assert_eq!(r110[0], 0x00);
    assert_eq!(r110[1], 0x04);
    assert_eq!(r110[3], 0x01);
}

#[test]
fn round2_pos_scanner_does_not_corrupt_bracket_at_index_1() {
    let mut asm = PosScanAssembler::default();
    let mut pkt = [0u8; 65];
    pkt[0] = 0x02; // Honeywell Report ID
    pkt[1] = 6; // length
    pkt[2..8].copy_from_slice(b"A]B123");
    let ev = asm.push_report(&pkt).expect("valid barcode with ']' at index 1");
    assert_eq!(ev.payload.as_str(), "A]B123");
}

#[test]
fn round2_xkeys_windows_zero_prefix_and_alienfx_sequence() {
    let model = XKeysModelInfo::from_vid_pid(0x05F3, 0x0405).expect("XK-24");
    let mut raw = vec![0u8; 34];
    raw[0] = 0x00; // Windows hidapi leading 0x00
    raw[1] = 0x05; // unit_id
    raw[2] = 0x01; // status <= 3
    raw[3] = 0xAA; // first button byte
    let decoded = decode_xkeys_input(&model, &raw).expect("decoded with 0x00 prefix");
    assert_eq!(decoded.unit_id, 0x05);
    assert_eq!(decoded.button_bytes[0], 0xAA);

    assert_eq!(encode_alienfx_elc_start_new()[..2], [0x03, 0x21]);
    assert_eq!(encode_alienfx_elc_static(0x01, 255, 0, 0).expect("elc")[..2], [0x03, 0x23]);
    assert_eq!(encode_alienfx_elc_finish_play()[..2], [0x03, 0x24]);
}

#[test]
fn round2_networking_dos_and_validation_regression() {
    // MQTT rejects overlong varint [0x80, 0x00] and embedded NUL in topic
    assert!(decode_varint(&[0x80, 0x00]).is_err());
    assert!(encode_subscribe(1, "neuron/\0/bad", MqttQos::AtLeastOnce).is_err());

    // OSC rejects >256 type-tag amplification payload
    let mut osc_pkt = Vec::new();
    osc_pkt.extend_from_slice(b"/a\0\0");
    osc_pkt.push(b',');
    osc_pkt.extend(std::iter::repeat_n(b'T', 300));
    osc_pkt.extend(std::iter::repeat_n(0u8, 4 - (301 & 3)));
    assert!(decode_osc_packet(&osc_pkt).is_err());

    // Nanoleaf token validation & sanitization
    assert!(is_valid_nanoleaf_token("abc-123_XYZ"));
    assert!(!is_valid_nanoleaf_token("../admin\r\n"));
    assert_eq!(nanoleaf_state_path("../ab?c"), "/api/v1/abc/state");

    // EnrolledLanDevice rejects 0.0.0.0, multicast, cloud metadata 169.254.169.254, and port 0
    let bad_meta = EnrolledLanDevice {
        id: "test".into(),
        ip: IpAddr::V4(Ipv4Addr::new(169, 254, 169, 254)),
        port: 80,
        kind: "awtrix3",
    };
    assert!(bad_meta.validate().is_err());
    let good_lan = EnrolledLanDevice {
        id: "desk-clock".into(),
        ip: IpAddr::V4(Ipv4Addr::new(192, 168, 1, 50)),
        port: 80,
        kind: "awtrix3",
    };
    assert!(good_lan.validate().is_ok());
}

#[test]
fn round3_new_hardware_events_project_onto_universal_trigger_spine() {
    use neuron::engine::Trigger;
    use neuron::env_desk::AirQualityBand;
    use neuron::studio_control::SpeedEditorEvent;
    use neuron::universal_bridge::{
        project_to_triggers, UniversalInputEvent, PAGE_AIR_QUALITY, PAGE_KVM_SWITCH,
        PAGE_MIC_MUTE, PAGE_SPEED_EDITOR,
    };

    assert_eq!(
        project_to_triggers(&UniversalInputEvent::AirQuality(AirQualityBand::Poor), None),
        vec![Trigger::Input { page: PAGE_AIR_QUALITY, usage: 0x0003, pid: None }]
    );
    assert_eq!(
        project_to_triggers(&UniversalInputEvent::MicMuteEdge { muted: true }, None),
        vec![Trigger::Input { page: PAGE_MIC_MUTE, usage: 0x0001, pid: None }]
    );
    assert_eq!(
        project_to_triggers(
            &UniversalInputEvent::SpeedEditor(SpeedEditorEvent::Jog { mode: 0, value: 2 }),
            None
        ),
        vec![
            Trigger::Input { page: PAGE_SPEED_EDITOR, usage: 0x8000, pid: None },
            Trigger::Input { page: PAGE_SPEED_EDITOR, usage: 0x8000, pid: None },
        ]
    );
    assert_eq!(
        project_to_triggers(&UniversalInputEvent::KvmPortChanged { port: 2 }, None),
        vec![Trigger::Input { page: PAGE_KVM_SWITCH, usage: 2, pid: None }]
    );
}

#[test]
fn round3_hardware_and_tracker_regressions() {
    use neuron::argb_ecosystem::{parse_asus_rog_mouse_battery, parse_hyperx_haste2_battery};
    use neuron::env_desk::{decode_co2mini_frame, Co2MiniReading};
    use neuron::studio_control::encode_apc_mini_mk2_rgb_sysex;
    use neuron::universal_bridge::SpeedEditorTracker;

    // APC Mini MK2 RGB SysEx uses 1+7 bit split
    let sysex = encode_apc_mini_mk2_rgb_sysex(0, 0, [255, 0, 128]);
    assert_eq!(&sysex[9..15], &[1, 127, 0, 0, 1, 0]);

    // CO2Mini humidity opcode is 0x41 (chk = (0x41 + 0x12 + 0x34) & 0xFF = 0x87)
    let hum = decode_co2mini_frame([0x41, 0x12, 0x34, 0x87, 0x0D, 0, 0, 0]);
    assert!(matches!(hum, Some(Co2MiniReading::HumidityPercent(_))));

    // HyperX Haste 2 status=2 (full on charger) counts as charging
    let hx_full = parse_hyperx_haste2_battery(&[0x51, 0x02, 100, 0x02, 0x1E, 0x00, 0x48, 0x0F]).expect("full");
    assert!(hx_full.charging);

    // ASUS ROG 0% + not charging is standby sentinel -> None
    let rog_standby = [0x03, 0x12, 0x07, 0x00, 0x00, 0, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00];
    assert_eq!(parse_asus_rog_mouse_battery(&rog_standby), None);

    // SpeedEditorTracker emits only newly pressed keys (no held-key re-fire)
    let mut tracker = SpeedEditorTracker::default();
    assert_eq!(tracker.update_keys([0x0F, 0, 0, 0, 0, 0]), vec![0x0F]);
    assert_eq!(tracker.update_keys([0x0F, 0x10, 0, 0, 0, 0]), vec![0x10]);
    assert!(tracker.update_keys([0x0F, 0x10, 0, 0, 0, 0]).is_empty());
}

#[test]
fn desk_rescue_routing_and_community_pain_point_codecs() {
    use neuron::ble_hid::{TransportLink, TransportLinkKind};
    use neuron::desk_rescue::{
        chatmix_gains, clamp_standing_desk_target_mm, decode_linak_reference_output,
        decode_uplift_v3_height_mm, encode_uplift_v3_command, resolve_audio_endpoint_by_name,
        AudioEndpointInfo, AudioEndpointRule, FootPedal, FootPedalTracker,
        PID_VEC_INFINITY_FOOT_PEDAL, USAGE_PAGE_STREAM_DOCK, USAGE_STREAM_DOCK, VID_VEC_INFINITY,
    };
    use neuron::open_desk::{PollingRateContext, PollingRatePolicy};
    use neuron::router::{CandidateEndpoint, DescriptorProbeHint, UniversalDeviceRouter};
    use neuron::transport::Transport;
    struct DummyHid;
    impl Transport for DummyHid {
        fn set_feature(&self, _buf: &[u8]) -> anyhow::Result<()> { Ok(()) }
        fn get_feature(&self, _buf: &mut [u8]) -> anyhow::Result<usize> { Ok(0) }
        fn write_output(&self, _buf: &[u8]) -> anyhow::Result<()> { Ok(()) }
        fn read_input(&self, _buf: &mut [u8], _timeout_ms: u32) -> anyhow::Result<usize> { Ok(0) }
    }

    let stream_dock = CandidateEndpoint {
        link: TransportLink {
            vid: 0x6603,
            pid: 0x1002,
            serial: Some("SDN3-001".into()),
            os_unit_key: "/dev/hidraw9".into(),
            bt_mac: None,
            pnp_id: None,
            kind: TransportLinkKind::WiredUsb,
            os_battery: None,
        },
        name: Some("Stream Dock N3".into()),
        device_path: None,
        report_map: None,
        hid_meta: None,
        usage_page: USAGE_PAGE_STREAM_DOCK,
        usage: USAGE_STREAM_DOCK,
        input_len: 512,
        output_len: 1024,
        feature_len: 0,
        feature_reports: std::collections::BTreeMap::new(),
        output_reports: std::collections::BTreeMap::new(),
    };
    let pedal = CandidateEndpoint {
        link: TransportLink {
            vid: VID_VEC_INFINITY,
            pid: PID_VEC_INFINITY_FOOT_PEDAL,
            serial: Some("VEC-001".into()),
            os_unit_key: "/dev/hidraw10".into(),
            bt_mac: None,
            pnp_id: None,
            kind: TransportLinkKind::WiredUsb,
            os_battery: None,
        },
        name: Some("VEC Infinity Foot Pedal".into()),
        device_path: None,
        report_map: None,
        hid_meta: None,
        usage_page: 0x000C,
        usage: 0x0001,
        input_len: 2,
        output_len: 0,
        feature_len: 0,
        feature_reports: std::collections::BTreeMap::new(),
        output_reports: std::collections::BTreeMap::new(),
    };

    let probed = UniversalDeviceRouter::route(&[stream_dock, pedal], |cand, hints| {
        UniversalDeviceRouter::open_live_backend(cand, hints, |_| Some(Box::new(DummyHid)))
    });
    assert_eq!(probed.len(), 2);
    let sd = probed
        .iter()
        .find(|d| d.hints.contains(&DescriptorProbeHint::StreamDock))
        .expect("StreamDock routed");
    assert_eq!(sd.backend.describe().dialect, "stream-dock-crt");
    assert_eq!(sd.backend.write_brightness_percent(60).expect("brightness"), 60);

    let fp = probed
        .iter()
        .find(|d| d.hints.contains(&DescriptorProbeHint::FootPedal))
        .expect("FootPedal routed");
    assert!(!fp.hints.contains(&DescriptorProbeHint::XKeys));

    // Foot pedal edge tracker + Linak/Uplift BLE + Polling policy + Audio/ChatMix
    let mut tr = FootPedalTracker::default();
    let (evs, n) = tr.update(0x02);
    assert_eq!(n, 1);
    assert_eq!(evs[0].map(|e| (e.pedal, e.pressed)), Some((FootPedal::Center, true)));

    let linak = decode_linak_reference_output(&[0xE8, 0x03, 0x00, 0x00]).expect("linak");
    assert_eq!(linak.height_mm, 720);
    assert_eq!(clamp_standing_desk_target_mm(200), 600);
    let up_cmd = encode_uplift_v3_command(0x07, &[]).expect("uplift");
    assert_eq!(up_cmd[0..2], [0xF1, 0xF1]);
    assert_eq!(
        decode_uplift_v3_height_mm(&[0xF2, 0xF2, 0x01, 0x02, 0x04, 0x1A, 0x21, 0x7E]),
        Some(1050)
    );

    let pol = PollingRatePolicy::default();
    assert_eq!(
        pol.resolve_hz(PollingRateContext {
            game_active: true,
            battery_pct: Some(15),
            charging: false,
            max_supported_hz: 8000,
        }),
        500
    );

    let eps = [AudioEndpointInfo {
        id: "{guid-2}".into(),
        friendly_name: "Speakers (Wave:3)".into(),
        active: true,
    }];
    assert_eq!(
        resolve_audio_endpoint_by_name(&eps, &AudioEndpointRule::Contains("Wave:3".into()))
            .map(|e| e.id.as_str()),
        Some("{guid-2}")
    );
    assert_eq!(chatmix_gains(0), (1.0, 1.0));
}


#[test]
fn all_expanded_niche_and_retro_backends_route_cleanly() {
    use neuron::ble_hid::{TransportLink, TransportLinkKind};
    use neuron::router::{CandidateEndpoint, DescriptorProbeHint, UniversalDeviceRouter};
    use neuron::transport::Transport;

    struct DummyHid;
    impl Transport for DummyHid {
        fn set_feature(&self, _buf: &[u8]) -> anyhow::Result<()> { Ok(()) }
        fn get_feature(&self, _buf: &mut [u8]) -> anyhow::Result<usize> { Ok(0) }
        fn write_output(&self, _buf: &[u8]) -> anyhow::Result<()> { Ok(()) }
        fn read_input(&self, _buf: &mut [u8], _timeout_ms: u32) -> anyhow::Result<usize> { Ok(0) }
    }

    type RouteSpec<'a> = (&'a str, u16, u16, u16, u16, u16, u16, DescriptorProbeHint, &'a str);
    let specs: &[RouteSpec<'_>] = &[
        ("Nintendo RVL-CNT-01-UC", 0x057E, 0x0330, 0x0001, 0x0005, 22, 22, DescriptorProbeHint::NintendoWii, "nintendo-wii"),
        ("Pro Controller", 0x057E, 0x2009, 0x0001, 0x0005, 64, 64, DescriptorProbeHint::NintendoSwitch, "nintendo-switch"),
        ("SpaceMouse Compact", 0x256F, 0xC635, 0x0001, 0x0008, 13, 2, DescriptorProbeHint::SpaceMouse, "3dconnexion-spacemouse"),
        ("Griffin PowerMate", 0x077D, 0x0410, 0x0001, 0x0000, 6, 1, DescriptorProbeHint::PowerMate, "griffin-powermate"),
        ("ShuttlePRO v2", 0x0B33, 0x0030, 0x000C, 0x0001, 5, 0, DescriptorProbeHint::ContourShuttle, "contour-shuttle"),
        ("Steam Controller", 0x28DE, 0x1142, 0xFF00, 0x0001, 64, 64, DescriptorProbeHint::SteamController, "valve-steam-controller"),
        ("FNIRSI FNB58", 0x2E3C, 0x5558, 0xFF00, 0x0001, 64, 64, DescriptorProbeHint::FnirsiPowerMeter, "fnirsi-power-meter"),
        ("Focus 40 Blue", 0x0F4E, 0x0114, 0x0041, 0x0001, 41, 41, DescriptorProbeHint::HidBraille, "hid-braille"),
        ("Elecom HUGE", 0x056E, 0x010C, 0x0001, 0x0002, 8, 0, DescriptorProbeHint::ClassicTrackball, "classic-trackball"),
        ("Apple IR", 0x05AC, 0x8242, 0x000C, 0x0001, 5, 0, DescriptorProbeHint::AppleIr, "apple-ir"),
        ("Flirc USB", 0x20A0, 0x0006, 0x000C, 0x0001, 8, 0, DescriptorProbeHint::MediaRemote, "media-remote"),
        ("WUP-028 GC Adapter", 0x057E, 0x0337, 0xFF00, 0x0001, 37, 5, DescriptorProbeHint::GameCubeAdapter, "gamecube-adapter"),
        ("PLAYSTATION(R)3 Controller", 0x054C, 0x0268, 0x0001, 0x0005, 49, 48, DescriptorProbeHint::DualShock3, "sony-dualshock3"),
        ("Guitar Hero Live", 0x12BA, 0x074B, 0x0001, 0x0005, 27, 8, DescriptorProbeHint::GhlGuitar, "ghl-guitar"),
        ("HORI Taiko Controller", 0x0F0D, 0x00F0, 0x0001, 0x0005, 8, 0, DescriptorProbeHint::TaikoDrum, "hori-taiko-drum"),
        ("DYMO M25 Scale", 0x0922, 0x8004, 0x008D, 0x0001, 6, 0, DescriptorProbeHint::UsbScale, "usb-hid-scale"),
        ("RDing FootSwitch", 0x0C45, 0x7403, 0xFF00, 0x0001, 8, 8, DescriptorProbeHint::PcSensorFootSwitch, "pcsensor-footswitch"),
    ];

    let candidates: Vec<CandidateEndpoint> = specs
        .iter()
        .enumerate()
        .map(|(i, &(name, vid, pid, up, u, in_len, out_len, _, _))| CandidateEndpoint {
            link: TransportLink {
                vid,
                pid,
                serial: Some(format!("SIM-{i:02}")),
                os_unit_key: format!("/dev/hidraw{}", 100 + i),
                bt_mac: None,
                pnp_id: None,
                kind: TransportLinkKind::WiredUsb,
                os_battery: None,
            },
            name: Some(name.into()),
            device_path: None,
            report_map: None,
            hid_meta: None,
            usage_page: up,
            usage: u,
            input_len: in_len,
            output_len: out_len,
            feature_len: out_len,
            feature_reports: std::collections::BTreeMap::new(),
            output_reports: std::collections::BTreeMap::new(),
        })
        .collect();

    let probed = UniversalDeviceRouter::route(&candidates, |cand, hints| {
        UniversalDeviceRouter::open_live_backend(cand, hints, |_| Some(Box::new(DummyHid)))
    });
    assert_eq!(probed.len(), specs.len(), "every distinct hardware family should route cleanly");
    for &(_, _, _, _, _, _, _, expected_hint, expected_dialect) in specs {
        let matched = probed
            .iter()
            .find(|d| d.hints.contains(&expected_hint))
            .unwrap_or_else(|| panic!("missing routed device for hint {expected_hint:?}"));
        assert_eq!(matched.backend.dialect(), expected_dialect);
    }
}

#[test]
fn composite_devices_respect_priority_and_shape_guards() {
    use neuron::ble_hid::{TransportLink, TransportLinkKind};
    use neuron::router::{classify_candidate, CandidateEndpoint, DescriptorProbeHint, UniversalDeviceRouter};
    use neuron::transport::Transport;

    struct DummyHid;
    impl Transport for DummyHid {
        fn set_feature(&self, _buf: &[u8]) -> anyhow::Result<()> { Ok(()) }
        fn get_feature(&self, _buf: &mut [u8]) -> anyhow::Result<usize> { Ok(0) }
        fn write_output(&self, _buf: &[u8]) -> anyhow::Result<()> { Ok(()) }
        fn read_input(&self, _buf: &mut [u8], _timeout_ms: u32) -> anyhow::Result<usize> { Ok(0) }
    }

    // 1. Logitech R500 presenter (0x046D:0xC53E): 0xFF00 HID++ pipe must NOT get MediaRemote,
    // while its Keyboard/Consumer interface DOES get MediaRemote.
    let r500_hidpp = CandidateEndpoint {
        link: TransportLink {
            vid: 0x046D,
            pid: 0xC53E,
            serial: Some("R500-1".into()),
            os_unit_key: "/dev/hidraw200".into(),
            bt_mac: None,
            pnp_id: None,
            kind: TransportLinkKind::WiredUsb,
            os_battery: None,
        },
        name: Some("Logitech R500".into()),
        device_path: None,
        report_map: None,
        hid_meta: None,
        usage_page: 0xFF00,
        usage: 0x0001,
        input_len: 20,
        output_len: 20,
        feature_len: 0,
        feature_reports: std::collections::BTreeMap::new(),
        output_reports: std::collections::BTreeMap::new(),
    };
    let h_hidpp = classify_candidate(&r500_hidpp);
    assert_eq!(h_hidpp.first().copied(), Some(DescriptorProbeHint::Hidpp20));
    assert!(!h_hidpp.contains(&DescriptorProbeHint::MediaRemote));

    let r500_kb = CandidateEndpoint {
        link: TransportLink {
            os_unit_key: "/dev/hidraw201".into(),
            ..r500_hidpp.link.clone()
        },
        usage_page: 0x0001,
        usage: 0x0006,
        input_len: 8,
        output_len: 1,
        feature_len: 0,
        ..r500_hidpp.clone()
    };
    let h_kb = classify_candidate(&r500_kb);
    assert_eq!(h_kb.first().copied(), Some(DescriptorProbeHint::MediaRemote));

    // 2. Flirc USB (0x20A0:0x0006): Keyboard collection must NOT steal MediaRemote from Consumer 0x0C:0x01.
    let flirc_kb = CandidateEndpoint {
        link: TransportLink {
            vid: 0x20A0,
            pid: 0x0006,
            serial: Some("FLIRC-1".into()),
            os_unit_key: "/dev/hidraw202".into(),
            bt_mac: None,
            pnp_id: None,
            kind: TransportLinkKind::WiredUsb,
            os_battery: None,
        },
        name: Some("Flirc".into()),
        device_path: None,
        report_map: None,
        hid_meta: None,
        usage_page: 0x0001,
        usage: 0x0006,
        input_len: 8,
        output_len: 1,
        feature_len: 0,
        feature_reports: std::collections::BTreeMap::new(),
        output_reports: std::collections::BTreeMap::new(),
    };
    assert!(!classify_candidate(&flirc_kb).contains(&DescriptorProbeHint::MediaRemote));

    // 3. SpaceMouse (0x256F:0xC635): hints must be sorted by descending priority (SpaceMouse > MultiAxis)
    let sm = CandidateEndpoint {
        link: TransportLink {
            vid: 0x256F,
            pid: 0xC635,
            serial: Some("SM-1".into()),
            os_unit_key: "/dev/hidraw203".into(),
            bt_mac: None,
            pnp_id: None,
            kind: TransportLinkKind::WiredUsb,
            os_battery: None,
        },
        name: Some("SpaceMouse Compact".into()),
        device_path: None,
        report_map: None,
        hid_meta: None,
        usage_page: 0x0001,
        usage: 0x0008,
        input_len: 13,
        output_len: 2,
        feature_len: 0,
        feature_reports: std::collections::BTreeMap::new(),
        output_reports: std::collections::BTreeMap::new(),
    };
    let sm_hints = classify_candidate(&sm);
    assert_eq!(sm_hints.first().copied(), Some(DescriptorProbeHint::SpaceMouse));
    assert!(sm_hints.windows(2).all(|w| w[0].priority() >= w[1].priority()));

    // 4. Priority-order dispatch invariant: HidBraille (27) passed before NintendoSwitch (36)
    // must STILL dispatch NintendoSwitch because open_live_backend sorts by descending priority().
    let sw = CandidateEndpoint {
        link: TransportLink {
            vid: 0x057E,
            pid: 0x2009,
            serial: Some("SW-1".into()),
            os_unit_key: "/dev/hidraw204".into(),
            bt_mac: None,
            pnp_id: None,
            kind: TransportLinkKind::WiredUsb,
            os_battery: None,
        },
        name: Some("Pro Controller".into()),
        device_path: None,
        report_map: None,
        hid_meta: None,
        usage_page: 0x0001,
        usage: 0x0005,
        input_len: 64,
        output_len: 64,
        feature_len: 0,
        feature_reports: std::collections::BTreeMap::new(),
        output_reports: std::collections::BTreeMap::new(),
    };
    let backend = UniversalDeviceRouter::open_live_backend(
        &sw,
        &[DescriptorProbeHint::HidBraille, DescriptorProbeHint::NintendoSwitch],
        |_| Some(Box::new(DummyHid)),
    )
    .expect("should dispatch highest-priority backend");
    assert_eq!(backend.dialect(), "nintendo-switch");

    // 5. Generic Obdev V-USB (0x16C0:0x05DF) without a relay product-name prefix must NOT route
    // to a relay backend; a named USBRelay/HIDRelay with feature_len >= 8 routes to usb-hid-relay.
    let vusb_unknown = CandidateEndpoint {
        link: TransportLink {
            vid: 0x16C0,
            pid: 0x05DF,
            serial: Some("VUSB-1".into()),
            os_unit_key: "/dev/hidraw205".into(),
            bt_mac: None,
            pnp_id: None,
            kind: TransportLinkKind::WiredUsb,
            os_battery: None,
        },
        name: Some("Custom V-USB Device".into()),
        device_path: None,
        report_map: None,
        hid_meta: None,
        usage_page: 0xFF00,
        usage: 0x0001,
        input_len: 8,
        output_len: 8,
        feature_len: 8,
        feature_reports: std::collections::BTreeMap::new(),
        output_reports: std::collections::BTreeMap::new(),
    };
    assert!(UniversalDeviceRouter::open_live_backend(
        &vusb_unknown,
        &[DescriptorProbeHint::DctRelay],
        |_| Some(Box::new(DummyHid)),
    )
    .is_none());

    let vusb_relay = CandidateEndpoint {
        name: Some("USBRelay4".into()),
        ..vusb_unknown
    };
    let relay_backend = UniversalDeviceRouter::open_live_backend(
        &vusb_relay,
        &[DescriptorProbeHint::DctRelay],
        |_| Some(Box::new(DummyHid)),
    )
    .expect("named USBRelay with 8B feature report should route");
    assert_eq!(relay_backend.dialect(), "usb-hid-relay");

    // 6. Zero-output HidBraille must be refused by the envelope guard.
    let braille_zero_out = CandidateEndpoint {
        link: TransportLink {
            vid: 0x0F4E,
            pid: 0x0114,
            serial: Some("BR-0".into()),
            os_unit_key: "/dev/hidraw206".into(),
            bt_mac: None,
            pnp_id: None,
            kind: TransportLinkKind::WiredUsb,
            os_battery: None,
        },
        name: Some("Focus 40 Blue".into()),
        device_path: None,
        report_map: None,
        hid_meta: None,
        usage_page: 0x0041,
        usage: 0x0001,
        input_len: 41,
        output_len: 0,
        feature_len: 0,
        feature_reports: std::collections::BTreeMap::new(),
        output_reports: std::collections::BTreeMap::new(),
    };
    assert!(UniversalDeviceRouter::open_live_backend(
        &braille_zero_out,
        &[DescriptorProbeHint::HidBraille],
        |_| Some(Box::new(DummyHid)),
    )
    .is_none());
}
