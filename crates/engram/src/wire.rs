// SPDX-FileCopyrightText: 2026 Woflo Labs
// SPDX-License-Identifier: LicenseRef-WLCSL-1.0
// See ../LICENSE.md.

#![allow(clippy::needless_range_loop)]
//! Wire format serialization and deserialization.
//!
//! Full v3 stores pairing, an explicit seed prefix flag, and per-block seeds.
//! Raw samples and optional pair RMS use f32. Quantized residuals use zigzag varints.
//! The full reader also accepts v1, which only stored the first block's seeds.
//! Compact v2 stores oscillator statistics without trajectory samples.

use crate::decode::{try_decode_block, valid_block_shape};
use crate::encode::dequantize;
use crate::predict::{energy, from_complex, predict_all, to_complex};
use crate::segment::is_permutation;
use crate::types::{Block, MACHINE_EPS, Mode, Packet, SEED_COUNT};
use num_complex::Complex64;

/// Wire format magic bytes.
const WIRE_MAGIC: [u8; 2] = *b"EN";

const WIRE_VERSION_LEGACY_FULL: u8 = 1;

/// Compact/brain format (K,G + `pair_rms` only, no residuals).
const WIRE_VERSION_COMPACT: u8 = 2;
const WIRE_VERSION_FULL: u8 = 3;
/// Compact/brain format when `pairing` differs from identity (carries explicit pairing).
const WIRE_VERSION_COMPACT_PAIRED: u8 = 4;

/// Maximum number of scalar samples (`length * dim`) in a wire packet.
/// Compact packets can represent these samples without carrying residual bytes.
pub const MAX_WIRE_VALUES: usize = 4 * 1024 * 1024;
/// Maximum number of blocks representable by the wire format's u16 block counter.
pub const MAX_WIRE_BLOCKS: usize = u16::MAX as usize;

fn is_identity_pairing(pairing: &[i32]) -> bool {
    pairing.iter().enumerate().all(|(i, &v)| i32::try_from(i).ok() == Some(v))
}

// Compact blocks can omit even their coefficients on the wire. Cap the materialized arrays
// independently of the input size so stationary trajectories can still use their short encoding.
const MAX_COMPACT_ALLOCATION: usize = 64 * 1024 * 1024;

fn compact_allocation_fits(dim: usize, length: usize, n_blocks: usize) -> bool {
    let pairs = dim / 2;
    let block_bytes = std::mem::size_of::<Block>()
        + 2 * std::mem::size_of::<Complex64>() * pairs
        + std::mem::size_of::<f32>() * (2 * dim + 2 * pairs);
    let packet_bytes = std::mem::size_of::<i32>() * dim + std::mem::size_of::<f32>() * length * dim;
    n_blocks.checked_mul(block_bytes)
        .and_then(|bytes| bytes.checked_add(packet_bytes))
        .is_some_and(|bytes| bytes <= MAX_COMPACT_ALLOCATION)
}

fn within_wire_budget(dim: usize, length: usize) -> bool {
    u16::try_from(dim).is_ok()
        && u32::try_from(length).is_ok()
        && (length == 0 || (dim > 0 && dim.is_multiple_of(2)))
        && length.checked_mul(dim).is_some_and(|count| count <= MAX_WIRE_VALUES)
}

// ─── Zigzag + Varint ────────────────────────────────────────────────

/// Zigzag encode: 0→0, -1→1, 1→2, -2→3, 2→4, ...
#[inline]
fn zigzag_encode(v: i32) -> u32 {
    ((v << 1) ^ (v >> 31)) as u32
}

/// Zigzag decode: inverse of `zigzag_encode`.
#[inline]
fn zigzag_decode(v: u32) -> i32 {
    ((v >> 1) as i32) ^ -((v & 1) as i32)
}

/// Pack a slice of i32 values as zigzag + varint bytes.
fn pack_varints(out: &mut Vec<u8>, values: impl IntoIterator<Item = i32>) {
    for v in values {
        let mut zz = zigzag_encode(v);
        loop {
            if zz < 0x80 {
                out.push(zz as u8);
                break;
            }
            out.push((zz as u8 & 0x7F) | 0x80);
            zz >>= 7;
        }
    }
}

fn read_varint(data: &mut impl Iterator<Item = u8>) -> Option<i32> {
    let mut result = 0;
    for shift in (0..32).step_by(7) {
        let byte = data.next()?;
        if shift == 28 && byte > 0x0F {
            return None;
        }
        result |= u32::from(byte & 0x7F) << shift;
        if byte & 0x80 == 0 {
            if shift != 0 && byte == 0 {
                return None;
            }
            return Some(zigzag_decode(result));
        }
    }
    None
}

/// Decode exactly `count` residuals from their length-delimited frame.
fn unpack_varints(data: &[u8], count: usize, exact: bool) -> Option<Vec<f32>> {
    if data.len() < count || data.len() > count.checked_mul(5)? {
        return None;
    }
    let mut bytes = data.iter().copied();
    let mut values = Vec::with_capacity(count);
    for _ in 0..count {
        let integer = read_varint(&mut bytes)?;
        let value = integer as f32;
        if exact && value as i64 != i64::from(integer) {
            return None;
        }
        values.push(value);
    }
    bytes.next().is_none().then_some(values)
}

// ─── Little-endian helpers ──────────────────────────────────────────

fn write_u16_le(buf: &mut Vec<u8>, v: u16) {
    buf.extend_from_slice(&v.to_le_bytes());
}

fn write_u32_le(buf: &mut Vec<u8>, v: u32) {
    buf.extend_from_slice(&v.to_le_bytes());
}

