// SPDX-FileCopyrightText: 2026 Woflo Labs
// SPDX-License-Identifier: LicenseRef-WLCSL-1.0
// See ../LICENSE.md.

//! The Engram brain: wells, dream buffer, measurement, and absorption.
//!
//! The brain is a constant-size knowledge base that stores:
//! - Wells: per-domain running means of eigenvalue centroids
//! - Dream buffer: circular history of recent K,G,S entries
//! - Reference pairing: shared coordinate system for all encodes
//!
//! No training loop. All thresholds derive from the data.

use num_complex::Complex64;
use std::collections::HashMap;

use crate::encode::encode;
use crate::fit::fit_all;
use crate::predict::{energy, to_complex};
use crate::segment::{derive_pairing, is_permutation};
use crate::types::{Block, DRIFT_WEIGHT, MACHINE_EPS, MIN_BLOCK, Mode, Packet, TEXTURE_WEIGHT};

/// Minimum blocks before a well is considered "established" for threshold calibration.
const MIN_WELL_BLOCKS: usize = 10;

/// Dream buffer capacity per dimension (cap = max(500, dim * this)).
const DREAM_CAP_PER_DIM: usize = 4;

/// A single well: running sufficient statistics in eigenvalue space.
#[derive(Debug, Clone)]
pub struct Well {
    /// Running sum of K eigenvalue vectors (complex, length P).
    pub sum_k: Vec<Complex64>,
    /// Observation count (number of blocks absorbed).
    pub count: usize,
}

impl Well {
    /// Create an empty well for P pairs.
    #[must_use]
    pub fn new(p: usize) -> Self {
        Self {
            sum_k: vec![Complex64::ZERO; p],
            count: 0,
        }
    }

    /// The centroid: mean K across all absorbed blocks.
    #[must_use]
    pub fn centroid(&self) -> Vec<Complex64> {
        if self.count == 0 {
            return self.sum_k.clone();
        }
        let inv = 1.0 / self.count as f64;
        self.sum_k.iter().map(|&k| k * inv).collect()
    }

    /// Absorb a K vector into this well.
    ///
    /// Panics if the vector length differs from the well size or the count overflows.
    pub fn absorb(&mut self, k: &[Complex64]) {
        self.try_absorb(k).expect("invalid well observation");
    }

    /// Absorb a matching K vector, or return `None` without updating the well.
    pub fn try_absorb(&mut self, k: &[Complex64]) -> Option<()> {
        if k.len() != self.sum_k.len() {
            return None;
        }
        let count = self.count.checked_add(1)?;
        for (s, &kv) in self.sum_k.iter_mut().zip(k.iter()) {
            *s += kv;
        }
        self.count = count;
        Some(())
    }
}

/// A dream buffer entry: one article's K, G, and `pair_rms` means.
#[derive(Debug, Clone)]
pub struct DreamEntry {
    pub k: Vec<Complex64>,
    pub g: Vec<Complex64>,
    pub s: Vec<f32>, // pair_rms
}

/// The Engram brain.
#[derive(Debug, Clone)]
pub struct Brain {
    /// Embedding dimension.
    pub dim: usize,
    /// Number of oscillator pairs (dim / 2).
    pub pairs: usize,
    /// Projection temperature.
    pub alpha: f32,

    /// Identity metadata.
    pub name: String,

    /// Wells: name → sufficient statistics.
    pub wells: HashMap<String, Well>,

    /// Reference pairing for consistent coordinate system.
    pub reference_pairing: Option<Vec<i32>>,

    /// Dream buffer (circular, newest at end).
    pub dream: Vec<DreamEntry>,

    /// Total articles absorbed.
    pub total_absorbed: usize,

    /// Next auto-generated well ID.
    pub(crate) next_well_id: usize,

    // --- Caches (invalidated on absorb) ---
    centroid_cache: Option<HashMap<String, Vec<Complex64>>>,
    global_centroid_cache: Option<Vec<Complex64>>,
}

