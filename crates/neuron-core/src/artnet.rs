// SPDX-FileCopyrightText: 2026 Woflo Labs
// SPDX-License-Identifier: GPL-3.0-or-later
// Additional permission: Neuron-Woflo exception; see repository-root LICENSE.md.

//! Art-Net 4 (`ArtDmx` + `ArtSync`) DMX512-over-UDP lighting backend (port `6454`).
//!
//! Verified against Art-Net 4 Specification Rev 1.4dp (23/10/2025):
//! - **18-byte `ArtDmx` header**: `"Art-Net\0"` (8B), `OpOutput = 0x5000` (LE), `ProtVer = 14`
//!   (BE `0x00 0x0E`), `Sequence` (`0` = disabled, `1..=255` incrementing), `Physical`, 15-bit
//!   `Port-Address` (`SubUni` low 8 bits + `Net` high 7 bits, valid `1..=32767` in Rev 1.4dp),
//!   even `Length` (`2..=512` BE), followed by DMX512 slot data (up to 170 RGB pixels = 510 bytes
//!   per universe).
//! - **14-byte `ArtSync` packet**: `"Art-Net\0"`, `OpSync = 0x5200` (LE), `ProtVer = 14` (BE),
//!   `Aux1 = 0`, `Aux2 = 0` for atomic multi-universe frame latching.
//! - **Unicast mandate**: `ArtDmx` is unicast to the target node IP; never broadcasts.

use std::net::{SocketAddr, UdpSocket};
use std::sync::atomic::{AtomicU8, Ordering};

use anyhow::{bail, ensure, Result};

use crate::facet::{CapabilityBackend, HardwareDescriptor, ZoneGeometry};

/// Default Art-Net 4 UDP port (`0x1936`).
pub const ARTNET_DEFAULT_PORT: u16 = 6454;
/// Maximum RGB pixels per DMX512 universe (`170 × 3 = 510` bytes, even per Art-Net 4 spec).
pub const ARTNET_RGB_PER_UNIVERSE: usize = 170;

const ARTNET_ID: [u8; 8] = *b"Art-Net\0";
const ARTNET_OP_DMX: u16 = 0x5000;
const ARTNET_OP_SYNC: u16 = 0x5200;
const ARTNET_PROT_VER: u16 = 14;

/// Build one 18-byte-header `ArtDmx` packet for up to 512 DMX512 channel bytes.
///
/// Enforces Art-Net 4's even-length rule (`2..=512` bytes, zero-padding an odd slice by 1 byte)
/// and 15-bit `Port-Address` masking (`port_address & 0x7FFF`).
pub fn build_artdmx_packet(
    port_address: u16,
    sequence: u8,
    physical: u8,
    dmx_data: &[u8],
) -> Result<Vec<u8>> {
    ensure!(
        port_address <= 0x7FFF,
        "Art-Net 4 Port-Address must be in 0..=32767 (got {port_address})"
    );
    ensure!(
        !dmx_data.is_empty() && dmx_data.len() <= 512,
        "ArtDmx payload must be 1..=512 bytes (got {})",
        dmx_data.len()
    );
    let padded_len = if dmx_data.len() % 2 == 1 {
        (dmx_data.len() + 1).min(512)
    } else {
        dmx_data.len().max(2)
    };
    let sub_uni = (port_address & 0x00FF) as u8;
    let net = ((port_address >> 8) & 0x007F) as u8;

    let mut pkt = Vec::with_capacity(18 + padded_len);
    pkt.extend_from_slice(&ARTNET_ID);
    pkt.extend_from_slice(&ARTNET_OP_DMX.to_le_bytes());
    pkt.extend_from_slice(&ARTNET_PROT_VER.to_be_bytes());
    pkt.push(sequence);
    pkt.push(physical);
    pkt.push(sub_uni);
    pkt.push(net);
    pkt.extend_from_slice(&(padded_len as u16).to_be_bytes());
    pkt.extend_from_slice(dmx_data);
    if padded_len > dmx_data.len() {
        pkt.push(0x00);
    }
    Ok(pkt)
}

/// Build a 14-byte Art-Net 4 `ArtSync` packet (`OpSync = 0x5200` LE) to latch multi-universe frames.
#[must_use]
pub fn build_artsync_packet() -> [u8; 14] {
    let mut pkt = [0u8; 14];
    pkt[0..8].copy_from_slice(&ARTNET_ID);
    pkt[8..10].copy_from_slice(&ARTNET_OP_SYNC.to_le_bytes());
    pkt[10..12].copy_from_slice(&ARTNET_PROT_VER.to_be_bytes());
    pkt
}

