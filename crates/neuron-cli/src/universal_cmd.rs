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
    /// Stream live OpenTrack UDP and OS-native MIDI input (ALSA rawmidi on Linux, WinMM on Windows) events onto Neuron's Trigger::Input spine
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
            println!("{:<15} {:<30} [{}]  {}", fam.id, fam.transport, fam.status, fam.coverage);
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
            loop {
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
                    Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => break,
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
            midi_ports.retain_mut(|open| match open.port.poll_messages() {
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
            });
        }
        std::thread::sleep(Duration::from_millis(5));
    }
    Ok(())
}
