// SPDX-FileCopyrightText: 2026 Woflo Labs
// SPDX-License-Identifier: GPL-3.0-or-later
// Additional permission: Neuron-Woflo exception; see repository-root LICENSE.md.

//! Retro console USB adapters, PlayStation 3 DualShock 3 / SIXAXIS USB-to-BT
//! pairing, and multi-dongle adapter-chain normalization.
//!
//! - **Nintendo GameCube 4-Port USB Adapter** (`0x057E:0x0337` Official WUP-028 &
//!   Mayflash W012 in Wii U/Switch mode): `0x13` init, 37-byte `0x21` 4-port input
//!   decoder, and 5-byte `0x11` rumble gated on normal wired + extra power (`0x04`).
//! - **Sony DualShock 3 / SIXAXIS** (`0x054C:0x0268`): kernel-verified USB wake
//!   Feature Report `0xF4` (`[0xF4, 0x42, 0x03, 0x00, 0x00]`), BT host MAC write
//!   Feature Report `0xF5` (`[0xF5, 0x00, mac[0..6]]`), 49-byte `0x01` input report
//!   (17 digital buttons, 4 sticks, 12 pressure-sensitive buttons, 4×10-bit SIXAXIS),
//!   and 48-byte `0x01` rumble + 4-LED output builder.
//! - **Dongle-Chain Normalizer**: tracks stacked hardware hops (e.g. `PS/2 -> USB`,
//!   `DB-9 -> FTDI -> USB Hub`, `GameCube -> 4-Port USB`) to deduplicate sibling
//!   endpoints and expose a single clean logical device per port.

use std::sync::Arc;

use anyhow::{bail, Result};

use crate::facet::{BatteryInfo, CapabilityBackend, HardwareDescriptor};
use crate::transport::Transport;

// ============================================================================
// 1. Nintendo GameCube 4-Port USB Adapter (0x057E:0x0337)
// ============================================================================

pub const VID_GAMECUBE_ADAPTER: u16 = 0x057E;
pub const PID_GAMECUBE_ADAPTER: u16 = 0x0337;

pub const GC_CMD_INIT: u8 = 0x13;
pub const GC_CMD_RUMBLE: u8 = 0x11;
pub const GC_IN_REPORT_ID: u8 = 0x21;

pub const GC_STATUS_EXTRA_POWER: u8 = 0x04;
pub const GC_STATUS_NORMAL: u8 = 0x10;
pub const GC_STATUS_WAVEBIRD: u8 = 0x20;

