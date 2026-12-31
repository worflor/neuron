// SPDX-FileCopyrightText: 2026 Woflo Labs
// SPDX-License-Identifier: LicenseRef-WLCSL-1.0
// See ../LICENSE.md.

//! Block decoding: the inverse of encode.
//!
//! Reconstructs the trajectory from oscillator parameters + quantized residuals.
//! `decode_block` is purely causal: micro seeds come from already-decoded data.

use crate::encode::dequantize;
use crate::predict::{from_complex, predict_all, to_complex};
use crate::segment::{is_permutation, undo_pairing};
use crate::types::{Block, Mode, Packet, SEED_COUNT};

/// Decode a single block back to a trajectory segment \[length × dim\]. `micro_size` is the
/// packet's `micro_block`, the sub-block span the encoder fitted its micro oscillators over.
///
/// Panics if the block has inconsistent dimensions or arrays. Use [`try_decode_block`] to
/// check caller-provided blocks.
#[must_use]
pub fn decode_block(block: &Block, dim: usize, micro_size: usize) -> Vec<f32> {
    try_decode_block(block, dim, micro_size).expect("invalid block shape")
}

/// Decode a caller-provided block or return `None` if its dimensions or arrays are inconsistent.
#[must_use]
pub fn try_decode_block(block: &Block, dim: usize, micro_size: usize) -> Option<Vec<f32>> {
    if dim == 0 || !dim.is_multiple_of(2) || !valid_block_shape(block, dim, micro_size) {
        return None;
    }
    Some(decode_valid_block(block, dim, micro_size))
}

pub(crate) fn valid_block_shape(block: &Block, dim: usize, micro_size: usize) -> bool {
    let p = dim / 2;
    if block.length.checked_mul(dim) != Some(block.residuals.len())
        || block.seed1.len() != dim || block.seed2.len() != dim
    {
        return false;
    }
    if matches!(block.mode, Mode::Cascaded | Mode::Linear)
        && (block.macro_k.len() != p || block.macro_g.len() != p || block.scales.len() != p
            || block.residuals.len() / 2 > isize::MAX as usize / std::mem::size_of::<num_complex::Complex64>())
    {
        return false;
    }
    block.mode != Mode::Cascaded
        || (block.micro_ks.len() == block.micro_gs.len()
            && block.micro_ks.len() <= block.length.div_ceil(micro_size.max(1))
            && block.micro_ks.iter().chain(&block.micro_gs).all(|coeffs| coeffs.len() == p))
}

fn decode_valid_block(block: &Block, dim: usize, micro_size: usize) -> Vec<f32> {
    let length = block.length;
    let p = dim / 2;

    match block.mode {
        Mode::Raw => block.residuals[..length * dim].to_vec(),

        Mode::Static => {
            // Repeat seed1 for every timestep
            let mut out = Vec::with_capacity(length * dim);
            for _ in 0..length {
                out.extend_from_slice(&block.seed1);
            }
            out
        }

        Mode::Linear | Mode::Cascaded => {
            // Macro prediction
            let s1_c = to_complex(&block.seed1, 1, dim);
            let s2_c = to_complex(&block.seed2, 1, dim);
            let macro_pred_c = predict_all(&s1_c, &s2_c, &block.macro_k, &block.macro_g, length);
            let macro_pred = from_complex(&macro_pred_c, length, p);

            // Dequantize residuals
            let resid = dequantize(&block.residuals, &block.scales, length, dim);

            if block.mode == Mode::Linear || block.micro_ks.is_empty() {
                // macro + residuals
                let mut out = vec![0.0_f32; length * dim];
                for i in 0..length * dim {
                    out[i] = macro_pred[i] + resid[i];
                }
                return out;
            }

            // Cascaded: spin up micro oscillators on sub-blocks
            let n_sub = block.micro_ks.len();
            let micro_size = micro_size.max(1);
            let mut micro_pred = vec![0.0_f32; length * dim];

            for si in 0..n_sub {
                let ss = si * micro_size;
                let se = (ss + micro_size).min(length);
                let sl = se - ss;
                if sl < 1 {
                    continue;
                }

                // Causal micro seeds from reconstructed macro_resid = micro_pred + resid
                let (ms2, ms1) = if ss >= SEED_COUNT {
                    let mut s2 = vec![0.0_f32; dim];
                    let mut s1 = vec![0.0_f32; dim];
                    for d in 0..dim {
                        s2[d] = micro_pred[(ss - 2) * dim + d] + resid[(ss - 2) * dim + d];
                        s1[d] = micro_pred[(ss - 1) * dim + d] + resid[(ss - 1) * dim + d];
                    }
                    (s2, s1)
                } else if ss == 1 {
                    let s2 = vec![0.0_f32; dim];
                    let mut s1 = vec![0.0_f32; dim];
                    for d in 0..dim {
                        s1[d] = micro_pred[d] + resid[d];
                    }
                    (s2, s1)
                } else {
                    (vec![0.0_f32; dim], vec![0.0_f32; dim])
                };

                let ms1_c = to_complex(&ms1, 1, dim);
                let ms2_c = to_complex(&ms2, 1, dim);
                let mp_c =
                    predict_all(&ms1_c, &ms2_c, &block.micro_ks[si], &block.micro_gs[si], sl);
                let mp = from_complex(&mp_c, sl, p);
                micro_pred[ss * dim..se * dim].copy_from_slice(&mp);
            }

            // macro + micro + residuals
            let mut out = vec![0.0_f32; length * dim];
            for i in 0..length * dim {
                out[i] = macro_pred[i] + micro_pred[i] + resid[i];
            }
            out
        }
    }
}

