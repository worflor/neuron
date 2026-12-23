// SPDX-FileCopyrightText: 2026 Woflo Labs
// SPDX-License-Identifier: GPL-3.0-or-later
// Additional permission: Neuron-Woflo exception; see repository-root LICENSE.md.

//! Zero-dependency Open Sound Control (OSC 1.0) binary UDP codec.
//!
//! Connects Neuron directly to pro-audio mixers (Behringer X32/M32/XR18, RME TotalMix FX),
//! wireless touch surfaces (TouchOSC, Lemur), DAWs (Reaper, Ableton, QLab), VRChat avatar
//! parameters, and broadcast tools with 4-byte-aligned binary UDP packets.

use anyhow::{bail, ensure, Result};

/// Maximum OSC `#bundle` nesting depth (guards against hostile recursive packets).
const MAX_BUNDLE_DEPTH: usize = 8;

/// Typed OSC 1.0 argument.
#[derive(Debug, Clone, PartialEq)]
pub enum OscArg {
    Int(i32),
    Float(f32),
    Str(String),
    Blob(Vec<u8>),
    Bool(bool),
}

/// One decoded OSC 1.0 message (`address` + typed `args`).
#[derive(Debug, Clone, PartialEq)]
pub struct OscMessage {
    pub address: String,
    pub args: Vec<OscArg>,
}

/// Pad `len` (excluding NUL) to the OSC 1.0 4-byte NUL-terminated string wire length:
/// `len + 4 - (len % 4)` (e.g. `len=0 -> 4`, `len=3 -> 4`, `len=4 -> 8`).
#[inline]
#[must_use]
pub const fn osc_padded_str_len(len: usize) -> usize {
    len.saturating_add(4 - (len & 3))
}

fn push_osc_str(s: &str, out: &mut Vec<u8>) {
    out.extend_from_slice(s.as_bytes());
    let pad = 4 - (s.len() & 3);
    out.extend(std::iter::repeat_n(0u8, pad));
}

/// Encode one [`OscMessage`] into `out` (reusable buffer; zero allocations once warmed up).
pub fn encode_osc_message_into(address: &str, args: &[OscArg], out: &mut Vec<u8>) -> Result<()> {
    out.clear();
    ensure!(address.starts_with('/'), "OSC address must start with '/'");
    ensure!(!address.as_bytes().contains(&0), "OSC address must not contain NUL");
    push_osc_str(address, out);

    // Type tag string: ',' followed by 1 byte per arg, 4-byte NUL-padded.
    out.push(b',');
    for a in args {
        let tag = match a {
            OscArg::Int(_) => b'i',
            OscArg::Float(_) => b'f',
            OscArg::Str(_) => b's',
            OscArg::Blob(_) => b'b',
            OscArg::Bool(true) => b'T',
            OscArg::Bool(false) => b'F',
        };
        out.push(tag);
    }
    let tag_len = 1 + args.len();
    let tag_pad = 4 - (tag_len & 3);
    out.extend(std::iter::repeat_n(0u8, tag_pad));

    for a in args {
        match a {
            OscArg::Int(v) => out.extend_from_slice(&v.to_be_bytes()),
            OscArg::Float(v) => out.extend_from_slice(&v.to_be_bytes()),
            OscArg::Str(s) => {
                ensure!(!s.as_bytes().contains(&0), "OSC string arg must not contain NUL");
                push_osc_str(s, out);
            }
            OscArg::Blob(b) => {
                let blen = i32::try_from(b.len())
                    .map_err(|_| anyhow::anyhow!("OSC blob exceeds i32 length"))?;
                out.extend_from_slice(&blen.to_be_bytes());
                out.extend_from_slice(b);
                let rem = b.len() & 3;
                if rem != 0 {
                    out.extend(std::iter::repeat_n(0u8, 4 - rem));
                }
            }
            OscArg::Bool(_) => {} // T/F carry 0 payload bytes
        }
    }
    Ok(())
}

/// Convenience allocating wrapper over [`encode_osc_message_into`].
pub fn encode_osc_message(address: &str, args: &[OscArg]) -> Result<Vec<u8>> {
    let mut out = Vec::with_capacity(64);
    encode_osc_message_into(address, args, &mut out)?;
    Ok(out)
}

fn read_osc_str(buf: &[u8], off: &mut usize) -> Result<String> {
    let start = *off;
    let rel_nul = buf
        .get(start..)
        .and_then(|s| s.iter().position(|&b| b == 0))
        .ok_or_else(|| anyhow::anyhow!("unterminated OSC string"))?;
    let s = std::str::from_utf8(&buf[start..start + rel_nul])?.to_string();
    let next = start + osc_padded_str_len(rel_nul);
    ensure!(next <= buf.len(), "truncated OSC string padding");
    ensure!(
        buf[start + rel_nul..next].iter().all(|&b| b == 0),
        "non-zero OSC string padding byte"
    );
    *off = next;
    Ok(s)
}

