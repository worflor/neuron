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
use neuron::router::{DescriptorProbeHint, UniversalDeviceRouter};
use neuron::transport;
use neuron::universal_bridge::{project_to_triggers, UniversalInputEvent};

use crate::out;

#[derive(Subcommand)]
pub enum UniversalCmd {
    /// Discover and classify all connected USB/BLE/I2C HID peripherals through the universal spine
    List,
    /// Show all built-in universal & fringe peripheral protocol families supported by this build
    Protocols,
    /// List connected OS-native USB-MIDI ports and inferred controller profiles
    Midi,
    /// Stream live OpenTrack UDP / raw MIDI events projected onto Neuron's Trigger::Input spine
    Watch {
        /// Optional loopback OpenTrack UDP port to listen on (0 disables)
        #[arg(long, default_value_t = OPENTRACK_DEFAULT_PORT)]
        opentrack_port: u16,
        /// Stop cleanly after N seconds (0 = run until Ctrl-C)
        #[arg(long, default_value_t = 0)]
        duration_secs: u64,
    },
}

#[derive(Serialize)]
struct UniversalDeviceRow {
    name: String,
    vid: String,
    pid: String,
    transport: String,
    dialect: &'static str,
    hints: Vec<String>,
    capabilities: Vec<&'static str>,
    battery_percent: Option<u8>,
    standby_links: usize,
}

#[derive(Serialize)]
struct ProtocolFamilyRow {
    id: &'static str,
    transport: &'static str,
    coverage: &'static str,
}