fn write_f32_le(buf: &mut Vec<u8>, v: f32) {
    buf.extend_from_slice(&v.to_le_bytes());
}

/// The next `N` bytes, or `None` when the buffer ends first (a truncated packet).
fn take<const N: usize>(data: &[u8], pos: &mut usize) -> Option<[u8; N]> {
    let bytes = data.get(*pos..pos.checked_add(N)?)?.try_into().ok()?;
    *pos += N;
    Some(bytes)
}

fn read_u8(data: &[u8], pos: &mut usize) -> Option<u8> {
    take::<1>(data, pos).map(|[b]| b)
}

fn read_u16_le(data: &[u8], pos: &mut usize) -> Option<u16> {
    take(data, pos).map(u16::from_le_bytes)
}

fn read_u32_le(data: &[u8], pos: &mut usize) -> Option<u32> {
    take(data, pos).map(u32::from_le_bytes)
}

fn read_f32_le(data: &[u8], pos: &mut usize) -> Option<f32> {
    take(data, pos).map(f32::from_le_bytes)
}

fn read_f32_array(data: &[u8], pos: &mut usize, len: usize) -> Option<Vec<f32>> {
    data.get(*pos..pos.checked_add(len.checked_mul(4)?)?)?;
    (0..len).map(|_| read_f32_le(data, pos)).collect()
}

fn read_f16_le(data: &[u8], pos: &mut usize) -> Option<f32> {
    take(data, pos).map(|b| f16_to_f32(u16::from_le_bytes(b)))
}

/// Write a complex value as two f32 (re, im).
fn write_complex_f32(buf: &mut Vec<u8>, c: Complex64) {
    write_f32_le(buf, c.re as f32);
    write_f32_le(buf, c.im as f32);
}

/// Read a complex value from two f32 (re, im).
fn read_complex_f32(data: &[u8], pos: &mut usize) -> Option<Complex64> {
    let re = f64::from(read_f32_le(data, pos)?);
    let im = f64::from(read_f32_le(data, pos)?);
    Some(Complex64::new(re, im))
}

// ─── Float16 conversion (minimal, no dependency) ───────────────────

fn f32_to_f16(v: f32) -> u16 {
    let bits = v.to_bits();
    let sign = (bits >> 16) & 0x8000;
    let exp = ((bits >> 23) & 0xFF) as i32 - 127 + 15;
    let frac = (bits >> 13) & 0x3FF;

    if exp <= 0 {
        sign as u16
    } else if exp >= 31 {
        (sign | 0x7C00) as u16 // infinity
    } else {
        (sign | (exp as u32) << 10 | frac) as u16
    }
}

fn f16_to_f32(bits: u16) -> f32 {
    let sign = u32::from((bits >> 15) & 1);
    let exp = u32::from((bits >> 10) & 0x1F);
    let frac = u32::from(bits & 0x3FF);

    if exp == 0 {
        if frac == 0 {
            f32::from_bits(sign << 31)
        } else {
            // subnormal
            let mut e = 1_u32;
            let mut f = frac;
            while f & 0x400 == 0 {
                f <<= 1;
                e += 1;
            }
            f &= 0x3FF;
            // frac/1024 * 2^-14 normalised: e left shifts put the leading 1 at bit 10.
            f32::from_bits((sign << 31) | ((127 - 15 + 2 - e) << 23) | (f << 13))
        }
    } else if exp == 31 {
        f32::from_bits((sign << 31) | 0x7F800000 | (frac << 13))
    } else {
        f32::from_bits((sign << 31) | ((exp + 127 - 15) << 23) | (frac << 13))
    }
}

// ─── Serialization ─────────────────────────────────────────────────

/// Serialize a Packet into wire bytes, or return `None` when its shape exceeds wire limits.
#[must_use]
pub fn try_to_wire(packet: &Packet) -> Option<Vec<u8>> {
    to_wire_inner(packet, false).ok()
}

/// Serialize a Packet into compact wire bytes, or return `None` when its shape exceeds limits.
#[must_use]
pub fn try_to_wire_compact(packet: &Packet) -> Option<Vec<u8>> {
    to_wire_inner(packet, true).ok()
}

/// Serialize a Packet to wire bytes (full format).
///
/// Panics if the packet exceeds wire limits or its dimensions, pairing, or blocks are malformed.
#[must_use]
pub fn to_wire(packet: &Packet) -> Vec<u8> {
    to_wire_inner(packet, false).unwrap_or_else(|msg| panic!("{msg}"))
}

/// Serialize a Packet to compact/brain wire bytes (no residuals).
///
/// Panics if the packet exceeds wire limits or its dimensions, pairing, or blocks are malformed.
#[must_use]
pub fn to_wire_compact(packet: &Packet) -> Vec<u8> {
    to_wire_inner(packet, true).unwrap_or_else(|msg| panic!("{msg}"))
}

