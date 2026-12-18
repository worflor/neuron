// SPDX-FileCopyrightText: 2026 Woflo Labs
// SPDX-License-Identifier: LicenseRef-WLCSL-1.0
// See ../LICENSE.md.

//! Brain file I/O: save and load .engram files.
//!
//! Format: binary sections (not ZIP, for minimal dependencies).
//!
//! Layout:
//!   [MAGIC: 4B "ENBR"]
//!   [VERSION: 1B]
//!   [DIM: 4B LE]
//!   [PAIRS: 4B LE]
//!   [ALPHA: 4B LE f32]
//!   [`TOTAL_ABSORBED`: 4B LE]
//!   [`NEXT_WELL_ID`: 4B LE]
//!   [`NAME_LEN`: 2B LE] [NAME: utf8]
//!   [`REF_PAIRING_PRESENT`: 1B] [if present: DIM × 4B LE i32]
//!   [`N_WELLS`: 4B LE]
//!   for each well:
//!     [`WELL_NAME_LEN`: 2B LE] [`WELL_NAME`: utf8]
//!     [COUNT: 4B LE]
//!     [`SUM_K`: PAIRS × 16B (re:f64 + im:f64)]
//!   [`N_DREAM`: 4B LE]
//!   for each dream entry:
//!     [K: PAIRS × 16B] [G: PAIRS × 16B] [S: PAIRS × 4B f32]

use crate::brain::{Brain, DreamEntry, Well};
use crate::segment::is_permutation;
use num_complex::Complex64;

const MAGIC: [u8; 4] = *b"ENBR";
const VERSION: u8 = 1;
const MAX_BRAIN_DIM: usize = 4096;
const MAX_BRAIN_BYTES: usize = 128 * 1024 * 1024;
const MAX_BRAIN_WELLS: usize = 65536;

fn valid_dimension(dim: usize, pairs: usize) -> bool {
    (2..=MAX_BRAIN_DIM).contains(&dim) && dim.is_multiple_of(2) && pairs == dim / 2
}

fn serialized_size(brain: &Brain) -> Option<usize> {
    let p = brain.pairs;
    if !valid_dimension(brain.dim, p) || !brain.alpha.is_finite() || brain.wells.len() > MAX_BRAIN_WELLS
        || brain.dream.len() > brain.dream_capacity()
    {
        return None;
    }
    u32::try_from(brain.total_absorbed).ok()?;
    u32::try_from(brain.next_well_id).ok()?;
    u16::try_from(brain.name.len()).ok()?;
    let mut size = 36 + brain.name.len() + brain.dream.len() * p * 36;
    if let Some(pairing) = &brain.reference_pairing {
        if !is_permutation(pairing, brain.dim) {
            return None;
        }
        size += pairing.len() * 4;
    }
    for (name, well) in &brain.wells {
        u16::try_from(name.len()).ok()?;
        u32::try_from(well.count).ok()?;
        size = size.checked_add(6 + name.len() + p * 16)?;
        if well.sum_k.len() != p
            || well.sum_k.iter().any(|c| !c.is_finite())
            || size > MAX_BRAIN_BYTES
        {
            return None;
        }
    }
    if size > MAX_BRAIN_BYTES
        || brain.dream.iter().any(|entry| {
            entry.k.len() != p
                || entry.g.len() != p
                || entry.s.len() != p
                || entry.k.iter().chain(&entry.g).any(|c| !c.is_finite())
                || entry.s.iter().any(|v| !v.is_finite())
        })
    {
        return None;
    }
    Some(size)
}

/// Serialize a Brain to bytes.
///
/// Panics if the brain has malformed shapes or exceeds the reader's format limits.
#[must_use]
pub fn save(brain: &Brain) -> Vec<u8> {
    try_save(brain).expect("brain exceeds format limits or has malformed shapes")
}