impl Brain {
    /// Create a new empty brain.
    #[must_use]
    pub fn new(dim: usize, alpha: f32) -> Self {
        Self {
            dim,
            pairs: dim / 2,
            alpha,
            name: String::new(),
            wells: HashMap::new(),
            reference_pairing: None,
            dream: Vec::new(),
            total_absorbed: 0,
            next_well_id: 0,
            centroid_cache: None,
            global_centroid_cache: None,
        }
    }

    /// Dream buffer capacity.
    #[must_use]
    pub fn dream_capacity(&self) -> usize {
        500_usize.max(self.dim.saturating_mul(DREAM_CAP_PER_DIM))
    }

    fn valid_dimensions(&self) -> bool {
        self.dim > 0 && self.dim.is_multiple_of(2) && self.pairs == self.dim / 2
    }

    fn valid_trajectory(&self, data: &[f32], t: usize) -> bool {
        self.valid_dimensions()
            && self.alpha.is_finite()
            && t.checked_mul(self.dim)
                .and_then(|len| data.get(..len))
                .is_some_and(|slice| slice.iter().all(|v| v.is_finite()))
            && self.reference_pairing.as_deref().is_none_or(|p| is_permutation(p, self.dim))
    }

    fn valid_well_shapes(&self) -> bool {
        self.wells.values().all(|well| well.sum_k.len() == self.pairs)
            && self.centroid_cache.as_ref().is_none_or(|cache| {
                cache.values().all(|centroid| centroid.len() == self.pairs)
            })
    }

    /// Invalidate all caches (must be called after any absorb).
    fn invalidate_caches(&mut self) {
        self.centroid_cache = None;
        self.global_centroid_cache = None;
    }

    fn ensure_centroid_cache(&mut self) {
        if self.centroid_cache.is_none() {
            self.centroid_cache = Some(
                self.wells
                    .iter()
                    .map(|(name, well)| (name.clone(), well.centroid()))
                    .collect(),
            );
        }
    }

    /// Get all well centroids (cached).
    pub fn well_centroids(&mut self) -> &HashMap<String, Vec<Complex64>> {
        self.centroid_cache.get_or_insert_with(|| {
            self.wells.iter().map(|(name, well)| (name.clone(), well.centroid())).collect()
        })
    }

    /// Global centroid: mean across all well centroids.
    pub fn global_centroid(&mut self) -> Option<Vec<Complex64>> {
        if let Some(centroid) = &self.global_centroid_cache {
            return (centroid.len() == self.pairs).then(|| centroid.clone());
        }

        self.ensure_centroid_cache();
        let centroids = self.centroid_cache.as_ref()?;
        if centroids.is_empty() || centroids.values().any(|c| c.len() != self.pairs) {
            return None;
        }

        let p = self.pairs;
        let n = centroids.len() as f64;
        let mut gc = vec![Complex64::ZERO; p];
        for c in centroids.values() {
            for j in 0..p {
                gc[j] += c[j];
            }
        }
        for g in &mut gc {
            *g /= n;
        }

        self.global_centroid_cache = Some(gc.clone());
        Some(gc)
    }

    /// Find the nearest well to an observation centroid.
    /// Returns (`well_name`, `rms_distance`), or the unknown result if no compatible well exists.
    pub fn nearest_well(&mut self, obs_centroid: &[Complex64]) -> (String, f64) {
        self.ensure_centroid_cache();
        let Some(centroids) = self.centroid_cache.as_ref() else {
            return ("unknown".into(), 50.0);
        };
        if obs_centroid.len() != self.pairs || centroids.is_empty()
            || centroids.values().any(|c| c.len() != self.pairs)
        {
            return ("unknown".into(), 50.0);
        }

        let p = self.pairs;
        let mut best_name = String::new();
        let mut best_sq = f64::MAX;

        for (name, centroid) in centroids {
            let mut sum_sq = 0.0;
            for j in 0..p {
                let diff = obs_centroid[j] - centroid[j];
                sum_sq += diff.norm_sqr();
            }
            if sum_sq < best_sq {
                best_sq = sum_sq;
                best_name.clone_from(name);
            }
        }

        (best_name, (best_sq / p as f64).sqrt())
    }

