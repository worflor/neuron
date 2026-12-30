// SPDX-FileCopyrightText: 2026 Woflo Labs
// SPDX-License-Identifier: GPL-3.0-or-later
// Additional permission: Neuron-Woflo exception; see repository-root LICENSE.md.

//! `neuron universal` — protocol-agnostic peripheral discovery and capability inspection.
//!
//! Runs Neuron's [`UniversalDeviceRouter`] over live OS HID/BLE candidates (read-only by default:
//! never writes to hardware) and reports deduplicated physical units, transport link precedence,
//! classified protocol hints, capabilities, lighting `ZoneGeometry`, and OS/BLE battery telemetry.

use anyhow::Result;
use clap::Subcommand;
use serde::Serialize;

use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::time::{Duration, Instant};

use neuron::midi_transport;
use neuron::opentrack::{self, OpenTrackTracker, OpenTrackTriggerConfig, OPENTRACK_DEFAULT_PORT};
use neuron::router::{DescriptorProbeHint, SchemaSource, UniversalDeviceRouter, UniversalSession};
use neuron::transport;
use neuron::universal_bridge::{project_to_triggers, UniversalInputEvent};

use crate::out;

#[derive(Subcommand)]
pub enum UniversalCmd {
    /// Discover and classify all connected USB/BLE/I2C HID peripherals through the universal spine
    List {
        /// Open live HID backends via UniversalSession::reconcile and expand Logitech HID++ receivers
        #[arg(long)]
        live: bool,
    },
    /// Show all built-in universal & fringe peripheral protocol families supported by this build
    Protocols,
    /// List connected OS-native USB-MIDI ports and inferred controller profiles
    Midi,
    /// Stream live OpenTrack UDP and OS-native MIDI input (ALSA rawmidi on Linux, WinMM on Windows) events onto Neuron's Trigger::Input spine
    Watch {
        /// Optional loopback OpenTrack UDP port to listen on (0 disables)
        #[arg(long, default_value_t = OPENTRACK_DEFAULT_PORT)]
        opentrack_port: u16,
        /// Stop cleanly after N seconds (0 = run until Ctrl-C)
        #[arg(long, default_value_t = 0)]
        duration_secs: u64,
    },
    /// Capture a zero-PII read-only JSON hardware fixture (descriptors, HidP_* maps, hints)
    Capture {
        /// Optional USB VID filter in hex (e.g. 0x046d or 046d)
        #[arg(long)]
        vid: Option<String>,
        /// Optional USB PID filter in hex (e.g. 0xc548 or c548)
        #[arg(long)]
        pid: Option<String>,
    },
    /// Headlessly pair a Nintendo Wii Remote / Wii U Pro / Balance Board via reversed-MAC binary PIN
    PairWiimote {
        /// Use temporary 1+2 guest pairing instead of red Sync button permanent bonding
        #[arg(long)]
        guest: bool,
    },
    /// Write a Bluetooth host MAC (AA:BB:CC:DD:EE:FF) to a USB-connected Sony DualShock 3 (0xF5)
    PairDs3 {
        /// Host Bluetooth adapter MAC address (e.g. AA:BB:CC:DD:EE:FF)
        host_mac: String,
    },
    /// Read-only hardware forensics: SMBIOS Type 0/1/2 board identity & cross-bus USB/I2C HID RGB classification
    Forensics,
    /// Read-only host USB xHCI, Bluetooth ghost, and filter-driver diagnostics (USBPcap, HidHide, failed ports)
    Doctor,
    /// Read-only Nintendo controller inspector (model, USB/BT bus, Switch SPI colors/stick/IMU calibration, optional 512 KiB archival backup)
    NintendoInspect {
        /// Optional output path for a strictly read-only 512 KiB Switch SPI flash archival dump (must not already exist)
        #[arg(long)]
        dump_spi: Option<std::path::PathBuf>,
    },
    /// Push a volatile RAM-only RGB colour (or --off) to a matching OEM RGB device
    Light {
        /// Optional USB VID filter in hex (e.g. 0x0b05 or 0b05)
        #[arg(long)]
        vid: Option<String>,
        /// Optional USB PID filter in hex (e.g. 0x19b6 or 19b6)
        #[arg(long)]
        pid: Option<String>,
        /// RGB hex colour (e.g. #ff4080 or ff4080)
        #[arg(long, conflicts_with = "off")]
        hex: Option<String>,
        /// Send blackout / restore firmware lighting
        #[arg(long)]
        off: bool,
    },
}

#[derive(Serialize)]
struct UniversalDeviceRow {
    name: String,
    vid: String,
    pid: String,
    transport: String,
    dialect: &'static str,
    schema_source: &'static str,
    hints: Vec<String>,
    capabilities: Vec<&'static str>,
    capabilities_state: &'static str,
    #[serde(skip_serializing_if = "Option::is_none")]
    feature_report_bytes: Option<u16>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    known_capabilities: Vec<&'static str>,
    battery_percent: Option<u8>,
    standby_links: usize,
}

#[derive(Serialize)]
struct ProtocolFamilyRow {
    id: &'static str,
    transport: &'static str,
    status: &'static str,
    coverage: &'static str,
}

const EXP_MOCK: &str = "experimental (mock-tested)";
const EXP_SRC: &str = "experimental (source-derived)";