const SUPPORTED_FAMILIES: &[ProtocolFamilyRow] = &[
    ProtocolFamilyRow { id: "hid-generic", transport: "USB / BLE HOGP / I2C", coverage: "Self-describing USB HID 1.11 (HOTAS, foot pedals, gamepads, trackballs)" },
    ProtocolFamilyRow { id: "lamparray", transport: "USB / BLE HID (0x59/0x01)", coverage: "USB-IF HUTRR 84 3D Spatial LampArray lighting" },
    ProtocolFamilyRow { id: "via-vial", transport: "USB HID (0xFF60)", coverage: "QMK VIA / Vial Raw HID keyboards, encoders, VialRGB" },
    ProtocolFamilyRow { id: "hidpp", transport: "USB / Bolt / Unifying / BLE", coverage: "Logitech HID++ 2.0 (DPI, SmartShift, battery, multi-slot receivers)" },
    ProtocolFamilyRow { id: "razer", transport: "USB / Dongle (91B feature)", coverage: "Razer mice, keyboards, keypads, audio sidecars" },
    ProtocolFamilyRow { id: "hall-effect", transport: "USB HID (0xFF53/54/55, 0xA9)", coverage: "Wooting V1/V2 analog & ARM actuation; Keychron/Lemokey HE VIA" },
    ProtocolFamilyRow { id: "streamdeck", transport: "USB HID (0x0FD9)", coverage: "Elgato Stream Deck Mini/Orig/V2/MK.2/XL/Plus/Plus XL/Neo/Pedal" },
    ProtocolFamilyRow { id: "elgato-light", transport: "LAN HTTP JSON (:9123)", coverage: "Elgato Key Light, Key Light Air/Mini, Ring Light, Light Strip" },
    ProtocolFamilyRow { id: "ddcci", transport: "VESA DDC/CI (I2C 0x37)", coverage: "Universal monitor brightness, contrast, KVM input source (0x60), volume & power" },
    ProtocolFamilyRow { id: "ch57x-macropad", transport: "USB HID (0x1189/0x514C)", coverage: "CH57x/WCH 3/6/12-key + rotary-knob programmable macro pads" },
    ProtocolFamilyRow { id: "compx", transport: "USB HID (0xFF02:0x0002)", coverage: "Compx 17B 0x08 wireless mice (Pulsar X2, VGN, ATK/VXE, Zaopin, LAMZU, Ajazz, Redragon)" },
    ProtocolFamilyRow { id: "corsair-bragi", transport: "USB HID (0x1B1C FF42)", coverage: "Corsair Bragi unified USB & Slipstream multi-slot mice, keyboards & headsets" },
    ProtocolFamilyRow { id: "steelseries", transport: "USB HID (0x1038 FFC0)", coverage: "SteelSeries Aerox/Prime wireless battery & Rival 110/106 polling/DPI/RGB" },
    ProtocolFamilyRow { id: "dualsense", transport: "USB 0x02 / BT 0x31+CRC32", coverage: "Sony DualSense & Edge adaptive triggers, rumble, lightbar" },
    ProtocolFamilyRow { id: "status-beacon", transport: "USB HID", coverage: "ThingM blink(1), Luxafor Flag, Kuando Busylight Alpha/Omega" },
    ProtocolFamilyRow { id: "hid-haptics", transport: "USB / BLE HID (0x0E / 0x0F)", coverage: "USB-IF HUTRR 63 SimpleHapticsController & PID rumble" },
    ProtocolFamilyRow { id: "plover-steno", transport: "USB / BLE HID (0xFF50/0x4C56)", coverage: "Plover HID 64-key steno chord tracker" },
    ProtocolFamilyRow { id: "multiaxis", transport: "USB HID (0x01/0x08)", coverage: "3Dconnexion SpaceMouse 6-DoF (+ Rel->Abs descriptor quirk)" },
    ProtocolFamilyRow { id: "radial", transport: "USB / BLE HID (0x01/0x0E)", coverage: "Surface Dial / HUTRR 72 Radial Controllers" },
    ProtocolFamilyRow { id: "hid-sensor", transport: "USB / I2C HID (Page 0x20)", coverage: "Ambient Light (0x41) & Human Presence (0x11) sensors" },
    ProtocolFamilyRow { id: "wled", transport: "LAN UDP (4048 DDP / 21324 DRGB)", coverage: "Zero-cloud WLED LED strips & 2D matrices" },
    ProtocolFamilyRow { id: "opentrack", transport: "Loopback UDP (4242)", coverage: "Vendor-agnostic 6-DoF head/gaze triggers" },
    ProtocolFamilyRow { id: "tourbox", transport: "USB CDC / BLE GATT (fff0)", coverage: "TourBox Neo, Lite, and Elite (+ 94B haptic detent config)" },
    ProtocolFamilyRow { id: "midi", transport: "USB-MIDI 1.0 / SysEx", coverage: "Launchpad X 8x8 RGB, MIDI Fighter Twister, X-Touch Mini, nanoKONTROL2" },
    ProtocolFamilyRow { id: "artnet4", transport: "LAN UDP (6454 ArtDmx/ArtSync)", coverage: "Art-Net 4 DMX512 stage & studio multi-universe lighting" },
    ProtocolFamilyRow { id: "hid-ups", transport: "USB HID (Page 0x84 / 0x85)", coverage: "USB-IF Power Device / UPS battery, load, voltage & AC-loss triggers (APC/CyberPower/Eaton)" },
    ProtocolFamilyRow { id: "hid-telephony", transport: "USB HID (Page 0x0B / 0x08)", coverage: "USB-IF Telephony headsets & speakerphones: HookSwitch/Mute + busylight LED sync (Jabra/Poly/Yealink)" },
    ProtocolFamilyRow { id: "osc", transport: "LAN / Loopback UDP (OSC 1.0)", coverage: "Open Sound Control 1.0 binary messages & bundles (X32/XR18, TotalMix, TouchOSC, VRChat, DAWs)" },
    ProtocolFamilyRow { id: "lifx-lan", transport: "LAN UDP (:56700 binary)", coverage: "Zero-cloud LIFX bulbs/strips/beams (49B SetColor & 42B SetLightPower stack frames)" },
    ProtocolFamilyRow { id: "govee-lan", transport: "LAN UDP (:4003 JSON)", coverage: "Zero-cloud Govee LAN desk strips, light bars & lamps (turn, brightness, colorwc)" },
    ProtocolFamilyRow { id: "uvc-camera", transport: "USB UVC 1.5 (V4L2 / Win KS)", coverage: "Webcam exposure, white balance, focus, zoom & PTZ presets (Logitech/Elgato/generic UVC)" },
    ProtocolFamilyRow { id: "mcu-hui", transport: "USB-MIDI 1.0 (MCU & HUI)", coverage: "Motorized 14-bit faders, touch-lockout, V-Pot LED rings & 2x56 LCD scribble strips" },
    ProtocolFamilyRow { id: "hid-digitizer", transport: "USB HID (Page 0x0D)", coverage: "Pen tablets & digitizers: active-area affine mapping, pressure curves, barrel/eraser edges (Wacom/Huion/XP-Pen)" },
    ProtocolFamilyRow { id: "mqtt", transport: "LAN TCP (:1883 MQTT 3.1.1)", coverage: "Zero-dep binary MQTT 3.1.1 local bridge & Home Assistant Auto-Discovery" },
    ProtocolFamilyRow { id: "visca-ip", transport: "LAN UDP (:52381 / :1259)", coverage: "Sony VISCA-over-IP & raw PTZ camera pan/tilt/zoom/presets (studio & conference rooms)" },
    ProtocolFamilyRow { id: "sim-telemetry", transport: "LAN / Loopback UDP", coverage: "Forza Data Out (311/323/331B), F1 24/25 (:20777) & Logitech G29/G920 7B HID shift LEDs" },
    ProtocolFamilyRow { id: "flight-panel", transport: "USB HID (0x06A3)", coverage: "Logitech/Saitek Pro Flight Switch, Multi (12B) & Radio (22B) panels + 7-seg LCDs" },
    ProtocolFamilyRow { id: "standing-desk", transport: "UART 9600 8N1 (5V)", coverage: "Jiecang / Fully Jarvis / Uplift desks: exact mm height (0x1B), presets & emergency stop" },
    ProtocolFamilyRow { id: "scpi", transport: "LAN TCP (:5025 ASCII)", coverage: "SCPI lab bench PSUs & meters with software OVP/OCP guardrails (Rigol/Siglent/Keysight)" },
    ProtocolFamilyRow { id: "shelly-rpc", transport: "LAN HTTP (:80 JSON-RPC)", coverage: "Shelly Gen2/3/4 smart plugs & relays: wattage/temp telemetry & relay control" },
    ProtocolFamilyRow { id: "pulse8-cec", transport: "USB-CDC 38400 (0x2548:0x1002)", coverage: "Pulse-Eight HDMI-CEC bridge: conference-room TV remote input, wake & standby" },
    ProtocolFamilyRow { id: "hid-braille", transport: "USB HID (Page 0x41)", coverage: "Refreshable Braille displays (ISO/TR 11548-1 8-dot) & Perkins chorded input" },
    ProtocolFamilyRow { id: "xkeys", transport: "USB HID (0x05F3, 36B out)", coverage: "P.I. Engineering X-keys XK-4/12/16/24/24M-RGB/60/80 & X-blox RGBx2 keypads" },
    ProtocolFamilyRow { id: "hid-pos-scanner", transport: "USB HID (Page 0x8C/0x02)", coverage: "Non-keyboard-wedge POS barcode & QR scanners (55B USB-IF & 64B Honeywell/Youjie)" },
    ProtocolFamilyRow { id: "workplace-ambient", transport: "Policy + Mute/Presence Spine", coverage: "Split mic-mute vs Teams/social presence lighting resolver & offline IT WorkplacePolicy" },
    ProtocolFamilyRow { id: "semantic-display", transport: "LAN HTTP/MQTT (:80 / :8080)", coverage: "Symbolic pixel clocks & desk displays (Ulanzi TC001 AWTRIX 3, Divoom Pixoo-64, LaMetric TIME)" },
    ProtocolFamilyRow { id: "yeelight-lan", transport: "LAN TCP (:55443 JSON-RPC)", coverage: "Yeelight Monitor Light Bar Pro & LAN ambient fixtures (RGB, CT, brightness, Music Mode)" },
    ProtocolFamilyRow { id: "nanoleaf-lan", transport: "LAN HTTP (:16021) / UDP (:60222)", coverage: "Nanoleaf Shapes, Lines, Canvas & 4D local state & External Control v2 streaming" },
    ProtocolFamilyRow { id: "twinkly-lan", transport: "LAN UDP (:5555 / :7777 v3)", coverage: "Twinkly zero-cloud discovery & Gen2 v3 fragmented real-time RGB/RGBW streaming" },
    ProtocolFamilyRow { id: "oem-ram-rgb", transport: "USB HID (RAM-only, PID-gated)", coverage: "Dell AlienFX AW-ELC (0x187C:0550/0551), Lenovo Legion ITE (0x048D), UltraSharp/ThinkVision VCP" },
    ProtocolFamilyRow { id: "razer-pro", transport: "USB HID (0x1532, 90B feature)", coverage: "Razer Pro Type Ergo (02C4), Pro Click V2/Vertical, Chroma ARGB Hub (6x80), Cooling Pad (0F43)" },
    ProtocolFamilyRow { id: "fringe-corp-hid", transport: "USB HID (Zero Kernel Driver)", coverage: "Contour ShuttlePRO v2, Olympus/Philips transcription pedals & SpeechMike, Loupedeck, Kensington" },
    ProtocolFamilyRow { id: "co2mini", transport: "USB HID (0x04D9:0xA052)", coverage: "Holtek/ZyAura CO2Mini air-quality sensor (CO2 ppm, Temp, RH) + AirQualityBand triggers" },
    ProtocolFamilyRow { id: "aranet4-ble", transport: "BLE GATT 0xFCE0 / Adv 0x0702", coverage: "Aranet4 wireless CO2, temperature, humidity & barometric pressure sensor" },
    ProtocolFamilyRow { id: "turing-screen", transport: "USB CDC (0x1A86:0x5722)", coverage: "Turing / UsbMonitor 3.5-inch USB-C IPS sub-display (RGB565 bitmap, brightness, orientation)" },
    ProtocolFamilyRow { id: "tesmart-kvm", transport: "LAN TCP (:5000) / RS-232", coverage: "TESMart HDMI/DP hardware KVM switching & active-port query (pairs with KvmSwitchPlan)" },
    ProtocolFamilyRow { id: "kasa-tasmota", transport: "LAN TCP (:9999) / HTTP", coverage: "Local TP-Link Kasa XOR-autokey & Tasmota/ESPHome smart plugs" },
    ProtocolFamilyRow { id: "blackmagic-speed-editor", transport: "USB HID (0x1EDB:0xDA0E)", coverage: "DaVinci Resolve Speed Editor auth, weighted jog/shuttle wheel, 6KRO keys, 21 LEDs & battery" },
    ProtocolFamilyRow { id: "elgato-wave3", transport: "USB UAC IF-3 (0x0FD9:0x0070)", coverage: "Elgato Wave:3 16-byte config block (mute, Clipguard, HP volume, mute-ring RGB, mix)" },
    ProtocolFamilyRow { id: "quadcast2-mute", transport: "USB HID (0x03F0:*)", coverage: "HyperX QuadCast 2 tap-to-mute state feeding workplace MicMuteState arbitration" },
    ProtocolFamilyRow { id: "nzxt-hue2", transport: "USB HID (0x1E71:*)", coverage: "NZXT Hue 2 / Smart Device V2 / Kraken 2024 Elite RAM-only GRB direct ARGB channels" },
    ProtocolFamilyRow { id: "hyperx-wireless", transport: "USB HID (0x03F0:*)", coverage: "HyperX Pulsefire Haste 2 / 2 S wireless battery, mV & charge telemetry" },
    ProtocolFamilyRow { id: "asus-rog-wireless", transport: "USB HID (0x0B05:*)", coverage: "ASUS ROG wireless mice/keyboards/OMNI receiver battery with FF AA wake-NAK retry" },
    ProtocolFamilyRow { id: "dct-usb-relay", transport: "USB HID (0x16C0:0x05DF)", coverage: "DCT Tech 1-8 channel driverless USB HID relay boards (policy-gated)" },
    ProtocolFamilyRow { id: "delcom-indicator", transport: "USB HID (0x0FC5:0xB080)", coverage: "Delcom USB HID visual status indicators (policy-gated)" },
    ProtocolFamilyRow { id: "patlite-lr6", transport: "USB HID (0x191A:0x8003)", coverage: "Patlite LR6-USB 5-tier industrial signal tower + buzzer" },
    ProtocolFamilyRow { id: "trmnl-byos", transport: "Local HTTP BYOS", coverage: "TRMNL OG/X e-ink desk badges & always-readable room status signs" },
    ProtocolFamilyRow { id: "open-desk", transport: "TCP (:6742) / MQTT / HTTPS", coverage: "Clean-room OpenRGB SDK framing, HA MQTT Discovery, Hue CLIP v2, circadian & WCAG 3 Hz limiter" },
];