    /// Single-pass fused equivalent of `nearest_well` + `well_profile`: computes each well's
    /// complex RMS distance once instead of twice.
    fn measure_wells(&mut self, obs_centroid: &[Complex64]) -> (String, f64, HashMap<String, f64>) {
        self.ensure_centroid_cache();
        let p = self.pairs;
        let Some(centroids) = self.centroid_cache.as_ref() else {
            return ("unknown".into(), 50.0, HashMap::new());
        };
        if p == 0 || obs_centroid.len() != p {
            return ("unknown".into(), 50.0, HashMap::new());
        }
        let all_compatible = !centroids.is_empty() && centroids.values().all(|c| c.len() == p);
        let mut best_name = String::new();
        let mut best_sq = f64::MAX;
        let mut profile = HashMap::new();
        let inv_p = 1.0 / p as f64;

        for (name, centroid) in centroids {
            if centroid.len() != p {
                continue;
            }
            let mut sum_sq = 0.0;
            for j in 0..p {
                let diff = obs_centroid[j] - centroid[j];
                sum_sq += diff.norm_sqr();
            }
            if all_compatible && sum_sq < best_sq {
                best_sq = sum_sq;
                best_name.clone_from(name);
            }
            if self.wells.get(name).is_some_and(|w| w.count >= MIN_WELL_BLOCKS) {
                profile.insert(name.clone(), (sum_sq * inv_p).sqrt());
            }
        }

        if all_compatible {
            (best_name, (best_sq * inv_p).sqrt(), profile)
        } else {
            ("unknown".into(), 50.0, profile)
        }
    }

    /// Distance from an observation centroid to every established well.
    /// Returns distances for compatible wells with count >= `MIN_WELL_BLOCKS`.
    pub fn well_profile(&mut self, obs_centroid: &[Complex64]) -> HashMap<String, f64> {
        let p = self.pairs;
        let mut profile = HashMap::new();
        if obs_centroid.len() != p {
            return profile;
        }
        self.ensure_centroid_cache();
        let Some(centroids) = self.centroid_cache.as_ref() else {
            return profile;
        };

        for (name, centroid) in centroids {
            if centroid.len() == p && self
                .wells
                .get(name)
                .is_some_and(|w| w.count >= MIN_WELL_BLOCKS)
            {
                let mut sum_sq = 0.0;
                for j in 0..p {
                    let diff = obs_centroid[j] - centroid[j];
                    sum_sq += diff.norm_sqr();
                }
                profile.insert(name.clone(), (sum_sq / p as f64).sqrt());
            }
        }

        profile
    }

    /// Absorb a packet into the brain.
    ///
    /// Panics if the packet or destination well has an incompatible shape or a counter overflows.
    /// Use [`Self::try_absorb`] to handle invalid observations.
    pub fn absorb(&mut self, packet: &Packet, source: Option<&str>) -> String {
        self.try_absorb(packet, source).expect("invalid brain observation")
    }