pub fn is_known_gamecube_adapter(vid: u16, pid: u16) -> bool {
    vid == VID_GAMECUBE_ADAPTER && pid == PID_GAMECUBE_ADAPTER
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum GameCubePortType {
    None,
    Wired,
    WaveBird,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct GameCubePortState {
    pub kind: GameCubePortType,
    pub extra_power: bool,
    pub a: bool,
    pub b: bool,
    pub x: bool,
    pub y: bool,
    pub d_left: bool,
    pub d_right: bool,
    pub d_down: bool,
    pub d_up: bool,
    pub start: bool,
    pub z: bool,
    pub r_digital: bool,
    pub l_digital: bool,
    pub stick_x: u8,
    pub stick_y: u8,
    pub c_stick_x: u8,
    pub c_stick_y: u8,
    pub l_analog: u8,
    pub r_analog: u8,
}

impl GameCubePortState {
    pub const fn can_rumble(self) -> bool {
        matches!(self.kind, GameCubePortType::Wired) && self.extra_power
    }
}

/// Parse a 37-byte GameCube USB Adapter `0x21` input report into 4 port states.
pub fn parse_gamecube_adapter_report(report: &[u8]) -> Option<[GameCubePortState; 4]> {
    if report.len() < 37 || report[0] != GC_IN_REPORT_ID {
        return None;
    }
    let mut ports = [GameCubePortState {
        kind: GameCubePortType::None,
        extra_power: false,
        a: false,
        b: false,
        x: false,
        y: false,
        d_left: false,
        d_right: false,
        d_down: false,
        d_up: false,
        start: false,
        z: false,
        r_digital: false,
        l_digital: false,
        stick_x: 128,
        stick_y: 128,
        c_stick_x: 128,
        c_stick_y: 128,
        l_analog: 0,
        r_analog: 0,
    }; 4];

    for (p, slot) in ports.iter_mut().enumerate() {
        let off = 1 + p * 9;
        let st = report[off];
        let b1 = report[off + 1];
        let b2 = report[off + 2];
        let kind = if (st & GC_STATUS_WAVEBIRD) != 0 {
            GameCubePortType::WaveBird
        } else if (st & GC_STATUS_NORMAL) != 0 {
            GameCubePortType::Wired
        } else {
            GameCubePortType::None
        };
        *slot = GameCubePortState {
            kind,
            extra_power: (st & GC_STATUS_EXTRA_POWER) != 0,
            a: (b1 & 0x01) != 0,
            b: (b1 & 0x02) != 0,
            x: (b1 & 0x04) != 0,
            y: (b1 & 0x08) != 0,
            d_left: (b1 & 0x10) != 0,
            d_right: (b1 & 0x20) != 0,
            d_down: (b1 & 0x40) != 0,
            d_up: (b1 & 0x80) != 0,
            start: (b2 & 0x01) != 0,
            z: (b2 & 0x02) != 0,
            r_digital: (b2 & 0x04) != 0,
            l_digital: (b2 & 0x08) != 0,
            stick_x: report[off + 3],
            stick_y: report[off + 4],
            c_stick_x: report[off + 5],
            c_stick_y: report[off + 6],
            l_analog: report[off + 7],
            r_analog: report[off + 8],
        };
    }
    Some(ports)
}

/// Build the 5-byte `0x11` rumble packet, automatically suppressing WaveBird / unpowered ports.
pub fn build_gamecube_rumble(requested: [bool; 4], ports: &[GameCubePortState; 4]) -> [u8; 5] {
    [
        GC_CMD_RUMBLE,
        u8::from(requested[0] && ports[0].can_rumble()),
        u8::from(requested[1] && ports[1].can_rumble()),
        u8::from(requested[2] && ports[2].can_rumble()),
        u8::from(requested[3] && ports[3].can_rumble()),
    ]
}

pub struct GameCubeAdapterBackend {
    transport: Arc<dyn Transport>,
}

impl GameCubeAdapterBackend {
    pub fn new(transport: Arc<dyn Transport>) -> Self {
        Self { transport }
    }

    pub fn init_streaming(&self) -> Result<()> {
        let wire = self.transport.wire_lock();
        let _wire = wire.as_ref().map(|w| w.acquire());
        if crate::transport::hid_schema::prefix_zero_for_unnumbered_platform() {
            self.transport.write_output(&[0x00, GC_CMD_INIT])
        } else {
            self.transport.write_output(&[GC_CMD_INIT])
        }
    }

    pub fn poll_ports(&self, timeout_ms: u32) -> Result<Option<[GameCubePortState; 4]>> {
        let wire = self.transport.wire_lock();
        let _wire = wire.as_ref().map(|w| w.acquire());
        let mut buf = [0u8; 40];
        let n = self.transport.read_input(&mut buf, timeout_ms)?.min(buf.len());
        Ok(parse_gamecube_adapter_report(&buf[..n]))
    }

    pub fn set_rumble(&self, requested: [bool; 4], ports: &[GameCubePortState; 4]) -> Result<()> {
        let pkt = build_gamecube_rumble(requested, ports);
        let wire = self.transport.wire_lock();
        let _wire = wire.as_ref().map(|w| w.acquire());
        if crate::transport::hid_schema::prefix_zero_for_unnumbered_platform() {
            let framed = [0x00, pkt[0], pkt[1], pkt[2], pkt[3], pkt[4]];
            self.transport.write_output(&framed)
        } else {
            self.transport.write_output(&pkt)
        }
    }
}

impl CapabilityBackend for GameCubeAdapterBackend {
    fn describe(&self) -> HardwareDescriptor {
        HardwareDescriptor {
            dialect: "gamecube-adapter",
            name: Some("GameCube 4-Port USB Adapter".to_string()),
            capabilities: vec!["hid-input", "multi-port-4x", "analog-triggers", "rumble"],
            zones: Vec::new(),
        }
    }

    fn dialect(&self) -> &'static str {
        "gamecube-adapter"
    }
}

// ============================================================================
// 2. Sony PlayStation 3 DualShock 3 / SIXAXIS (0x054C:0x0268)
// ============================================================================

pub const VID_SONY: u16 = 0x054C;
pub const PID_DUALSHOCK3: u16 = 0x0268;

/// Kernel-verified USB operational wake Feature Report (`0xF4`).
pub const DS3_FEATURE_WAKE_USB: [u8; 5] = [0xF4, 0x42, 0x03, 0x00, 0x00];

pub fn is_known_dualshock3(vid: u16, pid: u16) -> bool {
    vid == VID_SONY && pid == PID_DUALSHOCK3
}

/// Build Feature Report `0xF5` to write a Bluetooth host MAC (`AA:BB:CC:DD:EE:FF` in display order)
/// into a USB-connected DualShock 3 so it pairs natively without external drivers.
pub const fn ds3_pair_host_mac_feature(host_mac_display_order: [u8; 6]) -> [u8; 8] {
    [
        0xF5,
        0x00,
        host_mac_display_order[0],
        host_mac_display_order[1],
        host_mac_display_order[2],
        host_mac_display_order[3],
        host_mac_display_order[4],
        host_mac_display_order[5],
    ]
}

/// Decoded DualShock 3 49-byte `0x01` input report.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DualShock3State {
    pub buttons_low: u8,
    pub buttons_high: u8,
    pub ps_button: bool,
    pub lx: u8,
    pub ly: u8,
    pub rx: u8,
    pub ry: u8,
    /// 12 pressure-sensitive buttons (`0..=255`): Up, Right, Down, Left, L2, R2, L1, R1, Tri, Cir, Cross, Sq.
    pub pressures: [u8; 12],
    pub charge_byte: u8,
    pub power_byte: u8,
    pub accel_x: u16,
    pub accel_y: u16,
    pub accel_z: u16,
    pub gyro_z: u16,
}