/// Decode a full Packet back to trajectory \[T × D\].
///
/// Panics if the packet has an invalid shape. Use [`try_decode`] to check caller-provided packets.
#[must_use]
pub fn decode(packet: &Packet) -> Vec<f32> {
    try_decode(packet).expect("invalid packet shape")
}

/// Decode a caller-provided packet or return `None` for inconsistent dimensions, pairing, or blocks.
#[must_use]
pub fn try_decode(packet: &Packet) -> Option<Vec<f32>> {
    let dim = packet.dim;
    let values = packet.length.checked_mul(dim)?;
    if (packet.length != 0 && (dim == 0 || !dim.is_multiple_of(2)))
        || values > isize::MAX as usize / std::mem::size_of::<f32>()
        || packet.pairs != dim / 2 || !is_permutation(&packet.pairing, dim)
        || !packet.has_block_coverage()
        || !packet.blocks.iter().all(|block| valid_block_shape(block, dim, packet.micro_block))
    {
        return None;
    }
    if packet.length == 0 {
        return Some(Vec::new());
    }

    let mut out = vec![0.0_f32; values];

    for blk in &packet.blocks {
        let decoded = decode_valid_block(blk, dim, packet.micro_block);
        let start = blk.start * dim;
        let end = start + blk.length * dim;
        out[start..end].copy_from_slice(&decoded[..blk.length * dim]);
    }

    // Restore seed samples for first block
    if let Some(first) = packet.blocks.first()
        && first.start >= SEED_COUNT
    {
        out[..dim].copy_from_slice(&first.seed2);
        out[dim..2 * dim].copy_from_slice(&first.seed1);
    }

    // Undo pairing to restore original dimension order
    Some(undo_pairing(&out, packet.length, dim, &packet.pairing))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::encode::{encode, encode_block};
    use std::f64::consts::PI;

    #[test]
    fn decode_raw_block() {
        let dim = 4;
        let data = vec![1.0_f32, 2.0, 3.0, 4.0, 5.0, 6.0, 7.0, 8.0]; // 2 samples
        let seed1 = vec![0.0_f32; dim];
        let seed2 = vec![0.0_f32; dim];

        let blk = encode_block(&data, &seed1, &seed2, 2, dim, 4);
        let decoded = decode_block(&blk, dim, 4);
        assert_eq!(decoded, data);
    }

    #[test]
    fn checked_decode_rejects_inconsistent_in_memory_packets() {
        let packet = encode(&[1.0, 2.0], 1, 2, None);
        assert_eq!(try_decode(&packet), Some(vec![1.0, 2.0]));

        let mut changed = packet.clone();
        changed.pairing = vec![1, 1];
        assert!(try_decode(&changed).is_none());

        let mut changed = packet.clone();
        changed.blocks[0].start = 1;
        assert!(try_decode(&changed).is_none());

        let mut changed = packet;
        let _ = changed.blocks[0].residuals.pop();
        assert!(try_decode(&changed).is_none());
        assert!(try_decode_block(&changed.blocks[0], 2, 4).is_none());
    }

    #[test]
    fn checked_decode_rejects_inconsistent_cascaded_arrays() {
        let mut packet = encode(&[1.0, 2.0], 1, 2, None);
        packet.blocks[0].mode = Mode::Cascaded;
        packet.blocks[0].micro_ks.push(vec![num_complex::Complex64::ZERO]);
        assert!(try_decode(&packet).is_none());
    }

    #[test]
    fn decode_static_block() {
        let dim = 4;
        let length = 10;
        let data = vec![0.0_f32; length * dim];
        let seed1 = vec![0.0_f32; dim];
        let seed2 = vec![0.0_f32; dim];

        let blk = encode_block(&data, &seed1, &seed2, length, dim, 4);
        assert_eq!(blk.mode, Mode::Static);
        let decoded = decode_block(&blk, dim, 4);
        assert_eq!(decoded.len(), length * dim);
        for &v in &decoded {
            assert!(v.abs() < 1e-6);
        }
    }

    #[test]
    fn encode_decode_cosine_roundtrip() {
        let dim = 4;
        let t = 60;
        let freq = 2.0 * PI / 12.0;

        let w: Vec<f32> = (0..t * dim)
            .map(|i| {
                let row = i / dim;
                let col = i % dim;
                (freq * row as f64 + col as f64 * 0.7).sin() as f32
            })
            .collect();

        let packet = encode(&w, t, dim, None);
        let decoded = decode(&packet);

        assert_eq!(decoded.len(), w.len());

        // Roundtrip error should be bounded (quantization + prediction)
        let mut max_err = 0.0_f32;
        for (a, b) in w.iter().zip(decoded.iter()) {
            let err = (a - b).abs();
            if err > max_err {
                max_err = err;
            }
        }

        // With 8-bit quantization, error is bounded
        assert!(
            max_err < 0.05,
            "max roundtrip error = {max_err} (should be small for smooth signal)"
        );
    }

    #[test]
    fn encode_decode_ramp_roundtrip() {
        let dim = 6;
        let t = 80;

        let w: Vec<f32> = (0..t * dim)
            .map(|i| {
                let row = i / dim;
                (row as f32) * 0.01
            })
            .collect();

        let packet = encode(&w, t, dim, None);
        let decoded = decode(&packet);

        let mut max_err = 0.0_f32;
        for (a, b) in w.iter().zip(decoded.iter()) {
            let err = (a - b).abs();
            if err > max_err {
                max_err = err;
            }
        }

        // Linear ramp should be nearly perfect (linear mode)
        assert!(max_err < 0.02, "ramp roundtrip error = {max_err}");
    }

    #[test]
    fn cascaded_blocks_decode_on_the_encoders_sub_blocks() {
        // length 10 over micro 4: the encoder fits spans 0..4 and 4..8. A decoder that re-derived
        // the span from length / n_sub (5) put the micro oscillators back on 0..5 and 5..10.
        let dim = 4;
        let length = 10;
        let mut cascaded = 0;
        for k in 1..=24 {
            let f1 = 0.15 * f64::from(k);
            let data: Vec<f32> = (0..length * dim)
                .map(|i| {
                    let (row, col) = ((i / dim) as f64, (i % dim) as f64);
                    ((f1 * row + col).sin() + 0.6 * (3.7 * f1 * row + 0.3 * col).cos()) as f32
                })
                .collect();
            let seed1 = vec![0.1_f32; dim];
            let seed2 = vec![0.05_f32; dim];
            let blk = encode_block(&data, &seed1, &seed2, length, dim, 4);
            if blk.mode != Mode::Cascaded {
                continue;
            }
            cascaded += 1;
            let decoded = decode_block(&blk, dim, 4);
            let max_err = data.iter().zip(&decoded).map(|(a, b)| (a - b).abs()).fold(0.0_f32, f32::max);
            assert!(max_err < 0.1, "signal {k}: cascaded round trip error {max_err}");
        }
        assert!(cascaded > 0, "no probe signal encoded as cascaded");
    }

    #[test]
    fn encode_decode_preserves_energy() {
        let dim = 4;
        let t = 100;
        let freq = 2.0 * PI / 16.0;

        let w: Vec<f32> = (0..t * dim)
            .map(|i| {
                let row = i / dim;
                let col = i % dim;
                (freq * row as f64 * (col + 1) as f64).cos() as f32
            })
            .collect();

        let orig_energy: f64 = w.iter().map(|&x| f64::from(x) * f64::from(x)).sum();

        let packet = encode(&w, t, dim, None);
        let decoded = decode(&packet);
        let dec_energy: f64 = decoded.iter().map(|&x| f64::from(x) * f64::from(x)).sum();

        // Energy should be within 50% (quantization loses some)
        let ratio = dec_energy / orig_energy;
        assert!(
            ratio > 0.90 && ratio < 1.10,
            "energy ratio = {ratio} (should be ~1.0)"
        );
    }
}
