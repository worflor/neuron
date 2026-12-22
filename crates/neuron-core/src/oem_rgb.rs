// SPDX-FileCopyrightText: 2026 Woflo Labs
// SPDX-License-Identifier: GPL-3.0-or-later
// Additional permission: Neuron-Woflo exception; see repository-root LICENSE.md.

//! OEM Corporate RGB, Razer Productivity Hardware Metadata, & Vendor Monitor VCP Extensions.
//!
//! **Strict Safety Rule:** All OEM RGB helpers in this module are strictly **volatile / RAM-only**
//! and PID-gated — zero persistent onboard flash writes are ever emitted, preventing SKU flash
//! corruption across Dell AlienFX, Lenovo Legion, and HyperX hardware.

// ============================================================================
// 1. Razer Productivity & Desk Ecosystem Catalog (VID 0x1532)
// ============================================================================

pub const VID_RAZER: u16 = 0x1532;

/// Verified Razer productivity & desk hardware PIDs (90-byte standard HID feature report).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RazerProDeviceInfo {
    pub pid: u16,
    pub name: &'static str,
    pub tx_id: u8,
    pub led_zones: u16,
}

pub const RAZER_PRO_DEVICES: &[RazerProDeviceInfo] = &[
    RazerProDeviceInfo { pid: 0x02C4, name: "Razer Pro Type Ergo", tx_id: 0x1F, led_zones: 19 },
    RazerProDeviceInfo { pid: 0x0249, name: "Razer Pro Type", tx_id: 0x1F, led_zones: 1 },
    RazerProDeviceInfo { pid: 0x0277, name: "Razer Pro Type Ultra", tx_id: 0x1F, led_zones: 1 },
    RazerProDeviceInfo { pid: 0x00D0, name: "Razer Pro Click V2 (Wired)", tx_id: 0x1F, led_zones: 18 },
    RazerProDeviceInfo { pid: 0x00D1, name: "Razer Pro Click V2 (Wireless)", tx_id: 0x1F, led_zones: 18 },
    RazerProDeviceInfo { pid: 0x00C7, name: "Razer Pro Click V2 Vertical (Wired)", tx_id: 0x1F, led_zones: 18 },
    RazerProDeviceInfo { pid: 0x00C8, name: "Razer Pro Click V2 Vertical (Wireless)", tx_id: 0x1F, led_zones: 18 },
    RazerProDeviceInfo { pid: 0x009A, name: "Razer Pro Click Mini", tx_id: 0x1F, led_zones: 0 },
    RazerProDeviceInfo { pid: 0x0F1F, name: "Razer Chroma ARGB Controller (6x80)", tx_id: 0x1F, led_zones: 480 },
    RazerProDeviceInfo { pid: 0x0F2C, name: "Razer Chroma Wireless ARGB Controller", tx_id: 0x1F, led_zones: 240 },
    RazerProDeviceInfo { pid: 0x0F2E, name: "Razer Chroma Wireless ARGB Controller v2", tx_id: 0x1F, led_zones: 240 },
    RazerProDeviceInfo { pid: 0x0F26, name: "Razer Charging Pad Chroma", tx_id: 0x1F, led_zones: 10 },
    RazerProDeviceInfo { pid: 0x0F43, name: "Razer Laptop Cooling Pad", tx_id: 0x02, led_zones: 18 },
];

#[must_use]
pub fn lookup_razer_pro_device(vid: u16, pid: u16) -> Option<&'static RazerProDeviceInfo> {
    if vid != VID_RAZER {
        return None;
    }
    RAZER_PRO_DEVICES.iter().find(|d| d.pid == pid)
}

// ============================================================================
// 2. Dell AlienFX AW-ELC (VID 0x187C, RAM-only) & UltraSharp Vendor DDC/CI
// ============================================================================

pub const VID_ALIENFX: u16 = 0x187C;
pub const PID_ALIENFX_ELC_A: u16 = 0x0550;
pub const PID_ALIENFX_ELC_B: u16 = 0x0551;

/// Maximum valid AW-ELC zone index (`0..70`). Higher indices are rejected by `FINISH_PLAY`.
pub const ALIENFX_ELC_MAX_ZONES: u8 = 70;

/// Dell UltraSharp vendor DDC/CI VCP codes (U3425WE / U4025QW).
pub const DELL_VCP_NEXT_INPUT: u8 = 0xE7;
pub const DELL_VCP_NEXT_INPUT_VAL: u16 = 0xFF00;
pub const DELL_VCP_PIP_PBP_MODE: u8 = 0xE9;
pub const DELL_VCP_PBP_50_50: u16 = 0x0024;

/// Lenovo ThinkVision P44w-10 VCP `0x60` USB-C upstream input codes.
pub const THINKVISION_VCP60_USBC_10G: u8 = 0x14;
pub const THINKVISION_VCP60_USBC_5G: u8 = 0x13;

#[must_use]
pub const fn is_alienfx_elc(vid: u16, pid: u16) -> bool {
    vid == VID_ALIENFX && matches!(pid, PID_ALIENFX_ELC_A | PID_ALIENFX_ELC_B)
}