fn wire_check(cond: bool, msg: &'static str) -> Result<(), &'static str> {
    if cond { Ok(()) } else { Err(msg) }
}

fn to_wire_inner(packet: &Packet, compact: bool) -> Result<Vec<u8>, &'static str> {
    let dim = packet.dim;
    let p = packet.pairs;
    wire_check(within_wire_budget(dim, packet.length), "packet exceeds wire sample budget")?;
    wire_check(
        !compact || compact_allocation_fits(dim, packet.length, packet.blocks.len()),
        "compact wire packet exceeds materialization budget",
    )?;
    wire_check(p == dim / 2, "wire pair count must match the dimension")?;
    wire_check(packet.has_block_coverage(), "wire blocks must cover the declared frames")?;
    wire_check(is_permutation(&packet.pairing, dim), "wire pairing must be a permutation")?;
    let macro_block = u16::try_from(packet.macro_block).map_err(|_| "wire macro block size")?;
    let micro_block = u16::try_from(packet.micro_block).map_err(|_| "wire micro block size")?;
    let n_blocks = u16::try_from(packet.blocks.len()).map_err(|_| "wire block count")?;
    let identity_pairing = is_identity_pairing(&packet.pairing);
    let version = if compact {
        if identity_pairing {
            WIRE_VERSION_COMPACT
        } else {
            WIRE_VERSION_COMPACT_PAIRED
        }
    } else {
        WIRE_VERSION_FULL
    };

    let mut buf = Vec::with_capacity(1024);

    // Header: 19 bytes
    buf.extend_from_slice(&WIRE_MAGIC);
    buf.push(version);
    write_u16_le(&mut buf, dim as u16);
    write_u32_le(&mut buf, packet.length as u32);
    write_f32_le(&mut buf, packet.alpha);
    write_u16_le(&mut buf, macro_block);
    write_u16_le(&mut buf, micro_block);
    write_u16_le(&mut buf, n_blocks);

    if !compact {
        buf.push(if packet.blocks.first().is_some_and(|b| b.start == SEED_COUNT) { 1 } else { 0 });
    }
    if !compact || !identity_pairing {
        for &idx in &packet.pairing {
            write_u16_le(&mut buf, idx as u16);
        }
    }

    // Per-block data
    for blk in &packet.blocks {
        let blk_len = u16::try_from(blk.length).map_err(|_| "wire block length")?;
        buf.push(blk.mode as u8);
        write_u16_le(&mut buf, blk_len);
        if !compact {
            wire_check(blk.seed1.len() == dim, "wire seed1 shape")?;
            wire_check(blk.seed2.len() == dim, "wire seed2 shape")?;
            for &v in blk.seed1.iter().chain(&blk.seed2) {
                write_f32_le(&mut buf, v);
            }
            buf.push(u8::from(blk.pair_rms.is_some()));
            if let Some(rms) = &blk.pair_rms {
                wire_check(rms.len() == p, "wire pair RMS shape")?;
                for &v in rms {
                    write_f32_le(&mut buf, v);
                }
            }
        }

        match blk.mode {
            Mode::Cascaded => {
                wire_check(blk.macro_k.len() == p, "wire macro K shape")?;
                wire_check(blk.macro_g.len() == p, "wire macro G shape")?;
                // Reset flag = 1 (always full K,G for now, delta-coding TBD)
                buf.push(1);
                for j in 0..p {
                    write_complex_f32(&mut buf, blk.macro_k[j]);
                }
                for j in 0..p {
                    write_complex_f32(&mut buf, blk.macro_g[j]);
                }

                if compact {
                    // Pair RMS as float16
                    if let Some(ref rms) = blk.pair_rms {
                        wire_check(rms.len() == p, "wire pair RMS shape")?;
                        for &v in rms {
                            write_u16_le(&mut buf, f32_to_f16(v));
                        }
                    } else {
                        for _ in 0..p {
                            write_u16_le(&mut buf, 0);
                        }
                    }
                } else {
                    wire_check(blk.micro_ks.len() == blk.micro_gs.len(), "wire micro K/G counts differ")?;
                    wire_check(
                        blk.micro_ks.len() <= blk.length.div_ceil(packet.micro_block.max(1)),
                        "too many wire micro blocks",
                    )?;
                    let n_micro = u16::try_from(blk.micro_ks.len()).map_err(|_| "wire micro block count")?;
                    write_u16_le(&mut buf, n_micro);
                    for (k, g) in blk.micro_ks.iter().zip(&blk.micro_gs) {
                        wire_check(k.len() == p, "wire micro K shape")?;
                        wire_check(g.len() == p, "wire micro G shape")?;
                        for &v in k.iter().chain(g) {
                            write_complex_f32(&mut buf, v);
                        }
                    }
                }
            }
            Mode::Linear => {
                // No K,G needed (implied K=2, G=1)
                if compact {
                    if let Some(ref rms) = blk.pair_rms {
                        wire_check(rms.len() == p, "wire pair RMS shape")?;
                        for &v in rms {
                            write_u16_le(&mut buf, f32_to_f16(v));
                        }
                    } else {
                        for _ in 0..p {
                            write_u16_le(&mut buf, 0);
                        }
                    }
                }
            }
            Mode::Static | Mode::Raw => {
                // Nothing extra for compact
            }
        }

        if !compact {
            wire_check(blk.scales.len() == p, "wire scales shape")?;
            wire_check(blk.residuals.len() == blk.length * dim, "wire residual shape")?;
            for &v in &blk.scales {
                write_f32_le(&mut buf, v);
            }

            if blk.mode == Mode::Raw {
                for &v in &blk.residuals {
                    write_f32_le(&mut buf, v);
                }
            } else {
                let size_offset = buf.len();
                write_u32_le(&mut buf, 0);
                for &v in &blk.residuals {
                    wire_check(
                        v >= i32::MIN as f32 && v < -(i32::MIN as f32) && v.fract() == 0.0,
                        "wire quantized residual must be an i32",
                    )?;
                }
                pack_varints(&mut buf, blk.residuals.iter().map(|&v| v as i32));
                let size = (buf.len() - size_offset - 4) as u32;
                buf[size_offset..size_offset + 4].copy_from_slice(&size.to_le_bytes());
            }
        }
    }

    Ok(buf)
}

/// Deserialize wire bytes back to a Packet.
#[must_use]
pub fn from_wire(data: &[u8]) -> Option<Packet> {
    from_wire_inner(data, false)
}