/// Fragment an RGB pixel buffer across consecutive Art-Net universes (`170` RGB pixels = `510`
/// DMX channels per universe), starting at `start_port_address` (`1..=32767`).
pub fn build_artnet_rgb_packets(
    start_port_address: u16,
    sequence: u8,
    physical: u8,
    pixels: &[[u8; 3]],
) -> Result<Vec<Vec<u8>>> {
    ensure!(
        start_port_address <= 0x7FFF,
        "Art-Net 4 Port-Address must be in 0..=32767 (got {start_port_address})"
    );
    if pixels.is_empty() {
        return Ok(Vec::new());
    }
    let total_universes = pixels.len().div_ceil(ARTNET_RGB_PER_UNIVERSE);
    ensure!(
        usize::from(start_port_address) + total_universes - 1 <= 0x7FFF,
        "Art-Net frame exceeds 15-bit Port-Address limit"
    );

    let mut packets = Vec::with_capacity(total_universes);
    for (u_idx, chunk) in pixels.chunks(ARTNET_RGB_PER_UNIVERSE).enumerate() {
        let mut dmx = Vec::with_capacity(chunk.len() * 3);
        for rgb in chunk {
            dmx.extend_from_slice(rgb);
        }
        let universe = start_port_address + (u_idx as u16);
        packets.push(build_artdmx_packet(universe, sequence, physical, &dmx)?);
    }
    Ok(packets)
}

/// Art-Net 4 DMX-over-UDP lighting backend implementing Neuron's [`CapabilityBackend`] spine.
pub struct ArtNetBackend {
    pub name: String,
    pub addr: SocketAddr,
    pub start_port_address: u16,
    pub physical: u8,
    pub geometry: ZoneGeometry,
    seq: AtomicU8,
}

impl ArtNetBackend {
    pub fn try_new(
        name: impl Into<String>,
        addr: SocketAddr,
        start_port_address: u16,
        geometry: ZoneGeometry,
    ) -> Result<Self> {
        crate::ambient_workplace::validate_lan_socket_addr(addr)?;
        ensure!(
            start_port_address <= 0x7FFF,
            "Art-Net 4 Port-Address must be in 0..=32767"
        );
        Ok(Self {
            name: name.into(),
            addr,
            start_port_address,
            physical: 0,
            geometry,
            seq: AtomicU8::new(0),
        })
    }

    /// Encode and unicast an RGB frame over Art-Net 4 using a single 530-byte stack buffer
    /// (zero heap allocations per frame, emitting `ArtSync` when spanning >1 universe).
    pub fn send_frame(&self, socket: &UdpSocket, pixels: &[[u8; 3]]) -> Result<usize> {
        let policy = crate::ambient_workplace::active_workplace_policy_arc();
        self.send_frame_with_policy(socket, pixels, &policy, false)
    }

    pub(crate) fn send_frame_with_policy(
        &self,
        socket: &UdpSocket,
        pixels: &[[u8; 3]],
        policy: &crate::ambient_workplace::WorkplacePolicy,
        is_explicit_blackout: bool,
    ) -> Result<usize> {
        if !is_explicit_blackout && !policy.allow_lighting {
            anyhow::bail!("workplace policy denied Art-Net lighting write");
        }
        crate::ambient_workplace::validate_lan_socket_addr(self.addr)?;
        if pixels.is_empty() {
            return Ok(0);
        }
        let total_universes = pixels.len().div_ceil(ARTNET_RGB_PER_UNIVERSE);
        ensure!(
            usize::from(self.start_port_address) + total_universes - 1 <= 0x7FFF,
            "Art-Net frame exceeds 15-bit Port-Address limit"
        );
        let seq = self.next_seq();
        let mut pkt = [0u8; 18 + 512];
        pkt[0..8].copy_from_slice(&ARTNET_ID);
        pkt[8..10].copy_from_slice(&ARTNET_OP_DMX.to_le_bytes());
        pkt[10..12].copy_from_slice(&ARTNET_PROT_VER.to_be_bytes());
        pkt[12] = seq;
        pkt[13] = self.physical;

        let mut total = 0usize;
        for (idx, chunk) in pixels.chunks(ARTNET_RGB_PER_UNIVERSE).enumerate() {
            let port_address = self.start_port_address + idx as u16;
            let raw_len = chunk.len() * 3;
            let padded_len = if raw_len % 2 == 1 {
                (raw_len + 1).min(512)
            } else {
                raw_len.max(2)
            };
            pkt[14] = (port_address & 0x00FF) as u8;
            pkt[15] = ((port_address >> 8) & 0x007F) as u8;
            pkt[16..18].copy_from_slice(&(padded_len as u16).to_be_bytes());
            let mut off = 18;
            for &[r, g, b] in chunk {
                pkt[off] = r;
                pkt[off + 1] = g;
                pkt[off + 2] = b;
                off += 3;
            }
            if padded_len > raw_len {
                pkt[off] = 0;
                off += 1;
            }
            let sent = socket.send_to(&pkt[..off], self.addr)?;
            if sent != off {
                bail!(
                    "short Art-Net UDP send to {} (universe {}/{}): sent {sent} of {off}",
                    self.addr,
                    idx + 1,
                    total_universes,
                );
            }
            total = total.saturating_add(sent);
        }
        if total_universes > 1 {
            let sync = build_artsync_packet();
            let sent = socket.send_to(&sync, self.addr)?;
            if sent != sync.len() {
                bail!(
                    "short Art-Net ArtSync UDP send to {}: sent {sent} of {}",
                    self.addr,
                    sync.len()
                );
            }
            total = total.saturating_add(sent);
        }
        Ok(total)
    }