/// Serialize a brain or return `None` for inconsistent shapes or unrepresentable fields.
#[must_use]
pub fn try_save(brain: &Brain) -> Option<Vec<u8>> {
    let p = brain.pairs;
    let mut buf = Vec::with_capacity(serialized_size(brain)?);

    // Header
    buf.extend_from_slice(&MAGIC);
    buf.push(VERSION);
    buf.extend_from_slice(&(brain.dim as u32).to_le_bytes());
    buf.extend_from_slice(&(brain.pairs as u32).to_le_bytes());
    buf.extend_from_slice(&brain.alpha.to_le_bytes());
    buf.extend_from_slice(&(brain.total_absorbed as u32).to_le_bytes());
    buf.extend_from_slice(&(brain.next_well_id as u32).to_le_bytes());

    // Name
    let name_bytes = brain.name.as_bytes();
    buf.extend_from_slice(&(name_bytes.len() as u16).to_le_bytes());
    buf.extend_from_slice(name_bytes);

    // Reference pairing
    if let Some(ref pairing) = brain.reference_pairing {
        buf.push(1);
        for &v in pairing {
            buf.extend_from_slice(&v.to_le_bytes());
        }
    } else {
        buf.push(0);
    }

    // Wells — emit in a canonical (name-sorted) order so the serialized form is
    // deterministic regardless of HashMap iteration order. Load rebuilds the map either
    // way, so this is a pure canonicalization (KNOCKBACK relies on it for reproducible
    // brain bytes; see neuron::twin determinism tests).
    buf.extend_from_slice(&(brain.wells.len() as u32).to_le_bytes());
    let mut wells: Vec<(&String, &Well)> = brain.wells.iter().collect();
    wells.sort_by(|a, b| a.0.cmp(b.0));
    for (name, well) in wells {
        let name_bytes = name.as_bytes();
        buf.extend_from_slice(&(name_bytes.len() as u16).to_le_bytes());
        buf.extend_from_slice(name_bytes);
        buf.extend_from_slice(&(well.count as u32).to_le_bytes());
        for j in 0..p {
            buf.extend_from_slice(&well.sum_k[j].re.to_le_bytes());
            buf.extend_from_slice(&well.sum_k[j].im.to_le_bytes());
        }
    }

    // Dream buffer
    buf.extend_from_slice(&(brain.dream.len() as u32).to_le_bytes());
    for entry in &brain.dream {
        for j in 0..p {
            buf.extend_from_slice(&entry.k[j].re.to_le_bytes());
            buf.extend_from_slice(&entry.k[j].im.to_le_bytes());
        }
        for j in 0..p {
            buf.extend_from_slice(&entry.g[j].re.to_le_bytes());
            buf.extend_from_slice(&entry.g[j].im.to_le_bytes());
        }
        for j in 0..p {
            buf.extend_from_slice(&entry.s[j].to_le_bytes());
        }
    }

    Some(buf)
}