/// Deserialize compact wire bytes back to a Packet.
#[must_use]
pub fn from_wire_compact(data: &[u8]) -> Option<Packet> {
    from_wire_inner(data, true)
}

fn from_wire_inner(data: &[u8], compact: bool) -> Option<Packet> {
    if data.len() < 19 {
        return None;
    }

    // Magic
    if data[0] != WIRE_MAGIC[0] || data[1] != WIRE_MAGIC[1] {
        return None;
    }
    let mut pos = 2;

    let version = read_u8(data, &mut pos)?;
    if !matches!(
        (compact, version),
        (true, WIRE_VERSION_COMPACT | WIRE_VERSION_COMPACT_PAIRED)
            | (false, WIRE_VERSION_LEGACY_FULL | WIRE_VERSION_FULL)
    ) {
        return None;
    }
    let modern_full = version == WIRE_VERSION_FULL;

    let dim = read_u16_le(data, &mut pos)? as usize;
    let length = read_u32_le(data, &mut pos)? as usize;
    let alpha = read_f32_le(data, &mut pos)?;
    let macro_block = read_u16_le(data, &mut pos)? as usize;
    let micro_block = read_u16_le(data, &mut pos)? as usize;
    let n_blocks = read_u16_le(data, &mut pos)? as usize;
    let p = dim / 2;
    if !within_wire_budget(dim, length) || n_blocks > length
        || compact && !compact_allocation_fits(dim, length, n_blocks)
    {
        return None;
    }
    let (global_bytes, min_block_bytes) = if version == WIRE_VERSION_COMPACT {
        (0, 3)
    } else if version == WIRE_VERSION_COMPACT_PAIRED {
        (dim * 2, 3)
    } else if modern_full {
        (1 + dim * 2, 8 + dim * 8 + p * 4)
    } else {
        (dim * 10, 7 + p * 4)
    };
    if data.len().checked_sub(pos + global_bytes)? / min_block_bytes < n_blocks {
        return None;
    }

    let first_start = if modern_full {
        match read_u8(data, &mut pos)? {
            0 => 0,
            1 if n_blocks > 0 => SEED_COUNT,
            _ => return None,
        }
    } else {
        0
    };
    let pairing: Vec<i32> = if version == WIRE_VERSION_COMPACT {
        (0..dim as i32).collect()
    } else {
        let pairing: Vec<_> = (0..dim)
            .map(|_| read_u16_le(data, &mut pos).map(i32::from))
            .collect::<Option<_>>()?;
        if !is_permutation(&pairing, dim) {
            return None;
        }
        pairing
    };
    let (mut global_seed1, mut global_seed2) = if version == WIRE_VERSION_LEGACY_FULL {
        (read_f32_array(data, &mut pos, dim)?, read_f32_array(data, &mut pos, dim)?)
    } else {
        (Vec::new(), Vec::new())
    };

    let mut blocks = Vec::with_capacity(n_blocks);
    let mut block_start = first_start;
    let mut carried_seeds = (Vec::new(), Vec::new());
    for bi in 0..n_blocks {
        let mode_byte = read_u8(data, &mut pos)?;
        let mode = match mode_byte {
            0 => Mode::Cascaded,
            1 => Mode::Linear,
            2 => Mode::Static,
            3 => Mode::Raw,
            _ => return None,
        };
        let blk_length = read_u16_le(data, &mut pos)? as usize;
        let block_end = block_start.checked_add(blk_length)?;
        if blk_length == 0 || block_end > length {
            return None;
        }

        let (seed1, seed2) = if modern_full {
            (read_f32_array(data, &mut pos, dim)?, read_f32_array(data, &mut pos, dim)?)
        } else if bi == 0 {
            if version == WIRE_VERSION_LEGACY_FULL {
                (std::mem::take(&mut global_seed1), std::mem::take(&mut global_seed2))
            } else {
                (vec![0.0; dim], vec![0.0; dim])
            }
        } else {
            (std::mem::take(&mut carried_seeds.0), std::mem::take(&mut carried_seeds.1))
        };
        let mut pair_rms = if modern_full {
            match read_u8(data, &mut pos)? {
                0 => None,
                1 => Some(read_f32_array(data, &mut pos, p)?),
                _ => return None,
            }
        } else {
            None
        };
        let mut macro_k = vec![Complex64::ZERO; p];
        let mut macro_g = vec![Complex64::ZERO; p];
        let mut micro_ks = Vec::new();
        let mut micro_gs = Vec::new();

        match mode {
            Mode::Cascaded => {
                let reset_flag = read_u8(data, &mut pos)?;
                if reset_flag != 1 {
                    return None;
                }
                for j in 0..p {
                    macro_k[j] = read_complex_f32(data, &mut pos)?;
                }
                for j in 0..p {
                    macro_g[j] = read_complex_f32(data, &mut pos)?;
                }

                if compact {
                    let mut rms = vec![0.0_f32; p];
                    for j in 0..p {
                        rms[j] = read_f16_le(data, &mut pos)?;
                    }
                    pair_rms = Some(rms);
                } else {
                    let n_micro = read_u16_le(data, &mut pos)? as usize;
                    if n_micro > blk_length.div_ceil(micro_block.max(1))
                        || n_micro > (data.len() - pos) / (16 * p)
                    {
                        return None;
                    }
                    for _ in 0..n_micro {
                        let mut mk = vec![Complex64::ZERO; p];
                        let mut mg = vec![Complex64::ZERO; p];
                        for j in 0..p {
                            mk[j] = read_complex_f32(data, &mut pos)?;
                        }
                        for j in 0..p {
                            mg[j] = read_complex_f32(data, &mut pos)?;
                        }
                        micro_ks.push(mk);
                        micro_gs.push(mg);
                    }
                }
            }
            Mode::Linear => {
                macro_k.fill(Complex64::new(2.0, 0.0));
                macro_g.fill(Complex64::new(1.0, 0.0));

                if compact {
                    let mut rms = vec![0.0_f32; p];
                    for j in 0..p {
                        rms[j] = read_f16_le(data, &mut pos)?;
                    }
                    pair_rms = Some(rms);
                }
            }
            Mode::Static => {
                macro_k.fill(Complex64::new(1.0, 0.0));
            }
            Mode::Raw => {}
        }

        let scales = if compact {
            vec![0.0; p]
        } else {
            read_f32_array(data, &mut pos, p)?
        };
        let residual_count = blk_length * dim;
        let residuals = if compact {
            vec![0.0_f32; residual_count]
        } else if modern_full && mode == Mode::Raw {
            read_f32_array(data, &mut pos, residual_count)?
        } else {
            let varint_len = read_u32_le(data, &mut pos)? as usize;
            let packed = data.get(pos..pos.checked_add(varint_len)?)?;
            pos += varint_len;
            unpack_varints(packed, residual_count, modern_full)?
        };

        let mut block = Block {
            mode,
            start: block_start,
            length: blk_length,
            macro_k,
            macro_g,
            micro_ks,
            micro_gs,
            residuals,
            seed1,
            seed2,
            scales,
            pair_rms,
            signal_energy: 0.0,
            residual_energy: 0.0,
            macro_capture: 0.0,
            micro_capture: 0.0,
        };
        let carry = (!modern_full && bi + 1 < n_blocks).then_some(&mut carried_seeds);
        finish_wire_block(&mut block, dim, micro_block, compact, carry)?;
        blocks.push(block);
        block_start = block_end;
    }

    if pos != data.len() {
        return None;
    }
    match length - block_start {
        0 => {}
        // Streaming packets can carry the first two frames as global seeds.
        SEED_COUNT if !modern_full && !blocks.is_empty() => {
            for block in &mut blocks {
                block.start += SEED_COUNT;
            }
        }
        _ => return None,
    }

    Some(Packet {
        dim,
        pairs: p,
        length,
        alpha,
        macro_block,
        micro_block,
        pairing,
        blocks,
    })
}