const SUPPORTED_FAMILIES: &[ProtocolFamilyRow] = &[
    ProtocolFamilyRow { id: "hid-generic", transport: "USB / BLE HOGP / I2C", status: EXP_MOCK, coverage: "Self-describing USB HID 1.11 (HOTAS, foot pedals, gamepads, trackballs)" },
    ProtocolFamilyRow { id: "lamparray", transport: "USB / BLE HID (0x59/0x01)", status: EXP_SRC, coverage: "USB-IF HUTRR 84 3D Spatial LampArray lighting" },
    ProtocolFamilyRow { id: "via-vial", transport: "USB HID (0xFF60)", status: EXP_SRC, coverage: "QMK VIA / Vial Raw HID keyboards, encoders, VialRGB" },
    ProtocolFamilyRow { id: "hidpp", transport: "USB / Bolt / Unifying / BLE", status: EXP_SRC, coverage: "Logitech HID++ 2.0 (DPI, SmartShift, battery, multi-slot receivers)" },
    ProtocolFamilyRow { id: "razer", transport: "USB / Dongle (91B feature)", status: "proven (Naga V2 Pro / BW Chroma V2); extensions experimental", coverage: "Razer mice, keyboards, keypads, audio sidecars" },
    ProtocolFamilyRow { id: "hall-effect", transport: "USB HID (0xFF53/54/55, 0xA9)", status: EXP_MOCK, coverage: "Wooting V1/V2 analog & ARM actuation; Keychron/Lemokey HE VIA" },
    ProtocolFamilyRow { id: "streamdeck", transport: "USB HID (0x0FD9)", status: EXP_MOCK, coverage: "Elgato Stream Deck Mini/Orig/V2/MK.2/XL/Plus/Plus XL/Neo/Pedal" },
    ProtocolFamilyRow { id: "elgato-light", transport: "LAN HTTP JSON (:9123)", status: EXP_MOCK, coverage: "Elgato Key Light, Key Light Air/Mini, Ring Light, Light Strip" },
    ProtocolFamilyRow { id: "ddcci", transport: "VESA DDC/CI (I2C 0x37)", status: EXP_MOCK, coverage: "Universal monitor brightness, contrast, KVM input (0x60 & LG 0xF4/0x50), volume & power" },
    ProtocolFamilyRow { id: "ch57x-macropad", transport: "USB HID (0x1189/0x514C)", status: EXP_MOCK, coverage: "CH57x/WCH 3/6/12-key + rotary-knob programmable macro pads" },
    ProtocolFamilyRow { id: "compx", transport: "USB HID (0xFF02:0x0002)", status: EXP_MOCK, coverage: "Compx 17B 0x08 wireless mice (Pulsar X2, VGN, ATK/VXE, Zaopin, LAMZU, Ajazz, Redragon)" },
    ProtocolFamilyRow { id: "corsair-bragi", transport: "USB HID (0x1B1C FF42)", status: EXP_MOCK, coverage: "Corsair Bragi unified USB & Slipstream multi-slot mice, keyboards & headsets" },
    ProtocolFamilyRow { id: "steelseries", transport: "USB HID (0x1038 FFC0)", status: EXP_MOCK, coverage: "SteelSeries Aerox/Prime wireless battery & Rival 110/106 polling/DPI/RGB" },
    ProtocolFamilyRow { id: "dualsense", transport: "USB 0x02 / BT 0x31+CRC32", status: EXP_MOCK, coverage: "Sony DualSense & Edge adaptive triggers, rumble, lightbar" },
    ProtocolFamilyRow { id: "status-beacon", transport: "USB HID", status: EXP_MOCK, coverage: "ThingM blink(1), Luxafor Flag, Kuando Busylight Alpha/Omega" },
    ProtocolFamilyRow { id: "hid-haptics", transport: "USB / BLE HID (0x0E / 0x0F)", status: EXP_MOCK, coverage: "USB-IF HUTRR 63 SimpleHapticsController & PID rumble" },
    ProtocolFamilyRow { id: "plover-steno", transport: "USB / BLE HID (0xFF50/0x4C56)", status: EXP_MOCK, coverage: "Plover HID 64-key steno chord tracker" },
    ProtocolFamilyRow { id: "multiaxis", transport: "USB HID (0x01/0x08)", status: EXP_MOCK, coverage: "3Dconnexion SpaceMouse 6-DoF (+ Rel->Abs descriptor quirk)" },
    ProtocolFamilyRow { id: "radial", transport: "USB / BLE HID (0x01/0x0E)", status: EXP_MOCK, coverage: "Surface Dial / HUTRR 72 Radial Controllers" },
    ProtocolFamilyRow { id: "hid-sensor", transport: "USB / I2C HID (Page 0x20)", status: EXP_MOCK, coverage: "Ambient Light (0x41) & Human Presence (0x11) sensors" },
    ProtocolFamilyRow { id: "wled", transport: "LAN UDP (4048 DDP / 21324 DRGB)", status: EXP_MOCK, coverage: "Zero-cloud WLED LED strips & 2D matrices" },
    ProtocolFamilyRow { id: "opentrack", transport: "Loopback UDP (4242)", status: EXP_MOCK, coverage: "Vendor-agnostic 6-DoF head/gaze triggers" },
    ProtocolFamilyRow { id: "tourbox", transport: "USB CDC / BLE GATT (fff0)", status: EXP_MOCK, coverage: "TourBox Neo, Lite, and Elite (+ 94B haptic detent config)" },
    ProtocolFamilyRow { id: "midi", transport: "USB-MIDI 1.0 / SysEx", status: EXP_MOCK, coverage: "Launchpad X 8x8 RGB, MIDI Fighter Twister, X-Touch Mini, nanoKONTROL2" },
    ProtocolFamilyRow { id: "artnet4", transport: "LAN UDP (6454 ArtDmx/ArtSync)", status: EXP_MOCK, coverage: "Art-Net 4 DMX512 stage & studio multi-universe lighting" },
    ProtocolFamilyRow { id: "hid-ups", transport: "USB HID (Page 0x84 / 0x85)", status: EXP_MOCK, coverage: "USB-IF Power Device / UPS battery, load, voltage & AC-loss triggers (APC/CyberPower/Eaton)" },
    ProtocolFamilyRow { id: "hid-telephony", transport: "USB HID (Page 0x0B / 0x08)", status: EXP_MOCK, coverage: "USB-IF Telephony headsets & speakerphones: HookSwitch/Mute + busylight LED sync (Jabra/Poly/Yealink)" },
    ProtocolFamilyRow { id: "osc", transport: "LAN / Loopback UDP (OSC 1.0)", status: EXP_MOCK, coverage: "Open Sound Control 1.0 binary messages & bundles (X32/XR18, TotalMix, TouchOSC, VRChat, DAWs)" },
    ProtocolFamilyRow { id: "lifx-lan", transport: "LAN UDP (:56700 binary)", status: EXP_MOCK, coverage: "Zero-cloud LIFX bulbs/strips/beams (49B SetColor & 42B SetLightPower stack frames)" },
    ProtocolFamilyRow { id: "govee-lan", transport: "LAN UDP (:4003 JSON)", status: EXP_MOCK, coverage: "Zero-cloud Govee LAN desk strips, light bars & lamps (turn, brightness, colorwc)" },
    ProtocolFamilyRow { id: "uvc-camera", transport: "USB UVC 1.5 (Linux V4L2; Win KS unwired)", status: EXP_MOCK, coverage: "Webcam exposure, white balance, focus, zoom & PTZ presets (Logitech/Elgato/generic UVC)" },
    ProtocolFamilyRow { id: "mcu-hui", transport: "USB-MIDI 1.0 (MCU & HUI)", status: EXP_MOCK, coverage: "Motorized 14-bit faders, touch-lockout, V-Pot LED rings & 2x56 LCD scribble strips" },
    ProtocolFamilyRow { id: "hid-digitizer", transport: "USB HID (Page 0x0D)", status: EXP_MOCK, coverage: "Pen tablets & digitizers: active-area affine mapping, pressure curves, barrel/eraser edges (Wacom/Huion/XP-Pen)" },
    ProtocolFamilyRow { id: "mqtt", transport: "LAN TCP (:1883 MQTT 3.1.1)", status: EXP_MOCK, coverage: "Zero-dep binary MQTT 3.1.1 local bridge & Home Assistant Auto-Discovery" },
    ProtocolFamilyRow { id: "visca-ip", transport: "LAN UDP (:52381 / :1259)", status: EXP_MOCK, coverage: "Sony VISCA-over-IP & raw PTZ camera pan/tilt/zoom/presets (studio & conference rooms)" },
    ProtocolFamilyRow { id: "sim-telemetry", transport: "LAN / Loopback UDP", status: EXP_MOCK, coverage: "Forza Data Out (311/323/331B), F1 24/25 (:20777) & Logitech G29/G920 7B HID shift LEDs" },
    ProtocolFamilyRow { id: "flight-panel", transport: "USB HID (0x06A3)", status: EXP_MOCK, coverage: "Logitech/Saitek Pro Flight Switch, Multi (12B) & Radio (22B) panels + 7-seg LCDs" },
    ProtocolFamilyRow { id: "standing-desk", transport: "UART / BLE GATT", status: EXP_MOCK, coverage: "Jiecang/Jarvis UART + Linak/Idasen & Uplift V3 BLE desks: mm height, presets & safety bounds" },
    ProtocolFamilyRow { id: "scpi", transport: "LAN TCP (:5025 ASCII)", status: EXP_MOCK, coverage: "SCPI lab bench PSUs & meters with software OVP/OCP guardrails (Rigol/Siglent/Keysight)" },
    ProtocolFamilyRow { id: "shelly-rpc", transport: "LAN HTTP (:80 JSON-RPC)", status: EXP_MOCK, coverage: "Shelly Gen2/3/4 smart plugs & relays: wattage/temp telemetry & relay control" },
    ProtocolFamilyRow { id: "pulse8-cec", transport: "USB-CDC 38400 (0x2548:0x1002)", status: EXP_MOCK, coverage: "Pulse-Eight HDMI-CEC bridge: conference-room TV remote input, wake & standby" },
    ProtocolFamilyRow { id: "hid-braille", transport: "USB HID (Page 0x41)", status: EXP_MOCK, coverage: "Refreshable Braille displays (ISO/TR 11548-1 8-dot) & Perkins chorded input" },
    ProtocolFamilyRow { id: "xkeys", transport: "USB HID (0x05F3, 36B out)", status: EXP_MOCK, coverage: "P.I. Engineering X-keys XK-4/12/16/24/24M-RGB/60/80 & X-blox RGBx2 keypads" },
    ProtocolFamilyRow { id: "hid-pos-scanner", transport: "USB HID (Page 0x8C/0x02)", status: EXP_MOCK, coverage: "Non-keyboard-wedge POS barcode & QR scanners (55B USB-IF & 64B Honeywell/Youjie)" },
    ProtocolFamilyRow { id: "workplace-ambient", transport: "Policy + Mute/Presence Spine", status: EXP_MOCK, coverage: "Split mic-mute vs Teams/social presence lighting resolver & offline IT WorkplacePolicy" },
    ProtocolFamilyRow { id: "semantic-display", transport: "LAN HTTP/MQTT (:80 / :8080)", status: EXP_MOCK, coverage: "Symbolic pixel clocks & desk displays (Ulanzi TC001 AWTRIX 3, Divoom Pixoo-64, LaMetric TIME)" },
    ProtocolFamilyRow { id: "yeelight-lan", transport: "LAN TCP (:55443 JSON-RPC)", status: EXP_MOCK, coverage: "Yeelight Monitor Light Bar Pro & LAN ambient fixtures (RGB, CT, brightness, Music Mode)" },
    ProtocolFamilyRow { id: "nanoleaf-lan", transport: "LAN HTTP (:16021) / UDP (:60222)", status: EXP_MOCK, coverage: "Nanoleaf Shapes, Lines, Canvas & 4D local state & External Control v2 streaming" },
    ProtocolFamilyRow { id: "twinkly-lan", transport: "LAN UDP (:5555 / :7777 v3)", status: EXP_MOCK, coverage: "Twinkly zero-cloud discovery & Gen2 v3 fragmented real-time RGB/RGBW streaming" },
    ProtocolFamilyRow { id: "oem-ram-rgb", transport: "USB / I2C HID (RAM-only)", status: EXP_MOCK, coverage: "ASUS Aura N-Key & ROG OLED monitors, Lenovo 4/24/Gen7/Gen10 ITE, Tongfang IT8291E, Clevo ITE 8910, Acer ENE I2C-HID, LG UltraGear 48-LED, Lian Li SL-Inf, Dell AlienFX, MSI SteelSeries" },
    ProtocolFamilyRow { id: "hardware-forensics", transport: "SMBIOS / ACPI-WMI / USB / I2C", status: EXP_MOCK, coverage: "Read-only `universal forensics` SMBIOS Type 0/1/2 + cross-bus HID fingerprinting, Razer Blade EC, GPU I2C, DDR5 PMIC SMBus guard, PMBus PSU & UPS safety codecs" },
    ProtocolFamilyRow { id: "razer-pro", transport: "USB HID (0x1532, 90B feature)", status: EXP_MOCK, coverage: "Razer Pro Type Ergo (02C4), Pro Click V2/Vertical, Chroma ARGB Hub (6x80), Cooling Pad (0F43)" },
    ProtocolFamilyRow { id: "fringe-corp-hid", transport: "USB HID (Zero Kernel Driver)", status: EXP_MOCK, coverage: "Contour ShuttlePRO v2, Olympus/Philips transcription pedals & SpeechMike, Loupedeck, Kensington" },
    ProtocolFamilyRow { id: "co2mini", transport: "USB HID (0x04D9:0xA052)", status: EXP_MOCK, coverage: "Holtek/ZyAura CO2Mini air-quality sensor (CO2 ppm, Temp, RH) + AirQualityBand triggers" },
    ProtocolFamilyRow { id: "aranet4-ble", transport: "BLE GATT 0xFCE0 / Adv 0x0702", status: EXP_MOCK, coverage: "Aranet4 wireless CO2, temperature, humidity & barometric pressure sensor" },
    ProtocolFamilyRow { id: "turing-screen", transport: "USB CDC (0x1A86:0x5722)", status: EXP_MOCK, coverage: "Turing / UsbMonitor 3.5-inch USB-C IPS sub-display (RGB565 bitmap, brightness, orientation)" },
    ProtocolFamilyRow { id: "tesmart-kvm", transport: "LAN TCP (:5000) / RS-232", status: EXP_MOCK, coverage: "TESMart HDMI/DP hardware KVM switching & active-port query (pairs with KvmSwitchPlan)" },
    ProtocolFamilyRow { id: "kasa-tasmota", transport: "LAN TCP (:9999) / HTTP", status: EXP_MOCK, coverage: "Local TP-Link Kasa XOR-autokey & Tasmota/ESPHome smart plugs" },
    ProtocolFamilyRow { id: "blackmagic-speed-editor", transport: "USB HID (0x1EDB:0xDA0E)", status: EXP_MOCK, coverage: "DaVinci Resolve Speed Editor auth, weighted jog/shuttle wheel, 6KRO keys, 21 LEDs & battery" },
    ProtocolFamilyRow { id: "elgato-wave3", transport: "USB UAC IF-3 (0x0FD9:0x0070)", status: EXP_MOCK, coverage: "Elgato Wave:3 16-byte config block (mute, Clipguard, HP volume, mute-ring RGB, mix)" },
    ProtocolFamilyRow { id: "quadcast2-mute", transport: "USB HID (0x03F0:*)", status: EXP_MOCK, coverage: "HyperX QuadCast 2 tap-to-mute state feeding workplace MicMuteState arbitration" },
    ProtocolFamilyRow { id: "nzxt-hue2", transport: "USB HID (0x1E71:*)", status: EXP_MOCK, coverage: "NZXT Hue 2 / Smart Device V2 / Kraken 2024 Elite RAM-only GRB direct ARGB channels" },
    ProtocolFamilyRow { id: "hyperx-wireless", transport: "USB HID (0x03F0:*)", status: EXP_MOCK, coverage: "HyperX Pulsefire Haste 2 / 2 S wireless battery, mV & charge telemetry" },
    ProtocolFamilyRow { id: "asus-rog-wireless", transport: "USB HID (0x0B05:*)", status: EXP_MOCK, coverage: "ASUS ROG wireless mice/keyboards/OMNI receiver battery with FF AA wake-NAK retry" },
    ProtocolFamilyRow { id: "dct-usb-relay", transport: "USB HID (0x16C0:0x05DF)", status: EXP_MOCK, coverage: "DCT Tech 1-8 channel driverless USB HID relay boards (policy-gated)" },
    ProtocolFamilyRow { id: "delcom-indicator", transport: "USB HID (0x0FC5:0xB080)", status: EXP_MOCK, coverage: "Delcom USB HID visual status indicators (policy-gated)" },
    ProtocolFamilyRow { id: "patlite-lr6", transport: "USB HID (0x191A:0x8003)", status: EXP_MOCK, coverage: "Patlite LR6-USB 5-tier industrial signal tower + buzzer" },
    ProtocolFamilyRow { id: "trmnl-byos", transport: "Local HTTP BYOS", status: EXP_MOCK, coverage: "TRMNL OG/X e-ink desk badges & always-readable room status signs" },
    ProtocolFamilyRow { id: "open-desk", transport: "TCP (:6742) / MQTT / HTTPS", status: EXP_MOCK, coverage: "Clean-room OpenRGB SDK, HA MQTT Discovery, Hue CLIP v2, circadian, polling policy & WCAG 3 Hz" },
    ProtocolFamilyRow { id: "stream-dock-crt", transport: "USB HID (0xFFA0 512/1024B)", status: EXP_MOCK, coverage: "Mirabox / HotSpot / Stream Dock CRT LCD decks (wake, brightness, clear, keepalive, key events)" },
    ProtocolFamilyRow { id: "foot-pedal", transport: "USB HID (0x05F3:0x00FF)", status: EXP_MOCK, coverage: "VEC Infinity & 3-pedal USB foot switches (zero-alloc edge tracker + UVC/Audio/ChatMix rescue)" },
    ProtocolFamilyRow { id: "nintendo-wii", transport: "BT HID + Win32 Binary PIN", status: EXP_MOCK, coverage: "Wii Remote (RVL-CNT-01/TR), Wii U Pro (0x0120), Balance Board 3-pt calibration & headless pairing" },
    ProtocolFamilyRow { id: "nintendo-switch", transport: "USB 0x80 / BT HID 0x01/0x30", status: EXP_MOCK, coverage: "Switch Pro, Joy-Con L/R, NSO SNES/N64/Genesis: 6-axis IMU, SPI calibration & HD Rumble" },
    ProtocolFamilyRow { id: "legacy-surfaces", transport: "USB HID", status: EXP_MOCK, coverage: "3DConnexion SpaceMouse (split/combined 6-DoF), Griffin PowerMate, Contour ShuttlePRO/Xpress, Steam Controller" },
    ProtocolFamilyRow { id: "retro-bus", transport: "PS/2 / RS-232 / USB HID", status: EXP_MOCK, coverage: "PS/2 Set 2 & IntelliMouse/Explorer/TrackPoint, Microsoft/MSC serial mice, Kensington & Elecom 8-btn trackballs" },
    ProtocolFamilyRow { id: "remote-control", transport: "HDMI-CEC / IR / USB HID", status: EXP_MOCK, coverage: "Pulse-Eight USB-CEC framing, NEC/RC-5/RC-6 MCE IR, Apple IR receiver, Flirc & Logitech presenters" },
    ProtocolFamilyRow { id: "retro-adapters", transport: "USB HID Multi-Port / 0xF5", status: EXP_MOCK, coverage: "GameCube 4-Port USB Adapter (WUP-028/Mayflash), DualShock 3 USB-to-BT pairing & SIXAXIS, dongle-chain normalizer" },
    ProtocolFamilyRow { id: "bench-fitness", transport: "USB HID / BLE GATT", status: EXP_MOCK, coverage: "FNIRSI FNB48/C1/FNB58 USB-C PD meters, DCTTech/HIDRelay, BLE FTMS/HR/Cycling Power, legacy Wacom" },
    ProtocolFamilyRow { id: "pos-rhythm-scales", transport: "USB HID / ESC-POS / VFD", status: EXP_MOCK, coverage: "GHL 6-fret wake/HID, HORI Taiko drum, USB-IF 0x8D scales, PCsensor foot pedals, ESC/POS printers & 2x20 VFDs" },
    ProtocolFamilyRow { id: "physical-world", transport: "BLE Adv / GATT / Serial / CAN", status: EXP_MOCK, coverage: "Kitchen scales (Decent), BTHome v2, RuuviTag RAWv2, BLE ESS, OBD-II ELM327, GRBL v1.1, Victron VE.Direct & RGB threshold engine" },
];

