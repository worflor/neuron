// SPDX-FileCopyrightText: 2026 Woflo Labs
// SPDX-License-Identifier: GPL-3.0-or-later
// Additional permission: Neuron-Woflo exception; see repository-root LICENSE.md.

//! Extended Razer universal-spine protocol codecs spanning legacy through 2025/2026 hardware:
//!
//! - **HyperSpeed DualLink multi-device dongles** (`openrazer#3022`): bit-7 `tx_id` routing
//!   (`0x80 | (seq % 31)` master/dongle vs `seq % 31` paired secondary mouse), `0x00/0xBF` V2
//!   multi-device connection status (`size = 0x50`), `0x00/0xC5` primary device query (`size = 0x03`),
//!   and `[0x09, 0x35, 0x03, type, pid_hi, pid_lo]` wake/connect push notifications.
//! - **HyperPolling 4K/8K wireless dongle (`1532:00B3`, `openrazer#1869`)**: two-step `0x00/0x40`
//!   polling rate writes (`[0x00, code]` @ `tx=0x1F` + `[0x01, code]` @ `tx=0xFF`), `0x00/0xC0`
//!   reply decoder, `0x07/0x10` dongle indicator LED mode, and `0x00/0x46`/`0x00/0x41`/`0x00/0x42`
//!   pair/unpair frame builders.
//! - **Razer HID event push decoder**: Naga V2 Pro side-plate swaps (`05 0E`), Mouse Dock Pro
//!   dock/undock (`05 3B`) and nearby scan (`05 37`), DualLink wake (`09 35 03`), and BlackWidow
//!   V4 Pro Command Dial press (`04 60`).
//! - **Chroma ARGB Controller (`1532:0F1F`)**: per-channel extended brightness (`0x0F/0x04` on LED
//!   slots `0x1A..=0x1F`).
//! - **Huntsman V3 Pro Rapid Trigger unit codec**: big-endian `u16` fixed-point (`1638` units per
//!   `0.1 mm`).

use anyhow::{ensure, Result};

use crate::capability::Store;
use crate::protocol::Report;

pub use crate::dialect::RAZER_VID as VID_RAZER;
pub const PID_HYPERPOLLING_DONGLE: u16 = 0x00B3;
pub const PID_MOUSE_DOCK_PRO: u16 = 0x00A4;
pub const PID_CHARGING_DOCK_CHROMA: u16 = 0x007E;
pub const PID_CHROMA_ARGB_CONTROLLER: u16 = 0x0F1F;

// ============================================================================
// HyperSpeed DualLink Multi-Device Dongle (openrazer#3022)
// ============================================================================

/// Device class reported by Razer HyperSpeed DualLink dongles (`0x00/0xC5` & `09 35 03` push).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DualLinkDeviceType {
    Mouse,
    Keyboard,
    Headset,
    GameController(u8),
    Unknown(u8),
}

impl DualLinkDeviceType {
    #[must_use]
    pub const fn from_wire(code: u8) -> Self {
        match code {
            1 => Self::Mouse,
            2 => Self::Keyboard,
            3 => Self::Headset,
            4..=7 => Self::GameController(code - 3),
            other => Self::Unknown(other),
        }
    }
}

/// One paired slot entry decoded from DualLink `0x00/0xBF` V2 connection status (`size = 0x50`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DualLinkSlot {
    pub status: u8,
    pub connected: bool,
    pub pid: u16,
}

/// Primary device identity decoded from DualLink `0x00/0xC5` (`size = 0x03`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DualLinkPrimary {
    pub device_type: DualLinkDeviceType,
    pub pid: u16,
}

/// Compute the DualLink master/dongle `tx_id` (`0x80 | (seq % 31)` -> `0x80..=0x9E`).
#[must_use]
pub const fn duallink_tx_master(seq: u8) -> u8 {
    0x80 | (seq % 31)
}

/// Compute the DualLink secondary paired-mouse `tx_id` (`1 + (seq % 31)` -> `0x01..=0x1F`, never `0x00`).
#[must_use]
pub const fn duallink_tx_secondary(seq: u8) -> u8 {
    1 + (seq % 31)
}

/// Build a DualLink V2 Multi-Device Wireless Connection Status GET (`0x00/0xBF`, `size = 0x50`).
#[must_use]
pub fn build_duallink_status_v2_request(seq: u8) -> Report {
    Report::command(duallink_tx_master(seq), 0x00, 0xBF, 0x50)
}

