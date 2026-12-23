// SPDX-FileCopyrightText: 2026 Woflo Labs
// SPDX-License-Identifier: GPL-3.0-or-later
// Additional permission: Neuron-Woflo exception; see repository-root LICENSE.md.

//! Zero-cloud LAN lighting sink for WLED devices via DDP (port `4048`) and UDP Realtime DRGB
//! (port `21324`).
//!
//! Maps directly onto Neuron's [`ZoneGeometry`] and [`CapabilityBackend`] spine for 30–50+ FPS
//! desk strips and 2D LED matrices with zero vendor SDKs, zero cloud pairing, and zero new crates.
//!
//! Safety invariant: WLED's `udp.cpp` maps DRGB `timeout == 255` (`255001 ms`) to `UINT32_MAX`,
//! permanently locking out WLED's web UI until manually cleared or rebooted. This encoder strictly
//! clamps live DRGB timeouts to `1..=254` seconds (and exposes an explicit `build_drgb_release`
//! packet with `timeout == 0` to hand control back to WLED cleanly).

use std::net::{SocketAddr, UdpSocket};
use std::sync::atomic::{AtomicU8, Ordering};

use anyhow::{bail, Result};

use crate::facet::{CapabilityBackend, HardwareDescriptor, ZoneGeometry};

/// Default UDP port for Distributed Display Protocol (DDP).
pub const DDP_DEFAULT_PORT: u16 = 4048;
/// Default UDP port for WLED Realtime (DRGB / WARLS / DNRGB).
pub const WLED_UDP_DEFAULT_PORT: u16 = 21324;

/// Maximum RGB payload bytes per DDP datagram (`480` RGB LEDs × 3 bytes).
pub const DDP_MAX_DATALEN: usize = 480 * 3;
/// Hard per-frame DDP LED cap preventing giant allocation bombs.
pub const MAX_DDP_LEDS: usize = 65_536;
/// Maximum RGB LEDs in a single WLED DRGB datagram (`2 + 490*3 = 1472` bytes).
pub const WLED_DRGB_MAX_LEDS: usize = 490;

const DDP_FLAGS1_VER1: u8 = 0x40;
const DDP_FLAGS1_PUSH: u8 = 0x01;
/// Standard 8-bit-per-channel RGB (`C=0, R=0, TTT=001 [RGB], SSS=011 [8-bit]` = `0x0B`).
const DDP_TYPE_RGB_8BIT: u8 = 0x0B;
const DDP_ID_DISPLAY: u8 = 0x01;
const WLED_PROTO_DRGB: u8 = 0x02;

/// Wire transport protocol for a WLED LAN lighting target.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WledProtocol {
    /// Distributed Display Protocol (UDP `4048`, auto-chunked beyond 480 LEDs, `PUSH` frame sync).
    Ddp,
    /// WLED UDP Realtime DRGB (UDP `21324`, single packet up to 490 LEDs, safe timeout `1..=254`s).
    Drgb { timeout_secs: u8 },
}

