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

/// Encode an ASUS ROG Aura volatile RAM apply packet (`0x5D 0xB5`).
#[must_use]
pub const fn encode_asus_aura_apply() -> [u8; 65] {
    let mut pkt = [0u8; 65];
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

/// Recognized OEM / budget Amazon keyboard RGB controller family.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OemRgbFamily {
    AlienFxElc,
    LenovoLegion4Zone,
    LenovoLegion7,
    EvisionPerKey,
    HyperXAlloy,
    AsusAura,
    RoyalKludge,
}

/// Classify a `(vid, pid)` pair into an OEM/budget keyboard RGB family if known.
#[must_use]
pub const fn classify_oem_rgb(vid: u16, pid: u16) -> Option<OemRgbFamily> {
    if is_alienfx_elc(vid, pid) {
        return Some(OemRgbFamily::AlienFxElc);
    }
    if vid == VID_ITE_LEGION {
        return match pid {
            PID_LEGION_4ZONE => Some(OemRgbFamily::LenovoLegion4Zone),
            PID_LEGION_7 | PID_LEGION_7S => Some(OemRgbFamily::LenovoLegion7),
            _ => None,
        };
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

/// Unified policy-gated [`crate::facet::CapabilityBackend`] for OEM & budget Amazon keyboard RGB.
pub struct OemKeyboardRgbBackend {
    pub name: Option<String>,
    pub vid: u16,
    pub family: OemRgbFamily,
    transport: Box<dyn crate::transport::Transport>,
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
        }
    }

    /// Push a volatile RAM-only RGB frame using a pre-loaded policy (zero heap allocations
    /// across all 7 OEM RGB families).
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

    /// Explicit `[0, 0, 0]` blackout (allowed even when workplace policy revokes lighting;
    /// still enforces VID allowlist).
    pub fn blackout(&self) -> anyhow::Result<()> {
        let policy = crate::ambient_workplace::active_workplace_policy_arc();
        self.push_rgb_inner(&[[0, 0, 0]], &policy, true)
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
                let mean = crate::universal_bridge::mean_rgb(pixels);
                let z = (mean[0], mean[1], mean[2]);
                let pkt = encode_legion_4zone_static([z, z, z, z], 2);
                self.transport.set_feature(&pkt)?;
            }
            OemRgbFamily::LenovoLegion7 => {
                let mut pkt = [0u8; 192];
                pkt[0] = LEGION7_RAM_HOST_PREFIX[0];
                pkt[1] = LEGION7_RAM_HOST_PREFIX[1];
                let take = pixels.len().min(46);
                pkt[2] = take as u8;
                for (i, &[r, g, b]) in pixels.iter().take(take).enumerate() {
                    let off = 4 + i * 4;
                    pkt[off] = i as u8;
                    pkt[off + 1] = r;
                    pkt[off + 2] = g;
                    pkt[off + 3] = b;
                }
                self.transport.set_feature(&pkt)?;
            }
            OemRgbFamily::EvisionPerKey => {
                for_each_evision_per_key_frame(pixels, |pkt| self.transport.write_output(pkt))?;
            }
            OemRgbFamily::HyperXAlloy => {
                for pkt in encode_hyperx_alloy_direct_frames(pixels) {
                    self.transport.write_output(&pkt)?;
                }
            }
            OemRgbFamily::AsusAura => {
                let mean = crate::universal_bridge::mean_rgb(pixels);
                let pkt = encode_asus_aura_direct_rgb(0, mean);
                self.transport.set_feature(&pkt)?;
                let apply = encode_asus_aura_apply();
                self.transport.set_feature(&apply)?;
            }
            OemRgbFamily::RoyalKludge => {
                for_each_rk_per_key_rgb_packet(pixels, |pkt| self.transport.set_feature(pkt))?;
            }
        }
        Ok(())
    }
}

impl crate::facet::CapabilityBackend for OemKeyboardRgbBackend {
    fn describe(&self) -> crate::facet::HardwareDescriptor {
        let zones = match self.family {
            OemRgbFamily::LenovoLegion4Zone => vec![crate::facet::ZoneGeometry::Linear { count: 4 }],
            OemRgbFamily::AlienFxElc | OemRgbFamily::AsusAura => {
                vec![crate::facet::ZoneGeometry::Single]
            }
            _ => vec![crate::facet::ZoneGeometry::Matrix { rows: 6, cols: 18 }],
        };
        crate::facet::HardwareDescriptor {
            dialect: "oem-keyboard-rgb",
            name: self.name.clone(),
            capabilities: vec!["lighting-rgb", "ram-only"],
            zones,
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
}
