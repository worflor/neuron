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

// ============================================================================
// 4. Budget & Mainstream Amazon Keyboard RGB (EVision/Redragon/Glorious,
//    HyperX Alloy, ASUS ROG Aura, Lenovo Legion 7, Royal Kludge) — RAM-Only
// ============================================================================

pub const VID_EVISION: u16 = 0x0C45;
pub const VID_SONIX_EVISION: u16 = 0x320F;
pub const VID_SINOWEALTH_RK: u16 = 0x258A;
pub const VID_KINGSTON_HYPERX: u16 = 0x0951;
pub const VID_ASUS_AURA: u16 = 0x0B05;
pub const VID_ENE_I2C: u16 = 0x0CF2;
pub const PID_ENE_K5130: u16 = 0x5130;
pub const VID_MSI_STEELSERIES: u16 = 0x1038;
pub const VID_LG_ULTRAGEAR: u16 = 0x043E;
pub const PID_LG_ULTRAGEAR_SPHERE2: u16 = 0x9A8A;
pub const PID_ITE8910_CLEVO: u16 = 0x8910;
pub const VID_NZXT_HUE2: u16 = 0x1E71;

/// Verified ASUS ROG Swift / Strix OLED monitors & ALB01 Light Bar (`0x0B05`, `UsagePage 0xFF72`).
pub const ASUS_ROG_MONITOR_PIDS: &[u16] = &[
    0x1BA3, 0x1BC9, 0x1BB4, 0x1B2B, 0x1C9B, 0x1BCA, 0x1AC8,
];

/// Verified Lian Li UNI FAN SL / AL / SL-Infinity USB HID hub PIDs (`0x0CF2`, `UsagePage 0xFF72`).
pub const LIANLI_UNIFAN_PIDS: &[u16] = &[0xA100, 0xA101, 0xA102, 0xA103, 0xA106, 0x5254];

/// Verified ASUS ROG / TUF / ROG Ally Aura N-Key USB PIDs (`VID 0x0B05`, `UsagePage 0xFF31`).
pub const ASUS_AURA_NKEY_PIDS: &[u16] = &[
    0x17E0, 0x1807, 0x1822, 0x1837, 0x183D, 0x184A, 0x1854, 0x1866, 0x1869, 0x18C6, 0x19B6,
    0x1A30, 0x1ABE, 0x1B2C, 0x1B4C, 0x1B6E, 0x1BF2, 0x1BF3, 0x1CD7, 0x1CD8, 0x1CE6, 0x1CE7,
    0x4B42, 0x8502, 0x8854,
];

/// Verified Lenovo Legion / LOQ / IdeaPad Gaming 4-zone ITE USB PIDs (`33B` `0xCC 0x16`).
pub const LENOVO_ITE_4ZONE_PIDS: &[u16] = &[
    0xC955, 0xC963, 0xC965, 0xC973, 0xC975, 0xC983, 0xC984, 0xC985, 0xC993, 0xC994, 0xC995,
    0xC693,
];

/// Verified Tongfang / Mechrevo / TUXEDO / XMG / Eluktronics / Avell ITE `IT8291E` rev 0.03 PIDs.
pub const TONGFANG_ITE8291_PIDS: &[u16] = &[0x6004, 0x6006, 0x600B, 0xCE00];

/// Encode ASUS Aura N-Key direct-mode initialization (`64B` `0x5D 0xBC 0x00/0x01`, matching
/// `asusctl/rog-aura/src/keyboard/advanced.rs` `get_init_msg()`).
#[must_use]
pub const fn encode_asus_aura_direct_init(zoned: bool) -> [u8; 64] {
    let mut pkt = [0u8; 64];
    pkt[0] = 0x5D;
    pkt[1] = 0xBC;
    pkt[2] = if zoned { 0x01 } else { 0x00 };
    pkt
}

/// Encode ASUS Aura N-Key 4-zone + lightbar direct frame (`64B` `0x5D 0xBC 0x01 0x01 0x04`,
/// matching `asusctl/rog-aura` `new_zoned(true)` where byte 2 `0x01` selects zoned mode).
#[must_use]
pub const fn encode_asus_aura_4zone_direct(zones: [[u8; 3]; 4]) -> [u8; 64] {
    let mut pkt = [0u8; 64];
    pkt[0] = 0x5D;
    pkt[1] = 0xBC;
    pkt[2] = 0x01;
    pkt[3] = 0x01;
    pkt[4] = 0x04;
    let mut i = 0;
    while i < 4 {
        let off = 9 + i * 3;
        pkt[off] = zones[i][0];
        pkt[off + 1] = zones[i][1];
        pkt[off + 2] = zones[i][2];
        i += 1;
    }
    pkt
}

/// Encode ASUS Aura N-Key 17-byte volatile commit (`0x5D 0xB4`, exact length per `asusctl/rog-aura/src/usb.rs`).
#[must_use]
pub const fn encode_asus_aura_commit() -> [u8; 17] {
    let mut pkt = [0u8; 17];
    pkt[0] = 0x5D;
    pkt[1] = 0xB4;
    pkt
}

/// Encode Lenovo ITE 24-zone (`51B` `0x04 0x08`) three-packet volatile frame (`0xC195`/`0xC693`).
#[must_use]
pub fn encode_legion_24zone_frames(zones: &[[u8; 3]; 24]) -> [[u8; 51]; 3] {
    let mut pkts = [[0u8; 51]; 3];
    for p in 0..3usize {
        let pkt = &mut pkts[p];
        pkt[0] = 0x04;
        pkt[1] = 0x08;
        pkt[2] = if p == 2 { 0x01 } else { 0x00 }; // commit on 3rd packet
        let base_zone = (p * 8) as u8;
        for i in 0..8usize {
            pkt[3 + i * 2] = base_zone + (i as u8);
            pkt[3 + i * 2 + 1] = 0x00;
            let rgb = zones[p * 8 + i];
            let coff = 19 + i * 4;
            pkt[coff] = rgb[0];
            pkt[coff + 1] = rgb[1];
            pkt[coff + 2] = rgb[2];
            pkt[coff + 3] = 0x01; // commit bit
        }
    }
    pkts
}

/// Encode Lenovo Gen-10 `IT8258` (`0xC197`) 960-byte volatile direct-mode enable/disable (`0x07 0xD0`).
#[must_use]
pub const fn encode_legion_gen10_direct_mode(enable: bool, profile_id: u8) -> [u8; 960] {
    let mut pkt = [0u8; 960];
    pkt[0] = 0x07;
    pkt[1] = 0xD0;
    pkt[2] = 0xC0; // 0x03C0 = 960B report header (per legion-spectrum-control / LenovoLegionToolkit)
    pkt[3] = 0x03;
    pkt[4] = if enable { 0x01 } else { 0x02 };
    pkt[5] = profile_id;
    pkt
}

/// Encode Lenovo Gen-10 `IT8258` (`0xC197`) 960-byte volatile per-key direct frame (`0x07 0xA1`,
/// up to 191 LEDs per packet with `u16le` payload length header).
#[must_use]
pub fn encode_legion_gen10_direct_frame(entries: &[(u16, [u8; 3])]) -> [u8; 960] {
    let mut pkt = [0u8; 960];
    let count = entries.len().min(191);
    pkt[0] = 0x07;
    pkt[1] = 0xA1;
    pkt[2] = 0xC0; // 0x03C0 = 960B header
    pkt[3] = 0x03;
    for (i, &(led_id, [r, g, b])) in entries.iter().take(count).enumerate() {
        let off = 4 + i * 5;
        let id_le = led_id.to_le_bytes();
        pkt[off] = id_le[0];
        pkt[off + 1] = id_le[1];
        pkt[off + 2] = r;
        pkt[off + 3] = g;
        pkt[off + 4] = b;
    }
    pkt
}

/// Encode Tongfang / Mechrevo / XMG / TUXEDO `IT8291E` rev 0.03 9-byte HID Feature report
/// (leading `0x00` Report ID + 8-byte command). Clamps `speed <= 10` (blocking unsafe `speed = 11`)
/// and `brightness <= 50`, and always sets `save = 0` (volatile RAM).
#[must_use]
pub const fn encode_ite8291_set_effect(active: bool, effect_id: u8, speed: u8, brightness: u8) -> [u8; 9] {
    let spd = if speed > 10 { 10 } else { speed };
    let bri = if brightness > 50 { 50 } else { brightness };
    [
        0x00,
        0x08,
        if active { 0x02 } else { 0x01 },
        effect_id,
        spd,
        bri,
        0x00,
        0x00,
        0x00, // save = 0 (volatile RAM)
    ]
}

/// Encode `IT8291E` rev 0.03 9-byte `SET_ROW_INDEX` (`0x16`) HID Feature report (`row = 0..=5`).
#[must_use]
pub const fn encode_ite8291_set_row_index(row: u8) -> [u8; 9] {
    let r = if row > 5 { 5 } else { row };
    [0x00, 0x16, 0x00, r, 0x00, 0x00, 0x00, 0x00, 0x00]
}

/// Encode `IT8291E` rev 0.03 65-byte planar B-G-R row transfer (`[0x00, B*21, G*21, R*21, 0x00]`).
#[must_use]
pub fn encode_ite8291_row_frame(cols: &[[u8; 3]]) -> [u8; 65] {
    let mut pkt = [0u8; 65];
    for (c, &[r, g, b]) in cols.iter().take(21).enumerate() {
        pkt[1 + c] = b;
        pkt[22 + c] = g;
        pkt[43 + c] = r;
    }
    pkt
}

/// Encode Acer `ENE KB5130` (`0CF2:5130` I2C-HID) 11-byte `0xA4` Set Lighting Feature report.
/// Enforces safety guard: rejects animation modes (`mode > 0x02`) on single-LED target `0x65`
/// (which can hang `i2c_designware` until reboot).
#[must_use]
pub const fn encode_ene_k5130_set_lighting(
    target: u8,
    mode: u8,
    brightness_0_100: u8,
    rgb: [u8; 3],
    zone_mask: u16,
) -> Option<[u8; 11]> {
    if target == 0x65 && mode > 0x02 {
        return None;
    }
    let bri = if brightness_0_100 > 100 { 100 } else { brightness_0_100 };
    let dir = if target == 0x83 { 0x01 } else { 0x00 };
    let mask_le = zone_mask.to_le_bytes();
    Some([
        0xA4,
        target,
        mode,
        bri,
        0x00,
        dir,
        rgb[0],
        rgb[1],
        rgb[2],
        mask_le[0],
        mask_le[1],
    ])
}