fn finish_wire_block(
    blk: &mut Block,
    dim: usize,
    micro_block: usize,
    compact: bool,
    next_seeds: Option<&mut (Vec<f32>, Vec<f32>)>,
) -> Option<()> {
    if !valid_block_shape(blk, dim, micro_block) {
        return None;
    }
    let rms_energy = blk.pair_rms.as_ref().and_then(|rms| {
        let e = (blk.length as f64)
            * rms.iter().map(|&v| { let d = f64::from(v); d * d }).sum::<f64>();
        e.is_finite().then_some(e)
    });
    match blk.mode {
        Mode::Raw => {
            blk.signal_energy = energy(&blk.residuals);
            blk.residual_energy = blk.signal_energy;
            if let Some((s1, s2)) = next_seeds {
                *s1 = blk.residuals[(blk.length - 1) * dim..].to_vec();
                *s2 = if blk.length >= 2 {
                    blk.residuals[(blk.length - 2) * dim..(blk.length - 1) * dim].to_vec()
                } else {
                    blk.seed1.clone()
                };
            }
        }
        Mode::Static => {
            blk.signal_energy = (blk.length as f64) * energy(&blk.seed1);
            blk.residual_energy = 0.0;
            blk.macro_capture = 100.0;
            if let Some((s1, s2)) = next_seeds {
                *s1 = blk.seed1.clone();
                *s2 = blk.seed1.clone();
            }
        }
        Mode::Linear | Mode::Cascaded => {
            let recon = try_decode_block(blk, dim, micro_block)?;
            blk.signal_energy = energy(&recon);
            blk.residual_energy = if compact {
                rms_energy.unwrap_or(0.0)
            } else {
                rms_energy.unwrap_or_else(|| {
                    let resid = dequantize(&blk.residuals, &blk.scales, blk.length, dim);
                    energy(&resid)
                })
            };
            if blk.mode == Mode::Cascaded && !compact && dim > 0 {
                let p = dim / 2;
                let s1_c = to_complex(&blk.seed1, 1, dim);
                let s2_c = to_complex(&blk.seed2, 1, dim);
                let macro_pred = from_complex(
                    &predict_all(&s1_c, &s2_c, &blk.macro_k, &blk.macro_g, blk.length),
                    blk.length,
                    p,
                );
                let macro_resid_energy: f64 = recon
                    .iter()
                    .zip(&macro_pred)
                    .map(|(&a, &b)| {
                        let d = f64::from(a) - f64::from(b);
                        d * d
                    })
                    .sum();
                blk.macro_capture = if blk.signal_energy > MACHINE_EPS {
                    ((1.0 - macro_resid_energy / blk.signal_energy) * 100.0).max(0.0)
                } else {
                    0.0
                };
                blk.micro_capture = if macro_resid_energy > MACHINE_EPS {
                    ((1.0 - blk.residual_energy / macro_resid_energy) * 100.0).max(0.0)
                } else {
                    0.0
                };
            }
            if let Some((s1, s2)) = next_seeds {
                *s1 = recon[(blk.length - 1) * dim..].to_vec();
                *s2 = if blk.length >= 2 {
                    recon[(blk.length - 2) * dim..(blk.length - 1) * dim].to_vec()
                } else {
                    blk.seed1.clone()
                };
            }
        }
    }
    Some(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::decode::decode;
    use crate::encode::{encode, encode_block};

    #[test]
    fn rejects_truncated_packets_and_trailing_bytes() {
        let t = 40;
        let dim = 4;
        let w: Vec<f32> = (0..t * dim).map(|i| ((i / dim) as f32 * 0.3).sin()).collect();
        let packet = encode(&w, t, dim, None);
        for (mut bytes, read) in [
            (to_wire(&packet), from_wire as fn(&[u8]) -> Option<Packet>),
            (to_wire_compact(&packet), from_wire_compact),
        ] {
            assert!(read(&bytes).is_some());
            for cut in 0..bytes.len() {
                assert!(read(&bytes[..cut]).is_none(), "accepted truncated packet at byte {cut}");
            }
            bytes.push(0);
            assert!(read(&bytes).is_none());
        }
    }

    #[test]
    fn rejects_invalid_residual_frames() {
        let wire = legacy_raw_packet();
        let packed_len_offset = wire.len() - 6;
        for packed in [
            &[0x00][..],                        // one value instead of two
            &[0x00, 0x80],                      // missing terminator
            &[0x00, 0x00, 0x00],                // extra value
            &[0x00, 0x80, 0x80, 0x80, 0x80, 0x10], // overflow in byte five
            &[0x00, 0x80, 0x80, 0x80, 0x80, 0x80, 0x00], // six-byte value
            &[0x00, 0x80, 0x00],                 // overlong zero
            &[0x00, 0x82, 0x00],                 // overlong nonzero
        ] {
            let mut bytes = wire[..packed_len_offset].to_vec();
            write_u32_le(&mut bytes, packed.len() as u32);
            bytes.extend_from_slice(packed);
            assert!(from_wire(&bytes).is_none(), "accepted residual frame {packed:?}");
        }
    }

    fn legacy_raw_packet() -> Vec<u8> {
        vec![
            b'E', b'N', 1,                       // magic and v1
            2, 0, 1, 0, 0, 0,                   // dimensions and length
            0, 0, 128, 63, 4, 0, 4, 0, 1, 0,    // alpha, spans, block count
            0, 0, 1, 0,                         // pairing
            0, 0, 128, 63, 0, 0, 0, 64,          // seed1
            0, 0, 0, 0, 0, 0, 0, 0,             // seed2
            3, 1, 0,                           // Raw, 1 frame
            0, 0, 0, 0, 2, 0, 0, 0, 2, 4,       // scale, varint size, +1, +2
        ]
    }

    #[test]
    fn reads_legacy_wire_versions() {
        let legacy = legacy_raw_packet();
        let packet = from_wire(&legacy).unwrap();
        assert_eq!(decode(&packet), [1.0, 2.0]);
        assert_eq!(packet.blocks[0].seed1, [1.0, 2.0]);
        assert!(from_wire_compact(&legacy).is_none());

        let mut compact = legacy[..19].to_vec();
        compact[2] = 2;
        compact.extend([3, 1, 0]);
        assert_eq!(decode(&from_wire_compact(&compact).unwrap()), [0.0, 0.0]);
        assert!(from_wire(&compact).is_none());
    }

    #[test]
    fn full_wire_preserves_raw_sample_bits_and_optional_pair_rms() {
        let w = [-0.0, 1.25, f32::from_bits(1), 3_000_000_000.0, f32::from_bits(0x7FC0_0001), -0.5];
        let mut packet = encode(&w[..4], 2, 2, None);
        let mut second = encode(&w[4..], 1, 2, None).blocks.remove(0);
        second.start = 2;
        second.pair_rms = Some(vec![1.0e-20]);
        packet.blocks.push(second);
        packet.length = 3;
        let wire = to_wire(&packet);
        let restored = from_wire(&wire).unwrap();
        assert_eq!(restored.blocks[0].pair_rms, None);
        assert_eq!(restored.blocks[1].pair_rms, Some(vec![1.0e-20]));
        assert!(decode(&restored).iter().zip(w).all(|(a, b)| a.to_bits() == b.to_bits()));
        assert_eq!(to_wire(&restored), wire);
    }

    #[test]
    fn full_wire_preserves_a_later_static_blocks_seeds() {
        let seed = [3.25, 3.25];
        let data = [3.25; 8];
        let mut packet = encode(&seed, 1, 2, None);
        let mut block = encode_block(&data, &seed, &[1.0, 2.0], 4, 2, 4);
        assert_eq!(block.mode, Mode::Static);
        block.start = packet.length;
        packet.length += block.length;
        packet.blocks.push(block);

        let restored = from_wire(&to_wire(&packet)).unwrap();
        assert_eq!(restored.blocks[1].seed1, seed);
        assert_eq!(restored.blocks[1].seed2, [1.0, 2.0]);
        assert_eq!(decode(&restored), [3.25; 10]);
    }

    #[test]
    fn wire_restores_contiguous_block_offsets() {
        let mut packet = encode(&[1.0, 2.0], 1, 2, None);
        let mut second = packet.blocks[0].clone();
        second.start = 1;
        second.residuals = vec![3.0, 4.0];
        let mut third = second.clone();
        third.start = 2;
        third.length = 2;
        third.residuals = vec![5.0, 6.0, 7.0, 8.0];
        packet.blocks.extend([second, third]);
        packet.length = 4;

        let full = from_wire(&to_wire(&packet)).unwrap();
        assert_eq!(decode(&full), vec![1.0, 2.0, 3.0, 4.0, 5.0, 6.0, 7.0, 8.0]);
        packet.blocks[0].seed2 = vec![-2.0, -1.0];
        packet.blocks[0].seed1 = vec![0.0, 1.0];
        packet.length += SEED_COUNT;
        for block in &mut packet.blocks {
            block.start += SEED_COUNT;
        }
        let full = from_wire(&to_wire(&packet)).unwrap();
        assert_eq!(decode(&full), vec![-2.0, -1.0, 0.0, 1.0, 1.0, 2.0, 3.0, 4.0, 5.0, 6.0, 7.0, 8.0]);
        let compact = from_wire_compact(&to_wire_compact(&packet)).unwrap();
        let starts: Vec<_> = compact.blocks.iter().map(|block| block.start).collect();
        assert_eq!(starts, [2, 3, 4]);
    }

    #[test]
    fn wire_rejects_inconsistent_frame_counts() {
        let packet = encode(&[1.0, 2.0, 3.0, 4.0], 2, 2, None);
        for (mut bytes, read) in [
            (to_wire(&packet), from_wire as fn(&[u8]) -> Option<Packet>),
            (to_wire_compact(&packet), from_wire_compact),
        ] {
            for length in [0_u32, 1, 3, 5] {
                bytes[5..9].copy_from_slice(&length.to_le_bytes());
                assert!(read(&bytes).is_none(), "accepted declared frame count {length}");
            }
        }
    }

    #[test]
    fn compact_checks_the_sample_budget_before_expanding_residuals() {
        let dim = 128_u16;
        let max_length = MAX_WIRE_VALUES / usize::from(dim);
        assert!(within_wire_budget(usize::from(dim), max_length));
        let over_budget = (max_length + 1) as u16;
        let mut header = to_wire_compact(&encode(&[], 0, usize::from(dim), None));
        header[5..9].copy_from_slice(&u32::from(over_budget).to_le_bytes());
        header[17..19].copy_from_slice(&1_u16.to_le_bytes());
        header.push(Mode::Static as u8);
        write_u16_le(&mut header, over_budget);
        assert!(from_wire_compact(&header).is_none());
    }

    #[test]
    fn compact_bounds_omitted_block_array_expansion() {
        let dim = 1024;
        let n_blocks = (MAX_WIRE_VALUES / dim) as u16;
        let mut bytes = to_wire_compact(&encode(&[], 0, dim, None));
        bytes[5..9].copy_from_slice(&u32::from(n_blocks).to_le_bytes());
        bytes[17..19].copy_from_slice(&n_blocks.to_le_bytes());
        for _ in 0..n_blocks {
            bytes.extend([Mode::Static as u8, 1, 0]);
        }
        assert!(within_wire_budget(dim, usize::from(n_blocks)));
        assert!(from_wire_compact(&bytes).is_none());
    }

    #[test]
    fn compact_preserves_highly_compressible_stationary_trajectories() {
        let dim = 256;
        let length = 1024;
        let pairing = (0..dim as i32).collect::<Vec<_>>();
        let packet = encode(&vec![0.0; length * dim], length, dim, Some(&pairing));
        let bytes = to_wire_compact(&packet);
        assert_eq!(bytes.len(), 19 + 3 * packet.blocks.len());
        let restored = from_wire_compact(&bytes).unwrap();
        assert_eq!(decode(&restored), vec![0.0; length * dim]);
    }

    #[test]
    fn f16_subnormals_decode_to_their_value() {
        assert_eq!(f16_to_f32(0x0001), 2f32.powi(-24));
        assert_eq!(f16_to_f32(0x0200), 2f32.powi(-15));
        assert_eq!(f16_to_f32(0x8001), -(2f32.powi(-24)));
    }

    #[test]
    fn zigzag_roundtrip() {
        for v in [-100, -1, 0, 1, 42, i32::MAX, i32::MIN + 1] {
            assert_eq!(zigzag_decode(zigzag_encode(v)), v);
        }
    }

    #[test]
    fn varint_roundtrip() {
        let values = vec![0, -1, 1, -128, 127, 1000, -1000, 0, 42, i32::MIN, i32::MAX];
        let mut packed = Vec::new();
        pack_varints(&mut packed, values.iter().copied());
        let mut bytes = packed.into_iter();
        for value in values {
            assert_eq!(read_varint(&mut bytes), Some(value));
        }
        assert_eq!(bytes.next(), None);
    }

    #[test]
    fn varint_single_byte() {
        let mut packed = Vec::new();
        pack_varints(&mut packed, [0, 1, 63]);
        assert_eq!(packed, [0, 2, 126]);
    }

    #[test]
    fn f16_roundtrip() {
        for v in [0.0_f32, 1.0, -1.0, 0.5, 100.0, 0.001] {
            let bits = f32_to_f16(v);
            let back = f16_to_f32(bits);
            let err = (v - back).abs();
            // f16 has ~3 decimal digits of precision
            assert!(
                err < v.abs() * 0.01 + 0.001,
                "f16 roundtrip: {v} → {back} (err={err})"
            );
        }
    }

    #[test]
    fn wire_full_roundtrip() {
        let dim = 4;
        let t = 60;
        let w: Vec<f32> = (0..t * dim)
            .map(|i| {
                let row = i / dim;
                (row as f64 * 0.3).sin() as f32
            })
            .collect();

        let packet = encode(&w, t, dim, None);
        let bytes = to_wire(&packet);

        assert!(bytes.len() > 19, "wire should have header + data");
        assert_eq!(bytes[0], b'E');
        assert_eq!(bytes[1], b'N');
        assert_eq!(bytes[2], WIRE_VERSION_FULL);

        let decoded = from_wire(&bytes).expect("should parse");
        assert_eq!(decoded.dim, dim);
        assert_eq!(decoded.length, t);
        assert_eq!(decoded.blocks.len(), packet.blocks.len());

        // Verify K,G roundtrip
        for (orig, dec) in packet.blocks.iter().zip(decoded.blocks.iter()) {
            assert_eq!(orig.mode, dec.mode);
            assert_eq!(orig.length, dec.length);
            assert_eq!(orig.seed1, dec.seed1);
            assert_eq!(orig.seed2, dec.seed2);
            assert_eq!(orig.pair_rms, dec.pair_rms);
            for j in 0..dim / 2 {
                // f32 precision loss from wire
                assert!((orig.macro_k[j].re as f32 - dec.macro_k[j].re as f32).abs() < 1e-5);
            }
        }
        let original = decode(&packet);
        assert!(decode(&decoded).iter().zip(original).all(|(a, b)| (a - b).abs() < 1e-4));
    }

    #[test]
    fn wire_compact_roundtrip() {
        let dim = 4;
        let t = 40;
        let w: Vec<f32> = (0..t * dim)
            .map(|i| (i as f64 * 0.1).cos() as f32)
            .collect();

        let packet = encode(&w, t, dim, None);
        let bytes = to_wire_compact(&packet);

        assert!(
            bytes.len() < to_wire(&packet).len(),
            "compact should be smaller than full"
        );

        let decoded = from_wire_compact(&bytes).expect("should parse compact");
        assert_eq!(decoded.dim, dim);
        assert_eq!(decoded.length, t);
    }

    #[test]
    fn wire_empty_packet() {
        let packet = encode(&[], 0, 4, None);
        let bytes = to_wire(&packet);
        let decoded = from_wire(&bytes).expect("should parse empty");
        assert_eq!(decoded.length, 0);
        assert!(decoded.blocks.is_empty());
    }

    #[test]
    fn in_budget_long_trajectory_stays_within_u16_block_limit() {
        let dim = 2;
        let t = 524_296 / dim; // 262,148 frames; previously split into 65,537 blocks and panicked
        assert!(within_wire_budget(dim, t));
        let w = vec![0.0_f32; t * dim];
        let packet = encode(&w, t, dim, None);
        assert!(packet.blocks.len() <= MAX_WIRE_BLOCKS);
        let full = from_wire(&to_wire(&packet)).expect("full deserialize");
        let compact = from_wire_compact(&to_wire_compact(&packet)).expect("compact deserialize");
        assert_eq!((full.length, compact.length), (t, t));
    }

    #[test]
    fn wire_compact_preserves_non_identity_pairing() {
        let dim = 4;
        let t = 40;
        let mut w = vec![0.0_f32; t * dim];
        for r in 0..t {
            w[r * dim] = (r as f64 * 0.25).sin() as f32;
            w[r * dim + 1] = 100.0 + r as f32;
            w[r * dim + 2] = (r as f64 * 0.25 + 0.1).sin() as f32;
            w[r * dim + 3] = -50.0 - r as f32;
        }
        let pairing = vec![0, 2, 1, 3];
        let packet = encode(&w, t, dim, Some(&pairing));
        let bytes = to_wire_compact(&packet);
        let restored = from_wire_compact(&bytes).expect("paired compact wire should parse");
        assert_eq!(restored.pairing, pairing);
        assert!(from_wire(&bytes).is_none());
    }

    #[test]
    fn wire_restores_energy_and_capture_metadata() {
        let dim = 4;
        let t = 80;
        let w: Vec<f32> = (0..t * dim)
            .map(|i| ((i / dim) as f64 * 0.2 + (i % dim) as f64 * 0.1).sin() as f32)
            .collect();
        let packet = encode(&w, t, dim, None);
        let restored = from_wire(&to_wire(&packet)).expect("full deserialize");
        assert!(restored.total_energy() > 0.0);
        assert!((restored.total_energy() - packet.total_energy()).abs() < 1.0);
        assert!(restored.capture() > 50.0);
    }

    #[test]
    fn legacy_v1_preserves_later_block_seeds() {
        let mut bytes = Vec::new();
        bytes.extend_from_slice(&WIRE_MAGIC);
        bytes.push(WIRE_VERSION_LEGACY_FULL);
        write_u16_le(&mut bytes, 2); // dim
        write_u32_le(&mut bytes, 5); // length = 1 + 4
        write_f32_le(&mut bytes, 1.0); // alpha
        write_u16_le(&mut bytes, 4); // macro
        write_u16_le(&mut bytes, 4); // micro
        write_u16_le(&mut bytes, 2); // n_blocks
        write_u16_le(&mut bytes, 0);
        write_u16_le(&mut bytes, 1);
        for v in [3.25_f32, 3.25, 3.25, 3.25] {
            write_f32_le(&mut bytes, v);
        }
        // Block 0: Static, length 1 (takes global_seed1 = [3.25, 3.25])
        bytes.push(Mode::Static as u8);
        write_u16_le(&mut bytes, 1);
        write_f32_le(&mut bytes, 0.0); // scale
        write_u32_le(&mut bytes, 2); // varint_len
        bytes.extend_from_slice(&[0, 0]);
        // Block 1: Static, length 4 (must inherit [3.25, 3.25] instead of [0.0, 0.0])
        bytes.push(Mode::Static as u8);
        write_u16_le(&mut bytes, 4);
        write_f32_le(&mut bytes, 0.0); // scale
        write_u32_le(&mut bytes, 8); // varint_len
        bytes.extend_from_slice(&[0; 8]);

        let packet = from_wire(&bytes).expect("legacy v1 should parse");
        assert_eq!(packet.blocks[1].seed1, [3.25, 3.25]);
        assert_eq!(packet.blocks[1].seed2, [3.25, 3.25]);
        assert_eq!(decode(&packet), [3.25; 10]);
        assert!((packet.total_energy() - 10.0 * 3.25 * 3.25).abs() < 1e-3);
    }
}