/// Parse a DualLink V2 `0x00/0xBF` reply's `args` payload into paired slot records.
#[must_use]
pub fn parse_duallink_status_v2_reply(args: &[u8]) -> Vec<DualLinkSlot> {
    let Some(&count) = args.first() else {
        return Vec::new();
    };
    let max_slots = (args.len().saturating_sub(1)) / 3;
    let n = usize::from(count).min(max_slots);
    let mut out = Vec::with_capacity(n);
    for i in 0..n {
        let base = 1 + i * 3;
        let status = args[base];
        let pid = u16::from_be_bytes([args[base + 1], args[base + 2]]);
        if pid != 0 && pid != 0xFFFF {
            out.push(DualLinkSlot {
                status,
                connected: status == 1,
                pid,
            });
        }
    }
    out
}

/// Build a DualLink Primary Device GET (`0x00/0xC5`, `size = 0x03`).
#[must_use]
pub fn build_duallink_primary_request(seq: u8) -> Report {
    Report::command(duallink_tx_master(seq), 0x00, 0xC5, 0x03)
}

/// Parse a DualLink `0x00/0xC5` reply's `args` payload (`[type, pid_hi, pid_lo]`).
#[must_use]
pub fn parse_duallink_primary_reply(args: &[u8]) -> Option<DualLinkPrimary> {
    if args.len() < 3 {
        return None;
    }
    let pid = u16::from_be_bytes([args[1], args[2]]);
    if pid == 0 || pid == 0xFFFF {
        return None;
    }
    Some(DualLinkPrimary {
        device_type: DualLinkDeviceType::from_wire(args[0]),
        pid,
    })
}

// ============================================================================
// HyperPolling 4K/8K Wireless Dongle (1532:00B3, openrazer#1869)
// ============================================================================

/// Indicator LED mode on Razer HyperPolling Wireless Dongle (`1532:00B3`, `0x07/0x10`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(u8)]
pub enum DongleLedMode {
    ConnectionStatus = 0x01,
    BatteryStatus = 0x02,
    BatteryWarning = 0x03,
}

/// Snap any requested Hz down to the nearest supported Razer `0x00/0x40` HyperPolling v2 code byte.
#[must_use]
pub const fn hyperpolling_hz_to_code_floor(hz: u32) -> u8 {
    if hz >= 8000 {
        0x01
    } else if hz >= 4000 {
        0x02
    } else if hz >= 2000 {
        0x04
    } else if hz >= 1000 {
        0x08
    } else if hz >= 500 {
        0x10
    } else if hz >= 250 {
        0x20
    } else {
        0x40
    }
}

/// Map Hz (`125..=8000`) to the Razer `0x00/0x40` / `0x00/0xC0` polling-v2 code byte.
#[must_use]
pub const fn hyperpolling_hz_to_code(hz: u16) -> Option<u8> {
    match hz {
        8000 => Some(0x01),
        4000 => Some(0x02),
        2000 => Some(0x04),
        1000 => Some(0x08),
        500 => Some(0x10),
        250 => Some(0x20),
        125 => Some(0x40),
        _ => None,
    }
}

/// Map a Razer `0x00/0xC0` polling-v2 code byte back to Hz.
#[must_use]
pub const fn hyperpolling_code_to_hz(code: u8) -> Option<u16> {
    match code {
        0x01 => Some(8000),
        0x02 => Some(4000),
        0x04 => Some(2000),
        0x08 => Some(1000),
        0x10 => Some(500),
        0x20 => Some(250),
        0x40 => Some(125),
        _ => None,
    }
}

/// Build the two-step HyperPolling v2 SET (`0x00/0x40`, `size = 0x02`) sequence captured from
/// Synapse on `1532:00B3`: `[0x00, code]` on `tx=0x1F` followed by `[0x01, code]` on `tx=0xFF`.
pub fn build_hyperpolling_two_step(hz: u16) -> Result<[Report; 2]> {
    let Some(code) = hyperpolling_hz_to_code(hz) else {
        anyhow::bail!("unsupported HyperPolling rate {hz} Hz (expected 125/250/500/1000/2000/4000/8000)");
    };
    let mut step0 = Report::command(0x1F, 0x00, 0x40, 0x02);
    step0.args[0] = 0x00;
    step0.args[1] = code;
    let mut step1 = Report::command(0xFF, 0x00, 0x40, 0x02);
    step1.args[0] = 0x01;
    step1.args[1] = code;
    Ok([step0, step1])
}

/// Parse a `0x00/0xC0` HyperPolling v2 GET reply's `args`, preferring `args[1]` (OpenRazer #1869)
/// and falling back to `args[0]` only when `args[1]` is `0`.
#[must_use]
pub fn parse_hyperpolling_v2_reply(args: &[u8]) -> Option<u16> {
    if args.len() >= 2 && args[1] != 0 {
        hyperpolling_code_to_hz(args[1])
    } else if !args.is_empty() {
        hyperpolling_code_to_hz(args[0])
    } else {
        None
    }
}