/// Encode MSI SteelSeries (`0x1038:0x1122/0x113A/0x113E`) volatile per-key `0x0E` packet.
/// Strictly uses `0x0E` (static RAM mode `0x01`) — `0x0B` hardware effect uploads are
/// intentionally forbidden due to the `msi-perkeyrgb#24` zero-length brick hazard.
#[must_use]
pub fn encode_msi_steelseries_per_key_0e(region: u8, keys: &[(u8, [u8; 3])]) -> [u8; 64] {
    let mut pkt = [0u8; 64];
    pkt[0] = 0x0E;
    pkt[1] = region;
    for (i, &(keycode, [r, g, b])) in keys.iter().take(4).enumerate() {
        let off = 4 + i * 12;
        pkt[off] = r;
        pkt[off + 1] = g;
        pkt[off + 2] = b;
        // Reactive RGB = 0, duration = 0, effect_id = 0, mode = 1 (steady)
        pkt[off + 9] = 0x01;
        pkt[off + 11] = keycode;
    }
    pkt
}

/// Encode LG UltraGear Sphere Lighting 2.0 (`0x043E:0x9A8A`) `SetMode` frame
/// (`SC` + `[0xC7, 0x02, 0x02, 0x00, mode, mode ^ 0xD7]` + `ED`; `mode = 8` = Video Sync).
#[must_use]
pub const fn encode_lg_ultragear_set_mode(mode_1_to_8: u8) -> [u8; 10] {
    let m = if mode_1_to_8 < 1 {
        1
    } else if mode_1_to_8 > 8 {
        8
    } else {
        mode_1_to_8
    };
    [0x53, 0x43, 0xC7, 0x02, 0x02, 0x00, m, m ^ 0xD7, 0x45, 0x44]
}

/// Encode LG UltraGear Sphere Lighting 2.0 `SetModeChunkCount` (`0xCA`) for Video Sync mode (`8`).
#[must_use]
pub const fn encode_lg_ultragear_video_mode_chunks() -> [u8; 10] {
    [0x53, 0x43, 0xCA, 0x02, 0x02, 0x03, 0x08, 0x08 ^ 0xD9, 0x45, 0x44]
}

/// Encode LG UltraGear Sphere Lighting 2.0 `SetVideoLEDs` (`0xC1`) 48-LED ambient ring frame
/// (`SC` + `[0xC1, 0x02, 0x91, 0x00]` + `48 * (R, G, B)` + `0x42` + `ED` = 153 bytes across
/// three 65-byte HID Output reports, each prefixed with explicit unnumbered Report ID `0x00`
/// so Windows `WriteFile` and Linux `hidraw` never consume byte 0 as a Report ID).
#[must_use]
pub fn encode_lg_ultragear_video_leds(leds_48: &[[u8; 3]; 48]) -> [[u8; 65]; 3] {
    let mut stream = [0u8; 192];
    stream[0] = 0x53; // 'S'
    stream[1] = 0x43; // 'C'
    stream[2] = 0xC1; // SetVideoLEDs
    stream[3] = 0x02;
    stream[4] = 0x91;
    stream[5] = 0x00;
    for (i, &[r, g, b]) in leds_48.iter().enumerate() {
        let off = 6 + i * 3;
        stream[off] = r;
        stream[off + 1] = g;
        stream[off + 2] = b;
    }
    stream[150] = 0x42; // Video LEDs trailer
    stream[151] = 0x45; // 'E'
    stream[152] = 0x44; // 'D'
    let mut chunks = [[0u8; 65]; 3];
    chunks[0][1..65].copy_from_slice(&stream[0..64]);
    chunks[1][1..65].copy_from_slice(&stream[64..128]);
    chunks[2][1..65].copy_from_slice(&stream[128..192]);
    chunks
}

/// Encode ITE `8910` (`0x048D:0x8910`, `UsagePage 0xFF89`, 2023+ Clevo / Hansung / G-Tune / LEVEL∞ / ARDOR)
/// 6-byte HID Feature brightness report (`[0xCC, 0x09, level, 0, 0, 0]`).
#[must_use]
pub const fn encode_ite8910_brightness(level: u8) -> [u8; 6] {
    [0xCC, 0x09, level, 0x00, 0x00, 0x00]
}

/// Encode ITE `8910` (`0x048D:0x8910`) 6-byte HID Feature color report (`[0xCC, 0x0A, 0xAA, R, G, B]`).
#[must_use]
pub const fn encode_ite8910_color(rgb: [u8; 3]) -> [u8; 6] {
    [0xCC, 0x0A, 0xAA, rgb[0], rgb[1], rgb[2]]
}

/// Encode Lenovo Legion 7 / 7s Gen 6 (`0x048D:0xC967`/`0xC968`) 192-byte volatile RAM zone payload
/// (`[0x07, 0xA0 + zone, count, 0x00, (led_id, R, G, B)*]`, up to 46 LEDs per report).
/// Preceded by `[0x07, 0xB2]` RAM-host switch packet.
#[must_use]
pub fn encode_legion7_zone_frame(zone: u8, entries: &[(u8, [u8; 3])]) -> [u8; 192] {
    let mut pkt = [0u8; 192];
    pkt[0] = 0x07;
    pkt[1] = 0xA0u8.saturating_add(zone.min(0x0F));
    let take = entries.len().min(46);
    pkt[2] = take as u8;
    for (i, &(led_id, [r, g, b])) in entries.iter().take(take).enumerate() {
        let off = 4 + i * 4;
        pkt[off] = led_id;
        pkt[off + 1] = r;
        pkt[off + 2] = g;
        pkt[off + 3] = b;
    }
    pkt
}

/// Encode ASUS ROG Swift/Strix OLED monitor (`0x0B05`, `0xFF72`, `65B`) direct-mode init (`0xEC 0x35`).
#[must_use]
pub const fn encode_asus_monitor_init() -> [u8; 65] {
    let mut pkt = [0u8; 65];
    pkt[0] = 0xEC;
    pkt[1] = 0x35;
    pkt[5] = 0xFF;
    pkt[8] = 0x01;
    pkt
}

/// Encode ASUS ROG Swift/Strix OLED monitor (`65B`, Report ID `0xEC`) volatile direct RGB frame
/// (`[0xEC, 0x40, 0x84, 0x00, count, R0, G0, B0, ...]`, up to 20 LEDs).
#[must_use]
pub fn encode_asus_monitor_direct_rgb(leds: &[[u8; 3]]) -> [u8; 65] {
    let mut pkt = [0u8; 65];
    let count = leds.len().min(20);
    pkt[0] = 0xEC;
    pkt[1] = 0x40;
    pkt[2] = 0x84;
    pkt[3] = 0x00;
    pkt[4] = count as u8;
    for (i, &[r, g, b]) in leds.iter().take(count).enumerate() {
        let off = 5 + i * 3;
        pkt[off] = r;
        pkt[off + 1] = g;
        pkt[off + 2] = b;
    }
    pkt
}

/// Lian Li UNI FAN SL-Infinity thermal/current safety clamp: scales any LED whose `R+G+B > 460`
/// proportionally down to sum `<= 460` per manufacturer hardware limits (prevents pure-white thermal overload).
#[must_use]
pub const fn clamp_lianli_rgb_thermal(rgb: [u8; 3]) -> [u8; 3] {
    let sum = (rgb[0] as u32) + (rgb[1] as u32) + (rgb[2] as u32);
    if sum <= 460 {
        return rgb;
    }
    [
        ((rgb[0] as u32) * 460 / sum) as u8,
        ((rgb[1] as u32) * 460 / sum) as u8,
        ((rgb[2] as u32) * 460 / sum) as u8,
    ]
}

/// Encode Lian Li SL-Infinity (`0x0CF2:0xA102`/`0x5254`) 65-byte Output start (`E0 10 60 <port> <fans>`,
/// matching OpenRGB `LianLiUniHubSLInfinityController::SendStartAction`).
#[must_use]
pub const fn encode_lianli_slinf_start(port_1_to_4: u8, fan_count: u8) -> [u8; 65] {
    let port = if port_1_to_4 < 1 {
        1
    } else if port_1_to_4 > 4 {
        4
    } else {
        port_1_to_4
    };
    let fans = if fan_count == 0 {
        1
    } else if fan_count > 6 {
        6
    } else {
        fan_count
    };
    let mut pkt = [0u8; 65];
    pkt[0] = 0xE0;
    pkt[1] = 0x10;
    pkt[2] = 0x60;
    pkt[3] = port;
    pkt[4] = fans;
    pkt
}

/// Encode Lian Li SL-Infinity 353-byte HID Output color frame (`E0 <0x30+channel> <R, B, G>...`).
/// Applies [`clamp_lianli_rgb_thermal`] and packs in hardware **`R, B, G`** byte order.
#[must_use]
pub fn encode_lianli_slinf_color_frame(channel_0_to_7: u8, leds: &[[u8; 3]]) -> [u8; 353] {
    let mut pkt = [0u8; 353];
    pkt[0] = 0xE0;
    pkt[1] = 0x30u8.saturating_add(channel_0_to_7.min(7));
    for (i, &rgb) in leds.iter().take(117).enumerate() {
        let [r, g, b] = clamp_lianli_rgb_thermal(rgb);
        let off = 2 + i * 3;
        pkt[off] = r;
        pkt[off + 1] = b; // Hardware order is R, B, G!
        pkt[off + 2] = g;
    }
    pkt
}