    /// Strictly cycle Art-Net sequence `1..=255` (never `0` which disables sequencing).
    fn next_seq(&self) -> u8 {
        let mut cur = self.seq.load(Ordering::Relaxed);
        loop {
            let next = if cur == 0 || cur == 255 { 1 } else { cur + 1 };
            match self.seq.compare_exchange_weak(cur, next, Ordering::Relaxed, Ordering::Relaxed) {
                Ok(_) => return next,
                Err(actual) => cur = actual,
            }
        }
    }
}

impl CapabilityBackend for ArtNetBackend {
    fn describe(&self) -> HardwareDescriptor {
        HardwareDescriptor {
            dialect: "artnet4",
            name: Some(self.name.clone()),
            capabilities: vec!["lighting", "dmx"],
            zones: vec![self.geometry.clone()],
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn artdmx_header_even_padding_and_multi_universe_sync() -> Result<()> {
        // 171 RGB pixels -> universe 1 (170 px = 510B) + universe 2 (1 px = 3B -> padded to 4B!)
        let pixels = vec![[10u8, 20, 30]; 171];
        let pkts = build_artnet_rgb_packets(1, 7, 0, &pixels)?;
        assert_eq!(pkts.len(), 2);
        assert_eq!(&pkts[0][0..8], b"Art-Net\0");
        assert_eq!(&pkts[0][8..10], &[0x00, 0x50]); // OpOutput 0x5000 LE
        assert_eq!(&pkts[0][10..12], &[0x00, 0x0E]); // ProtVer 14 BE
        assert_eq!(pkts[0][12], 7); // Sequence
        assert_eq!(&pkts[0][14..16], &[0x01, 0x00]); // Universe 1
        assert_eq!(&pkts[0][16..18], &510u16.to_be_bytes());
        assert_eq!(pkts[0].len(), 18 + 510);

        // Universe 2: 3 bytes padded to even 4 bytes
        assert_eq!(&pkts[1][14..16], &[0x02, 0x00]);
        assert_eq!(&pkts[1][16..18], &4u16.to_be_bytes());
        assert_eq!(pkts[1].len(), 18 + 4);
        assert_eq!(pkts[1][21], 0x00);

        let sync = build_artsync_packet();
        assert_eq!(&sync[8..10], &[0x00, 0x52]); // OpSync 0x5200 LE
        Ok(())
    }

    #[test]
    fn artnet_loopback_udp_roundtrip_and_port_address_validation() -> Result<()> {
        assert!(ArtNetBackend::try_new("Universe0", "127.0.0.1:6454".parse()?, 0, ZoneGeometry::Single).is_ok());
        assert!(ArtNetBackend::try_new("OutOfRange", "127.0.0.1:6454".parse()?, 0x8000, ZoneGeometry::Single).is_err());
        assert!(ArtNetBackend::try_new("PublicIp", "8.8.8.8:6454".parse()?, 0, ZoneGeometry::Single).is_err());

        let rx = UdpSocket::bind("127.0.0.1:0")?;
        let dst = rx.local_addr()?;
        let tx = UdpSocket::bind("127.0.0.1:0")?;
        let backend = ArtNetBackend::try_new("Stage Bar", dst, 1, ZoneGeometry::Linear { count: 2 })?;
        let sent = backend.send_frame(&tx, &[[255, 0, 0], [0, 0, 255]])?;
        assert_eq!(sent, 18 + 6);

        let mut buf = [0u8; 64];
        let (n, _) = rx.recv_from(&mut buf)?;
        assert_eq!(n, 24);
        assert_eq!(&buf[0..8], b"Art-Net\0");
        assert_eq!(&buf[18..24], &[255, 0, 0, 0, 0, 255]);
        Ok(())
    }
}