pub fn parse_dualshock3_report(report: &[u8]) -> Option<DualShock3State> {
    if report.len() < 49 || report[0] != 0x01 {
        return None;
    }
    let mut pressures = [0u8; 12];
    pressures.copy_from_slice(&report[14..26]);
    Some(DualShock3State {
        buttons_low: report[2],
        buttons_high: report[3],
        ps_button: (report[4] & 0x01) != 0,
        lx: report[6],
        ly: report[7],
        rx: report[8],
        ry: report[9],
        pressures,
        charge_byte: report[29],
        power_byte: report[30],
        accel_x: u16::from_be_bytes([report[41], report[42]]) & 0x03FF,
        accel_y: u16::from_be_bytes([report[43], report[44]]) & 0x03FF,
        accel_z: u16::from_be_bytes([report[45], report[46]]) & 0x03FF,
        gyro_z: u16::from_be_bytes([report[47], report[48]]) & 0x03FF,
    })
}

/// Build a 49-byte DualShock 3 Interrupt OUT report (`0x01` Report ID + 48-byte payload).
/// `led_mask`: bit 0 = LED1 .. bit 3 = LED4 (mapped to wire bits `0x02..=0x10` at byte 10).
pub fn build_dualshock3_output(
    right_on: bool,
    right_duration: u8,
    left_force: u8,
    left_duration: u8,
    led_mask: u8,
) -> [u8; 49] {
    let mut pkt = [0u8; 49];
    pkt[0] = 0x01;
    pkt[2] = right_duration;
    pkt[3] = u8::from(right_on);
    pkt[4] = left_duration;
    pkt[5] = left_force;
    pkt[10] = (led_mask & 0x0F) << 1;
    // Solid-on defaults for all 4 LED slots (bytes 11..31, 5 bytes each).
    for i in 0..4 {
        let base = 11 + i * 5;
        pkt[base] = 0xFF;     // time_enabled = forever
        pkt[base + 1] = 0x27; // duty_length
        pkt[base + 2] = 0x10; // enabled
        pkt[base + 3] = 0x00; // duty_off
        pkt[base + 4] = 0x32; // duty_on
    }
    pkt
}