/// Encode Lian Li SL-Infinity 65-byte Output commit (`E0 <0x10+ch> <mode> <speed> <dir> <bri>`,
/// matching OpenRGB `LianLiUniHubSLInfinityController::SendCommitAction`).
#[must_use]
pub const fn encode_lianli_slinf_commit(
    channel_0_to_7: u8,
    mode: u8,
    speed: u8,
    direction: u8,
    brightness_code: u8,
) -> [u8; 65] {
    let ch = if channel_0_to_7 > 7 { 7 } else { channel_0_to_7 };
    let mut pkt = [0u8; 65];
    pkt[0] = 0xE0;
    pkt[1] = 0x10 + ch;
    pkt[2] = mode;
    pkt[3] = speed;
    pkt[4] = direction;
    pkt[5] = brightness_code;
    pkt
}

/// Encode NZXT Hue 2 / RGB & Fan Controller / Kraken 2024 Elite (`0x1E71:0x2012`/`0x2021`/`0x3012`)
/// 64-byte volatile direct RGB frames in hardware **`G, R, B`** byte order:
/// - Packet 1 (`0x22 0x10`): LEDs `0..20`
/// - Optional Packet 2 (`0x22 0x11`): LEDs `20..40` (emitted whenever `leds.len() > 20`)
/// - Packet 3 (`0x22 0xA0`): Apply/commit frame (byte `7 = 0x28`, verified on `1e71:3012` fw `1.2.0`).
#[must_use]
pub fn encode_nzxt_hue2_direct_frames(
    channel_mask: u8,
    leds: &[[u8; 3]],
) -> ([u8; 64], Option<[u8; 64]>, [u8; 64]) {
    let mut p1 = [0u8; 64];
    p1[0] = 0x22;
    p1[1] = 0x10;
    p1[2] = channel_mask;
    for (i, &[r, g, b]) in leds.iter().take(20).enumerate() {
        let off = 4 + i * 3;
        p1[off] = g; // Hardware order is G, R, B!
        p1[off + 1] = r;
        p1[off + 2] = b;
    }

    let p2 = if leds.len() > 20 {
        let mut pkt = [0u8; 64];
        pkt[0] = 0x22;
        pkt[1] = 0x11;
        pkt[2] = channel_mask;
        for (i, &[r, g, b]) in leds.iter().skip(20).take(20).enumerate() {
            let off = 4 + i * 3;
            pkt[off] = g;
            pkt[off + 1] = r;
            pkt[off + 2] = b;
        }
        Some(pkt)
    } else {
        None
    };

    let mut apply = [0u8; 64];
    apply[0] = 0x22;
    apply[1] = 0xA0;
    apply[2] = channel_mask;
    apply[4] = 0x01;
    apply[7] = 0x28;
    apply[10] = 0x80;
    apply[12] = 0x32;
    apply[15] = 0x01;
    (p1, p2, apply)
}

/// Build a 64-byte EVision / Redragon / Glorious GMMK checksummed HID packet (`0x04` report ID,
/// 16-bit LE additive checksum over bytes `3..64` stored in `pkt[1..=2]`).
#[must_use]
pub fn encode_evision_packet(cmd: u8, addr: u16, payload: &[u8]) -> [u8; 64] {
    let mut pkt = [0u8; 64];
    let take = payload.len().min(56);
    pkt[0] = 0x04;
    pkt[3] = cmd;
    pkt[4] = take as u8;
    pkt[5..7].copy_from_slice(&addr.to_le_bytes());
    pkt[8..8 + take].copy_from_slice(&payload[..take]);
    let chk: u16 = pkt[3..64]
        .iter()
        .fold(0u16, |acc, &b| acc.wrapping_add(u16::from(b)));
    pkt[1..3].copy_from_slice(&chk.to_le_bytes());
    pkt
}

/// Zero-allocation streaming encoder for volatile EVision RAM direct per-key RGB packets (`cmd = 0x11`).
pub fn for_each_evision_per_key_frame<E>(
    pixels: &[[u8; 3]],
    mut emit: impl FnMut(&[u8; 64]) -> Result<(), E>,
) -> Result<(), E> {
    for (idx, chunk) in pixels.chunks(18).enumerate() {
        let mut pkt = [0u8; 64];
        let addr = (idx * 54) as u16;
        pkt[0] = 0x04;
        pkt[3] = 0x11;
        pkt[4] = (chunk.len() * 3) as u8;
        pkt[5..7].copy_from_slice(&addr.to_le_bytes());
        for (i, &[r, g, b]) in chunk.iter().enumerate() {
            let off = 8 + i * 3;
            pkt[off] = r;
            pkt[off + 1] = g;
            pkt[off + 2] = b;
        }
        let mut chk: u16 = 0;
        for &b in &pkt[3..] {
            chk = chk.wrapping_add(u16::from(b));
        }
        pkt[1..3].copy_from_slice(&chk.to_le_bytes());
        emit(&pkt)?;
    }
    Ok(())
}

/// Chunk an RGB pixel slice into volatile EVision RAM direct per-key RGB packets (`cmd = 0x11`).
#[must_use]
pub fn encode_evision_per_key_frames(pixels: &[[u8; 3]]) -> Vec<[u8; 64]> {
    let mut out = Vec::with_capacity(pixels.len().div_ceil(18));
    let _ = for_each_evision_per_key_frame(pixels, |pkt| -> Result<(), std::convert::Infallible> {
        out.push(*pkt);
        Ok(())
    });
    out
}

/// Encode up to 108 keys into HyperX Alloy Origins 5x65-byte volatile RAM direct RGB frames
/// (`0x04 0xF2` start header + 4 payload frames).
#[must_use]
pub fn encode_hyperx_alloy_direct_frames(pixels: &[[u8; 3]]) -> [[u8; 65]; 5] {
    let mut pkts = [[0u8; 65]; 5];
    pkts[0][1] = 0x04;
    pkts[0][2] = 0xF2;
    for (frame_idx, chunk) in pixels.chunks(21).take(4).enumerate() {
        let p = &mut pkts[frame_idx + 1];
        for (i, &[r, g, b]) in chunk.iter().enumerate() {
            let off = 1 + i * 3;
            p[off] = r;
            p[off + 1] = g;
            p[off + 2] = b;
        }
    }
    pkts
}

/// Encode an ASUS ROG Aura volatile direct static RGB packet (`0x5D 0xB3`, zero EEPROM wear).
#[must_use]
pub const fn encode_asus_aura_direct_rgb(zone: u8, rgb: [u8; 3]) -> [u8; 65] {
    let mut pkt = [0u8; 65];
    pkt[0] = 0x5D;
    pkt[1] = 0xB3;
    pkt[2] = zone;
    pkt[3] = 0x00; // Direct / static
    pkt[4] = rgb[0];
    pkt[5] = rgb[1];
    pkt[6] = rgb[2];
    pkt
}

/// Encode an ASUS ROG Aura 17-byte volatile RAM apply packet (`0x5D 0xB5`, exact length per `asusctl/rog-aura/src/usb.rs`).
#[must_use]
pub const fn encode_asus_aura_apply() -> [u8; 17] {
    let mut pkt = [0u8; 17];
    pkt[0] = 0x5D;
    pkt[1] = 0xB5;
    pkt
}

/// Encode a Lenovo Legion 7 / 7s volatile RAM per-key RGB frame (`0x07 0xB2`, up to 46 keys).
#[must_use]
pub fn encode_legion7_per_key_frame(entries: &[(u16, [u8; 3])]) -> [u8; 192] {
    let mut pkt = [0u8; 192];
    pkt[0] = LEGION7_RAM_HOST_PREFIX[0];
    pkt[1] = LEGION7_RAM_HOST_PREFIX[1];
    let take = entries.len().min(46);
    pkt[2] = take as u8;
    for (i, &(key_id, [r, g, b])) in entries.iter().take(take).enumerate() {
        let off = 4 + i * 4;
        pkt[off] = (key_id & 0xFF) as u8;
        pkt[off + 1] = r;
        pkt[off + 2] = g;
        pkt[off + 3] = b;
    }
    pkt
}

/// Encode a Lenovo Legion 7 / 7s firmware-lighting restore frame (`0x07 0xB1`).
#[must_use]
pub const fn encode_legion7_restore_firmware() -> [u8; 192] {
    let mut pkt = [0u8; 192];
    pkt[0] = LEGION7_RESTORE_FW_PREFIX[0];
    pkt[1] = LEGION7_RESTORE_FW_PREFIX[1];
    pkt
}

/// Zero-allocation streaming encoder for Royal Kludge / Sinowealth (`0x258A`) Feature Report `0x0A`
/// multi-packet RAM per-key RGB (capped at 255 packets / 5100 LEDs to prevent `u8` count wrap).
pub fn for_each_rk_per_key_rgb_packet<E>(
    pixels: &[[u8; 3]],
    mut emit: impl FnMut(&[u8; 65]) -> Result<(), E>,
) -> Result<(), E> {
    if pixels.is_empty() {
        return Ok(());
    }
    let capped = &pixels[..pixels.len().min(255 * 20)];
    let total_pkts = capped.len().div_ceil(20) as u8;
    for (idx, chunk) in capped.chunks(20).enumerate() {
        let mut pkt = [0u8; 65];
        pkt[0] = 0x0A;
        pkt[1] = total_pkts;
        pkt[2] = (idx as u8).saturating_add(1);
        pkt[3] = 0x01; // Direct RAM mode
        for (i, &[r, g, b]) in chunk.iter().enumerate() {
            let off = 5 + i * 3;
            pkt[off] = r;
            pkt[off + 1] = g;
            pkt[off + 2] = b;
        }
        emit(&pkt)?;
    }
    Ok(())
}

/// Encode Royal Kludge / Sinowealth (`0x258A`) Feature Report `0x0A` multi-packet RAM per-key RGB.
#[must_use]
pub fn encode_rk_per_key_rgb_packets(pixels: &[[u8; 3]]) -> Vec<[u8; 65]> {
    if pixels.is_empty() {
        return Vec::new();
    }
    let capped_len = pixels.len().min(255 * 20);
    let mut out = Vec::with_capacity(capped_len.div_ceil(20));
    let _ = for_each_rk_per_key_rgb_packet(pixels, |pkt| -> Result<(), std::convert::Infallible> {
        out.push(*pkt);
        Ok(())
    });
    out
}