/// Deserialize a Brain from bytes.
#[must_use]
pub fn load(data: &[u8]) -> Option<Brain> {
    if !(5..=MAX_BRAIN_BYTES).contains(&data.len()) || data[..4] != MAGIC {
        return None;
    }
    let mut pos = 4;

    let version = data[pos];
    pos += 1;
    if version != VERSION {
        return None;
    }

    let dim = read_u32(data, &mut pos)? as usize;
    let pairs = read_u32(data, &mut pos)? as usize;
    let alpha = read_f32(data, &mut pos)?;
    let total_absorbed = read_u32(data, &mut pos)? as usize;
    let next_well_id = read_u32(data, &mut pos)? as usize;
    if !valid_dimension(dim, pairs) || !alpha.is_finite() {
        return None;
    }
    let mut brain = Brain::new(dim, alpha);

    // Name
    let name_len = read_u16(data, &mut pos)? as usize;
    let name_bytes = take(data, &mut pos, name_len)?;
    let name = std::str::from_utf8(name_bytes)
        .ok()?
        .to_string();

    // Reference pairing
    let has_pairing = *take(data, &mut pos, 1)?.first()?;
    let reference_pairing = if has_pairing == 1 {
        if dim > data.len().saturating_sub(pos) / 4 {
            return None;
        }
        let mut pairing = Vec::with_capacity(dim);
        for _ in 0..dim {
            pairing.push(read_i32(data, &mut pos)?);
        }
        if !is_permutation(&pairing, dim) {
            return None;
        }
        Some(pairing)
    } else if has_pairing == 0 {
        None
    } else {
        return None;
    };

    // Wells
    let n_wells = read_u32(data, &mut pos)? as usize;
    let well_payload = pairs.checked_mul(16)?;
    let min_well_size = 6_usize.checked_add(well_payload)?;
    if n_wells > MAX_BRAIN_WELLS || n_wells > data.len().saturating_sub(pos) / min_well_size {
        return None;
    }
    let mut wells = std::collections::HashMap::with_capacity(n_wells);
    for _ in 0..n_wells {
        let wname_len = read_u16(data, &mut pos)? as usize;
        let wname_bytes = take(data, &mut pos, wname_len)?;
        let wname = std::str::from_utf8(wname_bytes)
            .ok()?
            .to_string();
        let std::collections::hash_map::Entry::Vacant(well) = wells.entry(wname) else {
            return None;
        };
        let count = read_u32(data, &mut pos)? as usize;
        let mut sum_k = Vec::with_capacity(pairs);
        for _ in 0..pairs {
            let re = read_f64(data, &mut pos)?;
            let im = read_f64(data, &mut pos)?;
            if !re.is_finite() || !im.is_finite() {
                return None;
            }
            sum_k.push(Complex64::new(re, im));
        }
        well.insert(Well { sum_k, count });
    }

    // Dream buffer
    let n_dream = read_u32(data, &mut pos)? as usize;
    let dream_item_size = pairs.checked_mul(36)?;
    if n_dream > brain.dream_capacity()
        || n_dream.checked_mul(dream_item_size)? != data.len().checked_sub(pos)? {
        return None;
    }
    let mut dream = Vec::with_capacity(n_dream);
    for _ in 0..n_dream {
        let mut k = Vec::with_capacity(pairs);
        for _ in 0..pairs {
            let re = read_f64(data, &mut pos)?;
            let im = read_f64(data, &mut pos)?;
            if !re.is_finite() || !im.is_finite() {
                return None;
            }
            k.push(Complex64::new(re, im));
        }
        let mut g = Vec::with_capacity(pairs);
        for _ in 0..pairs {
            let re = read_f64(data, &mut pos)?;
            let im = read_f64(data, &mut pos)?;
            if !re.is_finite() || !im.is_finite() {
                return None;
            }
            g.push(Complex64::new(re, im));
        }
        let mut s = Vec::with_capacity(pairs);
        for _ in 0..pairs {
            let v = read_f32(data, &mut pos)?;
            if !v.is_finite() {
                return None;
            }
            s.push(v);
        }
        dream.push(DreamEntry { k, g, s });
    }

    brain.name = name;
    brain.wells = wells;
    brain.reference_pairing = reference_pairing;
    brain.dream = dream;
    brain.total_absorbed = total_absorbed;
    brain.next_well_id = next_well_id;

    (pos == data.len()).then_some(brain)
}

// --- LE helpers ---

fn take<'a>(data: &'a [u8], pos: &mut usize, len: usize) -> Option<&'a [u8]> {
    let end = pos.checked_add(len)?;
    let bytes = data.get(*pos..end)?;
    *pos = end;
    Some(bytes)
}

fn read_u16(data: &[u8], pos: &mut usize) -> Option<u16> {
    Some(u16::from_le_bytes(take(data, pos, 2)?.try_into().ok()?))
}

fn read_u32(data: &[u8], pos: &mut usize) -> Option<u32> {
    Some(u32::from_le_bytes(take(data, pos, 4)?.try_into().ok()?))
}

fn read_i32(data: &[u8], pos: &mut usize) -> Option<i32> {
    Some(i32::from_le_bytes(take(data, pos, 4)?.try_into().ok()?))
}

fn read_f32(data: &[u8], pos: &mut usize) -> Option<f32> {
    Some(f32::from_le_bytes(take(data, pos, 4)?.try_into().ok()?))
}