    /// Absorb compatible oscillator statistics or return `None` without recording the observation.
    pub fn try_absorb(&mut self, packet: &Packet, source: Option<&str>) -> Option<String> {
        let p = self.pairs;
        if !self.alpha.is_finite()
            || !self.valid_dimensions()
            || packet.dim != self.dim
            || packet.pairs != p
            || !is_permutation(&packet.pairing, self.dim)
            || !packet.alpha.is_finite()
            || self.reference_pairing.as_ref().is_some_and(|r| *r != packet.pairing)
            || packet.blocks.iter().any(|b| {
                b.pair_rms.as_ref().is_some_and(|rms| {
                    rms.len() != p || rms.iter().any(|v| !v.is_finite())
                })
            })
        {
            return None;
        }
        let total_absorbed = self.total_absorbed.checked_add(1)?;

        let observations: Vec<_> = packet
            .blocks
            .iter()
            .filter(|b| b.mode == Mode::Cascaded || b.mode == Mode::Linear)
            .collect();

        if observations.is_empty() {
            if self.reference_pairing.is_none() {
                self.reference_pairing = Some(packet.pairing.clone());
            }
            self.total_absorbed = total_absorbed;
            return Some("skipped".into());
        }
        if observations.iter().any(|b| {
            b.macro_k.len() != p
                || b.macro_g.len() != p
                || b.macro_k.iter().chain(&b.macro_g).any(|c| !c.is_finite())
        })
            || (source.is_none() && !self.valid_well_shapes())
        {
            return None;
        }

        // Observation centroid: mean of block K values
        let mut obs_centroid = vec![Complex64::ZERO; p];
        for block in &observations {
            for (dst, &src) in obs_centroid.iter_mut().zip(&block.macro_k) {
                *dst += src;
            }
        }
        let inv = 1.0 / observations.len() as f64;
        for c in &mut obs_centroid {
            *c *= inv;
        }
        if obs_centroid.iter().any(|c| !c.is_finite()) {
            return None;
        }

        // Route to well
        let (well_name, assign_id) = if let Some(src) = source {
            (src.to_string(), false)
        } else {
            self.route_unsupervised(&obs_centroid)
        };
        let next_well_id = self.next_well_id.checked_add(usize::from(assign_id))?;
        let mut projected_sum = if let Some(well) = self.wells.get(&well_name) {
            if well.sum_k.len() != p {
                return None;
            }
            well.count.checked_add(observations.len())?;
            well.sum_k.clone()
        } else {
            vec![Complex64::ZERO; p]
        };
        for block in &observations {
            for (acc, &k) in projected_sum.iter_mut().zip(&block.macro_k) {
                *acc += k;
                if !acc.is_finite() {
                    return None;
                }
            }
        }

        // Dream buffer: add per-article mean K, G, S before mutating state.
        // When all observations for pair `j` are strictly Schur-stable, average in
        // Schur/reflection coordinates so the dream memory stays strictly Schur-stable;
        // otherwise fall back to Cartesian mean (e.g. marginally stable / linear-ramp blocks).
        let mut mean_k = vec![Complex64::ZERO; p];
        let mut mean_g = vec![Complex64::ZERO; p];
        let mut mean_s = vec![0.0_f32; p];
        let n = observations.len() as f64;

        for b in &packet.blocks {
            if let Some(ref rms) = b.pair_rms {
                for j in 0..p {
                    mean_s[j] += rms[j];
                }
            }
        }
        let mut pair_buf = Vec::with_capacity(observations.len());
        for j in 0..p {
            pair_buf.clear();
            for block in &observations {
                pair_buf.push((block.macro_k[j], block.macro_g[j]));
            }
            if let Some((sk, sg)) = crate::stability::average_schur(&pair_buf) {
                mean_k[j] = sk;
                mean_g[j] = sg;
            } else {
                let mut sk = Complex64::ZERO;
                let mut sg = Complex64::ZERO;
                for &(k, g) in &pair_buf {
                    sk += k;
                    sg += g;
                }
                mean_k[j] = sk / n;
                mean_g[j] = sg / n;
            }
            mean_s[j] /= n as f32;
            if !mean_k[j].is_finite() || !mean_g[j].is_finite() || !mean_s[j].is_finite() {
                return None;
            }
        }

        // Absorb all block K values into the well
        let well = self.wells.entry(well_name.clone()).or_insert_with(|| Well::new(p));
        for block in &observations {
            well.absorb(&block.macro_k);
        }

        self.dream.push(DreamEntry {
            k: mean_k,
            g: mean_g,
            s: mean_s,
        });

        // Trim dream buffer
        let cap = self.dream_capacity();
        if self.dream.len() > cap {
            let excess = self.dream.len() - cap;
            self.dream.drain(..excess);
        }

        if self.reference_pairing.is_none() {
            self.reference_pairing = Some(packet.pairing.clone());
        }
        self.total_absorbed = total_absorbed;
        self.next_well_id = next_well_id;
        self.invalidate_caches();

        Some(well_name)
    }