/// Recognized OEM / laptop / budget keyboard RGB controller family.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OemRgbFamily {
    AlienFxElc,
    LenovoLegion4Zone,
    LenovoLegion24Zone,
    LenovoLegion7,
    LenovoSpectrumGen10,
    Ite8291PerKey,
    Ite8910Clevo,
    LgUltraGear48,
    AsusRogMonitor,
    LianLiSlInf,
    EneK5130I2cHid,
    MsiSteelSeriesPerKey,
    EvisionPerKey,
    HyperXAlloy,
    AsusAura,
    RoyalKludge,
}

/// Classify a `(vid, pid)` pair into an OEM/laptop/budget keyboard RGB family if known.
#[must_use]
pub fn classify_oem_rgb(vid: u16, pid: u16) -> Option<OemRgbFamily> {
    if is_alienfx_elc(vid, pid) {
        return Some(OemRgbFamily::AlienFxElc);
    }
    if vid == VID_ASUS_AURA && ASUS_ROG_MONITOR_PIDS.contains(&pid) {
        return Some(OemRgbFamily::AsusRogMonitor);
    }
    if vid == VID_ASUS_AURA && ASUS_AURA_NKEY_PIDS.contains(&pid) {
        return Some(OemRgbFamily::AsusAura);
    }
    if vid == VID_ENE_I2C && LIANLI_UNIFAN_PIDS.contains(&pid) {
        return Some(OemRgbFamily::LianLiSlInf);
    }
    if vid == VID_LG_ULTRAGEAR && pid == PID_LG_ULTRAGEAR_SPHERE2 {
        return Some(OemRgbFamily::LgUltraGear48);
    }
    if vid == VID_ITE_LEGION {
        if pid == PID_ITE8910_CLEVO {
            return Some(OemRgbFamily::Ite8910Clevo);
        }
        if TONGFANG_ITE8291_PIDS.contains(&pid) {
            return Some(OemRgbFamily::Ite8291PerKey);
        }
        if pid == 0xC195 {
            return Some(OemRgbFamily::LenovoLegion24Zone);
        }
        if pid == 0xC197 {
            return Some(OemRgbFamily::LenovoSpectrumGen10);
        }
        if matches!(pid, PID_LEGION_7 | PID_LEGION_7S) {
            return Some(OemRgbFamily::LenovoLegion7);
        }
        if LENOVO_ITE_4ZONE_PIDS.contains(&pid) {
            return Some(OemRgbFamily::LenovoLegion4Zone);
        }
        return None;
    }
    if vid == VID_ENE_I2C && pid == PID_ENE_K5130 {
        return Some(OemRgbFamily::EneK5130I2cHid);
    }
    if vid == VID_MSI_STEELSERIES && matches!(pid, 0x1122 | 0x113A | 0x113E) {
        return Some(OemRgbFamily::MsiSteelSeriesPerKey);
    }
    if vid == VID_KINGSTON_HYPERX && matches!(pid, 0x16E5 | 0x16E6 | 0x16F8 | 0x171F) {
        return Some(OemRgbFamily::HyperXAlloy);
    }
    if matches!(vid, VID_EVISION | VID_SONIX_EVISION)
        && matches!(pid, 0x5004 | 0x5104 | 0x652F | 0x760B | 0x8008)
    {
        return Some(OemRgbFamily::EvisionPerKey);
    }
    if vid == VID_SINOWEALTH_RK && matches!(pid, 0x0049 | 0x0055 | 0x006A | 0x0075 | 0x00A1) {
        return Some(OemRgbFamily::RoyalKludge);
    }
    None
}

/// Descriptor-first classifier that recognizes both known PIDs and future/unknown
/// laptop RGB controllers by `(vid, usage_page, feature_report_len)` across USB-HID and I2C-HID.
#[must_use]
pub fn classify_oem_rgb_descriptor(
    vid: u16,
    pid: u16,
    usage_page: u16,
    feature_report_len: usize,
) -> Option<OemRgbFamily> {
    if vid == VID_ITE_LEGION && usage_page == 0xFF89 {
        match feature_report_len {
            6 => return Some(OemRgbFamily::Ite8910Clevo),
            33 => return Some(OemRgbFamily::LenovoLegion4Zone),
            51 => return Some(OemRgbFamily::LenovoLegion24Zone),
            960 => return Some(OemRgbFamily::LenovoSpectrumGen10),
            _ => {}
        }
    }
    if vid == VID_ASUS_AURA && usage_page == 0xFF31 {
        return Some(OemRgbFamily::AsusAura);
    }
    classify_oem_rgb(vid, pid)
}

/// Zero-allocation nearest-neighbor zone resampler shared across fixed-zone OEM lighting families.
#[inline]
fn resample_zones<const N: usize>(pixels: &[[u8; 3]], blackout: bool) -> [[u8; 3]; N] {
    let mut out = [[0u8; 3]; N];
    if !blackout && !pixels.is_empty() {
        for (i, slot) in out.iter_mut().enumerate() {
            *slot = pixels[(i * pixels.len() / N).min(pixels.len() - 1)];
        }
    }
    out
}

const OEM_INIT_NONE: u8 = 0;
const OEM_INIT_RUNNING: u8 = 1;
const OEM_INIT_READY: u8 = 2;

/// Unified policy-gated [`crate::facet::CapabilityBackend`] for OEM & budget Amazon keyboard RGB.
pub struct OemKeyboardRgbBackend {
    pub name: Option<String>,
    pub vid: u16,
    pub family: OemRgbFamily,
    transport: Box<dyn crate::transport::Transport>,
    // Packed into a single byte so LP64/LLP64 structs stay within the 48B layout budget.
    init_state: std::sync::atomic::AtomicU8,
}

impl OemKeyboardRgbBackend {
    #[must_use]
    pub fn new(
        name: Option<String>,
        vid: u16,
        family: OemRgbFamily,
        transport: Box<dyn crate::transport::Transport>,
    ) -> Self {
        Self {
            name,
            vid,
            family,
            transport,
            init_state: std::sync::atomic::AtomicU8::new(OEM_INIT_NONE),
        }
    }