pub fn run(action: UniversalCmd) -> Result<()> {
    match action {
        UniversalCmd::List { live } => run_list(live),
        UniversalCmd::Protocols => run_protocols(),
        UniversalCmd::Midi => run_midi(),
        UniversalCmd::Watch { opentrack_port, duration_secs } => run_watch(opentrack_port, duration_secs),
        UniversalCmd::Capture { vid, pid } => run_capture(vid.as_deref(), pid.as_deref()),
        UniversalCmd::PairWiimote { guest } => run_pair_wiimote(guest),
        UniversalCmd::PairDs3 { host_mac } => run_pair_ds3(&host_mac),
        UniversalCmd::Forensics => run_forensics(),
        UniversalCmd::Doctor => run_doctor(),
        UniversalCmd::NintendoInspect { dump_spi } => run_nintendo_inspect(dump_spi.as_deref()),
        UniversalCmd::Light { vid, pid, hex, off } => {
            run_light(vid.as_deref(), pid.as_deref(), hex.as_deref(), off)
        }
    }
}

fn capabilities_state_for(
    dialect: &str,
    hints: &[DescriptorProbeHint],
    capabilities: &[&'static str],
    schema_source: SchemaSource,
) -> &'static str {
    let has_protocol_hint = hints.iter().any(|h| *h != DescriptorProbeHint::GenericHid);
    if dialect != "hid-generic" {
        "probed"
    } else if has_protocol_hint {
        "unqueried"
    } else if !capabilities.is_empty() {
        "descriptor"
    } else if schema_source == SchemaSource::CapsOnly {
        "unavailable"
    } else {
        "none"
    }
}

fn known_capabilities_for(vid: u16, pid: u16) -> Vec<&'static str> {
    neuron::registry::builtin_def(vid, pid)
        .map(|d| {
            d.capabilities()
                .into_iter()
                .map(neuron::registry::Capability::label)
                .collect()
        })
        .unwrap_or_default()
}

/// Resolve the exact OS [`transport::HidDeviceInfo`] for a routed [`neuron::router::CandidateEndpoint`].
///
/// Prefers `cand.device_path()` (exact per-TLC path on both Windows and Linux), then an exact
/// `path == os_unit_key` match, and finally a unique per-unit + per-collection shape match —
/// never matching bare `path_instance(&path) == os_unit_key` across arbitrary sibling collections.
fn select_os_device_for_candidate<'a>(
    cand: &neuron::router::CandidateEndpoint,
    os_devices: &'a [transport::HidDeviceInfo],
) -> Option<&'a transport::HidDeviceInfo> {
    if let Some(target_path) = cand.device_path() {
        if let Some(hit) = os_devices.iter().find(|d| &d.path == target_path) {
            return Some(hit);
        }
    }
    if let Some(hit) = os_devices
        .iter()
        .find(|d| d.path.as_os_str().to_string_lossy() == cand.link.os_unit_key)
    {
        return Some(hit);
    }
    let shape_matches = |d: &&transport::HidDeviceInfo| {
        d.vid == cand.link.vid
            && d.pid == cand.link.pid
            && d.usage_page == cand.usage_page
            && d.usage == cand.usage
            && d.feature_len == cand.feature_len
            && d.output_len == cand.output_len
    };
    let mut unit_scoped = os_devices.iter().filter(|d| {
        shape_matches(d)
            && neuron::transport::path_instance(&d.path.as_os_str().to_string_lossy())
                == cand.link.os_unit_key
    });
    if let Some(first) = unit_scoped.next() {
        if unit_scoped.next().is_none() {
            return Some(first);
        }
    }
    let mut unique_shape = os_devices.iter().filter(shape_matches);
    let first = unique_shape.next()?;
    unique_shape.next().is_none().then_some(first)
}

/// Resolve the exact HID++ control-pipe path for a Logitech Bolt/Unifying/Lightspeed receiver
/// unit without colliding across multiple receivers or non-HID++ sibling `0xFF00` collections.
fn select_receiver_path<'a>(
    unit: &neuron::ble_hid::ResolvedUnit,
    primary: Option<&'a neuron::router::CandidateEndpoint>,
    os_devices: &'a [transport::HidDeviceInfo],
) -> Option<&'a transport::DevicePath> {
    if let Some(path) = primary.and_then(neuron::router::CandidateEndpoint::device_path) {
        return Some(path);
    }
    let is_hidpp_pipe = |d: &&transport::HidDeviceInfo| {
        d.vid == unit.active_link.vid
            && d.pid == unit.active_link.pid
            && (d.usage_page == 0xFF00 || d.usage_page == 0xFF43)
            && (d.supports_output_report(0x10, 7) || d.supports_output_report(0x11, 20))
    };
    os_devices
        .iter()
        .find(|d| {
            is_hidpp_pipe(d)
                && neuron::transport::path_instance(&d.path.as_os_str().to_string_lossy())
                    == unit.active_link.os_unit_key
        })
        .or_else(|| os_devices.iter().find(is_hidpp_pipe))
        .map(|d| &d.path)
}

