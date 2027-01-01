// SPDX-FileCopyrightText: 2026 Woflo Labs
// SPDX-License-Identifier: LicenseRef-WLCSL-1.0
// See ../LICENSE.md.

//! Integration tests: full end-to-end pipeline on real text.
//!
//! Feeds article-shaped .txt fixtures through `ByteHistogram` → encode →
//! wire → decode, verifying the complete pipeline.

use engram::brain::Brain;
use engram::brain_io;
use engram::decode::decode;
use engram::encode::encode;
use engram::histogram;
use engram::types::Mode;
use engram::wire::{from_wire, from_wire_compact, to_wire, to_wire_compact};

/// Cargo runs integration tests from the package root. A relative path also survives a shared
/// target cache reused by another worktree, whose compiled `CARGO_MANIFEST_DIR` would be stale.
const FIXTURES_DIR: &str = "tests/fixtures";

/// External golden vector corpus, used when present (e.g. some CI/dev
/// setups vendor a larger real-article corpus outside the repo). Falls
/// back to the in-repo fixtures above when absent.
const GOLDEN_DIR: &str = "../rag_tests/engram/cache/_golden_vectors";

/// Load a fixture text file, preferring the in-repo corpus and falling
/// back to the external golden corpus. Panics loudly if neither is
/// readable — tests must never silently skip for a missing corpus.
fn load_text(name: &str) -> String {
    let fixture_path = format!("{FIXTURES_DIR}/{name}.txt");
    if let Ok(t) = std::fs::read_to_string(&fixture_path) {
        return t;
    }
    // a test binary run by hand from elsewhere still finds the crate's own fixtures
    let anchored = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join(&fixture_path);
    if let Ok(t) = std::fs::read_to_string(&anchored) {
        return t;
    }

    let golden_path = format!("{GOLDEN_DIR}/{name}.txt");
    if let Ok(t) = std::fs::read_to_string(&golden_path) {
        return t;
    }

    panic!(
        "missing text corpus for '{name}': not found at in-repo fixture \
         path ({fixture_path}) or external golden-vector path ({golden_path}). \
         Add crates/engram/tests/fixtures/{name}.txt or provide the external corpus."
    );
}

/// All article fixture names (in-repo corpus, see tests/fixtures/).
const ARTICLES: &[&str] = &["repetitive", "short_burst", "varied_vocab", "long_form"];

// ─── Full pipeline tests ───────────────────────────────────────────

#[test]
fn histogram_produces_valid_trajectories() {
    for &name in ARTICLES {
        let text = load_text(name);

        let (traj, t) = histogram::text_to_trajectory(&text, histogram::default_chunk_size());

        assert!(t >= 4, "{name}: only {t} chunks (need ≥4)");
        assert_eq!(traj.len(), t * histogram::embedding_dim());

        // Each row should sum to ~1.0 (normalized frequencies)
        for row in 0..t {
            let sum: f32 = (0..256).map(|d| traj[row * 256 + d]).sum();
            assert!(
                (sum - 1.0).abs() < 1e-4,
                "{name} row {row}: sum = {sum}"
            );
        }
    }
}

#[test]
fn encode_decode_roundtrip_all_articles() {
    for &name in ARTICLES {
        let text = load_text(name);

        let (traj, t) = histogram::text_to_trajectory(&text, histogram::default_chunk_size());
        if t < 4 {
            continue;
        }

        let dim = histogram::embedding_dim();
        let packet = encode(&traj, t, dim, None);

        assert_eq!(packet.dim, dim);
        assert_eq!(packet.length, t);
        assert!(!packet.blocks.is_empty(), "{name}: no blocks");
        assert!(packet.capture() > 0.0, "{name}: zero capture");

        let decoded = decode(&packet);
        assert_eq!(
            decoded.len(),
            traj.len(),
            "{name}: decoded length mismatch"
        );

        // Roundtrip error bounded by quantization
        let mut max_err: f32 = 0.0;
        for (a, b) in traj.iter().zip(decoded.iter()) {
            let err = (a - b).abs();
            if err > max_err {
                max_err = err;
            }
        }
        // Int8 quantization: max error ≈ max_scale / 127. For byte histograms
        // (values in [0,1]), this is bounded by ~1/127 per pair. Cascaded
        // prediction residuals can exceed this for high-frequency content.
        assert!(
            max_err < 0.15,
            "{name}: max roundtrip error = {max_err} (too high)"
        );
    }
}