    #[inline]
    fn ensure_init_once(&self, init_fn: impl FnOnce() -> anyhow::Result<()>) -> anyhow::Result<()> {
        use std::sync::atomic::Ordering;
        if self.init_state.load(Ordering::Acquire) == OEM_INIT_READY {
            return Ok(());
        }
        loop {
            match self.init_state.compare_exchange(
                OEM_INIT_NONE,
                OEM_INIT_RUNNING,
                Ordering::AcqRel,
                Ordering::Acquire,
            ) {
                Ok(_) => {
                    struct Reset<'a>(&'a std::sync::atomic::AtomicU8, bool);
                    impl Drop for Reset<'_> {
                        fn drop(&mut self) {
                            if !self.1 {
                                self.0.store(OEM_INIT_NONE, Ordering::Release);
                            }
                        }
                    }
                    let mut guard = Reset(&self.init_state, false);
                    init_fn()?;
                    guard.1 = true;
                    self.init_state.store(OEM_INIT_READY, Ordering::Release);
                    return Ok(());
                }
                Err(OEM_INIT_READY) => return Ok(()),
                Err(_) => std::thread::yield_now(),
            }
        }
    }

    /// Push a volatile RAM-only RGB frame using a pre-loaded policy (zero heap allocations
    /// across all OEM RGB families).
    pub fn push_rgb_frame_with_policy(
        &self,
        pixels: &[[u8; 3]],
        policy: &crate::ambient_workplace::WorkplacePolicy,
    ) -> anyhow::Result<()> {
        self.push_rgb_inner(pixels, policy, false)
    }

    /// Push a volatile RAM-only RGB frame (policy-gated by `enforce_lighting(self.vid)`).
    pub fn push_rgb_frame(&self, pixels: &[[u8; 3]]) -> anyhow::Result<()> {
        let policy = crate::ambient_workplace::active_workplace_policy_arc();
        self.push_rgb_inner(pixels, &policy, false)
    }

    /// Explicit `[0, 0, 0]` blackout using a pre-loaded policy (avoids re-fetching global Arc).
    pub fn blackout_with_policy(
        &self,
        policy: &crate::ambient_workplace::WorkplacePolicy,
    ) -> anyhow::Result<()> {
        self.push_rgb_inner(&[], policy, true)
    }

    /// Explicit `[0, 0, 0]` blackout (allowed even when workplace policy revokes lighting;
    /// still enforces VID allowlist).
    pub fn blackout(&self) -> anyhow::Result<()> {
        let policy = crate::ambient_workplace::active_workplace_policy_arc();
        self.blackout_with_policy(&policy)
    }

    fn push_rgb_inner(
        &self,
        pixels: &[[u8; 3]],
        policy: &crate::ambient_workplace::WorkplacePolicy,
        is_explicit_blackout: bool,
    ) -> anyhow::Result<()> {
        if crate::safety::writes_paused() {
            anyhow::bail!("device writes are paused");
        }
        let check = if is_explicit_blackout {
            policy.enforce_vid(self.vid)
        } else {
            policy.enforce_lighting(self.vid)
        };
        if let Err(denial) = check {
            anyhow::bail!("workplace policy denied {}: {}", denial.boundary, denial.reason);
        }
        let wire = self.transport.wire_lock();
        let _wire_guard = wire.as_ref().map(|w| w.acquire());
        let result: anyhow::Result<()> = (|| {
            match self.family {
            OemRgbFamily::AlienFxElc => {
                let mean = crate::universal_bridge::mean_rgb(pixels);
                if let Some(tx) = encode_alienfx_elc_transaction(0, mean[0], mean[1], mean[2]) {
                    for pkt in &tx {
                        self.transport.write_output(pkt)?;
                    }
                }
            }
            OemRgbFamily::LenovoLegion4Zone => {
                let z4 = resample_zones::<4>(pixels, is_explicit_blackout);
                let z = [
                    (z4[0][0], z4[0][1], z4[0][2]),
                    (z4[1][0], z4[1][1], z4[1][2]),
                    (z4[2][0], z4[2][1], z4[2][2]),
                    (z4[3][0], z4[3][1], z4[3][2]),
                ];
                let bri = if is_explicit_blackout { 1 } else { 2 };
                let pkt = encode_legion_4zone_static(z, bri);
                self.transport.set_feature(&pkt)?;
            }
            OemRgbFamily::LenovoLegion24Zone => {
                let zones = resample_zones::<24>(pixels, is_explicit_blackout);
                for pkt in encode_legion_24zone_frames(&zones) {
                    self.transport.set_feature(&pkt)?;
                }
            }
            OemRgbFamily::LenovoSpectrumGen10 => {
                if is_explicit_blackout {
                    let dm_off = encode_legion_gen10_direct_mode(false, 1);
                    self.transport.set_feature(&dm_off)?;
                } else {
                    self.ensure_init_once(|| {
                        let dm = encode_legion_gen10_direct_mode(true, 1);
                        self.transport.set_feature(&dm)
                    })?;
                    let mut entries = [(0u16, [0u8; 3]); 191];
                    let count = pixels.len().min(191);
                    for (i, slot) in entries.iter_mut().take(count).enumerate() {
                        *slot = ((i + 1) as u16, pixels[i]);
                    }
                    let pkt = encode_legion_gen10_direct_frame(&entries[..count]);
                    self.transport.set_feature(&pkt)?;
                }
            }
            OemRgbFamily::Ite8291PerKey => {
                if is_explicit_blackout {
                    let eff = encode_ite8291_set_effect(false, 0x33, 5, 50);
                    self.transport.set_feature(&eff)?;
                } else {
                    self.ensure_init_once(|| {
                        let eff = encode_ite8291_set_effect(true, 0x33, 5, 50);
                        self.transport.set_feature(&eff)
                    })?;
                }
                for row in 0..6u8 {
                    let sel = encode_ite8291_set_row_index(row);
                    self.transport.set_feature(&sel)?;
                    let start = usize::from(row) * 21;
                    let slice = if is_explicit_blackout || start >= pixels.len() {
                        &[]
                    } else {
                        &pixels[start..(start + 21).min(pixels.len())]
                    };
                    let row_pkt = encode_ite8291_row_frame(slice);
                    self.transport.write_output(&row_pkt)?;
                }
            }
            OemRgbFamily::EneK5130I2cHid => {
                let z4 = resample_zones::<4>(pixels, is_explicit_blackout);
                let mode = if is_explicit_blackout { 0x01 } else { 0x02 };
                for (zone, &rgb) in z4.iter().enumerate() {
                    if let Some(pkt) =
                        encode_ene_k5130_set_lighting(0x21, mode, 100, rgb, 1u16 << zone)
                    {
                        self.transport.set_feature(&pkt)?;
                    }
                }
            }
            OemRgbFamily::MsiSteelSeriesPerKey => {
                let mut keys = [(0u8, [0u8; 3]); 4];
                let count = if is_explicit_blackout { 4 } else { pixels.len().min(4) };
                for (i, slot) in keys.iter_mut().take(count).enumerate() {
                    let rgb = if is_explicit_blackout { [0, 0, 0] } else { pixels[i] };
                    *slot = (i as u8, rgb);
                }
                let pkt = encode_msi_steelseries_per_key_0e(0, &keys[..count]);
                self.transport.set_feature(&pkt)?;
            }
            OemRgbFamily::Ite8910Clevo => {
                let mean = if is_explicit_blackout {
                    [0, 0, 0]
                } else {
                    crate::universal_bridge::mean_rgb(pixels)
                };
                let bri = encode_ite8910_brightness(if is_explicit_blackout { 0 } else { 0xFF });
                self.transport.set_feature(&bri)?;
                let col = encode_ite8910_color(mean);
                self.transport.set_feature(&col)?;
            }
            OemRgbFamily::LgUltraGear48 => {
                let leds = resample_zones::<48>(pixels, is_explicit_blackout);
                for chunk in encode_lg_ultragear_video_leds(&leds) {
                    self.transport.write_output(&chunk)?;
                }
            }
            OemRgbFamily::AsusRogMonitor => {
                self.ensure_init_once(|| {
                    let init = encode_asus_monitor_init();
                    self.transport.write_output(&init)
                })?;
                let leds = resample_zones::<20>(pixels, is_explicit_blackout);
                let pkt = encode_asus_monitor_direct_rgb(&leds);
                self.transport.write_output(&pkt)?;
            }
            OemRgbFamily::LianLiSlInf => {
                self.ensure_init_once(|| {
                    let start = encode_lianli_slinf_start(1, 4);
                    self.transport.write_output(&start)
                })?;
                let leds: &[[u8; 3]] = if is_explicit_blackout { &[[0, 0, 0]; 20] } else { pixels };
                let color_pkt = encode_lianli_slinf_color_frame(0, leds);
                self.transport.write_output(&color_pkt)?;
                let bri_code = if is_explicit_blackout { 0x08 } else { 0x00 };
                let commit = encode_lianli_slinf_commit(0, 0x01, 0x00, 0x00, bri_code);
                self.transport.write_output(&commit)?;
            }
            OemRgbFamily::LenovoLegion7 => {
                if is_explicit_blackout {
                    let restore = encode_legion7_restore_firmware();
                    self.transport.set_feature(&restore)?;
                } else {
                    self.ensure_init_once(|| {
                        let mut ram_mode = [0u8; 192];
                        ram_mode[0] = LEGION7_RAM_HOST_PREFIX[0];
                        ram_mode[1] = LEGION7_RAM_HOST_PREFIX[1];
                        self.transport.set_feature(&ram_mode)
                    })?;
                    let mut entries = [(0u8, [0u8; 3]); 46];
                    let take = pixels.len().min(46);
                    for (i, slot) in entries.iter_mut().take(take).enumerate() {
                        *slot = (i as u8, pixels[i]);
                    }
                    let zone_pkt = encode_legion7_zone_frame(0, &entries[..take]);
                    self.transport.set_feature(&zone_pkt)?;
                }
            }
            OemRgbFamily::EvisionPerKey => {
                let src_px: &[[u8; 3]] =
                    if is_explicit_blackout { &[[0, 0, 0]; 108] } else { pixels };
                for_each_evision_per_key_frame(src_px, |pkt| self.transport.write_output(pkt))?;
            }
            OemRgbFamily::HyperXAlloy => {
                let src_px: &[[u8; 3]] = if is_explicit_blackout { &[] } else { pixels };
                for pkt in encode_hyperx_alloy_direct_frames(src_px) {
                    self.transport.write_output(&pkt)?;
                }
            }
            OemRgbFamily::AsusAura => {
                if is_explicit_blackout {
                    if self.init_state.load(std::sync::atomic::Ordering::Acquire) == OEM_INIT_READY {
                        let raw_pkt = encode_asus_aura_direct_rgb(0, [0, 0, 0]);
                        self.transport.set_feature(&raw_pkt[..64])?;
                        let mut commit = [0u8; 64];
                        let raw_commit = encode_asus_aura_commit();
                        commit[..raw_commit.len()].copy_from_slice(&raw_commit);
                        self.transport.set_feature(&commit)?;
                    }
                    let off = encode_asus_aura_direct_init(false);
                    self.transport.set_feature(&off)?;
                } else {
                    self.ensure_init_once(|| {
                        let init = encode_asus_aura_direct_init(true);
                        self.transport.set_feature(&init)
                    })?;
                    let mean = crate::universal_bridge::mean_rgb(pixels);
                    // Windows HidD_SetFeature requires the exact 64B Report ID 0x5D report length.
                    let raw_pkt = encode_asus_aura_direct_rgb(0, mean);
                    self.transport.set_feature(&raw_pkt[..64])?;
                    let mut commit = [0u8; 64];
                    let raw_commit = encode_asus_aura_commit();
                    commit[..raw_commit.len()].copy_from_slice(&raw_commit);
                    self.transport.set_feature(&commit)?;
                }
            }
            OemRgbFamily::RoyalKludge => {
                let src_px: &[[u8; 3]] =
                    if is_explicit_blackout { &[[0, 0, 0]; 108] } else { pixels };
                for_each_rk_per_key_rgb_packet(src_px, |pkt| self.transport.set_feature(pkt))?;
            }
            }
            Ok(())
        })();
        if result.is_err() || is_explicit_blackout {
            let _ = self.init_state.compare_exchange(
                OEM_INIT_READY,
                OEM_INIT_NONE,
                std::sync::atomic::Ordering::AcqRel,
                std::sync::atomic::Ordering::Relaxed,
            );
        }
        result
    }
}

/// Physical zone geometry for an OEM RGB family.
#[must_use]
pub const fn family_zone_geometry(family: OemRgbFamily) -> crate::facet::ZoneGeometry {
    match family {
        OemRgbFamily::LenovoLegion4Zone | OemRgbFamily::EneK5130I2cHid => {
            crate::facet::ZoneGeometry::Linear { count: 4 }
        }
        OemRgbFamily::LenovoLegion24Zone => crate::facet::ZoneGeometry::Linear { count: 24 },
        OemRgbFamily::LgUltraGear48 => crate::facet::ZoneGeometry::Linear { count: 48 },
        OemRgbFamily::AsusRogMonitor | OemRgbFamily::LianLiSlInf => {
            crate::facet::ZoneGeometry::Linear { count: 20 }
        }
        OemRgbFamily::AlienFxElc | OemRgbFamily::AsusAura | OemRgbFamily::Ite8910Clevo => {
            crate::facet::ZoneGeometry::Single
        }
        OemRgbFamily::Ite8291PerKey => crate::facet::ZoneGeometry::Matrix { rows: 6, cols: 21 },
        OemRgbFamily::LenovoSpectrumGen10 => {
            crate::facet::ZoneGeometry::Matrix { rows: 9, cols: 22 }
        }
        _ => crate::facet::ZoneGeometry::Matrix { rows: 6, cols: 18 },
    }
}