/// Build a 33-byte volatile AlienFX AW-ELC static color action frame (`0x03 0x23`) for `zone < 70`.
#[must_use]
pub fn encode_alienfx_elc_static(zone: u8, r: u8, g: u8, b: u8) -> Option<[u8; 33]> {
    if zone >= ALIENFX_ELC_MAX_ZONES {
        return None;
    }
    let mut pkt = [0u8; 33];
    pkt[0] = 0x03; // Report ID / prefix
    pkt[1] = 0x23; // Select + action pair
    pkt[2] = 0x01; // 1 zone
    pkt[3] = zone;
    pkt[4] = 0x01; // Static color action
    pkt[5] = r;
    pkt[6] = g;
    pkt[7] = b;
    Some(pkt)
}

/// Build the complete 3-packet volatile AlienFX AW-ELC static color transaction
/// (`StartNew` -> `StaticColor` -> `FinishPlay`) so callers cannot leave a transaction open.
#[must_use]
pub fn encode_alienfx_elc_transaction(zone: u8, r: u8, g: u8, b: u8) -> Option<[[u8; 33]; 3]> {
    let static_pkt = encode_alienfx_elc_static(zone, r, g, b)?;
    Some([
        encode_alienfx_elc_start_new(),
        static_pkt,
        encode_alienfx_elc_finish_play(),
    ])
}

// ============================================================================
// 3. Lenovo Legion ITE RGB HID (VID 0x048D, RAM-only)
// ============================================================================

pub const VID_ITE_LEGION: u16 = 0x048D;
pub const PID_LEGION_7S: u16 = 0xC967;
pub const PID_LEGION_7: u16 = 0xC968;
pub const PID_LEGION_4ZONE: u16 = 0xC985;

/// Lenovo Legion 7 volatile RAM-only host lighting header (`0x07 0xB2`; `0x07 0xB1` restores FW).
pub const LEGION7_RAM_HOST_PREFIX: [u8; 2] = [0x07, 0xB2];
pub const LEGION7_RESTORE_FW_PREFIX: [u8; 2] = [0x07, 0xB1];

#[must_use]
pub const fn is_lenovo_legion_rgb(vid: u16, pid: u16) -> bool {
    vid == VID_ITE_LEGION && matches!(pid, PID_LEGION_7S | PID_LEGION_7 | PID_LEGION_4ZONE)
}

/// Build a 33-byte Lenovo Legion 4-zone (`048d:c985`) static RGB HID Feature Report (`0xCC 0x16`).
#[must_use]
pub const fn encode_legion_4zone_static(
    zones: [(u8, u8, u8); 4],
    brightness_1_to_2: u8,
) -> [u8; 33] {
    let bri = if brightness_1_to_2 < 1 {
        1
    } else if brightness_1_to_2 > 2 {
        2
    } else {
        brightness_1_to_2
    };
    let mut pkt = [0u8; 33];
    pkt[0] = 0xCC;
    pkt[1] = 0x16;
    pkt[2] = 0x01; // Static effect
    pkt[3] = 0x01; // Speed (1..=4)
    pkt[4] = bri;
    let mut i = 0;
    while i < 4 {
        let base = 5 + i * 3;
        pkt[base] = zones[i].0;
        pkt[base + 1] = zones[i].1;
        pkt[base + 2] = zones[i].2;
        i += 1;
    }
    pkt
}


/// AlienFX AW-ELC `START_NEW` (`0x03 0x21`) packet required before `encode_alienfx_elc_static`.
#[must_use]
pub const fn encode_alienfx_elc_start_new() -> [u8; 33] {
    let mut pkt = [0u8; 33];
    pkt[0] = 0x03;
    pkt[1] = 0x21;
    pkt[2] = 0x00;
    pkt[3] = 0x01;
    pkt[4] = 0xFF;
    pkt
}

/// AlienFX AW-ELC `FINISH_PLAY` (`0x03 0x24`) packet required after `encode_alienfx_elc_static`
/// so real AW-ELC (`0x187C:0x0550`/`0x0551`) controllers latch and display the color.
#[must_use]
pub const fn encode_alienfx_elc_finish_play() -> [u8; 33] {
    let mut pkt = [0u8; 33];
    pkt[0] = 0x03;
    pkt[1] = 0x24;
    pkt[2] = 0x00;
    pkt[3] = 0x01;
    pkt[4] = 0xFF;
    pkt
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn razer_pro_alienfx_and_legion_encoders() {
        let ergo = lookup_razer_pro_device(VID_RAZER, 0x02C4).unwrap();
        assert_eq!(ergo.name, "Razer Pro Type Ergo");
        assert_eq!(ergo.led_zones, 19);

        let pad = lookup_razer_pro_device(VID_RAZER, 0x0F43).unwrap();
        assert_eq!(pad.tx_id, 0x02);

        assert!(is_alienfx_elc(VID_ALIENFX, PID_ALIENFX_ELC_A));
        assert!(encode_alienfx_elc_static(70, 255, 0, 0).is_none());
        let afx = encode_alienfx_elc_static(3, 10, 20, 30).unwrap();
        assert_eq!(&afx[..8], &[0x03, 0x23, 0x01, 3, 0x01, 10, 20, 30]);

        assert!(is_lenovo_legion_rgb(VID_ITE_LEGION, PID_LEGION_4ZONE));
        let leg = encode_legion_4zone_static([(255, 0, 0), (0, 255, 0), (0, 0, 255), (255, 255, 255)], 2);
        assert_eq!(&leg[..8], &[0xCC, 0x16, 0x01, 0x01, 2, 255, 0, 0]);
    }
}