pub fn run(action: UniversalCmd) -> Result<()> {
    match action {
        UniversalCmd::List => run_list(),
        UniversalCmd::Protocols => run_protocols(),
        UniversalCmd::Midi => run_midi(),
        UniversalCmd::Watch { opentrack_port, duration_secs } => run_watch(opentrack_port, duration_secs),
    }
}

fn run_list() -> Result<()> {
    let candidates = transport::enumerate_candidates()?;
    // Strictly read-only discovery: classify & deduplicate without issuing hardware writes.
    let probed = UniversalDeviceRouter::route(&candidates, |_, _| None);

    let rows: Vec<UniversalDeviceRow> = probed
        .iter()
        .map(|dev| {
            let desc = dev.backend.describe();
            let battery = dev.backend.read_battery().map(|b| b.percent);
            UniversalDeviceRow {
                name: desc.name.unwrap_or_else(|| {
                    format!("{:04x}:{:04x}", dev.unit.active_link.vid, dev.unit.active_link.pid)
                }),
                vid: format!("{:#06x}", dev.unit.active_link.vid),
                pid: format!("{:#06x}", dev.unit.active_link.pid),
                transport: format!("{:?}", dev.unit.active_link.kind),
                dialect: desc.dialect,
                hints: dev.hints.iter().copied().map(hint_label).collect(),
                capabilities: desc.capabilities,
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
            println!(
                "{} ({}:{}) [{}] hints=[{}] caps=[{}]{bat}",
                row.name,
                row.vid,
                row.pid,
                row.transport,
                row.hints.join(","),
                row.capabilities.join(","),
            );
        }
    })
}