/// Stable slug used in surface keys for an OEM RGB family.
#[must_use]
pub const fn family_slug(family: OemRgbFamily) -> &'static str {
    match family {
        OemRgbFamily::AlienFxElc => "alienfx-elc",
        OemRgbFamily::LenovoLegion4Zone => "legion-4zone",
        OemRgbFamily::LenovoLegion24Zone => "legion-24zone",
        OemRgbFamily::LenovoLegion7 => "legion-7",
        OemRgbFamily::LenovoSpectrumGen10 => "legion-gen10",
        OemRgbFamily::Ite8291PerKey => "ite8291",
        OemRgbFamily::Ite8910Clevo => "ite8910",
        OemRgbFamily::LgUltraGear48 => "lg-ultragear",
        OemRgbFamily::AsusRogMonitor => "asus-rog-monitor",
        OemRgbFamily::LianLiSlInf => "lianli-slinf",
        OemRgbFamily::EneK5130I2cHid => "ene-k5130",
        OemRgbFamily::MsiSteelSeriesPerKey => "msi-steelseries",
        OemRgbFamily::EvisionPerKey => "evision",
        OemRgbFamily::HyperXAlloy => "hyperx-alloy",
        OemRgbFamily::AsusAura => "asus-aura",
        OemRgbFamily::RoyalKludge => "royal-kludge",
    }
}

/// Fallback human-readable name when an OEM RGB device reports no USB product string.
#[must_use]
pub const fn family_name(family: OemRgbFamily) -> &'static str {
    match family {
        OemRgbFamily::AlienFxElc => "AlienFX ELC RGB",
        OemRgbFamily::LenovoLegion4Zone => "Lenovo Legion 4-Zone RGB",
        OemRgbFamily::LenovoLegion24Zone => "Lenovo Legion 24-Zone RGB",
        OemRgbFamily::LenovoLegion7 => "Lenovo Legion 7 RGB",
        OemRgbFamily::LenovoSpectrumGen10 => "Lenovo Spectrum Gen-10 RGB",
        OemRgbFamily::Ite8291PerKey => "Tongfang ITE 8291E RGB",
        OemRgbFamily::Ite8910Clevo => "Clevo ITE 8910 RGB",
        OemRgbFamily::LgUltraGear48 => "LG UltraGear Sphere Lighting",
        OemRgbFamily::AsusRogMonitor => "ASUS ROG Monitor RGB",
        OemRgbFamily::LianLiSlInf => "Lian Li SL-Infinity RGB",
        OemRgbFamily::EneK5130I2cHid => "Acer ENE KB5130 RGB",
        OemRgbFamily::MsiSteelSeriesPerKey => "MSI SteelSeries Per-Key RGB",
        OemRgbFamily::EvisionPerKey => "EVision Per-Key RGB",
        OemRgbFamily::HyperXAlloy => "HyperX Alloy RGB",
        OemRgbFamily::AsusAura => "ASUS Aura RGB",
        OemRgbFamily::RoyalKludge => "Royal Kludge RGB",
    }
}

/// Whether `family` represents a keyboard surface rather than a monitor, hub, or chassis strip.
#[must_use]
pub const fn family_is_keyboard(family: OemRgbFamily) -> bool {
    !matches!(
        family,
        OemRgbFamily::LgUltraGear48
            | OemRgbFamily::AsusRogMonitor
            | OemRgbFamily::LianLiSlInf
            | OemRgbFamily::AlienFxElc
    )
}

/// Shared shape + Report-ID predicate for all 16 RAM-only OEM RGB families.
///
/// Called by both [`match_oem_rgb_collection`] (`HidDeviceInfo`) and
/// `router::classify_candidate` / `router::open_live_backend` (`CandidateEndpoint`) so
/// discovery, CLI lighting, and the OpenRGB/Chroma bridge can never diverge on which
/// sibling collection carries the real RGB pipe.
#[must_use]
pub fn match_oem_rgb_shape<F, O>(
    vid: u16,
    pid: u16,
    usage_page: u16,
    usage: u16,
    feature_len: u16,
    supports_feature: F,
    supports_output: O,
) -> Option<OemRgbFamily>
where
    F: Fn(u8, u16) -> bool,
    O: Fn(u8, u16) -> bool,
{
    if usage_page < 0xFF00 {
        return None;
    }
    let family = classify_oem_rgb_descriptor(vid, pid, usage_page, usize::from(feature_len))?;
    let ok = match family {
        OemRgbFamily::AlienFxElc => supports_output(0x03, 33),
        OemRgbFamily::LenovoLegion4Zone => supports_feature(0xCC, 33),
        OemRgbFamily::LenovoLegion24Zone => supports_feature(0x04, 51),
        OemRgbFamily::LenovoLegion7 => supports_feature(0x07, 192),
        OemRgbFamily::LenovoSpectrumGen10 => supports_feature(0x07, 960),
        OemRgbFamily::Ite8291PerKey => supports_feature(0x00, 9) && supports_output(0x00, 65),
        OemRgbFamily::Ite8910Clevo => supports_feature(0xCC, 6),
        OemRgbFamily::LianLiSlInf => supports_output(0xE0, 353),
        OemRgbFamily::LgUltraGear48 => supports_output(0x00, 65),
        OemRgbFamily::AsusRogMonitor => supports_output(0xEC, 65),
        OemRgbFamily::HyperXAlloy => supports_output(0x00, 65),
        OemRgbFamily::EvisionPerKey => supports_output(0x04, 64),
        OemRgbFamily::EneK5130I2cHid => supports_feature(0xA4, 11),
        OemRgbFamily::MsiSteelSeriesPerKey => supports_feature(0x0E, 64),
        // Verified on real Windows hardware (ROG Strix G10CE 0B05:1866, 2026-12-29):
        // UP=0xFF31 U=0x0076 is Report ID 0x5A and U=0x0080 is Report ID 0x5E; only U=0x0079
        // carries the 0x5D Aura RGB feature report (HidD_SetFeature rejects 0x5D on 0x5A/0x5E with err=87).
        OemRgbFamily::AsusAura => {
            usage_page == 0xFF31 && usage == 0x0079 && supports_feature(0x5D, 64)
        }
        OemRgbFamily::RoyalKludge => supports_feature(0x0A, 65),
    };
    ok.then_some(family)
}

/// Match an enumerated vendor HID collection capable of carrying the family's RAM-only RGB frames.
///
/// Checks both report direction/length and, when the OS descriptor provides per-ID maps
/// (`feature_reports` / `output_reports`), the exact Report ID each encoder writes so decoy
/// sibling collections sharing the same `path_instance()` can never shadow the real RGB pipe.
#[must_use]
pub fn match_oem_rgb_collection(hid: &crate::transport::HidDeviceInfo) -> Option<OemRgbFamily> {
    match_oem_rgb_shape(
        hid.vid,
        hid.pid,
        hid.usage_page,
        hid.usage,
        hid.feature_len,
        |id, min_len| hid.supports_feature_report(id, min_len),
        |id, min_len| hid.supports_output_report(id, min_len),
    )
}

impl OemKeyboardRgbBackend {
    /// Physical zone geometry for spatial canvas resampling.
    #[must_use]
    pub const fn zone_geometry(&self) -> crate::facet::ZoneGeometry {
        family_zone_geometry(self.family)
    }
}

impl crate::facet::CapabilityBackend for OemKeyboardRgbBackend {
    fn describe(&self) -> crate::facet::HardwareDescriptor {
        crate::facet::HardwareDescriptor {
            dialect: "oem-keyboard-rgb",
            name: self.name.clone(),
            capabilities: vec!["lighting-rgb", "ram-only"],
            zones: vec![self.zone_geometry()],
        }
    }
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

    #[test]
    fn apex_laptop_codecs_and_safety_guards_match_verified_specs() {
        // ASUS Aura N-Key activated in classify_oem_rgb + descriptor fallback
        assert_eq!(classify_oem_rgb(VID_ASUS_AURA, 0x19B6), Some(OemRgbFamily::AsusAura));
        assert_eq!(classify_oem_rgb(VID_ASUS_AURA, 0x1B4C), Some(OemRgbFamily::AsusAura));
        assert_eq!(
            classify_oem_rgb_descriptor(VID_ASUS_AURA, 0x9999, 0xFF31, 64),
            Some(OemRgbFamily::AsusAura)
        );
        let init = encode_asus_aura_direct_init(true);
        assert_eq!(&init[0..3], &[0x5D, 0xBC, 0x01]);
        let z4 = encode_asus_aura_4zone_direct([[1, 2, 3], [4, 5, 6], [7, 8, 9], [10, 11, 12]]);
        assert_eq!(&z4[0..5], &[0x5D, 0xBC, 0x01, 0x01, 0x04]);
        assert_eq!(&z4[9..21], &[1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12]);

        // Lenovo ITE 4-zone, 24-zone, Gen-10 Spectrum + descriptor auto-detection
        assert_eq!(classify_oem_rgb(VID_ITE_LEGION, 0xC955), Some(OemRgbFamily::LenovoLegion4Zone));
        assert_eq!(classify_oem_rgb(VID_ITE_LEGION, 0xC195), Some(OemRgbFamily::LenovoLegion24Zone));
        assert_eq!(classify_oem_rgb(VID_ITE_LEGION, 0xC197), Some(OemRgbFamily::LenovoSpectrumGen10));
        assert_eq!(
            classify_oem_rgb_descriptor(VID_ITE_LEGION, 0xC999, 0xFF89, 51),
            Some(OemRgbFamily::LenovoLegion24Zone)
        );
        let z24 = [[0x11, 0x22, 0x33]; 24];
        let pkts24 = encode_legion_24zone_frames(&z24);
        assert_eq!(pkts24[0][2], 0x00);
        assert_eq!(pkts24[1][2], 0x00);
        assert_eq!(pkts24[2][2], 0x01); // commit on 3rd packet
        assert_eq!(&pkts24[0][19..23], &[0x11, 0x22, 0x33, 0x01]);

        let gen10 = encode_legion_gen10_direct_frame(&[(0x0001, [255, 0, 128]), (0x0002, [0, 255, 64])]);
        assert_eq!(&gen10[0..4], &[0x07, 0xA1, 0xC0, 0x03]); // 0x03C0 = 960B header
        assert_eq!(&gen10[4..9], &[0x01, 0x00, 255, 0, 128]);

        // Tongfang / Mechrevo / XMG / TUXEDO IT8291E rev 0.03
        assert_eq!(classify_oem_rgb(VID_ITE_LEGION, 0xCE00), Some(OemRgbFamily::Ite8291PerKey));
        let eff = encode_ite8291_set_effect(true, 0x33, 11, 80);
        assert_eq!(eff[4], 10); // speed 11 clamped to safe max 10
        assert_eq!(eff[5], 50); // brightness clamped to 50
        assert_eq!(eff[8], 0);  // save = 0 (volatile RAM)
        let row = encode_ite8291_row_frame(&[[0xAA, 0xBB, 0xCC]]);
        assert_eq!(row[1], 0xCC);  // Blue planar offset 1
        assert_eq!(row[22], 0xBB); // Green planar offset 22
        assert_eq!(row[43], 0xAA); // Red planar offset 43

        // Acer ENE KB5130 I2C-HID safety guard on target 0x65
        assert_eq!(classify_oem_rgb(VID_ENE_I2C, PID_ENE_K5130), Some(OemRgbFamily::EneK5130I2cHid));
        assert!(encode_ene_k5130_set_lighting(0x65, 0x07, 100, [255, 0, 0], 1).is_none());
        let ene = encode_ene_k5130_set_lighting(0x21, 0x02, 100, [10, 20, 30], 0x000F);
        assert_eq!(ene, Some([0xA4, 0x21, 0x02, 100, 0x00, 0x00, 10, 20, 30, 0x0F, 0x00]));

        // MSI SteelSeries per-key uses 0x0E volatile only (never 0x0B)
        assert_eq!(classify_oem_rgb(VID_MSI_STEELSERIES, 0x113A), Some(OemRgbFamily::MsiSteelSeriesPerKey));
        let msi = encode_msi_steelseries_per_key_0e(0, &[(0x1E, [255, 128, 0])]);
        assert_eq!(msi[0], 0x0E);
        assert_eq!(msi[13], 0x01); // steady mode
        assert_eq!(msi[15], 0x1E); // keycode
    }