    /// Unsupervised well routing: nearest well or new well if 2x median NN gap.
    fn route_unsupervised(&mut self, obs_centroid: &[Complex64]) -> (String, bool) {
        if self.wells.len() < 2 {
            return (format!("well_{}", self.next_well_id), true);
        }

        let (nearest, dist) = self.nearest_well(obs_centroid);

        // Only established wells (>= MIN_WELL_BLOCKS) set the gap threshold
        self.ensure_centroid_cache();
        let established: Vec<(&String, &Vec<Complex64>)> = self
            .centroid_cache
            .as_ref()
            .into_iter()
            .flat_map(|m| m.iter())
            .filter(|(name, _)| {
                self.wells
                    .get(*name)
                    .is_some_and(|w| w.count >= MIN_WELL_BLOCKS)
            })
            .collect();

        if established.len() < 2 {
            return (nearest, false);
        }

        // Median nearest-neighbor gap among established wells (symmetric upper-triangle scan)
        let p = self.pairs;
        if p == 0 {
            return (nearest, false);
        }
        let established: Vec<_> = established
            .into_iter()
            .filter(|(_, c)| c.len() == p)
            .collect();
        if established.len() < 2 {
            return (nearest, false);
        }
        let mut min_sq = vec![f64::MAX; established.len()];
        for i in 0..established.len() {
            let ci = established[i].1;
            for j in (i + 1)..established.len() {
                let cj = established[j].1;
                let mut sq = 0.0;
                for k in 0..p {
                    let d = ci[k] - cj[k];
                    sq += d.norm_sqr();
                }
                if sq < min_sq[i] {
                    min_sq[i] = sq;
                }
                if sq < min_sq[j] {
                    min_sq[j] = sq;
                }
            }
        }
        let inv_p = 1.0 / p as f64;
        let mut nn_dists: Vec<f64> = min_sq.into_iter().map(|sq| (sq * inv_p).sqrt()).collect();

        nn_dists.sort_by(f64::total_cmp);
        let typical_gap = if nn_dists.len() % 2 == 0 {
            f64::midpoint(nn_dists[nn_dists.len() / 2 - 1], nn_dists[nn_dists.len() / 2])
        } else {
            nn_dists[nn_dists.len() / 2]
        };

        if dist > typical_gap * 2.0 {
            (format!("well_{}", self.next_well_id), true)
        } else {
            (nearest, false)
        }
    }

    /// Fast absorb: fit K on entire trajectory, skip segmentation/micro/residuals.
    ///
    /// Panics on incompatible shapes or counter overflow. Use [`Self::try_fast_absorb`] to check
    /// caller-provided observations.
    pub fn fast_absorb(&mut self, trajectory: &[f32], t: usize, source: Option<&str>) -> String {
        self.try_fast_absorb(trajectory, t, source).expect("invalid trajectory for brain absorption")
    }

    /// Fit and absorb a trajectory or return `None` for incompatible shapes or counter overflow.
    pub fn try_fast_absorb(&mut self, trajectory: &[f32], t: usize, source: Option<&str>) -> Option<String> {
        let dim = self.dim;
        let p = self.pairs;

        if !self.valid_trajectory(trajectory, t) {
            return None;
        }
        if t < MIN_BLOCK || dim < 2 {
            self.total_absorbed = self.total_absorbed.checked_add(1)?;
            return Some("skipped".into());
        }

        let pairing = self.reference_pairing.clone().unwrap_or_else(|| derive_pairing(trajectory, t, dim));

        let wp = crate::segment::apply_pairing(
            trajectory,
            t,
            dim,
            &pairing,
        );

        let z = to_complex(&wp, t, dim);
        let fit = fit_all(&z, t, p);

        // Build minimal single-block packet
        let blk = Block {
            mode: Mode::Cascaded,
            start: 0,
            length: t,
            macro_k: fit.k,
            macro_g: fit.g,
            micro_ks: Vec::new(),
            micro_gs: Vec::new(),
            residuals: Vec::new(),
            seed1: wp[dim..2 * dim].to_vec(),
            seed2: wp[..dim].to_vec(),
            scales: vec![0.0; p],
            pair_rms: None,
            signal_energy: energy(&wp),
            residual_energy: 0.0,
            macro_capture: 0.0,
            micro_capture: 0.0,
        };

        let pkt = Packet {
            dim,
            pairs: p,
            length: t,
            alpha: self.alpha,
            macro_block: t,
            micro_block: MIN_BLOCK,
            pairing,
            blocks: vec![blk],
        };

        let name = self.try_absorb(&pkt, source)?;
        if self.reference_pairing.is_none() {
            self.reference_pairing = Some(pkt.pairing);
        }
        Some(name)
    }