/// Build one or more DDP datagrams for an RGB frame (`&[[u8; 3]]`).
///
/// `seq` follows the 3waylabs DDP spec: `0` = sequence ignored, `1..=15` = active sequence counter
/// (values > 15 wrap into `1..=15`). Automatically fragments frames larger than 480 LEDs (`1440`
/// bytes) and sets `PUSH` (`0x01`) on the final packet. Returns an empty `Vec` if the byte length
/// would overflow DDP's 32-bit `offset` field.
#[must_use]
pub fn build_ddp_packets(pixels: &[[u8; 3]], seq: u8) -> Vec<Vec<u8>> {
    let seq_nibble = if seq == 0 { 0 } else { ((seq - 1) % 15) + 1 };
    let max_leds_per_pkt = DDP_MAX_DATALEN / 3;

    if pixels.is_empty() {
        let header = [
            DDP_FLAGS1_VER1 | DDP_FLAGS1_PUSH,
            seq_nibble,
            DDP_TYPE_RGB_8BIT,
            DDP_ID_DISPLAY,
            0, 0, 0, 0,
            0, 0,
        ];
        return vec![header.to_vec()];
    }

    if pixels.len() > MAX_DDP_LEDS {
        return Vec::new();
    }
    let Some(total_bytes) = pixels.len().checked_mul(3) else {
        return Vec::new();
    };
    if u32::try_from(total_bytes).is_err() {
        return Vec::new();
    }

    let total_chunks = pixels.len().div_ceil(max_leds_per_pkt);
    let mut packets = Vec::with_capacity(total_chunks);
    let mut byte_offset: u32 = 0;

    for (idx, chunk) in pixels.chunks(max_leds_per_pkt).enumerate() {
        let is_last = idx + 1 == total_chunks;
        let flags1 = if is_last {
            DDP_FLAGS1_VER1 | DDP_FLAGS1_PUSH
        } else {
            DDP_FLAGS1_VER1
        };
        let payload_len = (chunk.len() * 3) as u16;
        let mut pkt = Vec::with_capacity(10 + usize::from(payload_len));
        pkt.push(flags1);
        pkt.push(seq_nibble);
        pkt.push(DDP_TYPE_RGB_8BIT);
        pkt.push(DDP_ID_DISPLAY);
        pkt.extend_from_slice(&byte_offset.to_be_bytes());
        pkt.extend_from_slice(&payload_len.to_be_bytes());
        for rgb in chunk {
            pkt.extend_from_slice(rgb);
        }
        packets.push(pkt);
        byte_offset = byte_offset.wrapping_add(u32::from(payload_len));
    }

    packets
}

/// Build a single WLED UDP Realtime DRGB packet (`[0x02, timeout, R0, G0, B0, ...]`).
///
/// Returns an empty `Vec` when `pixels` is empty (WLED `udp.cpp` drops DRGB packets with
/// `packetSize <= 4`). `timeout_secs` is strictly clamped to `1..=254` (never `255`, which locks
/// out WLED's web UI indefinitely) and `pixels` is capped at [`WLED_DRGB_MAX_LEDS`] (`490`).
#[must_use]
pub fn build_drgb_packet(pixels: &[[u8; 3]], timeout_secs: u8) -> Vec<u8> {
    if pixels.is_empty() {
        return Vec::new();
    }
    let safe_timeout = timeout_secs.clamp(1, 254);
    let count = pixels.len().min(WLED_DRGB_MAX_LEDS);
    let mut pkt = Vec::with_capacity(2 + count * 3);
    pkt.push(WLED_PROTO_DRGB);
    pkt.push(safe_timeout);
    for rgb in &pixels[..count] {
        pkt.extend_from_slice(rgb);
    }
    pkt
}

/// Build a WLED DRGB release packet (`timeout = 0`) that immediately returns control to WLED's
/// onboard effects / web UI.
#[must_use]
pub const fn build_drgb_release() -> [u8; 5] {
    // `wled00/udp.cpp` requires `packetSize > 4` before processing DRGB byte 1 (`timeout == 0`).
    [WLED_PROTO_DRGB, 0x00, 0x00, 0x00, 0x00]
}

/// WLED LAN lighting backend implementing Neuron's [`CapabilityBackend`] spine.
pub struct WledBackend {
    pub name: String,
    pub addr: SocketAddr,
    pub geometry: ZoneGeometry,
    pub protocol: WledProtocol,
    seq: AtomicU8,
}

impl WledBackend {
    #[must_use]
    pub fn new(
        name: impl Into<String>,
        addr: SocketAddr,
        geometry: ZoneGeometry,
        protocol: WledProtocol,
    ) -> Self {
        Self {
            name: name.into(),
            addr,
            geometry,
            protocol,
            seq: AtomicU8::new(0),
        }
    }

    /// Encode an RGB frame into UDP datagrams without touching the network.
    #[must_use]
    pub fn encode_frame(&self, pixels: &[[u8; 3]]) -> Vec<Vec<u8>> {
        match self.protocol {
            WledProtocol::Ddp => {
                let seq = self.next_ddp_seq();
                build_ddp_packets(pixels, seq)
            }
            WledProtocol::Drgb { timeout_secs } => {
                let pkt = build_drgb_packet(pixels, timeout_secs);
                if pkt.is_empty() {
                    Vec::new()
                } else {
                    vec![pkt]
                }
            }
        }
    }