fn decode_packet_depth(buf: &[u8], depth: usize, out: &mut Vec<OscMessage>) -> Result<()> {
    ensure!(depth <= MAX_BUNDLE_DEPTH, "OSC bundle nesting depth exceeded");
    ensure!(buf.len() >= 4 && (buf.len() & 3) == 0, "OSC packet must be 4-byte aligned");

    if buf.starts_with(b"#bundle\0") {
        ensure!(buf.len() >= 16, "truncated OSC bundle header");
        let mut off = 16usize; // 8B "#bundle\0" + 8B NTP timetag
        while off < buf.len() {
            ensure!(off + 4 <= buf.len(), "truncated OSC bundle element length");
            let elem_len = i32::from_be_bytes([buf[off], buf[off + 1], buf[off + 2], buf[off + 3]]);
            off += 4;
            ensure!(elem_len > 0 && (elem_len & 3) == 0, "invalid OSC bundle element length");
            let elem_len = elem_len as usize;
            let end = off
                .checked_add(elem_len)
                .ok_or_else(|| anyhow::anyhow!("OSC bundle offset overflow"))?;
            ensure!(end <= buf.len(), "truncated OSC bundle element");
            const MAX_TOTAL_MESSAGES: usize = 256;
            ensure!(out.len() < MAX_TOTAL_MESSAGES, "OSC bundle exceeds {MAX_TOTAL_MESSAGES} messages");
            decode_packet_depth(&buf[off..end], depth + 1, out)?;
            off = end;
        }
        return Ok(());
    }

    let mut off = 0usize;
    let address = read_osc_str(buf, &mut off)?;
    ensure!(address.starts_with('/'), "OSC address must start with '/'");
    let tags = read_osc_str(buf, &mut off)?;
    let Some(tag_chars) = tags.strip_prefix(',') else {
        bail!("OSC type tag string must start with ','");
    };
    const MAX_OSC_ARGS: usize = 256;
    ensure!(
        tag_chars.len() <= MAX_OSC_ARGS,
        "OSC argument count {} exceeds limit {MAX_OSC_ARGS}",
        tag_chars.len()
    );
    let mut args = Vec::with_capacity(tag_chars.len());
    for ch in tag_chars.bytes() {
        match ch {
            b'i' => {
                ensure!(off + 4 <= buf.len(), "truncated OSC int32");
                let v = i32::from_be_bytes([buf[off], buf[off + 1], buf[off + 2], buf[off + 3]]);
                off += 4;
                args.push(OscArg::Int(v));
            }
            b'f' => {
                ensure!(off + 4 <= buf.len(), "truncated OSC float32");
                let v = f32::from_be_bytes([buf[off], buf[off + 1], buf[off + 2], buf[off + 3]]);
                ensure!(v.is_finite(), "non-finite OSC float32");
                off += 4;
                args.push(OscArg::Float(v));
            }
            b's' | b'S' => {
                args.push(OscArg::Str(read_osc_str(buf, &mut off)?));
            }
            b'b' => {
                ensure!(off + 4 <= buf.len(), "truncated OSC blob length");
                let len = i32::from_be_bytes([buf[off], buf[off + 1], buf[off + 2], buf[off + 3]]);
                off += 4;
                ensure!(len >= 0, "negative OSC blob length");
                let len = len as usize;
                let padded = len.checked_add(3).map(|v| v & !3).ok_or_else(|| anyhow::anyhow!("osc blob length overflow"))?;
                let end = off
                    .checked_add(padded)
                    .ok_or_else(|| anyhow::anyhow!("OSC blob offset overflow"))?;
                ensure!(end <= buf.len(), "truncated OSC blob payload");
                ensure!(
                    buf[off + len..end].iter().all(|&b| b == 0),
                    "non-zero OSC blob padding byte"
                );
                args.push(OscArg::Blob(buf[off..off + len].to_vec()));
                off = end;
            }
            b'T' => args.push(OscArg::Bool(true)),
            b'F' => args.push(OscArg::Bool(false)),
            other => bail!("unsupported OSC type tag '{}'", char::from(other)),
        }
    }
    ensure!(off == buf.len(), "trailing bytes after OSC message");
    out.push(OscMessage { address, args });
    Ok(())
}

/// Decode an OSC 1.0 UDP datagram (single message or `#bundle`) into [`OscMessage`]s.
pub fn decode_osc_packet(buf: &[u8]) -> Result<Vec<OscMessage>> {
    let mut out = Vec::new();
    decode_packet_depth(buf, 0, &mut out)?;
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn osc_message_and_bundle_roundtrip() -> Result<()> {
        let pkt = encode_osc_message(
            "/ch/01/mix/fader",
            &[
                OscArg::Float(0.75),
                OscArg::Int(42),
                OscArg::Str("vocal".into()),
                OscArg::Bool(true),
                OscArg::Blob(vec![1, 2, 3]),
            ],
        )?;
        assert_eq!(pkt.len() % 4, 0);
        let decoded = decode_osc_packet(&pkt)?;
        assert_eq!(decoded.len(), 1);
        assert_eq!(decoded[0].address, "/ch/01/mix/fader");
        assert_eq!(decoded[0].args.len(), 5);
        assert_eq!(decoded[0].args[0], OscArg::Float(0.75));
        assert_eq!(decoded[0].args[1], OscArg::Int(42));
        assert_eq!(decoded[0].args[2], OscArg::Str("vocal".into()));
        assert_eq!(decoded[0].args[3], OscArg::Bool(true));
        assert_eq!(decoded[0].args[4], OscArg::Blob(vec![1, 2, 3]));

        // Wrap inside an OSC #bundle with immediate timetag (1)
        let mut bundle = Vec::new();
        bundle.extend_from_slice(b"#bundle\0");
        bundle.extend_from_slice(&1u64.to_be_bytes());
        bundle.extend_from_slice(&(pkt.len() as i32).to_be_bytes());
        bundle.extend_from_slice(&pkt);
        let b_dec = decode_osc_packet(&bundle)?;
        assert_eq!(b_dec, decoded);
        Ok(())
    }
}