    /// Measure an observation against the brain's wells.
    ///
    /// Panics on incompatible shapes. Use [`Self::try_measure`] to check caller-provided observations.
    pub fn measure(&mut self, observation: &[f32], t: usize) -> MeasureResult {
        self.try_measure(observation, t).expect("invalid trajectory for brain measurement")
    }

    /// Measure an observation or return `None` for incompatible trajectory, pairing, or well shapes.
    pub fn try_measure(&mut self, observation: &[f32], t: usize) -> Option<MeasureResult> {
        let dim = self.dim;
        let p = self.pairs;

        if !self.valid_trajectory(observation, t) || !self.valid_well_shapes() {
            return None;
        }
        if t < MIN_BLOCK || dim < 2 {
            return Some(MeasureResult::default());
        }

        // Derive reference pairing on first use
        if self.reference_pairing.is_none() {
            self.reference_pairing = Some(derive_pairing(observation, t, dim));
        }

        // Encode with reference pairing
        let packet = encode(observation, t, dim, self.reference_pairing.as_deref());

        let sig_energy = packet.total_energy();
        let _res_energy = packet.residual_energy();
        let capture = packet.capture();
        let texture = 100.0 - capture;

        // Observation K centroid
        let obs_ks: Vec<&Vec<Complex64>> = packet
            .blocks
            .iter()
            .filter(|b| b.mode == Mode::Cascaded || b.mode == Mode::Linear)
            .map(|b| &b.macro_k)
            .collect();

        if obs_ks.is_empty() {
            return Some(MeasureResult {
                drift: 50.0,
                texture,
                combined: DRIFT_WEIGHT * 50.0 + TEXTURE_WEIGHT * texture,
                nearest_well: "unknown".into(),
                well_distance: 50.0,
                capture,
                energy: sig_energy,
                well_profile: HashMap::new(),
            });
        }

        let mut obs_centroid = vec![Complex64::ZERO; p];
        let inv = 1.0 / obs_ks.len() as f64;
        for k in &obs_ks {
            for j in 0..p {
                obs_centroid[j] += k[j];
            }
        }
        for c in &mut obs_centroid {
            *c *= inv;
        }

        let (nearest_well, well_distance, profile) = self.measure_wells(&obs_centroid);

        // Drift: normalized by global centroid scale
        let drift = if let Some(gc) = self.global_centroid() {
            let scale = (gc.iter().map(num_complex::Complex::norm_sqr).sum::<f64>() / p as f64)
                .sqrt()
                .max(MACHINE_EPS);
            (well_distance / scale * 100.0).min(100.0)
        } else {
            50.0
        };

        let combined = DRIFT_WEIGHT * drift + TEXTURE_WEIGHT * texture;

        Some(MeasureResult {
            drift,
            texture,
            combined,
            nearest_well,
            well_distance,
            capture,
            energy: sig_energy,
            well_profile: profile,
        })
    }

    /// Number of established wells (count >= `MIN_WELL_BLOCKS`).
    #[must_use]
    pub fn established_well_count(&self) -> usize {
        self.wells
            .values()
            .filter(|w| w.count >= MIN_WELL_BLOCKS)
            .count()
    }
}