pub struct DualShock3Backend {
    transport: Arc<dyn Transport>,
}

impl DualShock3Backend {
    pub fn new(transport: Arc<dyn Transport>) -> Self {
        Self { transport }
    }

    pub fn wake_usb(&self) -> Result<()> {
        let wire = self.transport.wire_lock();
        let _wire = wire.as_ref().map(|w| w.acquire());
        self.transport.set_feature(&DS3_FEATURE_WAKE_USB)
    }

    pub fn pair_to_host_bt_mac(&self, host_mac: [u8; 6]) -> Result<()> {
        crate::safety::gate_write(crate::safety::WriteClass::HardwareConfig, Some(VID_SONY))?;
        let wire = self.transport.wire_lock();
        let _wire = wire.as_ref().map(|w| w.acquire());
        self.transport.set_feature(&ds3_pair_host_mac_feature(host_mac))
    }

    pub fn set_rumble_and_leds(
        &self,
        right_on: bool,
        right_duration: u8,
        left_force: u8,
        left_duration: u8,
        led_mask: u8,
    ) -> Result<()> {
        let class = if led_mask != 0 && !right_on && left_force == 0 {
            crate::safety::WriteClass::Lighting
        } else {
            crate::safety::WriteClass::HardwareConfig
        };
        crate::safety::gate_write(class, Some(VID_SONY))?;
        let pkt = build_dualshock3_output(right_on, right_duration, left_force, left_duration, led_mask);
        let wire = self.transport.wire_lock();
        let _wire = wire.as_ref().map(|w| w.acquire());
        self.transport.write_output(&pkt)
    }
}

impl CapabilityBackend for DualShock3Backend {
    fn describe(&self) -> HardwareDescriptor {
        HardwareDescriptor {
            dialect: "sony-dualshock3",
            name: Some("Sony DualShock 3 / SIXAXIS".to_string()),
            capabilities: vec![
                "hid-input",
                "pressure-buttons-12x",
                "sixaxis-imu",
                "rumble",
                "player-leds",
            ],
            zones: Vec::new(),
        }
    }

    fn dialect(&self) -> &'static str {
        "sony-dualshock3"
    }

    fn read_battery(&self) -> Option<BatteryInfo> {
        let wire = self.transport.wire_lock();
        let _wire = wire.as_ref().map(|w| w.acquire());
        let mut buf = [0u8; 64];
        for _ in 0..8 {
            let Ok(n) = self.transport.read_input(&mut buf, 25) else {
                continue;
            };
            let n = n.min(buf.len());
            let Some(st) = parse_dualshock3_report(&buf[..n]) else {
                continue;
            };
            let charging = st.charge_byte == 0x02 || st.power_byte == 0xEE;
            let percent = match st.power_byte {
                0xEF | 0x05 => 100,
                0x04 => 80,
                0x03 => 60,
                0x02 => 40,
                0x01 => 20,
                0xEE => 50,
                _ => 0,
            };
            return Some(BatteryInfo {
                percent,
                charging,
                voltage_mv: None,
                source: "dualshock3-0x01",
            });
        }
        None
    }
}

// ============================================================================
// 3. Dongle-Chain Normalizer (Multi-Adapter Deduplication & Identity)
// ============================================================================

/// A single physical bridge/adapter hop in a stacked dongle chain.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AdapterHop {
    NativeUsbHid,
    Ps2ToUsbBridge,
    Rs232ToUsbSerial,
    GameCube4Port { port_index: u8 },
    PulseEightCecCdc,
    Wireless24GhzDongle { slot: u8 },
    BluetoothLegacyPin,
}

