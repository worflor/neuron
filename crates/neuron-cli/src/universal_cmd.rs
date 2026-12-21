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

use neuron::router::{DescriptorProbeHint, UniversalDeviceRouter};
use neuron::transport;

use crate::out;

#[derive(Subcommand)]
pub enum UniversalCmd {
    /// Discover and classify all connected USB/BLE/I2C HID peripherals through the universal spine
    List,
    /// Show all built-in universal & fringe peripheral protocol families supported by this build
    Protocols,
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
];

pub fn run(action: UniversalCmd) -> Result<()> {
    match action {
        UniversalCmd::List => run_list(),
        UniversalCmd::Protocols => run_protocols(),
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
                hints: dev.hints.iter().map(hint_label).collect(),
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

fn hint_label(h: &DescriptorProbeHint) -> String {
    format!("{h:?}")
}