fn run_list(live: bool) -> Result<()> {
    let candidates = transport::enumerate_candidates()?;
    let mut session = UniversalSession::default();
    let probed: Vec<_> = if live {
        let os_devices = transport::enumerate().unwrap_or_default();
        let open_for_cand = |cand: &neuron::router::CandidateEndpoint| {
            if let Some(path) = cand.device_path() {
                return transport::open_path(path).ok();
            }
            select_os_device_for_candidate(cand, &os_devices)
                .and_then(|d| transport::open_path(&d.path).ok())
        };
        let mut out = Vec::new();
        let diff = session.reconcile(&candidates, |c, hints| {
            UniversalDeviceRouter::open_live_backend(c, hints, open_for_cand)
        });
        for key in &diff.added {
            let Some(unit) = session.unit(key) else {
                continue;
            };
            let Some(backend) = session.backend(key) else {
                continue;
            };
            let desc = backend.describe();
            let hints = session.hints(key).unwrap_or(&[]);
            let primary = neuron::router::select_best_candidate_for(&candidates, &unit.active_link);
            let schema_source = neuron::router::schema_source_for(primary);
            let feature_report_bytes = primary.map(|c| c.feature_len).filter(|&n| n > 0);
            let capabilities_state =
                capabilities_state_for(desc.dialect, hints, &desc.capabilities, schema_source);
            let known_capabilities =
                known_capabilities_for(unit.active_link.vid, unit.active_link.pid);
            out.push(UniversalDeviceRow {
                name: desc.name.unwrap_or_else(|| {
                    format!("{:04x}:{:04x}", unit.active_link.vid, unit.active_link.pid)
                }),
                vid: format!("{:#06x}", unit.active_link.vid),
                pid: format!("{:#06x}", unit.active_link.pid),
                transport: format!("{:?}", unit.active_link.kind),
                dialect: desc.dialect,
                schema_source: schema_source.as_str(),
                hints: hints.iter().copied().map(hint_label).collect(),
                capabilities: desc.capabilities,
                capabilities_state,
                feature_report_bytes,
                known_capabilities,
                battery_percent: session.read_battery(key).map(|b| b.percent),
                standby_links: unit.standby_links.len(),
            });
            // Expand any Logitech Bolt/Unifying/Lightspeed receiver paired child slots.
            if unit.active_link.vid == neuron::hidpp::HIDPP_VID
                && neuron::hidpp::is_receiver_pid(unit.active_link.pid)
            {
                if let Some(path) = select_receiver_path(unit, primary, &os_devices) {
                    if let Ok(t) = transport::open_path(path) {
                        for child in UniversalDeviceRouter::expand_hidpp_receiver(t, unit) {
                            let cdesc = child.backend.describe();
                            let capabilities_state = capabilities_state_for(
                                cdesc.dialect,
                                &child.hints,
                                &cdesc.capabilities,
                                child.schema_source,
                            );
                            let known_capabilities = known_capabilities_for(
                                child.unit.active_link.vid,
                                child.unit.active_link.pid,
                            );
                            out.push(UniversalDeviceRow {
                                name: cdesc.name.unwrap_or_else(|| {
                                    format!(
                                        "{:04x}:{:04x}",
                                        child.unit.active_link.vid, child.unit.active_link.pid
                                    )
                                }),
                                vid: format!("{:#06x}", child.unit.active_link.vid),
                                pid: format!("{:#06x}", child.unit.active_link.pid),
                                transport: format!("{:?}", child.unit.active_link.kind),
                                dialect: cdesc.dialect,
                                schema_source: child.schema_source.as_str(),
                                hints: child.hints.iter().copied().map(hint_label).collect(),
                                capabilities: cdesc.capabilities,
                                capabilities_state,
                                feature_report_bytes: (child.feature_report_bytes > 0)
                                    .then_some(child.feature_report_bytes),
                                known_capabilities,
                                battery_percent: child.backend.read_battery().map(|b| b.percent),
                                standby_links: child.unit.standby_links.len(),
                            });
                        }
                    }
                }
            }
        }
        return out::emit(&out, || {
            if out.is_empty() {
                println!("No universal HID/BLE peripherals discovered.");
                return;
            }
            for row in &out {
                let batt = row
                    .battery_percent
                    .map(|p| format!("  battery={p}%"))
                    .unwrap_or_default();
                let standby = if row.standby_links > 0 {
                    format!("  (+{} standby)", row.standby_links)
                } else {
                    String::new()
                };
                println!(
                    "{} ({}:{})  [{}]  dialect={}  hints=[{}]  caps=[{}]{}{}",
                    row.name,
                    row.vid,
                    row.pid,
                    row.transport,
                    row.dialect,
                    row.hints.join(","),
                    row.capabilities.join(","),
                    batt,
                    standby,
                );
            }
        });
    } else {
        // Strictly read-only discovery: classify & deduplicate without issuing hardware writes.
        UniversalDeviceRouter::route(&candidates, |_, _| None)
    };

    let rows: Vec<UniversalDeviceRow> = probed
        .iter()
        .map(|dev| {
            let desc = dev.backend.describe();
            let battery = dev.backend.read_battery().map(|b| b.percent);
            let capabilities_state = capabilities_state_for(
                desc.dialect,
                &dev.hints,
                &desc.capabilities,
                dev.schema_source,
            );
            let known_capabilities =
                known_capabilities_for(dev.unit.active_link.vid, dev.unit.active_link.pid);
            UniversalDeviceRow {
                name: desc.name.unwrap_or_else(|| {
                    format!("{:04x}:{:04x}", dev.unit.active_link.vid, dev.unit.active_link.pid)
                }),
                vid: format!("{:#06x}", dev.unit.active_link.vid),
                pid: format!("{:#06x}", dev.unit.active_link.pid),
                transport: format!("{:?}", dev.unit.active_link.kind),
                dialect: desc.dialect,
                schema_source: dev.schema_source.as_str(),
                hints: dev.hints.iter().copied().map(hint_label).collect(),
                capabilities: desc.capabilities,
                capabilities_state,
                feature_report_bytes: (dev.feature_report_bytes > 0).then_some(dev.feature_report_bytes),
                known_capabilities,
                battery_percent: battery,
                standby_links: dev.unit.standby_links.len(),
            }
        })
        .collect();

    out::emit(&rows, || {
        if rows.is_empty() {
            println!("No universal HID/BLE peripherals discovered.");
            return;
        }
        for row in &rows {
            let bat = row
                .battery_percent
                .map_or_else(String::new, |p| format!("  battery={p}%"));
            let caps = if row.capabilities.is_empty() {
                row.capabilities_state.to_string()
            } else {
                format!("[{}] ({})", row.capabilities.join(","), row.capabilities_state)
            };
            let known = if row.known_capabilities.is_empty() {
                String::new()
            } else {
                format!(" known={} (builtin,unqueried)", row.known_capabilities.len())
            };
            let feat_tx = row
                .feature_report_bytes
                .map_or_else(String::new, |n| format!(" feature-transport={n}B"));
            println!(
                "{} ({}:{}) [{}] schema={} hints=[{}] caps={caps}{feat_tx}{known}{bat}",
                row.name,
                row.vid,
                row.pid,
                row.transport,
                row.schema_source,
                row.hints.join(","),
            );
        }
    })
}

fn run_protocols() -> Result<()> {
    out::emit(&SUPPORTED_FAMILIES, || {
        for fam in SUPPORTED_FAMILIES {
            println!("{:<24} {:<30} [{}]  {}", fam.id, fam.transport, fam.status, fam.coverage);
        }
    })
}

fn hint_label(h: DescriptorProbeHint) -> String {
    format!("{h:?}")
}

#[derive(Serialize)]
struct MidiPortRow {
    id: String,
    name: String,
    direction: String,
    profile: String,
}

fn run_midi() -> Result<()> {
    let ports = midi_transport::enumerate_midi_ports()?;
    let rows: Vec<MidiPortRow> = ports
        .into_iter()
        .map(|p| MidiPortRow {
            id: p.id,
            name: p.name,
            direction: format!("{:?}", p.direction),
            profile: format!("{:?}", p.profile),
        })
        .collect();
    out::emit(&rows, || {
        if rows.is_empty() {
            println!("No OS-native MIDI ports discovered.");
            return;
        }
        for r in &rows {
            println!("{:<14} {:<8} {:<20} {}", r.id, r.direction, r.profile, r.name);
        }
    })
}

#[cfg(any(target_os = "linux", windows))]
struct OpenMidiPort {
    id: String,
    name: String,
    #[cfg(target_os = "linux")]
    port: midi_transport::RawMidiPort,
    #[cfg(windows)]
    port: midi_transport::WinMidiInPort,
}

#[cfg(any(target_os = "linux", windows))]
fn open_midi_in(info: &midi_transport::MidiPortInfo) -> Option<OpenMidiPort> {
    #[cfg(target_os = "linux")]
    let port = midi_transport::RawMidiPort::open(info.dev_path.as_deref()?).ok()?;
    #[cfg(windows)]
    let port = {
        if info.direction != midi_transport::MidiPortDirection::Input {
            return None;
        }
        midi_transport::WinMidiInPort::open_by_id(&info.id).ok()?
    };
    Some(OpenMidiPort {
        id: info.id.clone(),
        name: info.name.clone(),
        port,
    })
}