    /// Transmit an encoded RGB frame over UDP to `self.addr` using a single stack buffer
    /// (zero heap allocations per frame).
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
            bail!("workplace policy denied WLED lighting write");
        }
        crate::ambient_workplace::validate_lan_socket_addr(self.addr)?;
        if pixels.is_empty() {
            return Ok(0);
        }
        const WLED_MAX_PKT: usize = 2 + WLED_DRGB_MAX_LEDS * 3; // 1472 >= 10 + 1440 (DDP max)
        let mut buf = [0u8; WLED_MAX_PKT];
        match self.protocol {
            WledProtocol::Ddp => {
                let seq = self.next_ddp_seq() & 0x0F;
                let capped = pixels.len().min(MAX_DDP_LEDS);
                let total_chunks = capped.div_ceil(DDP_MAX_DATALEN / 3);
                let mut total_bytes = 0usize;
                for (idx, chunk) in pixels[..capped].chunks(DDP_MAX_DATALEN / 3).enumerate() {
                    let is_last = idx + 1 == total_chunks;
                    let flags = DDP_FLAGS1_VER1 | if is_last { DDP_FLAGS1_PUSH } else { 0 };
                    let byte_offset = (idx * (DDP_MAX_DATALEN / 3) * 3) as u32;
                    let data_len = (chunk.len() * 3) as u16;
                    buf[0] = flags;
                    buf[1] = seq;
                    buf[2] = DDP_TYPE_RGB_8BIT;
                    buf[3] = DDP_ID_DISPLAY;
                    buf[4..8].copy_from_slice(&byte_offset.to_be_bytes());
                    buf[8..10].copy_from_slice(&data_len.to_be_bytes());
                    let mut off = 10;
                    for &[r, g, b] in chunk {
                        buf[off] = r;
                        buf[off + 1] = g;
                        buf[off + 2] = b;
                        off += 3;
                    }
                    let sent = socket.send_to(&buf[..off], self.addr)?;
                    if sent != off {
                        bail!(
                            "short UDP send to WLED {} (chunk {}/{}): sent {sent} of {off} bytes",
                            self.addr,
                            idx + 1,
                            total_chunks,
                        );
                    }
                    total_bytes = total_bytes.saturating_add(sent);
                }
                Ok(total_bytes)
            }
            WledProtocol::Drgb { timeout_secs } => {
                let take = pixels.len().min(WLED_DRGB_MAX_LEDS);
                buf[0] = WLED_PROTO_DRGB;
                buf[1] = timeout_secs.clamp(1, 254);
                let mut off = 2;
                for &[r, g, b] in &pixels[..take] {
                    buf[off] = r;
                    buf[off + 1] = g;
                    buf[off + 2] = b;
                    off += 3;
                }
                let sent = socket.send_to(&buf[..off], self.addr)?;
                if sent != off {
                    bail!(
                        "short UDP send to WLED {} (chunk 1/1): sent {sent} of {off} bytes",
                        self.addr,
                    );
                }
                if is_explicit_blackout {
                    let _ = self.send_drgb_release(socket);
                }
                Ok(sent)
            }
        }
    }

    /// Release WLED DRGB realtime control cleanly so onboard effects resume immediately.
    pub fn send_drgb_release(&self, socket: &UdpSocket) -> Result<()> {
        crate::ambient_workplace::validate_lan_socket_addr(self.addr)?;
        let pkt = build_drgb_release();
        let sent = socket.send_to(&pkt, self.addr)?;
        if sent != pkt.len() {
            bail!("short UDP release send to WLED {}: sent {sent} of {}", self.addr, pkt.len());
        }
        Ok(())
    }

    /// Strictly cycle DDP sequence numbers through `1..=15` with zero duplicates on wraparound.
    fn next_ddp_seq(&self) -> u8 {
        let mut current = self.seq.load(Ordering::Relaxed);
        loop {
            let next = if current == 0 || current >= 15 {
                1
            } else {
                current + 1
            };
            match self.seq.compare_exchange_weak(
                current,
                next,
                Ordering::Relaxed,
                Ordering::Relaxed,
            ) {
                Ok(_) => return next,
                Err(actual) => current = actual,
            }
        }
    }
}