#[test]
fn wire_roundtrip_all_articles() {
    for &name in ARTICLES {
        let text = load_text(name);

        let (traj, t) = histogram::text_to_trajectory(&text, histogram::default_chunk_size());
        if t < 4 {
            continue;
        }

        let dim = histogram::embedding_dim();
        let packet = encode(&traj, t, dim, None);

        // Full wire roundtrip
        let wire_bytes = to_wire(&packet);
        let wire_packet =
            from_wire(&wire_bytes).unwrap_or_else(|| panic!("{name}: wire parse failed"));

        assert_eq!(wire_packet.dim, dim);
        assert_eq!(wire_packet.length, t);
        assert_eq!(wire_packet.blocks.len(), packet.blocks.len());

        // Seeds, RMS, and decoded trajectory survive wire roundtrip (K/G stored at f32 precision)
        for (orig, wire) in packet.blocks.iter().zip(wire_packet.blocks.iter()) {
            assert_eq!(orig.mode, wire.mode);
            assert_eq!(orig.length, wire.length);
            assert_eq!(orig.seed1, wire.seed1);
            assert_eq!(orig.seed2, wire.seed2);
            assert_eq!(orig.pair_rms, wire.pair_rms);
        }
        let orig_dec = decode(&packet);
        let wire_dec = decode(&wire_packet);
        assert_eq!(orig_dec.len(), wire_dec.len());
        for (a, b) in orig_dec.iter().zip(wire_dec.iter()) {
            let tol = 1e-3 + 2e-4 * a.abs().max(b.abs());
            assert!((a - b).abs() < tol, "{name}: wire decode drift {a} vs {b}");
        }

        // Compact wire roundtrip
        let compact_bytes = to_wire_compact(&packet);
        assert!(
            compact_bytes.len() <= wire_bytes.len(),
            "{}: compact ({}) > full ({})",
            name,
            compact_bytes.len(),
            wire_bytes.len()
        );

        let compact_packet = from_wire_compact(&compact_bytes)
            .unwrap_or_else(|| panic!("{name}: compact parse failed"));
        assert_eq!(compact_packet.dim, dim);
        assert_eq!(compact_packet.length, t);
    }
}

#[test]
fn brain_absorb_all_articles() {
    let dim = histogram::embedding_dim();
    let mut brain = Brain::new(dim, 0.005);

    let mut absorbed = 0;
    for &name in ARTICLES {
        let text = load_text(name);

        let (traj, t) = histogram::text_to_trajectory(&text, histogram::default_chunk_size());
        if t < 4 {
            continue;
        }

        let well = brain.fast_absorb(&traj, t, None);
        assert!(!well.is_empty());
        absorbed += 1;
    }

    assert!(absorbed > 0, "expected article fixtures to load");

    assert!(brain.total_absorbed == absorbed);
    assert!(!brain.wells.is_empty(), "should have created wells");
    assert!(!brain.dream.is_empty(), "should have dream entries");

    // Reference pairing should be set
    assert!(brain.reference_pairing.is_some());
}

#[test]
fn brain_measure_after_absorb() {
    let dim = histogram::embedding_dim();
    let mut brain = Brain::new(dim, 0.005);

    let mut trajs = Vec::new();
    for &name in ARTICLES {
        let text = load_text(name);
        let (traj, t) = histogram::text_to_trajectory(&text, histogram::default_chunk_size());
        if t < 4 {
            continue;
        }
        brain.fast_absorb(&traj, t, Some(name));
        trajs.push((name, traj, t));
    }

    assert!(!trajs.is_empty(), "expected article fixtures to load");

    // Measure each article — the one absorbed into its own well should be closest
    for (name, traj, t) in &trajs {
        let result = brain.measure(traj, *t);
        assert_eq!(
            result.nearest_well, *name,
            "{name}: article absorbed into its own well should measure closest to itself"
        );
        assert!(result.capture > 0.0, "{name}: zero capture on measure");
        assert!(result.drift >= 0.0, "{name}: negative drift");
    }
}