fn run_watch(opentrack_port: u16, duration_secs: u64) -> Result<()> {
    #[cfg(not(any(target_os = "linux", windows)))]
    if opentrack_port == 0 {
        anyhow::bail!("no watch sources enabled: pass --opentrack-port <PORT> on this platform");
    }
    let ot_sock = if opentrack_port > 0 {
        let addr = SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), opentrack_port);
        Some(opentrack::bind_listener(addr)?)
    } else {
        None
    };
    let mut ot_tracker = OpenTrackTracker::try_new(OpenTrackTriggerConfig::default())?;
    let deadline = (duration_secs > 0).then(|| Instant::now() + Duration::from_secs(duration_secs));

    if !out::json() {
        println!(
            "Watching universal peripheral streams (opentrack_udp={}, midi={})...",
            if opentrack_port > 0 { format!("127.0.0.1:{opentrack_port}") } else { "off".into() },
            if cfg!(target_os = "linux") {
                "alsa"
            } else if cfg!(windows) {
                "winmm"
            } else {
                "off"
            },
        );
    }

    #[cfg(any(target_os = "linux", windows))]
    let mut midi_ports: Vec<OpenMidiPort> = Vec::new();
    #[cfg(any(target_os = "linux", windows))]
    let mut last_midi_scan: Option<Instant> = None;

    let mut buf = [0u8; 128];
    loop {
        if let Some(end) = deadline {
            if Instant::now() >= end {
                break;
            }
        }
        if let Some(sock) = &ot_sock {
            const MAX_UDP_PACKETS_PER_TICK: usize = 256;
            for _ in 0..MAX_UDP_PACKETS_PER_TICK {
                if let Some(end) = deadline {
                    if Instant::now() >= end {
                        break;
                    }
                }
                match sock.recv_from(&mut buf) {
                    Ok((n, _)) => {
                        if let Some(events) = ot_tracker.apply_packet(&buf[..n]) {
                            for ev in events {
                                for trig in project_to_triggers(&UniversalInputEvent::OpenTrack(ev), None) {
                                    if out::json() {
                                        let line = serde_json::to_string(&serde_json::json!({
                                            "source": "opentrack",
                                            "trigger": trig,
                                        }))?;
                                        println!("{line}");
                                    } else {
                                        println!("opentrack -> {ev:?} => {}", trig.describe());
                                    }
                                }
                            }
                        }
                    }
                    Err(e) if matches!(e.kind(), std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut | std::io::ErrorKind::ConnectionReset) => break,
                    Err(e) if e.kind() == std::io::ErrorKind::Interrupted => {}
                    Err(e) => return Err(e.into()),
                }
            }
        }
        #[cfg(any(target_os = "linux", windows))]
        {
            if last_midi_scan.is_none_or(|t| t.elapsed() >= Duration::from_secs(2)) {
                last_midi_scan = Some(Instant::now());
                let discovered = midi_transport::enumerate_midi_ports().unwrap_or_default();
                midi_ports.retain(|open| {
                    discovered.iter().any(|info| info.id == open.id && info.name == open.name)
                });
                for info in &discovered {
                    if !midi_ports.iter().any(|open| open.id == info.id && open.name == info.name) {
                        if let Some(open) = open_midi_in(info) {
                            midi_ports.push(open);
                        }
                    }
                }
            }
            midi_ports.retain_mut(|open| {
                #[cfg(windows)]
                {
                    let dropped = open.port.take_dropped_count();
                    if dropped > 0 && !out::json() {
                        eprintln!("warning: midi[{}] dropped {dropped} queued short message(s)", open.name);
                    }
                }
                match open.port.poll_messages() {
                Ok(msgs) => {
                    for msg in msgs {
                        for trig in project_to_triggers(&UniversalInputEvent::Midi(msg.clone()), None) {
                            if out::json() {
                                if let Ok(line) = serde_json::to_string(&serde_json::json!({
                                    "source": "midi",
                                    "port": open.name.as_str(),
                                    "trigger": trig,
                                })) {
                                    println!("{line}");
                                }
                            } else {
                                println!("midi[{}] -> {msg:?} => {}", open.name, trig.describe());
                            }
                        }
                    }
                    true
                }
                Err(_) => false, // Evict unplugged / broken MIDI handle cleanly
            }});
        }
        std::thread::sleep(Duration::from_millis(5));
    }
    Ok(())
}

#[derive(Serialize)]
struct CaptureFixture {
    schema_version: u32,
    os: &'static str,
    arch: &'static str,
    devices: Vec<CapturedDevice>,
}

#[derive(Serialize)]
struct CapturedDevice {
    name: Option<String>,
    vid: String,
    pid: String,
    transport: String,
    dialect: &'static str,
    serial_hash: Option<String>,
    bt_mac_hash: Option<String>,
    standby_links: usize,
    usage_page: String,
    usage: String,
    input_len: u16,
    output_len: u16,
    feature_len: u16,
    hints: Vec<String>,
    capabilities: Vec<&'static str>,
    report_map: Option<ReportMapSummary>,
}

#[derive(Serialize)]
struct ReportLengthRow {
    report_id: u8,
    bytes: u16,
}

#[derive(Serialize)]
struct VendorPipeSummary {
    usage_page: String,
    report_id: u8,
    input_bytes: u16,
    output_bytes: u16,
    feature_bytes: u16,
}

#[derive(Serialize)]
struct ReportMapSummary {
    uses_report_ids: bool,
    total_fields: usize,
    input_reports: Vec<ReportLengthRow>,
    output_reports: Vec<ReportLengthRow>,
    feature_reports: Vec<ReportLengthRow>,
    vendor_pipes: Vec<VendorPipeSummary>,
}

fn parse_hex_u16_filter(flag: &str, raw: &str) -> Result<u16> {
    let hex = raw
        .trim()
        .strip_prefix("0x")
        .or_else(|| raw.trim().strip_prefix("0X"))
        .unwrap_or(raw.trim());
    if hex.is_empty() || hex.len() > 4 || !hex.bytes().all(|b| b.is_ascii_hexdigit()) {
        anyhow::bail!("invalid --{flag} hex value '{raw}' (expected 1..=4 hex digits)");
    }
    Ok(u16::from_str_radix(hex, 16)?)
}

fn summarize_report_map(map: &neuron::transport::hid_schema::CompiledReportMap) -> ReportMapSummary {
    use neuron::transport::hid_schema::ReportKind;
    let total_fields: usize = map.fields.values().map(Vec::len).sum();
    let collect_kind = |k: ReportKind| -> Vec<ReportLengthRow> {
        map.report_bytes
            .iter()
            .filter(|((rk, _), _)| *rk == k)
            .map(|((_, rid), &bytes)| ReportLengthRow {
                report_id: *rid,
                bytes,
            })
            .collect()
    };
    let vendor_pipes = map
        .vendor_pipes
        .iter()
        .map(|vp| VendorPipeSummary {
            usage_page: format!("{:#06x}", vp.usage_page),
            report_id: vp.report_id,
            input_bytes: vp.input_bytes,
            output_bytes: vp.output_bytes,
            feature_bytes: vp.feature_bytes,
        })
        .collect();
    ReportMapSummary {
        uses_report_ids: map.uses_report_ids,
        total_fields,
        input_reports: collect_kind(ReportKind::Input),
        output_reports: collect_kind(ReportKind::Output),
        feature_reports: collect_kind(ReportKind::Feature),
        vendor_pipes,
    }
}

fn run_capture(vid_filter: Option<&str>, pid_filter: Option<&str>) -> Result<()> {
    let want_vid = vid_filter
        .map(|v| parse_hex_u16_filter("vid", v))
        .transpose()?;
    let want_pid = pid_filter
        .map(|p| parse_hex_u16_filter("pid", p))
        .transpose()?;

    let candidates = transport::enumerate_candidates()?;
    let probed = UniversalDeviceRouter::route(&candidates, |_, _| None);

    let mut devices = Vec::new();
    for dev in &probed {
        let link = &dev.unit.active_link;
        if want_vid.is_some_and(|v| v != link.vid) || want_pid.is_some_and(|p| p != link.pid) {
            continue;
        }
        let desc = dev.backend.describe();
        let primary = neuron::router::select_best_candidate_for(&candidates, link);
        let (usage_page, usage, input_len, output_len, feature_len, report_map) = match primary {
            Some(c) => (
                c.usage_page,
                c.usage,
                c.input_len,
                c.output_len,
                c.feature_len,
                c.report_map().map(summarize_report_map),
            ),
            None => (0, 0, 0, 0, 0, None),
        };
        devices.push(CapturedDevice {
            name: desc.name,
            vid: format!("{:#06x}", link.vid),
            pid: format!("{:#06x}", link.pid),
            transport: format!("{:?}", link.kind),
            dialect: desc.dialect,
            serial_hash: link
                .serial
                .as_deref()
                .map(|v| neuron::router::redact_identifier_sha256("serial", v)),
            bt_mac_hash: link
                .bt_mac
                .as_deref()
                .map(|v| neuron::router::redact_identifier_sha256("bt_mac", v)),
            standby_links: dev.unit.standby_links.len(),
            usage_page: format!("{usage_page:#06x}"),
            usage: format!("{usage:#06x}"),
            input_len,
            output_len,
            feature_len,
            hints: dev.hints.iter().copied().map(hint_label).collect(),
            capabilities: desc.capabilities,
            report_map,
        });
    }

    let fixture = CaptureFixture {
        schema_version: 1,
        os: std::env::consts::OS,
        arch: std::env::consts::ARCH,
        devices,
    };

    out::emit(&fixture, || {
        println!(
            "Captured {} zero-PII device fixture(s) on {}/{} (pass --json for machine-readable fixture).",
            fixture.devices.len(),
            fixture.os,
            fixture.arch,
        );
        for d in &fixture.devices {
            let fields = d.report_map.as_ref().map_or(0, |r| r.total_fields);
            println!(
                "  {}:{} [{}] dialect={} usage={}:{} fields={} hints=[{}]",
                d.vid,
                d.pid,
                d.transport,
                d.dialect,
                d.usage_page,
                d.usage,
                fields,
                d.hints.join(","),
            );
        }
    })
}


#[derive(Serialize)]
struct PairWiimoteRow {
    device_name: String,
    mac: String,
    bonded: bool,
    hid_service_enabled: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    auth_error: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    service_error: Option<u32>,
}