/// Build a HyperPolling dongle indicator LED mode SET (`0x07/0x10`, `size = 0x01`, `tx = 0x1F`).
#[must_use]
pub fn build_dongle_led_mode_set(mode: DongleLedMode) -> Report {
    let mut r = Report::command(0x1F, 0x07, 0x10, 0x01);
    r.args[0] = mode as u8;
    r
}

/// Build HyperPolling dongle pairing step 1 (`0x00/0x46`, `[0x01]`, `tx = 0x1F`).
#[must_use]
pub fn build_dongle_pair_step1() -> Report {
    let mut r = Report::command(0x1F, 0x00, 0x46, 0x01);
    r.args[0] = 0x01;
    r
}

/// Build HyperPolling dongle pairing step 2 (`0x00/0x41`, `[0x01, pid_hi, pid_lo]`, `tx = 0x1F`).
#[must_use]
pub fn build_dongle_pair_step2(pid: u16) -> Report {
    let [hi, lo] = pid.to_be_bytes();
    let mut r = Report::command(0x1F, 0x00, 0x41, 0x03);
    r.args[0] = 0x01;
    r.args[1] = hi;
    r.args[2] = lo;
    r
}

/// Build HyperPolling dongle unpair (`0x00/0x42`, `[0x00, pid_lo]`, `tx = 0xFF`).
#[must_use]
pub fn build_dongle_unpair(pid_lo: u8) -> Report {
    let mut r = Report::command(0xFF, 0x00, 0x42, 0x02);
    r.args[0] = 0x00;
    r.args[1] = pid_lo;
    r
}

// ============================================================================
// Unified Razer Vendor HID Event Push Decoder
// ============================================================================

/// Magnetic side plate seated on a Razer Naga V2 Pro (`05 0E <plate>` push).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NagaSidePlate {
    Detached,
    TwoButton,
    SixButton,
    TwelveButton,
    Unknown(u8),
}

impl NagaSidePlate {
    #[must_use]
    pub const fn from_wire(code: u8) -> Self {
        match code {
            0 => Self::Detached,
            1 => Self::TwoButton,
            3 => Self::TwelveButton,
            4 => Self::SixButton,
            other => Self::Unknown(other),
        }
    }
}

/// Decoded asynchronous HID push notification from modern Razer peripherals & docks.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RazerPushEvent {
    /// Naga V2 Pro magnetic side-plate swap (`05 0E <plate>`).
    NagaSidePlate(NagaSidePlate),
    /// Mouse Dock Pro mouse seated/removed (`05 3B <0|1>`).
    DockState { docked: bool },
    /// Mouse Dock Pro nearby-device scan notification (`05 37 ...`).
    DockNearbyScan,
    /// HyperSpeed DualLink paired device connect/wake (`09 35 03 <type> <pid_hi> <pid_lo>`).
    DualLinkConnected {
        device_type: DualLinkDeviceType,
        pid: u16,
    },
    /// BlackWidow V4 Pro Command Dial press (`04 60 ...`).
    CommandDialPress,
}

/// Decode a raw Razer vendor HID input push report into a typed [`RazerPushEvent`].
#[must_use]
pub fn decode_razer_push_event(report: &[u8]) -> Option<RazerPushEvent> {
    let report = if report.first() == Some(&0x00) {
        &report[1..]
    } else {
        report
    };
    if report.len() < 2 {
        return None;
    }
    match (report[0], report[1]) {
        (0x05, 0x0E) if report.len() >= 3 => {
            Some(RazerPushEvent::NagaSidePlate(NagaSidePlate::from_wire(report[2])))
        }
        (0x05, 0x3B) if report.len() >= 3 => Some(RazerPushEvent::DockState {
            docked: report[2] != 0,
        }),
        (0x05, 0x37) => Some(RazerPushEvent::DockNearbyScan),
        (0x09, 0x35) if report.len() >= 6 && report[2] == 0x03 => {
            let pid = u16::from_be_bytes([report[4], report[5]]);
            (pid != 0 && pid != 0xFFFF).then_some(RazerPushEvent::DualLinkConnected {
                device_type: DualLinkDeviceType::from_wire(report[3]),
                pid,
            })
        }
        (0x04, 0x60) => Some(RazerPushEvent::CommandDialPress),
        _ => None,
    }
}

// ============================================================================
// Chroma ARGB Controller (1532:0F1F) & Huntsman V3 Pro RT Fixed-Point Units
// ============================================================================

/// Build a per-channel extended brightness SET (`0x0F/0x04`) for the Razer Chroma ARGB Controller
/// (`1532:0F1F`), targeting channel `0..6` (LED slots `0x1A..=0x1F`).
pub fn build_argb_channel_brightness(channel: u8, brightness: u8, store: Store) -> Result<Report> {
    ensure!(channel < 6, "Chroma ARGB channel must be 0..6 (got {channel})");
    let led_id = 0x1A + channel;
    let mut r = Report::command(0x1F, 0x0F, 0x04, 0x03);
    r.args[0] = match store {
        Store::Volatile => 0x00,
        Store::Persist => 0x01,
    };
    r.args[1] = led_id;
    r.args[2] = brightness;
    Ok(r)
}