fn run_protocols() -> Result<()> {
    out::emit(&SUPPORTED_FAMILIES, || {
        for fam in SUPPORTED_FAMILIES {
            println!("{:<15} {:<30} {}", fam.id, fam.transport, fam.coverage);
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

fn run_watch(opentrack_port: u16, duration_secs: u64) -> Result<()> {
    #[cfg(not(target_os = "linux"))]
    if opentrack_port == 0 {
        anyhow::bail!("no watch sources enabled: pass --opentrack-port <PORT> on non-Linux platforms");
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
            "Watching universal peripheral streams (opentrack_udp={})...",
            if opentrack_port > 0 { format!("127.0.0.1:{opentrack_port}") } else { "off".into() }
        );
    }

    #[cfg(target_os = "linux")]
    let mut midi_ports: Vec<(std::path::PathBuf, String, midi_transport::RawMidiPort)> = Vec::new();
    #[cfg(target_os = "linux")]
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
        #[cfg(target_os = "linux")]
        {
            if last_midi_scan.is_none_or(|t| t.elapsed() >= Duration::from_secs(2)) {
                last_midi_scan = Some(Instant::now());
                for info in midi_transport::enumerate_midi_ports().unwrap_or_default() {
                    if let Some(path) = info.dev_path {
                        if !midi_ports.iter().any(|(p, _, _)| *p == path) {
                            if let Ok(port) = midi_transport::RawMidiPort::open(&path) {
                                midi_ports.push((path, info.name, port));
                            }
                        }
                    }
                }
            }
            midi_ports.retain_mut(|(_, name, port)| match port.poll_messages() {
                Ok(msgs) => {
                    for msg in msgs {
                        for trig in project_to_triggers(&UniversalInputEvent::Midi(msg.clone()), None) {
                            if out::json() {
                                if let Ok(line) = serde_json::to_string(&serde_json::json!({
                                    "source": "midi",
                                    "port": name.as_str(),
                                    "trigger": trig,
                                })) {
                                    println!("{line}");
                                }
                            } else {
                                println!("midi[{name}] -> {msg:?} => {}", trig.describe());
                            }
                        }
                    }
                    true
                }
                Err(_) => false, // Evict unplugged / broken MIDI fd cleanly
            });
        }
        std::thread::sleep(Duration::from_millis(5));
    }
    Ok(())
}