fn run_pair_wiimote(guest: bool) -> Result<()> {
    let mode = if guest {
        neuron::nintendo::WiimotePairMode::GuestOneTwo
    } else {
        neuron::nintendo::WiimotePairMode::BondSync
    };
    let outcomes = neuron::nintendo::pair_wiimote_headless(mode)?;
    let rows: Vec<PairWiimoteRow> = outcomes
        .into_iter()
        .map(|o| PairWiimoteRow {
            device_name: o.device_name,
            mac: format!(
                "{:02X}:{:02X}:{:02X}:{:02X}:{:02X}:{:02X}",
                o.device_mac_msb[0],
                o.device_mac_msb[1],
                o.device_mac_msb[2],
                o.device_mac_msb[3],
                o.device_mac_msb[4],
                o.device_mac_msb[5],
            ),
            bonded: o.bonded,
            hid_service_enabled: o.hid_service_enabled,
            auth_error: o.auth_error,
            service_error: o.service_error,
        })
        .collect();
    out::emit(&rows, || {
        if rows.is_empty() {
            println!("No discoverable Nintendo Wii/Wii U controllers found. Press the red Sync button and retry.");
            return;
        }
        for r in &rows {
            use std::fmt::Write as _;
            let mut detail = String::new();
            if let Some(code) = r.auth_error {
                let _ = write!(detail, " auth_err={code}");
            }
            if let Some(code) = r.service_error {
                let _ = write!(detail, " hid_service_err={code}");
            }
            println!(
                "{} ({}) bonded={} hid_service={}{}",
                r.device_name, r.mac, r.bonded, r.hid_service_enabled, detail
            );
        }
    })?;
    let failed = rows.iter().filter(|r| !r.bonded || !r.hid_service_enabled).count();
    if failed > 0 {
        anyhow::bail!("{failed} of {} discovered Nintendo controller(s) failed to complete pairing or HID service activation", rows.len());
    }
    Ok(())
}

fn parse_mac_hex(input: &str) -> Result<[u8; 6]> {
    let sep = if input.contains(':') && !input.contains('-') {
        ':'
    } else if input.contains('-') && !input.contains(':') {
        '-'
    } else {
        anyhow::bail!("expected 6-byte MAC address (AA:BB:CC:DD:EE:FF or AA-BB-CC-DD-EE-FF), got '{input}'");
    };
    let parts: Vec<&str> = input.split(sep).collect();
    if parts.len() != 6 {
        anyhow::bail!("expected 6-byte MAC address (AA:BB:CC:DD:EE:FF), got '{input}'");
    }
    let mut mac = [0u8; 6];
    for (slot, part) in mac.iter_mut().zip(parts) {
        if part.len() != 2 || !part.bytes().all(|b| b.is_ascii_hexdigit()) {
            anyhow::bail!("invalid 2-digit hex octet '{part}' in MAC '{input}'");
        }
        *slot = u8::from_str_radix(part, 16)
            .map_err(|_| anyhow::anyhow!("invalid hex octet '{part}' in MAC '{input}'"))?;
    }
    Ok(mac)
}

#[derive(Serialize)]
struct PairDs3Result {
    path: String,
    host_mac: String,
    report_id: &'static str,
    status: &'static str,
}

fn run_pair_ds3(host_mac: &str) -> Result<()> {
    let mac = parse_mac_hex(host_mac)?;
    let devices = transport::enumerate()?;
    let mut matches: Vec<_> = devices
        .iter()
        .filter(|d| neuron::retro_adapters::is_known_dualshock3(d.vid, d.pid))
        .collect();
    if matches.is_empty() {
        anyhow::bail!("no USB-connected DualShock 3 (0x054C:0x0268) found");
    }
    // Prefer interfaces that actually expose HID Feature reports (`0xF5`), and reject
    // ambiguous multi-controller setups rather than silently writing to the wrong controller.
    let with_feature: Vec<_> = matches.iter().copied().filter(|d| d.feature_len > 0).collect();
    if !with_feature.is_empty() {
        matches = with_feature;
    }
    if matches.len() > 1 {
        anyhow::bail!(
            "found {} USB-connected DualShock 3 interfaces; disconnect extra controllers so only one is attached during pairing",
            matches.len()
        );
    }
    let ds3 = matches[0];
    neuron::safety::gate_write(neuron::safety::WriteClass::HardwareConfig, Some(ds3.vid))?;
    let dev = transport::open_path(&ds3.path)?;
    let backend = neuron::retro_adapters::DualShock3Backend::new(dev.into());
    backend.pair_to_host_bt_mac(mac)?;
    let res = PairDs3Result {
        path: ds3.path.as_os_str().to_string_lossy().into_owned(),
        host_mac: host_mac.to_ascii_uppercase(),
        report_id: "0xF5",
        status: "written",
    };
    out::emit(&res, || {
        println!(
            "Wrote Bluetooth host MAC {} to DualShock 3 ({}) via Feature Report 0xF5.",
            res.host_mac, res.path
        );
    })
}

#[derive(Serialize)]
struct ForensicsHidMatchRow {
    name: String,
    bus: &'static str,
    vid: String,
    pid: String,
    usage_page: String,
    usage: String,
    feature_bytes: usize,
    output_bytes: usize,
    classification: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    razer_blade_matrix: Option<String>,
}

#[derive(Serialize)]
struct ForensicsReport {
    sys_manufacturer: String,
    sys_product: String,
    board_manufacturer: String,
    board_product: String,
    bios_version: String,
    scanned_collections: usize,
    matched_rgb_controllers: Vec<ForensicsHidMatchRow>,
}

fn run_forensics() -> Result<()> {
    use neuron::ble_hid::TransportLinkKind;
    use neuron::hardware_forensics::{
        classify_hid_collection, razer_blade_matrix_dims, read_live_smbios_identity, HidBus,
        HidCollectionFingerprint,
    };

    let smbios = read_live_smbios_identity();
    let candidates = transport::enumerate_candidates().unwrap_or_default();
    let mut matched = Vec::new();
    for c in &candidates {
        let key_upper = c.link.os_unit_key.to_ascii_uppercase();
        let bus = if key_upper.contains("PNP0C50")
            || key_upper.contains("I2C")
            || key_upper.contains("ACPI\\")
        {
            HidBus::I2c
        } else {
            match c.link.kind {
                TransportLinkKind::WiredUsb | TransportLinkKind::ProprietaryDongle => HidBus::Usb,
                TransportLinkKind::Bluetooth => HidBus::Bluetooth,
                TransportLinkKind::Unknown => HidBus::Other(0),
            }
        };
        let fp = HidCollectionFingerprint {
            bus,
            vid: c.link.vid,
            pid: c.link.pid,
            usage_page: c.usage_page,
            usage: c.usage,
            feature_report_len: usize::from(c.feature_len),
            output_report_len: usize::from(c.output_len),
        };
        if let Some(m) = classify_hid_collection(&fp, smbios.as_ref()) {
            let bus_label = match bus {
                HidBus::Usb => "usb-hid",
                HidBus::I2c => "i2c-hid",
                HidBus::Bluetooth => "ble-hid",
                HidBus::Other(_) => "other-hid",
            };
            let blade_matrix = if c.link.vid == 0x1532 {
                razer_blade_matrix_dims(c.link.pid).map(|(r, col)| format!("{r}x{col}"))
            } else {
                None
            };
            matched.push(ForensicsHidMatchRow {
                name: c.name.clone().unwrap_or_else(|| "Unknown HID".into()),
                bus: bus_label,
                vid: format!("0x{:04X}", c.link.vid),
                pid: format!("0x{:04X}", c.link.pid),
                usage_page: format!("0x{:04X}", c.usage_page),
                usage: format!("0x{:04X}", c.usage),
                feature_bytes: usize::from(c.feature_len),
                output_bytes: usize::from(c.output_len),
                classification: format!("{m:?}"),
                razer_blade_matrix: blade_matrix,
            });
        }
    }

    let id = smbios.unwrap_or_default();
    let report = ForensicsReport {
        sys_manufacturer: id.sys_manufacturer,
        sys_product: id.sys_product,
        board_manufacturer: id.board_manufacturer,
        board_product: id.board_product,
        bios_version: id.bios_version,
        scanned_collections: candidates.len(),
        matched_rgb_controllers: matched,
    };

    out::emit(&report, || {
        println!("SMBIOS System: {} {}", report.sys_manufacturer, report.sys_product);
        println!(
            "SMBIOS Board:  {} {} (BIOS {})",
            report.board_manufacturer, report.board_product, report.bios_version
        );
        println!(
            "HID Forensics: {} matched RGB controllers ({} collections scanned)",
            report.matched_rgb_controllers.len(),
            report.scanned_collections
        );
        for row in &report.matched_rgb_controllers {
            let matrix_suffix = row
                .razer_blade_matrix
                .as_deref()
                .map(|m| format!(" [Blade {m}]"))
                .unwrap_or_default();
            println!(
                "  - [{}] {} ({}:{}, UP {}, feat={}B, out={}B) -> {}{}",
                row.bus,
                row.name,
                row.vid,
                row.pid,
                row.usage_page,
                row.feature_bytes,
                row.output_bytes,
                row.classification,
                matrix_suffix
            );
        }
    })
}

fn parse_rgb_hex(raw: &str) -> Result<[u8; 3]> {
    let trimmed = raw.trim();
    let s = trimmed.strip_prefix('#').unwrap_or(trimmed);
    if s.len() != 6 || !s.bytes().all(|b| b.is_ascii_hexdigit()) {
        anyhow::bail!("invalid --hex colour '{raw}' (expected RRGGBB or #RRGGBB)");
    }
    Ok([
        u8::from_str_radix(&s[0..2], 16)?,
        u8::from_str_radix(&s[2..4], 16)?,
        u8::from_str_radix(&s[4..6], 16)?,
    ])
}

#[derive(Serialize)]
struct OemLightResult {
    name: String,
    vid: String,
    pid: String,
    family: &'static str,
    action: String,
}