impl CapabilityBackend for WledBackend {
    fn describe(&self) -> HardwareDescriptor {
        HardwareDescriptor {
            dialect: match self.protocol {
                WledProtocol::Ddp => "wled-ddp",
                WledProtocol::Drgb { .. } => "wled-drgb",
            },
            name: Some(self.name.clone()),
            capabilities: vec!["lighting"],
            zones: vec![self.geometry.clone()],
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ddp_chunks_large_frame_uses_0x0b_type_and_sets_push_only_on_last_packet() {
        let pixels = vec![[10u8, 20, 30]; 600];
        let pkts = build_ddp_packets(&pixels, 3);
        assert_eq!(pkts.len(), 2);

        assert_eq!(pkts[0].len(), 10 + 1440);
        assert_eq!(pkts[0][0], DDP_FLAGS1_VER1);
        assert_eq!(pkts[0][1], 3);
        assert_eq!(pkts[0][2], 0x0B);
        assert_eq!(pkts[0][3], DDP_ID_DISPLAY);
        assert_eq!(&pkts[0][4..8], &0u32.to_be_bytes());
        assert_eq!(&pkts[0][8..10], &1440u16.to_be_bytes());

        assert_eq!(pkts[1].len(), 10 + 360);
        assert_eq!(pkts[1][0], DDP_FLAGS1_VER1 | DDP_FLAGS1_PUSH);
        assert_eq!(&pkts[1][4..8], &1440u32.to_be_bytes());
        assert_eq!(&pkts[1][8..10], &360u16.to_be_bytes());

        // Spec-valid seq=0 ("sequence ignored") is preserved
        let seq0 = build_ddp_packets(&[[1, 2, 3]], 0);
        assert_eq!(seq0[0][1], 0);
    }

    #[test]
    fn ddp_seq_cycles_strictly_1_to_15_without_wraparound_duplicates() -> Result<()> {
        let backend = WledBackend::new(
            "Test",
            "127.0.0.1:4048".parse()?,
            ZoneGeometry::Linear { count: 1 },
            WledProtocol::Ddp,
        );
        let mut prev = 0u8;
        for i in 0..300 {
            let seq = backend.encode_frame(&[[1, 2, 3]])[0][1];
            assert!((1..=15).contains(&seq));
            assert_ne!(seq, prev, "duplicate DDP seq at step {i}");
            prev = seq;
        }
        Ok(())
    }

    #[test]
    fn drgb_clamps_timeout_rejects_empty_and_caps_at_490_leds() {
        assert!(build_drgb_packet(&[], 2).is_empty());

        let pixels = vec![[255, 0, 128]; 550];
        let pkt = build_drgb_packet(&pixels, 255);
        assert_eq!(pkt[0], WLED_PROTO_DRGB);
        assert_eq!(pkt[1], 254);
        assert_eq!(pkt.len(), 2 + WLED_DRGB_MAX_LEDS * 3);

        let pkt_zero = build_drgb_packet(&pixels[..1], 0);
        assert_eq!(pkt_zero[1], 1);

        let rel = build_drgb_release();
        assert_eq!(rel.len(), 5);
        assert_eq!(rel[0], WLED_PROTO_DRGB);
        assert_eq!(rel[1], 0);
    }

    #[test]
    fn wled_ddp_loopback_udp_roundtrip() -> Result<()> {
        let rx = UdpSocket::bind("127.0.0.1:0")?;
        let dst = rx.local_addr()?;
        let tx = UdpSocket::bind("127.0.0.1:0")?;

        let backend = WledBackend::new(
            "Desk Strip",
            dst,
            ZoneGeometry::Linear { count: 4 },
            WledProtocol::Ddp,
        );
        let frame = [[255, 0, 0], [0, 255, 0], [0, 0, 255], [255, 255, 255]];
        let sent = backend.send_frame(&tx, &frame)?;
        assert_eq!(sent, 10 + 12);

        let mut buf = [0u8; 64];
        let (n, _) = rx.recv_from(&mut buf)?;
        assert_eq!(n, 22);
        assert_eq!(buf[0], DDP_FLAGS1_VER1 | DDP_FLAGS1_PUSH);
        assert_eq!(buf[2], 0x0B);
        assert_eq!(&buf[10..13], &[255, 0, 0]);
        assert_eq!(backend.describe().dialect, "wled-ddp");
        Ok(())
    }
}