/// Normalized identity for a peripheral connected through 1..=N stacked adapters.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DongleChain {
    pub hops: Vec<AdapterHop>,
    pub logical_label: String,
    pub estimated_added_latency_us: u32,
}

impl DongleChain {
    pub fn new(hops: Vec<AdapterHop>, logical_label: impl Into<String>) -> Result<Self> {
        if hops.is_empty() || hops.len() > 8 {
            bail!("adapter chain must contain 1..=8 hops, got {}", hops.len());
        }
        let estimated_added_latency_us = hops
            .iter()
            .map(|h| match h {
                AdapterHop::NativeUsbHid => 0,
                AdapterHop::Ps2ToUsbBridge => 1_500,
                AdapterHop::Rs232ToUsbSerial => 8_300, // 1200 baud ~8.3 ms/byte
                AdapterHop::GameCube4Port { .. } => 8_000,
                AdapterHop::PulseEightCecCdc => 24_000, // CEC bit time ~2.4 ms/bit
                AdapterHop::Wireless24GhzDongle { .. } => 1_000,
                AdapterHop::BluetoothLegacyPin => 7_500,
            })
            .sum();
        Ok(Self {
            hops,
            logical_label: logical_label.into(),
            estimated_added_latency_us,
        })
    }

    pub fn is_stacked_chain(&self) -> bool {
        self.hops.len() > 1
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn gamecube_4port_decoder_and_wavebird_rumble_suppression() {
        let mut rep = [0u8; 37];
        rep[0] = GC_IN_REPORT_ID;
        // Port 0: wired + extra power, A + Start pressed, stick (128, 200)
        rep[1] = GC_STATUS_NORMAL | GC_STATUS_EXTRA_POWER;
        rep[2] = 0x01; // A
        rep[3] = 0x01; // Start
        rep[4] = 128;
        rep[5] = 200;
        // Port 1: WaveBird (rumble must be suppressed even if requested)
        rep[10] = GC_STATUS_WAVEBIRD | GC_STATUS_EXTRA_POWER;
        let ports = parse_gamecube_adapter_report(&rep).unwrap();
        assert_eq!(ports[0].kind, GameCubePortType::Wired);
        assert!(ports[0].a && ports[0].start && ports[0].stick_y == 200);
        assert_eq!(ports[1].kind, GameCubePortType::WaveBird);
        assert_eq!(
            build_gamecube_rumble([true, true, true, false], &ports),
            [GC_CMD_RUMBLE, 1, 0, 0, 0]
        );
    }

    #[test]
    fn dualshock3_pair_packet_and_sixaxis_decode() {
        assert_eq!(
            ds3_pair_host_mac_feature([0xAA, 0xBB, 0xCC, 0xDD, 0xEE, 0xFF]),
            [0xF5, 0x00, 0xAA, 0xBB, 0xCC, 0xDD, 0xEE, 0xFF]
        );
        let mut rep = [0u8; 49];
        rep[0] = 0x01;
        rep[4] = 0x01; // PS button
        rep[24] = 250; // Cross pressure
        rep[41..43].copy_from_slice(&0x0205u16.to_be_bytes());
        let st = parse_dualshock3_report(&rep).unwrap();
        assert!(st.ps_button);
        assert_eq!(st.pressures[10], 250);
        assert_eq!(st.accel_x, 0x0205);

        let out = build_dualshock3_output(true, 0xFF, 180, 0xFF, 0b0001);
        assert_eq!((out[0], out[3], out[5], out[10]), (0x01, 1, 180, 0x02));
    }

    #[test]
    fn dongle_chain_tracks_stacked_adapters() {
        let chain = DongleChain::new(
            vec![AdapterHop::Ps2ToUsbBridge, AdapterHop::Wireless24GhzDongle { slot: 1 }],
            "IBM Model M over PS/2 -> USB",
        )
        .unwrap();
        assert!(chain.is_stacked_chain());
        assert_eq!(chain.estimated_added_latency_us, 2_500);
    }
}