fn read_f64(data: &[u8], pos: &mut usize) -> Option<f64> {
    Some(f64::from_le_bytes(take(data, pos, 8)?.try_into().ok()?))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn load_requires_a_permutation_for_reference_pairing() {
        let mut brain = Brain::new(4, 0.01);
        let pairing = vec![2, 0, 3, 1];
        brain.reference_pairing = Some(pairing.clone());
        let bytes = save(&brain);
        assert_eq!(load(&bytes).unwrap().reference_pairing, Some(pairing));

        for pairing in [[2_i32, 0, 3, 3], [2, -1, 3, 1], [2, 0, 4, 1]] {
            let mut changed = bytes.clone();
            for (field, index) in changed[28..44].chunks_exact_mut(4).zip(pairing) {
                field.copy_from_slice(&index.to_le_bytes());
            }
            assert!(load(&changed).is_none());
        }
    }

    #[test]
    fn wider_brains_and_larger_well_registries_still_roundtrip() {
        let wide = Brain::new(1026, 0.01);
        assert_eq!(load(&save(&wide)).unwrap().dim, wide.dim);

        let mut brain = Brain::new(2, 0.01);
        for i in 0..4097 {
            brain.wells.insert(i.to_string(), Well::new(1));
        }
        assert_eq!(load(&save(&brain)).unwrap().wells.len(), brain.wells.len());
    }

    #[test]
    fn checked_save_rejects_unrepresentable_names_and_shapes() {
        let mut brain = Brain::new(2, 0.01);
        brain.name = "a".repeat(usize::from(u16::MAX) + 1);
        assert!(try_save(&brain).is_none());
        brain.name.clear();
        brain.wells.insert("short".into(), Well::new(0));
        assert!(try_save(&brain).is_none());
    }

    #[test]
    fn save_load_empty_brain() {
        let brain = Brain::new(8, 0.005);
        let bytes = save(&brain);
        let loaded = load(&bytes).expect("should load");

        assert_eq!(loaded.dim, 8);
        assert_eq!(loaded.pairs, 4);
        assert!((loaded.alpha - 0.005).abs() < 1e-6);
        assert!(loaded.wells.is_empty());
        assert!(loaded.dream.is_empty());
    }

    #[test]
    fn save_load_with_wells() {
        let mut brain = Brain::new(8, 0.005);
        brain.name = "Alexandria".into();

        // Add some wells
        let mut w = Well::new(4);
        w.sum_k = vec![Complex64::new(1.5, -0.3); 4];
        w.count = 42;
        brain.wells.insert("physics".into(), w);

        let mut w2 = Well::new(4);
        w2.sum_k = vec![Complex64::new(-0.7, 2.1); 4];
        w2.count = 100;
        brain.wells.insert("biology".into(), w2);

        brain.reference_pairing = Some(vec![0, 1, 2, 3, 4, 5, 6, 7]);
        brain.total_absorbed = 500;

        let bytes = save(&brain);
        let loaded = load(&bytes).expect("should load");

        assert_eq!(loaded.name, "Alexandria");
        assert_eq!(loaded.wells.len(), 2);
        assert_eq!(loaded.wells["physics"].count, 42);
        assert!((loaded.wells["physics"].sum_k[0].re - 1.5).abs() < 1e-10);
        assert_eq!(loaded.total_absorbed, 500);
        assert!(loaded.reference_pairing.is_some());
    }

    #[test]
    fn save_load_with_dream() {
        let mut brain = Brain::new(4, 0.01);
        let p = 2;

        for i in 0..5 {
            brain.dream.push(DreamEntry {
                k: vec![Complex64::new(f64::from(i) * 0.1, 0.0); p],
                g: vec![Complex64::new(0.0, f64::from(i) * 0.2); p],
                s: vec![i as f32 * 0.5; p],
            });
        }

        let bytes = save(&brain);
        let loaded = load(&bytes).expect("should load");

        assert_eq!(loaded.dream.len(), 5);
        assert!((loaded.dream[3].k[0].re - 0.3).abs() < 1e-10);
        assert!((loaded.dream[3].s[0] - 1.5).abs() < 1e-5);
    }

    #[test]
    fn save_load_roundtrip_after_absorb() {
        let mut brain = Brain::new(8, 0.005);

        // Absorb a few trajectories
        for i in 0..10 {
            let traj: Vec<f32> = (0..50 * 8)
                .map(|j| ((f64::from(j) + f64::from(i) * 100.0) * 0.1).sin() as f32)
                .collect();
            brain.fast_absorb(&traj, 50, Some("domain_a"));
        }

        let bytes = save(&brain);
        let loaded = load(&bytes).expect("should load");

        assert_eq!(loaded.total_absorbed, brain.total_absorbed);
        assert_eq!(loaded.wells.len(), brain.wells.len());
        assert_eq!(loaded.dream.len(), brain.dream.len());

        // Check well K values match
        for (name, well) in &brain.wells {
            let lw = &loaded.wells[name];
            assert_eq!(lw.count, well.count);
            for j in 0..brain.pairs {
                assert!((lw.sum_k[j] - well.sum_k[j]).norm() < 1e-10);
            }
        }
    }

    #[test]
    fn bad_magic_returns_none() {
        assert!(load(b"XXXX").is_none());
        assert!(load(b"").is_none());
        assert!(load(b"ENB").is_none());
    }

    #[test]
    fn every_truncated_prefix_returns_none() {
        let bytes = save(&Brain::new(8, 0.005));
        for end in 0..bytes.len() {
            assert!(load(&bytes[..end]).is_none(), "accepted prefix ending at {end}");
        }
    }

    #[test]
    fn hostile_counts_return_none_without_allocating_from_them() {
        let bytes = save(&Brain::new(8, 0.005));

        let mut huge_wells = bytes.clone();
        huge_wells[28..32].copy_from_slice(&u32::MAX.to_le_bytes());
        assert!(load(&huge_wells).is_none());

        let mut huge_dream = bytes;
        huge_dream[32..36].copy_from_slice(&u32::MAX.to_le_bytes());
        assert!(load(&huge_dream).is_none());

        let mut huge_dimension = save(&Brain::new(8, 0.005));
        let dim = u32::MAX - 1;
        huge_dimension[5..9].copy_from_slice(&dim.to_le_bytes());
        huge_dimension[9..13].copy_from_slice(&(dim / 2).to_le_bytes());
        assert!(load(&huge_dimension).is_none());
    }

    #[test]
    fn load_rejects_degenerate_dimensions_and_excess_dream_entries() {
        let brain = Brain::new(2, 0.005);
        let empty = save(&brain);
        for dim in [0_u32, 1, 3] {
            let mut bytes = empty.clone();
            bytes[5..9].copy_from_slice(&dim.to_le_bytes());
            bytes[9..13].copy_from_slice(&(dim / 2).to_le_bytes());
            assert!(load(&bytes).is_none());
        }

        let mut bytes = empty;
        let count = brain.dream_capacity() + 1;
        bytes[32..36].copy_from_slice(&(count as u32).to_le_bytes());
        bytes.resize(bytes.len() + count * 36, 0);
        assert!(load(&bytes).is_none());
    }

    #[test]
    fn load_rejects_duplicate_well_names() {
        let mut brain = Brain::new(2, 0.005);
        brain.wells.insert("a".into(), Well::new(1));
        brain.wells.insert("b".into(), Well::new(1));
        let mut bytes = save(&brain);
        assert_eq!(load(&bytes).unwrap().wells.len(), 2);
        let second_name = 32 + (2 + 1 + 4 + 16) + 2;
        assert_eq!(bytes[second_name], b'b');
        bytes[second_name] = b'a';
        assert!(load(&bytes).is_none());
    }

    #[test]
    fn try_save_and_load_reject_non_finite_values() {
        let mut brain = Brain::new(2, 0.005);
        let mut well = Well::new(1);
        well.sum_k[0] = Complex64::new(f64::NAN, 0.0);
        brain.wells.insert("bad".into(), well);
        assert!(try_save(&brain).is_none());

        let mut clean = Brain::new(2, 0.005);
        clean.wells.insert("good".into(), Well::new(1));
        let mut bytes = save(&clean);
        bytes[13..17].copy_from_slice(&f32::NAN.to_le_bytes());
        assert!(load(&bytes).is_none());
    }
}