#[test]
fn brain_save_load_roundtrip() {
    let dim = histogram::embedding_dim();
    let mut brain = Brain::new(dim, 0.005);
    brain.name = "Alexandria".into();

    for &name in &ARTICLES[..3] {
        let text = load_text(name);
        let (traj, t) = histogram::text_to_trajectory(&text, histogram::default_chunk_size());
        if t < 4 {
            continue;
        }
        brain.fast_absorb(&traj, t, Some(name));
    }

    assert!(brain.total_absorbed > 0, "expected article fixtures to load");

    let bytes = brain_io::save(&brain);
    let loaded = brain_io::load(&bytes).expect("should load");

    assert_eq!(loaded.name, "Alexandria");
    assert_eq!(loaded.dim, dim);
    assert_eq!(loaded.total_absorbed, brain.total_absorbed);
    assert_eq!(loaded.wells.len(), brain.wells.len());
    assert_eq!(loaded.dream.len(), brain.dream.len());

    // Well K sums should match exactly
    for (name, well) in &brain.wells {
        let lw = &loaded.wells[name];
        assert_eq!(lw.count, well.count);
        for j in 0..brain.pairs {
            assert!(
                (lw.sum_k[j] - well.sum_k[j]).norm() < 1e-10,
                "well {name} pair {j} K mismatch"
            );
        }
    }
}

#[test]
fn encoding_modes_are_realistic() {
    // Real articles should produce mostly CASCADED blocks
    for &name in ARTICLES {
        let text = load_text(name);

        let (traj, t) = histogram::text_to_trajectory(&text, histogram::default_chunk_size());
        if t < 4 {
            continue;
        }

        let dim = histogram::embedding_dim();
        let packet = encode(&traj, t, dim, None);

        let cascaded = packet
            .blocks
            .iter()
            .filter(|b| b.mode == Mode::Cascaded)
            .count();
        let linear = packet
            .blocks
            .iter()
            .filter(|b| b.mode == Mode::Linear)
            .count();
        let total = packet.blocks.len();

        // Byte histograms should have oscillatory structure
        assert!(
            cascaded + linear > 0,
            "{name}: no CASCADED or LINEAR blocks ({total} blocks total)"
        );

        // Capture should be meaningful for text
        assert!(
            packet.capture() > 20.0,
            "{}: capture {}% too low for text",
            name,
            packet.capture()
        );
    }
}

#[test]
fn compression_ratio_is_meaningful() {
    for &name in ARTICLES {
        let text = load_text(name);

        let (traj, t) = histogram::text_to_trajectory(&text, histogram::default_chunk_size());
        if t < 4 {
            continue;
        }

        let dim = histogram::embedding_dim();
        let packet = encode(&traj, t, dim, None);

        let raw_size = traj.len() * 4; // f32
        let wire_size = to_wire(&packet).len();
        let compact_size = to_wire_compact(&packet).len();

        // Wire should be smaller than raw (oscillators compress the signal)
        // Compact should be much smaller (no residuals)
        assert!(
            compact_size < raw_size,
            "{name}: compact {compact_size} >= raw {raw_size}"
        );

        eprintln!(
            "{}: raw={}B wire={}B compact={}B capture={:.1}%",
            name,
            raw_size,
            wire_size,
            compact_size,
            packet.capture()
        );
    }
}

mod properties {
    use super::*;
    use engram::{fit, predict, segment, stability, streaming};
    use num_complex::Complex64;
    use proptest::prelude::*;

    fn even_dim() -> impl Strategy<Value = usize> {
        (1usize..=8).prop_map(|p| p * 2)
    }