/// Convert micrometers (clamped `100..=4000 µm` = `0.1..=4.0 mm`) into Huntsman V3 Pro `0x02/0x1A`
/// big-endian fixed-point units (`1638` units per `0.1 mm`).
#[must_use]
pub fn razer_v3_um_to_raw(um: u16) -> u16 {
    let clamped = u32::from(um.clamp(100, 4000));
    ((clamped * 1638 + 50) / 100).min(u32::from(u16::MAX)) as u16
}

/// Convert Huntsman V3 Pro `0x02/0x9A` fixed-point units back to micrometers.
#[must_use]
pub fn razer_v3_raw_to_um(raw: u16) -> Option<u16> {
    let um = (u32::from(raw) * 100 + 819) / 1638;
    let um16 = u16::try_from(um).ok()?;
    (100..=4000).contains(&um16).then_some(um16)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn duallink_tx_routing_and_status_v2_decode() {
        assert_eq!(duallink_tx_master(0), 0x80);
        assert_eq!(duallink_tx_master(30), 0x9E);
        assert_eq!(duallink_tx_master(31), 0x80);
        assert_eq!(duallink_tx_secondary(0), 0x01);
        assert_eq!(duallink_tx_secondary(30), 0x1F);

        let req = build_duallink_status_v2_request(3);
        assert_eq!((req.transaction_id, req.class, req.id, req.data_size), (0x83, 0x00, 0xBF, 0x50));

        // 2 paired devices: DA V3 Pro (0x00B7) connected + DS V2 Pro (0x0290) asleep
        let args = [2, 1, 0x00, 0xB7, 0, 0x02, 0x90];
        let slots = parse_duallink_status_v2_reply(&args);
        assert_eq!(
            slots,
            vec![
                DualLinkSlot { status: 1, connected: true, pid: 0x00B7 },
                DualLinkSlot { status: 0, connected: false, pid: 0x0290 },
            ]
        );

        let pri = parse_duallink_primary_reply(&[2, 0x02, 0x90]);
        assert_eq!(
            pri,
            Some(DualLinkPrimary {
                device_type: DualLinkDeviceType::Keyboard,
                pid: 0x0290,
            })
        );
    }

    #[test]
    fn hyperpolling_two_step_and_reply_decode() -> Result<()> {
        let [s0, s1] = build_hyperpolling_two_step(8000)?;
        assert_eq!((s0.transaction_id, s0.class, s0.id, s0.args[0], s0.args[1]), (0x1F, 0x00, 0x40, 0x00, 0x01));
        assert_eq!((s1.transaction_id, s1.class, s1.id, s1.args[0], s1.args[1]), (0xFF, 0x00, 0x40, 0x01, 0x01));
        assert_eq!(parse_hyperpolling_v2_reply(&[0x00, 0x02]), Some(4000));
        assert_eq!(parse_hyperpolling_v2_reply(&[0x01, 0x00]), Some(8000));
        assert!(build_hyperpolling_two_step(333).is_err());
        Ok(())
    }

    #[test]
    fn razer_push_event_decodes_naga_dock_duallink_and_dial() {
        assert_eq!(
            decode_razer_push_event(&[0x05, 0x0E, 0x03]),
            Some(RazerPushEvent::NagaSidePlate(NagaSidePlate::TwelveButton))
        );
        assert_eq!(
            decode_razer_push_event(&[0x05, 0x3B, 0x01]),
            Some(RazerPushEvent::DockState { docked: true })
        );
        assert_eq!(
            decode_razer_push_event(&[0x09, 0x35, 0x03, 0x01, 0x00, 0xB7]),
            Some(RazerPushEvent::DualLinkConnected {
                device_type: DualLinkDeviceType::Mouse,
                pid: 0x00B7,
            })
        );
        assert_eq!(
            decode_razer_push_event(&[0x04, 0x60, 0x01]),
            Some(RazerPushEvent::CommandDialPress)
        );
    }

    #[test]
    fn argb_channel_brightness_and_huntsman_v3_units() -> Result<()> {
        let r = build_argb_channel_brightness(5, 200, Store::Volatile)?;
        assert_eq!((r.class, r.id, r.args[0], r.args[1], r.args[2]), (0x0F, 0x04, 0x00, 0x1F, 200));
        assert!(build_argb_channel_brightness(6, 200, Store::Volatile).is_err());

        let raw = razer_v3_um_to_raw(1200);
        assert_eq!(raw, 19_656);
        assert_eq!(razer_v3_raw_to_um(raw), Some(1200));
        Ok(())
    }
}