fn run_light(
    vid_filter: Option<&str>,
    pid_filter: Option<&str>,
    hex: Option<&str>,
    off: bool,
) -> Result<()> {
    use neuron::oem_rgb::{
        family_name, family_slug, match_oem_rgb_collection, OemKeyboardRgbBackend,
    };

    if !off && hex.is_none() {
        anyhow::bail!("pass --hex RRGGBB or --off");
    }
    let rgb = match hex {
        Some(h) => Some(parse_rgb_hex(h)?),
        None => None,
    };
    let vid_want = vid_filter
        .map(|s| parse_hex_u16_filter("--vid", s))
        .transpose()?;
    let pid_want = pid_filter
        .map(|s| parse_hex_u16_filter("--pid", s))
        .transpose()?;

    let hids = transport::enumerate()?;
    let mut seen_units = std::collections::HashSet::new();
    let mut results = Vec::new();
    for hid in hids {
        if vid_want.is_some_and(|v| hid.vid != v) || pid_want.is_some_and(|p| hid.pid != p) {
            continue;
        }
        let Some(family) = match_oem_rgb_collection(&hid) else {
            continue;
        };
        if !seen_units.insert(hid.instance()) {
            continue;
        }
        let name = if hid.product.trim().is_empty() {
            family_name(family).to_string()
        } else {
            hid.product.trim().to_string()
        };
        let tx = transport::open_path(&hid.path)?;
        let backend = OemKeyboardRgbBackend::new(Some(name.clone()), hid.vid, family, tx);
        let action = if off {
            backend.blackout()?;
            "off".to_string()
        } else {
            let color = rgb.unwrap_or([0, 0, 0]);
            let led_count = match backend.zone_geometry() {
                neuron::facet::ZoneGeometry::Single => 1,
                neuron::facet::ZoneGeometry::Linear { count } => usize::from(count).max(1),
                neuron::facet::ZoneGeometry::Matrix { rows, cols } => {
                    (usize::from(rows) * usize::from(cols)).max(1)
                }
                neuron::facet::ZoneGeometry::Spatial3D { positions_um, .. } => {
                    positions_um.len().max(1)
                }
            };
            let px = vec![color; led_count];
            backend.push_rgb_frame(&px)?;
            format!("#{:02x}{:02x}{:02x}", color[0], color[1], color[2])
        };
        results.push(OemLightResult {
            name,
            vid: format!("0x{:04x}", hid.vid),
            pid: format!("0x{:04x}", hid.pid),
            family: family_slug(family),
            action,
        });
    }
    if results.is_empty() {
        anyhow::bail!("no matching OEM RGB HID device found");
    }
    out::emit(&results, || {
        for r in &results {
            println!("{} ({}:{}, {}) -> {}", r.name, r.vid, r.pid, r.family, r.action);
        }
    })
}

fn run_doctor() -> Result<()> {
    use neuron::host_diag::{collect_live, HazardSeverity};
    let diag = collect_live();
    out::emit(&diag, || {
        println!(
            "Host Bus Doctor ({}): {} USB hub(s) scanned, {} active port(s), {} ghost port(s)",
            diag.os,
            diag.usb_hubs_scanned,
            diag.usb_active_ports,
            diag.usb_ghost_ports.len(),
        );
        if !diag.usb_class_lower_filters.is_empty() {
            println!("  USB Class LowerFilters: {}", diag.usb_class_lower_filters.join(", "));
        }
        if !diag.usb_class_upper_filters.is_empty() {
            println!("  USB Class UpperFilters: {}", diag.usb_class_upper_filters.join(", "));
        }
        for p in &diag.usb_ghost_ports {
            println!(
                "  USB Ghost Port {:02}: status={} ({}) driver_key={}",
                p.port, p.status_label, p.connection_status, p.has_driver_key
            );
        }
        if diag.bt_radios.is_empty() {
            println!("  Bluetooth Radios: none");
        } else {
            for r in &diag.bt_radios {
                println!(
                    "  Bluetooth Radio: {} ({}) mfg={} lmp_sub={}",
                    r.name, r.mac, r.manufacturer, r.lmp_subversion
                );
            }
        }
        for g in &diag.bt_ghost_devices {
            println!(
                "  Bluetooth Ghost: '{}' ({}) remembered={} authenticated={} connected={}",
                g.name, g.mac, g.remembered, g.authenticated, g.connected
            );
        }
        if !diag.installed_services.is_empty() {
            println!("  Relevant Services: {}", diag.installed_services.join(", "));
        }
        if diag.hazards.is_empty() {
            println!("Hazards: none detected.");
        } else {
            println!("Hazards ({}):", diag.hazards.len());
            for h in &diag.hazards {
                let tag = match h.severity {
                    HazardSeverity::Error => "ERROR",
                    HazardSeverity::Warning => "WARN",
                    HazardSeverity::Info => "INFO",
                };
                println!("  [{tag}] ({}/{}) {}", h.area, h.code, h.summary);
                println!("        -> {}", h.remediation);
            }
        }
    })
}

#[derive(Serialize)]
struct StickCalRow {
    x_center: u16,
    x_max_above: u16,
    x_min_below: u16,
    y_center: u16,
    y_max_above: u16,
    y_min_below: u16,
}

#[derive(Serialize)]
struct ImuCalRow {
    accel_origin: [i16; 3],
    accel_sens: [i16; 3],
    gyro_origin: [i16; 3],
    gyro_sens: [i16; 3],
}

#[derive(Serialize)]
struct ShellColorRow {
    body: String,
    buttons: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    left_grip: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    right_grip: Option<String>,
}

#[derive(Serialize)]
struct StickParamsRow {
    deadzone: u16,
    range_ratio: u16,
}

#[derive(Serialize)]
struct NintendoInspectRow {
    model: &'static str,
    vid: String,
    pid: String,
    bus: &'static str,
    input_bytes: u16,
    output_bytes: u16,
    #[serde(skip_serializing_if = "Option::is_none")]
    firmware: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    bt_mac: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    serial: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    colors: Option<ShellColorRow>,
    #[serde(skip_serializing_if = "Option::is_none")]
    left_stick_cal: Option<StickCalRow>,
    #[serde(skip_serializing_if = "Option::is_none")]
    right_stick_cal: Option<StickCalRow>,
    #[serde(skip_serializing_if = "Option::is_none")]
    left_stick_params: Option<StickParamsRow>,
    #[serde(skip_serializing_if = "Option::is_none")]
    right_stick_params: Option<StickParamsRow>,
    #[serde(skip_serializing_if = "Option::is_none")]
    imu_cal: Option<ImuCalRow>,
    #[serde(skip_serializing_if = "Option::is_none")]
    wii_battery_percent: Option<u8>,
    #[serde(skip_serializing_if = "Option::is_none")]
    wii_extension: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    spi_dump_path: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    spi_dump_bytes: Option<usize>,
}

fn fmt_rgb_hex(rgb: [u8; 3]) -> String {
    format!("#{:02X}{:02X}{:02X}", rgb[0], rgb[1], rgb[2])
}