    #[test]
    fn lg_ultragear_48_ite8910_and_legion7_gen6_codecs_match_verified_specs() {
        assert_eq!(
            classify_oem_rgb(VID_LG_ULTRAGEAR, PID_LG_ULTRAGEAR_SPHERE2),
            Some(OemRgbFamily::LgUltraGear48)
        );
        let mode = encode_lg_ultragear_set_mode(8);
        assert_eq!(mode, [0x53, 0x43, 0xC7, 0x02, 0x02, 0x00, 8, 8 ^ 0xD7, 0x45, 0x44]);
        let chunks = encode_lg_ultragear_video_leds(&[[0x11, 0x22, 0x33]; 48]);
        assert_eq!(chunks[0][0], 0x00); // Explicit unnumbered Report ID
        assert_eq!(chunks[1][0], 0x00);
        assert_eq!(chunks[2][0], 0x00);
        assert_eq!(&chunks[0][1..7], &[0x53, 0x43, 0xC1, 0x02, 0x91, 0x00]);
        assert_eq!(&chunks[0][7..10], &[0x11, 0x22, 0x33]);
        // Stream bytes 150..153 ('B','E','D') -> chunk[2] offsets 23..26 after Report ID
        assert_eq!(&chunks[2][23..26], &[0x42, 0x45, 0x44]);

        assert_eq!(
            classify_oem_rgb(VID_ITE_LEGION, PID_ITE8910_CLEVO),
            Some(OemRgbFamily::Ite8910Clevo)
        );
        assert_eq!(
            classify_oem_rgb_descriptor(VID_ITE_LEGION, 0x9999, 0xFF89, 6),
            Some(OemRgbFamily::Ite8910Clevo)
        );
        assert_eq!(encode_ite8910_brightness(0x80), [0xCC, 0x09, 0x80, 0, 0, 0]);
        assert_eq!(encode_ite8910_color([10, 20, 30]), [0xCC, 0x0A, 0xAA, 10, 20, 30]);

        let l7 = encode_legion7_zone_frame(0, &[(0x01, [255, 0, 128])]);
        assert_eq!(&l7[0..8], &[0x07, 0xA0, 1, 0x00, 0x01, 255, 0, 128]);
    }

    #[test]
    fn wave4_asus_monitor_lianli_thermal_rbg_and_nzxt_grb_codecs_match_specs() {
        // ASUS ROG Swift OLED monitor (65B 0xEC)
        assert_eq!(classify_oem_rgb(VID_ASUS_AURA, 0x1B2B), Some(OemRgbFamily::AsusRogMonitor));
        let mon = encode_asus_monitor_direct_rgb(&[[10, 20, 30], [40, 50, 60]]);
        assert_eq!(&mon[0..11], &[0xEC, 0x40, 0x84, 0x00, 2, 10, 20, 30, 40, 50, 60]);

        // Lian Li SL-Infinity: thermal clamp (R+G+B <= 460) + R, B, G wire order
        assert_eq!(classify_oem_rgb(VID_ENE_I2C, 0xA102), Some(OemRgbFamily::LianLiSlInf));
        let clamped = clamp_lianli_rgb_thermal([255, 255, 255]);
        assert!(u32::from(clamped[0]) + u32::from(clamped[1]) + u32::from(clamped[2]) <= 460);
        let ll = encode_lianli_slinf_color_frame(2, &[[100, 150, 200]]);
        assert_eq!(&ll[0..5], &[0xE0, 0x32, 100, 200, 150]); // R, B, G!

        // NZXT Hue 2 / Kraken Elite: G, R, B wire order + 20-LED split across 0x22 0x10 & 0x22 0x11
        assert!(crate::argb_ecosystem::is_nzxt_hue2_controller(VID_NZXT_HUE2, 0x3012));
        assert!(crate::argb_ecosystem::is_nzxt_hue2_controller(VID_NZXT_HUE2, 0x2012));
        let leds24 = [[10, 20, 30]; 24];
        let (p1, p2, apply) = encode_nzxt_hue2_direct_frames(0x01, &leds24);
        assert_eq!(&p1[0..7], &[0x22, 0x10, 0x01, 0x00, 20, 10, 30]); // G, R, B!
        let pkt2 = p2.unwrap();
        assert_eq!(&pkt2[0..7], &[0x22, 0x11, 0x01, 0x00, 20, 10, 30]);
        assert_eq!(&apply[0..8], &[0x22, 0xA0, 0x01, 0x00, 0x01, 0x00, 0x00, 0x28]);
    }

    #[test]
    fn stateful_init_once_and_mock_transport_wire_verification() {
        use std::sync::{Arc, Mutex};
        struct WireRecorder {
            features: Arc<Mutex<Vec<Vec<u8>>>>,
            outputs: Arc<Mutex<Vec<Vec<u8>>>>,
        }
        impl crate::transport::Transport for WireRecorder {
            fn set_feature(&self, data: &[u8]) -> anyhow::Result<()> {
                self.features.lock().unwrap().push(data.to_vec());
                Ok(())
            }
            fn get_feature(&self, _buf: &mut [u8]) -> anyhow::Result<usize> {
                Ok(0)
            }
            fn write_output(&self, data: &[u8]) -> anyhow::Result<()> {
                self.outputs.lock().unwrap().push(data.to_vec());
                Ok(())
            }
            fn read_input(&self, _buf: &mut [u8], _timeout_ms: u32) -> anyhow::Result<usize> {
                Ok(0)
            }
        }

        let policy = crate::ambient_workplace::WorkplacePolicy::default();

        // Volatile OEM RGB works without an env opt-in, while still honoring workplace policy.
        let mut blocked_policy = policy.clone();
        blocked_policy.allow_lighting = false;
        let feats_blocked = Arc::new(Mutex::new(Vec::new()));
        let outs_blocked = Arc::new(Mutex::new(Vec::new()));
        let mon_blocked = OemKeyboardRgbBackend::new(
            Some("PG32UCDM".into()),
            VID_ASUS_AURA,
            OemRgbFamily::AsusRogMonitor,
            Box::new(WireRecorder { features: Arc::clone(&feats_blocked), outputs: Arc::clone(&outs_blocked) }),
        );
        assert!(mon_blocked.push_rgb_frame_with_policy(&[[255, 0, 0]], &blocked_policy).is_err());
        assert!(outs_blocked.lock().unwrap().is_empty());

        // 1. ASUS ROG Monitor: init (0xEC 0x35) emitted ONCE across 3 frames
        let feats = Arc::new(Mutex::new(Vec::new()));
        let outs = Arc::new(Mutex::new(Vec::new()));
        let mon = OemKeyboardRgbBackend::new(
            Some("PG32UCDM".into()),
            VID_ASUS_AURA,
            OemRgbFamily::AsusRogMonitor,
            Box::new(WireRecorder { features: Arc::clone(&feats), outputs: Arc::clone(&outs) }),
        );
        mon.push_rgb_frame_with_policy(&[[255, 0, 0]], &policy).unwrap();
        mon.push_rgb_frame_with_policy(&[[0, 255, 0]], &policy).unwrap();
        mon.push_rgb_frame_with_policy(&[[0, 0, 255]], &policy).unwrap();
        let o = outs.lock().unwrap();
        // Frame 1: init + direct (2 pkts); Frame 2: direct (1 pkt); Frame 3: direct (1 pkt) = 4 total
        assert_eq!(o.len(), 4);
        assert_eq!(o[0][1], 0x35);
        assert_eq!(o[1][1], 0x40);
        assert_eq!(o[2][1], 0x40);
        assert_eq!(o[3][1], 0x40);

        // 2. Lenovo Gen-10 init-once sends 0x07 0xD0 enable ONCE, and blackout restores firmware (0x07 0xD0 disable)
        let l10_feats = Arc::new(Mutex::new(Vec::new()));
        let l10 = OemKeyboardRgbBackend::new(
            Some("Legion Gen 10".into()),
            VID_ITE_LEGION,
            OemRgbFamily::LenovoSpectrumGen10,
            Box::new(WireRecorder {
                features: Arc::clone(&l10_feats),
                outputs: Arc::new(Mutex::new(Vec::new())),
            }),
        );
        l10.push_rgb_frame_with_policy(&[[255, 0, 0]], &policy).unwrap();
        l10.push_rgb_frame_with_policy(&[[0, 255, 0]], &policy).unwrap();
        l10.blackout_with_policy(&policy).unwrap();
        let lf = l10_feats.lock().unwrap();
        assert_eq!(lf.len(), 4);
        assert_eq!(&lf[0][0..5], &[0x07, 0xD0, 0xC0, 0x03, 0x01]); // direct enable once
        assert_eq!(&lf[1][0..4], &[0x07, 0xA1, 0xC0, 0x03]); // frame 1
        assert_eq!(&lf[2][0..4], &[0x07, 0xA1, 0xC0, 0x03]); // frame 2
        assert_eq!(&lf[3][0..5], &[0x07, 0xD0, 0xC0, 0x03, 0x02]); // blackout restores firmware

        // 3. LG UltraGear emits 3 x 65B packets all prefixed with explicit 0x00 Report ID
        let lg_outs = Arc::new(Mutex::new(Vec::new()));
        let lg = OemKeyboardRgbBackend::new(
            Some("UltraGear".into()),
            VID_LG_ULTRAGEAR,
            OemRgbFamily::LgUltraGear48,
            Box::new(WireRecorder {
                features: Arc::new(Mutex::new(Vec::new())),
                outputs: Arc::clone(&lg_outs),
            }),
        );
        lg.push_rgb_frame_with_policy(&[[10, 20, 30]], &policy).unwrap();
        let lo = lg_outs.lock().unwrap();
        assert_eq!(lo.len(), 3);
        assert!(lo.iter().all(|p| p.len() == 65 && p[0] == 0x00));
    }