/// Measurement result.
#[derive(Debug, Clone)]
pub struct MeasureResult {
    /// Eigenvalue centroid distance from nearest well (0-100%).
    pub drift: f64,
    /// Residual energy (100 - capture%).
    pub texture: f64,
    /// Weighted combination: 0.7 * drift + 0.3 * texture.
    pub combined: f64,
    /// Name of nearest well.
    pub nearest_well: String,
    /// Raw RMS distance to nearest well.
    pub well_distance: f64,
    /// Signal capture percentage.
    pub capture: f64,
    /// Total signal energy.
    pub energy: f64,
    /// Distances to all established wells.
    pub well_profile: HashMap<String, f64>,
}

impl Default for MeasureResult {
    fn default() -> Self {
        Self {
            drift: 0.0,
            texture: 0.0,
            combined: 0.0,
            nearest_well: "unknown".into(),
            well_distance: 0.0,
            capture: 0.0,
            energy: 0.0,
            well_profile: HashMap::new(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn checked_brain_operations_reject_incompatible_shapes_without_recording_them() {
        let mut brain = Brain::new(4, 0.005);
        let mut packet = encode(&[0.0, 1.0, 2.0, 3.0], 1, 4, None);
        packet.blocks[0].mode = Mode::Linear;
        let _ = packet.blocks[0].macro_g.pop();
        assert!(brain.try_absorb(&packet, Some("bad")).is_none());

        assert!(brain.try_fast_absorb(&[0.0; 15], 4, None).is_none());
        assert!(brain.try_measure(&[0.0; 15], 4).is_none());
        brain.reference_pairing = Some(vec![0, 1, 2, 2]);
        assert!(brain.try_fast_absorb(&[0.0; 16], 4, None).is_none());
        assert_eq!(brain.total_absorbed, 0);
        assert!(brain.wells.is_empty());
        assert!(brain.dream.is_empty());
    }

    #[test]
    fn incompatible_wells_and_counters_do_not_partially_absorb() {
        let mut brain = Brain::new(2, 0.005);
        let mut packet = encode(&[1.0, 2.0], 1, 2, None);
        packet.blocks[0].mode = Mode::Linear;
        brain.wells.insert("wrong width".into(), Well::new(0));
        assert!(brain.try_absorb(&packet, None).is_none());
        assert!(brain.global_centroid().is_none());
        assert_eq!(brain.nearest_well(&[Complex64::ZERO]).0, "unknown");
        assert!(brain.try_measure(&[0.0; 8], 4).is_none());
        let mut well = Well::new(1);
        well.count = usize::MAX;
        brain.wells.insert("full".into(), well);
        assert!(brain.try_absorb(&packet, Some("full")).is_none());
        assert_eq!(brain.wells["full"].count, usize::MAX);
        assert_eq!(brain.total_absorbed, 0);
        assert!(brain.dream.is_empty());
    }
    fn make_trajectory(t: usize, dim: usize, freq_scale: f64) -> Vec<f32> {
        (0..t * dim)
            .map(|i| {
                let row = i / dim;
                let col = i % dim;
                (freq_scale * row as f64 + col as f64 * 0.3).sin() as f32
            })
            .collect()
    }

    #[test]
    fn brain_create_empty() {
        let brain = Brain::new(300, 0.005);
        assert_eq!(brain.dim, 300);
        assert_eq!(brain.pairs, 150);
        assert!(brain.wells.is_empty());
        assert!(brain.dream.is_empty());
        assert_eq!(brain.dream_capacity(), 1200);
    }

    #[test]
    fn brain_absorb_creates_well() {
        let mut brain = Brain::new(8, 0.005);
        let traj = make_trajectory(50, 8, 0.3);

        let well = brain.fast_absorb(&traj, 50, Some("test_domain"));
        assert_eq!(well, "test_domain");
        assert!(brain.wells.contains_key("test_domain"));
        assert!(brain.wells["test_domain"].count > 0);
        assert_eq!(brain.total_absorbed, 1);
    }

    #[test]
    fn brain_unsupervised_routing() {
        let mut brain = Brain::new(8, 0.005);

        // Feed two very different trajectories
        let traj_a = make_trajectory(50, 8, 0.1);
        let traj_b = make_trajectory(50, 8, 3.0);

        let well_a = brain.fast_absorb(&traj_a, 50, None);
        let well_b = brain.fast_absorb(&traj_b, 50, None);

        // Should create two different wells (auto-named)
        assert!(well_a.starts_with("well_"));
        assert!(well_b.starts_with("well_"));
        assert!(brain.wells.len() >= 2, "got {} wells", brain.wells.len());
    }

    #[test]
    fn brain_dream_buffer_trims() {
        let mut brain = Brain::new(8, 0.005);
        let cap = brain.dream_capacity();

        for i in 0..(cap + 10) {
            let traj = make_trajectory(50, 8, 0.1 + i as f64 * 0.001);
            brain.fast_absorb(&traj, 50, Some("domain"));
        }

        assert!(
            brain.dream.len() <= cap,
            "dream {} > cap {}",
            brain.dream.len(),
            cap
        );
    }

    #[test]
    fn brain_measure_returns_sane() {
        let mut brain = Brain::new(8, 0.005);

        // Absorb some data first
        for i in 0..20 {
            let traj = make_trajectory(50, 8, 0.3 + f64::from(i) * 0.01);
            brain.fast_absorb(&traj, 50, Some("music"));
        }

        // Measure a similar trajectory
        let obs = make_trajectory(50, 8, 0.35);
        let result = brain.measure(&obs, 50);

        assert!(result.drift >= 0.0);
        assert!(result.texture >= 0.0);
        assert!(result.capture >= 0.0);
        assert!(!result.nearest_well.is_empty());
    }

    #[test]
    fn well_centroid_is_mean() {
        let p = 4;
        let mut well = Well::new(p);

        let k1 = vec![Complex64::new(1.0, 0.0); p];
        let k2 = vec![Complex64::new(3.0, 0.0); p];

        well.absorb(&k1);
        well.absorb(&k2);

        let centroid = well.centroid();
        for c in &centroid {
            assert!((c.re - 2.0).abs() < 1e-10);
        }
    }

    #[test]
    fn nearest_well_finds_closest() {
        let mut brain = Brain::new(4, 0.005);
        let p = 2;

        // Manually insert two wells far apart
        let mut w1 = Well::new(p);
        w1.sum_k = vec![Complex64::new(1.0, 0.0); p];
        w1.count = 1;

        let mut w2 = Well::new(p);
        w2.sum_k = vec![Complex64::new(10.0, 0.0); p];
        w2.count = 1;

        brain.wells.insert("near".into(), w1);
        brain.wells.insert("far".into(), w2);
        brain.invalidate_caches();

        let obs = vec![Complex64::new(1.5, 0.0); p];
        let (name, _dist) = brain.nearest_well(&obs);
        assert_eq!(name, "near");
    }

    #[test]
    fn try_absorb_enforces_reference_pairing_and_finite_inputs() {
        let mut brain = Brain::new(4, 0.005);
        let traj = make_trajectory(20, 4, 0.2);
        let packet_a = encode(&traj, 20, 4, Some(&[0, 1, 2, 3]));
        assert!(brain.try_absorb(&packet_a, Some("a")).is_some());
        assert_eq!(brain.reference_pairing.as_deref(), Some(&[0, 1, 2, 3][..]));

        let packet_b = encode(&traj, 20, 4, Some(&[0, 2, 1, 3]));
        assert!(brain.try_absorb(&packet_b, Some("b")).is_none());

        let mut bad_perm = packet_a.clone();
        bad_perm.pairing = vec![0, 0, 1, 2];
        assert!(Brain::new(4, 0.005).try_absorb(&bad_perm, Some("c")).is_none());

        let mut bad_nan = packet_a;
        bad_nan.blocks[0].macro_k[0] = Complex64::new(f64::NAN, 0.0);
        assert!(brain.try_absorb(&bad_nan, Some("a")).is_none());

        let mut nan_traj = traj.clone();
        nan_traj[3] = f32::NAN;
        assert!(brain.try_fast_absorb(&nan_traj, 20, Some("n")).is_none());
        assert!(brain.try_measure(&nan_traj, 20).is_none());
    }
}