fn run_nintendo_inspect(dump_spi: Option<&std::path::Path>) -> Result<()> {
    use neuron::nintendo::{
        NintendoModel, SwitchControllerBackend, WiimoteBackend, WiimoteExtension,
        SWITCH_SPI_FLASH_SIZE, VID_NINTENDO,
    };

    if let Some(p) = dump_spi {
        if p.exists() {
            anyhow::bail!(
                "refusing to overwrite existing SPI dump path '{}'",
                p.display()
            );
        }
    }

    let devices = transport::enumerate()?;
    let mut rows = Vec::new();
    let mut dumped_once = false;

    for d in &devices {
        if d.vid != VID_NINTENDO {
            continue;
        }
        let prod = (!d.product.trim().is_empty()).then_some(d.product.trim());
        let Some(mut model) = NintendoModel::detect(d.vid, d.pid, prod) else {
            continue;
        };
        let is_bt = transport::is_bluetooth_path(&d.path);
        let mut firmware = None;
        let mut bt_mac = None;
        let mut serial = None;
        let mut colors = None;
        let mut left_stick_cal = None;
        let mut right_stick_cal = None;
        let mut left_stick_params = None;
        let mut right_stick_params = None;
        let mut imu_cal = None;
        let mut wii_battery_percent = None;
        let mut wii_extension = None;
        let mut spi_dump_path = None;
        let mut spi_dump_bytes = None;

        if model.is_switch_family() && d.output_len > 0 {
            if let Ok(tx) = transport::open_path(&d.path) {
                let backend = SwitchControllerBackend::new(tx.into(), model);
                if let Ok(info) = backend.read_device_info() {
                    firmware = Some(format!("{}.{:02}", info.fw_major, info.fw_minor));
                    bt_mac = Some(format!(
                        "{:02X}:{:02X}:{:02X}:{:02X}:{:02X}:{:02X}",
                        info.bt_mac[0],
                        info.bt_mac[1],
                        info.bt_mac[2],
                        info.bt_mac[3],
                        info.bt_mac[4],
                        info.bt_mac[5]
                    ));
                }
                let id = backend.read_device_identity();
                serial = id.serial;
                colors = id.colors.map(|c| ShellColorRow {
                    body: fmt_rgb_hex(c.body),
                    buttons: fmt_rgb_hex(c.buttons),
                    left_grip: c.left_grip.map(fmt_rgb_hex),
                    right_grip: c.right_grip.map(fmt_rgb_hex),
                });
                let cal = backend.read_calibration();
                left_stick_cal = cal.left_stick.map(|s| StickCalRow {
                    x_center: s.x_center,
                    x_max_above: s.x_max_above,
                    x_min_below: s.x_min_below,
                    y_center: s.y_center,
                    y_max_above: s.y_max_above,
                    y_min_below: s.y_min_below,
                });
                right_stick_cal = cal.right_stick.map(|s| StickCalRow {
                    x_center: s.x_center,
                    x_max_above: s.x_max_above,
                    x_min_below: s.x_min_below,
                    y_center: s.y_center,
                    y_max_above: s.y_max_above,
                    y_min_below: s.y_min_below,
                });
                let (lp, rp) = backend.read_stick_factory_params();
                left_stick_params = lp.map(|p| StickParamsRow {
                    deadzone: p.deadzone,
                    range_ratio: p.range_ratio,
                });
                right_stick_params = rp.map(|p| StickParamsRow {
                    deadzone: p.deadzone,
                    range_ratio: p.range_ratio,
                });
                imu_cal = cal.imu.map(|im| ImuCalRow {
                    accel_origin: im.accel_origin,
                    accel_sens: im.accel_sens,
                    gyro_origin: im.gyro_origin,
                    gyro_sens: im.gyro_sens,
                });
                if let Some(out_path) = dump_spi {
                    if !dumped_once {
                        let image = backend.read_spi_range(0, SWITCH_SPI_FLASH_SIZE)?;
                        std::fs::write(out_path, &image)?;
                        spi_dump_path = Some(out_path.display().to_string());
                        spi_dump_bytes = Some(image.len());
                        dumped_once = true;
                    }
                }
            }
        } else if model.is_wiimote_family() && d.output_len > 0 {
            if let Ok(tx) = transport::open_path(&d.path) {
                let backend = WiimoteBackend::new(tx.into(), model);
                if let Ok(st) = backend.read_status() {
                    wii_battery_percent = Some(st.battery_percent);
                }
                if let Ok(ext) = backend.probe_extension(true) {
                    if ext == WiimoteExtension::WiiUProController {
                        model = NintendoModel::WiiUPro;
                    }
                    wii_extension = Some(format!("{ext:?}"));
                }
            }
        }

        rows.push(NintendoInspectRow {
            model: model.name(),
            vid: format!("0x{:04X}", d.vid),
            pid: format!("0x{:04X}", d.pid),
            bus: if is_bt { "bluetooth" } else { "usb" },
            input_bytes: d.input_len,
            output_bytes: d.output_len,
            firmware,
            bt_mac,
            serial,
            colors,
            left_stick_cal,
            right_stick_cal,
            left_stick_params,
            right_stick_params,
            imu_cal,
            wii_battery_percent,
            wii_extension,
            spi_dump_path,
            spi_dump_bytes,
        });
    }

    if dump_spi.is_some() && !dumped_once {
        anyhow::bail!("no Switch-family controller with writable HID output pipe found to dump SPI flash");
    }

    out::emit(&rows, || {
        if rows.is_empty() {
            println!("No connected Nintendo HID controllers found (run `neuron universal doctor` to check USB/BT host health).");
            return;
        }
        for r in &rows {
            println!(
                "{} ({}:{}) [{}] in={}B out={}B",
                r.model, r.vid, r.pid, r.bus, r.input_bytes, r.output_bytes
            );
            if let Some(fw) = &r.firmware {
                let mac = r.bt_mac.as_deref().map(|m| format!(" bt_mac={m}")).unwrap_or_default();
                println!("  firmware: {fw}{mac}");
            }
            if let Some(s) = &r.serial {
                println!("  serial: {s}");
            }
            if let Some(c) = &r.colors {
                let grips = match (&c.left_grip, &c.right_grip) {
                    (Some(l), Some(rg)) => format!(" grips=({l},{rg})"),
                    _ => String::new(),
                };
                println!("  colors: body={} buttons={}{grips}", c.body, c.buttons);
            }
            if let Some(s) = &r.left_stick_cal {
                let extra = r.left_stick_params.as_ref().map(|p| {
                    format!(" deadzone={} range_ratio={}", p.deadzone, p.range_ratio)
                }).unwrap_or_default();
                println!(
                    "  left-stick-cal:  center=({},{}) x=[-{},+{}] y=[-{},+{}]{extra}",
                    s.x_center, s.y_center, s.x_min_below, s.x_max_above, s.y_min_below, s.y_max_above
                );
            }
            if let Some(s) = &r.right_stick_cal {
                let extra = r.right_stick_params.as_ref().map(|p| {
                    format!(" deadzone={} range_ratio={}", p.deadzone, p.range_ratio)
                }).unwrap_or_default();
                println!(
                    "  right-stick-cal: center=({},{}) x=[-{},+{}] y=[-{},+{}]{extra}",
                    s.x_center, s.y_center, s.x_min_below, s.x_max_above, s.y_min_below, s.y_max_above
                );
            }
            if let Some(im) = &r.imu_cal {
                println!(
                    "  imu-cal: accel_origin={:?} accel_sens={:?} gyro_origin={:?} gyro_sens={:?}",
                    im.accel_origin, im.accel_sens, im.gyro_origin, im.gyro_sens
                );
            }
            if let Some(batt) = r.wii_battery_percent {
                let ext = r.wii_extension.as_deref().map(|e| format!(" extension={e}")).unwrap_or_default();
                println!("  wii-status: battery={batt}%{ext}");
            } else if let Some(ext) = &r.wii_extension {
                println!("  wii-extension: {ext}");
            }
            if let (Some(p), Some(n)) = (&r.spi_dump_path, r.spi_dump_bytes) {
                println!("  spi-backup: {p} ({n} bytes, read-only 0x10)");
            }
        }
    })
}

#[cfg(test)]
mod light_tests {
    use super::{parse_rgb_hex, select_os_device_for_candidate, select_receiver_path};
    use neuron::ble_hid::{ResolvedUnit, TransportLink, TransportLinkKind};
    use neuron::router::CandidateEndpoint;
    use neuron::transport::{DevicePath, HidDeviceInfo};
    use std::collections::BTreeMap;

    #[test]
    fn parse_rgb_hex_accepts_hash_and_rejects_bad_lengths() {
        assert_eq!(parse_rgb_hex("#ff4080").unwrap(), [0xFF, 0x40, 0x80]);
        assert_eq!(parse_rgb_hex("0a0B0c").unwrap(), [0x0A, 0x0B, 0x0C]);
        assert!(parse_rgb_hex("#fff").is_err());
        assert!(parse_rgb_hex("zzzzzz").is_err());
    }

    #[test]
    fn select_os_device_never_picks_wrong_sibling_collection() {
        let mk_hid = |path: &str, up: u16, u: u16, feat: u16, out: u16| HidDeviceInfo {
            vid: 0x0B05,
            pid: 0x1866,
            usage_page: up,
            usage: u,
            feature_len: feat,
            input_len: 0,
            output_len: out,
            input_reports: BTreeMap::new(),
            output_reports: BTreeMap::new(),
            feature_reports: BTreeMap::new(),
            path: DevicePath::from_str_for_tests(path),
            product: "ASUS N-Key".into(),
        };
        // Linux-like shared path_instance across sibling collections + Windows-like shared ContainerId.
        let col_5a = mk_hid("/sys/devices/usb1/1-2/1-2:1.2/hidraw/hidraw0#col01", 0xFF31, 0x0076, 64, 0);
        let col_5d = mk_hid("/sys/devices/usb1/1-2/1-2:1.2/hidraw/hidraw0#col03", 0xFF31, 0x0079, 64, 64);
        let unit_key = neuron::transport::path_instance("/sys/devices/usb1/1-2/1-2:1.2/hidraw/hidraw0#col01");

        // Even without device_path, shared path_instance must pick col03 (0x0079) — never col01 (0x0076).
        let cand_no_path = CandidateEndpoint {
            link: TransportLink {
                kind: TransportLinkKind::WiredUsb,
                os_unit_key: unit_key,
                vid: 0x0B05,
                pid: 0x1866,
                serial: None,
                bt_mac: None,
                pnp_id: None,
                os_battery: None,
            },
            name: None,
            usage_page: 0xFF31,
            usage: 0x0079,
            input_len: 0,
            output_len: 64,
            feature_len: 64,
            extra: None,
        };
        let expected_5d_path = col_5d.path.clone();
        let os = [col_5a, col_5d];
        assert_eq!(
            select_os_device_for_candidate(&cand_no_path, &os).map(|d| &d.path),
            Some(&expected_5d_path)
        );

        // Two identical Windows units with identical (vid, pid, usage_page, usage): device_path disambiguates cleanly.
        let win_a = mk_hid(r"\\?\hid#vid_0b05&pid_1866&col03#unit_a#{g}", 0xFF31, 0x0079, 64, 64);
        let win_b = mk_hid(r"\\?\hid#vid_0b05&pid_1866&col03#unit_b#{g}", 0xFF31, 0x0079, 64, 64);
        let expected_win_b_path = win_b.path.clone();
        let cand_b = CandidateEndpoint {
            link: TransportLink {
                os_unit_key: "win-container:{unit-b}".into(),
                ..cand_no_path.link.clone()
            },
            extra: neuron::router::CandidateEndpointMeta {
                device_path: Some(expected_win_b_path.clone()),
                ..neuron::router::CandidateEndpointMeta::default()
            }
            .into_opt_arc(),
            ..cand_no_path
        };
        assert_eq!(
            select_os_device_for_candidate(&cand_b, &[win_a, win_b]).map(|d| &d.path),
            Some(&expected_win_b_path)
        );
    }

    #[test]
    fn select_receiver_path_scopes_to_unit_and_skips_non_hidpp_ff00_decoys() {
        let decoy = HidDeviceInfo {
            vid: 0x046D,
            pid: 0xC548,
            usage_page: 0xFF00,
            usage: 0x0001,
            feature_len: 0,
            input_len: 64,
            output_len: 64,
            input_reports: BTreeMap::new(),
            output_reports: BTreeMap::from([(0x55, 64)]),
            feature_reports: BTreeMap::new(),
            path: DevicePath::from_str_for_tests(r"\\?\hid#vid_046d&pid_c548&mi_02&col01#unit_b#{g}"),
            product: "Logi Bolt".into(),
        };
        let real_b = HidDeviceInfo {
            vid: 0x046D,
            pid: 0xC548,
            usage_page: 0xFF00,
            usage: 0x0001,
            feature_len: 0,
            input_len: 64,
            output_len: 20,
            input_reports: BTreeMap::new(),
            output_reports: BTreeMap::from([(0x11, 20)]),
            feature_reports: BTreeMap::new(),
            path: DevicePath::from_str_for_tests(r"\\?\hid#vid_046d&pid_c548&mi_02&col02#unit_b#{g}"),
            product: "Logi Bolt".into(),
        };
        let expected_real_b_path = real_b.path.clone();
        let unit_b_key = neuron::transport::path_instance(&real_b.path.as_os_str().to_string_lossy());
        let unit = ResolvedUnit {
            canonical_key: format!("os:{unit_b_key}"),
            active_link: TransportLink {
                kind: TransportLinkKind::ProprietaryDongle,
                os_unit_key: unit_b_key,
                vid: 0x046D,
                pid: 0xC548,
                serial: None,
                bt_mac: None,
                pnp_id: None,
                os_battery: None,
            },
            standby_links: Vec::new(),
        };
        assert_eq!(
            select_receiver_path(&unit, None, &[decoy, real_b]),
            Some(&expected_real_b_path)
        );
    }
}