    #[test]
    fn match_oem_rgb_collection_checks_exact_output_lengths() {
        let mk = |vid, pid, usage_page, feature_len, output_len| crate::transport::HidDeviceInfo {
            vid,
            pid,
            usage_page,
            usage: 0x01,
            feature_len,
            input_len: 0,
            output_len,
            input_reports: std::collections::BTreeMap::new(),
            output_reports: std::collections::BTreeMap::new(),
            feature_reports: std::collections::BTreeMap::new(),
            path: crate::transport::DevicePath::from_str_for_tests(r"\\?\hid#test#a#{g}"),
            product: String::new(),
        };
        assert_eq!(match_oem_rgb_collection(&mk(VID_ENE_I2C, 0xA102, 0xFF00, 0, 64)), None);
        assert_eq!(match_oem_rgb_collection(&mk(VID_ENE_I2C, 0xA102, 0xFF00, 0, 353)), Some(OemRgbFamily::LianLiSlInf));
        assert_eq!(match_oem_rgb_collection(&mk(VID_LG_ULTRAGEAR, PID_LG_ULTRAGEAR_SPHERE2, 0xFF00, 0, 64)), None);
        assert_eq!(match_oem_rgb_collection(&mk(VID_LG_ULTRAGEAR, PID_LG_ULTRAGEAR_SPHERE2, 0xFF00, 0, 65)), Some(OemRgbFamily::LgUltraGear48));
        assert_eq!(match_oem_rgb_collection(&mk(VID_ASUS_AURA, 0x1B2B, 0xFF72, 0, 64)), None);
        assert_eq!(match_oem_rgb_collection(&mk(VID_ASUS_AURA, 0x1B2B, 0xFF72, 0, 65)), Some(OemRgbFamily::AsusRogMonitor));
        assert_eq!(match_oem_rgb_collection(&mk(VID_KINGSTON_HYPERX, 0x16E5, 0xFF00, 0, 64)), None);
        assert_eq!(match_oem_rgb_collection(&mk(VID_KINGSTON_HYPERX, 0x16E5, 0xFF00, 0, 65)), Some(OemRgbFamily::HyperXAlloy));

        // ASUS 0xFF31 splits 0x5A (U=0x0076), 0x5D (U=0x0079, Aura RGB), and 0x5E (U=0x0080).
        let mut aura_5a = mk(VID_ASUS_AURA, 0x1866, 0xFF31, 64, 0);
        aura_5a.usage = 0x0076;
        assert_eq!(match_oem_rgb_collection(&aura_5a), None);
        let mut aura_5e = mk(VID_ASUS_AURA, 0x1866, 0xFF31, 64, 0);
        aura_5e.usage = 0x0080;
        assert_eq!(match_oem_rgb_collection(&aura_5e), None);
        let mut aura_5d = mk(VID_ASUS_AURA, 0x1866, 0xFF31, 64, 0);
        aura_5d.usage = 0x0079;
        assert_eq!(match_oem_rgb_collection(&aura_5d), Some(OemRgbFamily::AsusAura));

        // Even with U=0x0079, a collection that only declares Report ID 0x5A must be rejected.
        let mut aura_wrong_rid = aura_5d;
        aura_wrong_rid.feature_reports.insert(0x5A, 64);
        assert_eq!(match_oem_rgb_collection(&aura_wrong_rid), None);
    }

    #[test]
    fn all_16_oem_families_reject_wrong_report_id_decoys_and_match_real_pipe() {
        type Spec = (OemRgbFamily, u16, u16, u16, u16, Option<(u8, u16)>, Option<(u8, u16)>);
        let specs: &[Spec] = &[
            (OemRgbFamily::AlienFxElc, VID_ALIENFX, PID_ALIENFX_ELC_A, 0xFF00, 0x0001, None, Some((0x03, 33))),
            (OemRgbFamily::LenovoLegion4Zone, VID_ITE_LEGION, PID_LEGION_4ZONE, 0xFF89, 0x00CC, Some((0xCC, 33)), None),
            (OemRgbFamily::LenovoLegion24Zone, VID_ITE_LEGION, 0xC195, 0xFF89, 0x0001, Some((0x04, 51)), None),
            (OemRgbFamily::LenovoLegion7, VID_ITE_LEGION, PID_LEGION_7, 0xFF89, 0x0001, Some((0x07, 192)), None),
            (OemRgbFamily::LenovoSpectrumGen10, VID_ITE_LEGION, 0xC197, 0xFF89, 0x0001, Some((0x07, 960)), None),
            (OemRgbFamily::Ite8291PerKey, VID_ITE_LEGION, 0xCE00, 0xFF89, 0x0001, Some((0x00, 9)), Some((0x00, 65))),
            (OemRgbFamily::Ite8910Clevo, VID_ITE_LEGION, PID_ITE8910_CLEVO, 0xFF89, 0x0001, Some((0xCC, 6)), None),
            (OemRgbFamily::LgUltraGear48, VID_LG_ULTRAGEAR, PID_LG_ULTRAGEAR_SPHERE2, 0xFF00, 0x0001, None, Some((0x00, 65))),
            (OemRgbFamily::AsusRogMonitor, VID_ASUS_AURA, 0x1B2B, 0xFF72, 0x00A1, None, Some((0xEC, 65))),
            (OemRgbFamily::LianLiSlInf, VID_ENE_I2C, 0xA102, 0xFF00, 0x0001, None, Some((0xE0, 353))),
            (OemRgbFamily::EneK5130I2cHid, VID_ENE_I2C, PID_ENE_K5130, 0xFF5A, 0x0001, Some((0xA4, 11)), None),
            (OemRgbFamily::MsiSteelSeriesPerKey, VID_MSI_STEELSERIES, 0x113A, 0xFF00, 0x0001, Some((0x0E, 64)), None),
            (OemRgbFamily::EvisionPerKey, VID_EVISION, 0x5004, 0xFF00, 0x0001, None, Some((0x04, 64))),
            (OemRgbFamily::HyperXAlloy, VID_KINGSTON_HYPERX, 0x16E5, 0xFF00, 0x0001, None, Some((0x00, 65))),
            (OemRgbFamily::AsusAura, VID_ASUS_AURA, 0x1866, 0xFF31, 0x0079, Some((0x5D, 64)), None),
            (OemRgbFamily::RoyalKludge, VID_SINOWEALTH_RK, 0x0049, 0xFF00, 0x0001, Some((0x0A, 65)), None),
        ];
        assert_eq!(specs.len(), 16);

        for &(family, vid, pid, usage_page, usage, feat, out) in specs {
            let mut real = crate::transport::HidDeviceInfo {
                vid,
                pid,
                usage_page,
                usage,
                feature_len: feat.map_or(0, |(_, l)| l),
                input_len: 0,
                output_len: out.map_or(0, |(_, l)| l),
                input_reports: std::collections::BTreeMap::new(),
                output_reports: out.into_iter().collect(),
                feature_reports: feat.into_iter().collect(),
                path: crate::transport::DevicePath::from_str_for_tests(r"\\?\hid#real#a#{g}"),
                product: String::new(),
            };
            assert_eq!(match_oem_rgb_collection(&real), Some(family), "{family:?} real pipe");

            // Decoy 1: wrong Report ID (same usage_page, usage, and length) must never match.
            let mut wrong_id = crate::transport::HidDeviceInfo {
                vid,
                pid,
                usage_page,
                usage,
                feature_len: real.feature_len,
                input_len: 0,
                output_len: real.output_len,
                input_reports: std::collections::BTreeMap::new(),
                output_reports: out.map(|(id, l)| (id ^ 0x55, l)).into_iter().collect(),
                feature_reports: feat.map(|(id, l)| (id ^ 0x55, l)).into_iter().collect(),
                path: crate::transport::DevicePath::from_str_for_tests(r"\\?\hid#decoy#a#{g}"),
                product: String::new(),
            };
            assert_eq!(match_oem_rgb_collection(&wrong_id), None, "{family:?} wrong Report ID decoy");

            // Decoy 2: short length (-1 byte) must never match.
            if let Some((id, l)) = feat {
                wrong_id.feature_reports.clear();
                wrong_id.feature_reports.insert(id, l - 1);
                wrong_id.feature_len = l - 1;
            }
            if let Some((id, l)) = out {
                wrong_id.output_reports.clear();
                wrong_id.output_reports.insert(id, l - 1);
                wrong_id.output_len = l - 1;
            }
            assert_eq!(match_oem_rgb_collection(&wrong_id), None, "{family:?} short-report decoy");

            // Decoy 3: non-vendor usage page (keyboard 0x01) must never match.
            real.usage_page = 0x0001;
            assert_eq!(match_oem_rgb_collection(&real), None, "{family:?} generic page decoy");
        }
    }
}