    fn trajectory_strategy() -> impl Strategy<Value = (usize, usize, Vec<f32>)> {
        (even_dim(), 4usize..=48).prop_flat_map(|(dim, t)| {
            prop::collection::vec(-50.0f32..50.0f32, t * dim).prop_map(move |w| (dim, t, w))
        })
    }

    proptest! {
        #![proptest_config(ProptestConfig { cases: 64, failure_persistence: None, ..ProptestConfig::default() })]

        /// Wire + compact wire round-trip preserves dimensions, block modes, contiguous starts,
        /// and compact encoding never exceeds full wire size.
        #[test]
        fn wire_and_compact_roundtrip_preserve_structure((dim, t, w) in trajectory_strategy()) {
            let packet = encode(&w, t, dim, None);
            let full = to_wire(&packet);
            let parsed_full = from_wire(&full).expect("full wire must parse");
            prop_assert_eq!(parsed_full.dim, dim);
            prop_assert_eq!(parsed_full.length, t);
            prop_assert_eq!(parsed_full.blocks.len(), packet.blocks.len());
            prop_assert_eq!(&parsed_full.pairing, &packet.pairing);
            let orig_decoded = decode(&packet);
            let full_decoded = decode(&parsed_full);
            prop_assert_eq!(orig_decoded.len(), full_decoded.len());
            for (orig, got) in packet.blocks.iter().zip(parsed_full.blocks.iter()) {
                prop_assert_eq!(orig.mode, got.mode);
                prop_assert_eq!(orig.start, got.start);
                prop_assert_eq!(orig.length, got.length);
                prop_assert_eq!(&orig.seed1, &got.seed1);
                prop_assert_eq!(&orig.seed2, &got.seed2);
                prop_assert_eq!(&orig.pair_rms, &got.pair_rms);
            }
            // Wire format stores K/G coefficients in f32 (truncating from f64), so decoded
            // samples can drift proportionally to magnitude over a block; check relative+abs bound.
            for (a, b) in orig_decoded.iter().zip(full_decoded.iter()) {
                let tol = 1e-3 + 2e-4 * a.abs().max(b.abs());
                prop_assert!((a - b).abs() < tol, "full wire decode drifted: {a} vs {b} (tol={tol})");
            }

            let compact = to_wire_compact(&packet);
            prop_assert!(compact.len() <= full.len(), "compact ({}) > full ({})", compact.len(), full.len());
            let parsed_compact = from_wire_compact(&compact).expect("compact wire must parse");
            prop_assert_eq!(parsed_compact.dim, dim);
            prop_assert_eq!(parsed_compact.length, t);
            prop_assert_eq!(parsed_compact.blocks.len(), packet.blocks.len());
            prop_assert_eq!(&parsed_compact.pairing, &packet.pairing);
            for (orig, got) in packet.blocks.iter().zip(parsed_compact.blocks.iter()) {
                prop_assert_eq!(orig.mode, got.mode);
                prop_assert_eq!(orig.start, got.start);
                prop_assert_eq!(orig.length, got.length);
            }
            prop_assert_eq!(decode(&parsed_compact).len(), t * dim);
        }

        /// Arbitrary or mutated bytes fed to from_wire, from_wire_compact, and brain_io::load
        /// never panic, and any accepted decode satisfies exact structural invariants.
        #[test]
        fn hostile_codec_bytes_never_panic_and_preserve_invariants(
            (dim, t, w) in trajectory_strategy(),
            flips in prop::collection::vec((any::<usize>(), 1u8..=255u8), 1..12),
            trunc_ratio in prop::option::of(0usize..100usize),
            raw_noise in prop::collection::vec(any::<u8>(), 0..128),
        ) {
            let packet = encode(&w, t, dim, None);
            let mut brain = Brain::new(dim, 0.005);
            brain.absorb(&packet, Some("fuzz"));
            let valid_bufs = [to_wire(&packet), to_wire_compact(&packet), brain_io::save(&brain), raw_noise];
            for base in valid_bufs {
                let mut mutated = base;
                if !mutated.is_empty() {
                    for &(idx, mask) in &flips {
                        let pos = idx % mutated.len();
                        mutated[pos] ^= mask;
                    }
                    if let Some(pct) = trunc_ratio {
                        let new_len = (mutated.len() * pct) / 100;
                        mutated.truncate(new_len);
                    }
                }
                for pkt in [from_wire(&mutated), from_wire_compact(&mutated)].into_iter().flatten() {
                    prop_assert_eq!(decode(&pkt).len(), pkt.length * pkt.dim);
                }
                if let Some(b) = brain_io::load(&mutated) {
                    prop_assert_eq!(b.pairs * 2, b.dim);
                    prop_assert!(b.dream.len() <= b.dream_capacity());
                }
            }
        }

        /// Truncating any non-empty prefix of a populated Brain returns None (never half-parses).
        #[test]
        fn populated_brain_roundtrip_and_prefix_truncation((dim, t, w) in trajectory_strategy()) {
            let packet = encode(&w, t, dim, None);
            let mut brain = Brain::new(dim, 0.005);
            brain.name = "prop-brain".into();
            brain.absorb(&packet, Some("well-a"));
            let saved = brain_io::save(&brain);
            let loaded = brain_io::load(&saved).expect("populated brain must load");
            prop_assert_eq!(loaded.name, brain.name);
            prop_assert_eq!(loaded.dim, brain.dim);
            prop_assert_eq!(loaded.total_absorbed, brain.total_absorbed);
            prop_assert_eq!(loaded.wells.len(), brain.wells.len());
            prop_assert_eq!(loaded.reference_pairing, brain.reference_pairing);
            // Sample prefix cuts across header, wells, and dream sections.
            for cut in [0, 1, saved.len() / 4, saved.len() / 2, saved.len().saturating_sub(1)] {
                prop_assert!(brain_io::load(&saved[..cut]).is_none(), "truncated brain at {cut} must fail");
            }
        }

        /// StreamEncoder conserves total frame count with contiguous, non-overlapping block starts.
        #[test]
        fn streaming_conserves_frames_and_contiguity((dim, t, w) in trajectory_strategy()) {
            let mut enc = streaming::StreamEncoder::new(dim);
            let mut blocks = Vec::new();
            for row in w.chunks_exact(dim) {
                if let Some(blk) = enc.push(row) {
                    blocks.push(blk);
                }
            }
            if let Some(blk) = enc.flush() {
                blocks.push(blk);
            }
            prop_assert!(!blocks.is_empty());
            let mut expected = 2usize; // SEED_COUNT
            for blk in &blocks {
                prop_assert!(blk.length > 0);
                prop_assert_eq!(blk.start, expected);
                expected += blk.length;
            }
            prop_assert_eq!(expected, t);
        }

        /// Pairing always produces a valid permutation of 0..dim, and apply/undo is bit-exact.
        #[test]
        fn pairing_is_valid_permutation_and_exact_inverse((dim, t, w) in trajectory_strategy()) {
            let pairing = segment::derive_pairing(&w, t, dim);
            prop_assert_eq!(pairing.len(), dim);
            let mut sorted = pairing.clone();
            sorted.sort_unstable();
            let expected: Vec<i32> = (0..dim as i32).collect();
            prop_assert_eq!(sorted, expected);

            let paired = segment::apply_pairing(&w, t, dim, &pairing);
            let undone = segment::undo_pairing(&paired, t, dim, &pairing);
            for (a, b) in w.iter().zip(undone.iter()) {
                prop_assert_eq!(a.to_bits(), b.to_bits());
            }
        }

        /// fit_all matches scalar fit_pair, and predict_all matches predict_all_into.
        #[test]
        fn fit_and_predict_batch_match_scalar((dim, t, w) in trajectory_strategy()) {
            let pairs = dim / 2;
            let z_c: Vec<Complex64> = (0..t * pairs)
                .map(|i| {
                    let row = i / pairs;
                    let p = i % pairs;
                    Complex64::new(f64::from(w[row * dim + 2 * p]), f64::from(w[row * dim + 2 * p + 1]))
                })
                .collect();
            let all = fit::fit_all(&z_c, t, pairs);
            prop_assert_eq!(all.k.len(), pairs);
            let mut rms_sum = 0.0f64;
            for p in 0..pairs {
                let z: Vec<Complex64> = (0..t).map(|row| z_c[row * pairs + p]).collect();
                let single = fit::fit_pair(&z);
                prop_assert!((all.k[p] - single.k).norm() < 1e-10);
                prop_assert!((all.g[p] - single.g).norm() < 1e-10);
                rms_sum += single.rms;
            }
            prop_assert!((all.mean_rms - rms_sum / pairs as f64).abs() < 1e-10);
            let s2 = &z_c[..pairs];
            let s1 = &z_c[pairs..2 * pairs];
            let pred = predict::predict_all(s1, s2, &all.k, &all.g, t - 2);
            let mut into = vec![Complex64::new(0.0, 0.0); (t - 2) * pairs];
            predict::predict_all_into(s1, s2, &all.k, &all.g, t - 2, &mut into);
            for p in 0..pairs {
                let scalar_pred = predict::predict_pair(s1[p], s2[p], all.k[p], all.g[p], t - 2);
                for step in 0..(t - 2) {
                    let a = pred[step * pairs + p];
                    let b = into[step * pairs + p];
                    let c = scalar_pred[step];
                    prop_assert!((a - b).norm() < 1e-12 || (a.re.is_nan() && b.re.is_nan() && a.im.is_nan() && b.im.is_nan()));
                    prop_assert!((a - c).norm() < 1e-10 || (a.re.is_nan() && c.re.is_nan() && a.im.is_nan() && c.im.is_nan()));
                }
            }
        }

        /// Schur convex blend of any two strictly stable pole pairs remains strictly stable.
        #[test]
        fn schur_blend_preserves_strict_stability(
            r1_mag in 0.05f64..0.90, r1_ang in -std::f64::consts::PI..std::f64::consts::PI,
            r2_mag in 0.05f64..0.90, r2_ang in -std::f64::consts::PI..std::f64::consts::PI,
            r3_mag in 0.05f64..0.90, r3_ang in -std::f64::consts::PI..std::f64::consts::PI,
            r4_mag in 0.05f64..0.90, r4_ang in -std::f64::consts::PI..std::f64::consts::PI,
            blend_t in 0.0f64..=1.0,
        ) {
            let r1 = Complex64::from_polar(r1_mag, r1_ang);
            let r2 = Complex64::from_polar(r2_mag, r2_ang);
            let r3 = Complex64::from_polar(r3_mag, r3_ang);
            let r4 = Complex64::from_polar(r4_mag, r4_ang);
            let (k1, g1) = (r1 + r2, r1 * r2);
            let (k2, g2) = (r3 + r4, r3 * r4);
            let (k0, g0) = stability::blend_schur(k1, g1, k2, g2, 0.0).expect("t=0 blend");
            prop_assert!((k0 - k1).norm() < 1e-9 && (g0 - g1).norm() < 1e-9, "t=0 must recover (k1,g1)");
            let (k_end, g_end) = stability::blend_schur(k1, g1, k2, g2, 1.0).expect("t=1 blend");
            prop_assert!((k_end - k2).norm() < 1e-9 && (g_end - g2).norm() < 1e-9, "t=1 must recover (k2,g2)");
            let (k_id, g_id) = stability::blend_schur(k1, g1, k1, g1, blend_t).expect("identity blend");
            prop_assert!((k_id - k1).norm() < 1e-9 && (g_id - g1).norm() < 1e-9, "self-blend must be identity");

            let (kb, gb) = stability::blend_schur(k1, g1, k2, g2, blend_t)
                .expect("blend of strictly stable poles must succeed");
            let sr = stability::spectral_radius(kb, gb);
            prop_assert!(sr < 1.0, "blended spectral radius must stay < 1.0, got {sr}");
        }
    }
}
