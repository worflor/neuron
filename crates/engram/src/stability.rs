// SPDX-FileCopyrightText: 2026 Woflo Labs
// SPDX-License-Identifier: LicenseRef-WLCSL-1.0
// See ../LICENSE.md.

//! Numerically stable AR(2) root solving and Schur/reflection-coordinate blending.
//!
//! For the monic characteristic polynomial `λ² - k·λ + g = 0` of a complex AR(2)
//! recurrence `z[t] = k·z[t-1] - g·z[t-2]`, ordinary convex averaging of `(k, g)`
//! does not preserve Schur stability (`|λ₁| < 1` and `|λ₂| < 1`). Mapping to
//! Schur/reflection coordinates `(κ, g)` where
//!
//!   `κ = (k - g·conj(k)) / (1 - |g|²)`
//!
//! maps the open Schur stability region bijectively onto the convex product of
//! two open unit disks `D × D`, so any convex combination `(1-t)(κ₁, g₁) + t(κ₂, g₂)`
//! is guaranteed strictly stable.

use num_complex::Complex64;

/// Solve `λ² - k·λ + g = 0` with sign-chosen dominant root and Vieta's product
/// formula `λ₂ = g / λ₁` to avoid catastrophic cancellation when `|g| ≪ |k|²`.
pub fn quadratic_roots(k: Complex64, g: Complex64) -> [Complex64; 2] {
    let scale = k
        .re
        .abs()
        .max(k.im.abs())
        .max(g.re.abs().sqrt())
        .max(g.im.abs().sqrt());
    if scale == 0.0 || !scale.is_finite() {
        return [Complex64::new(0.0, 0.0), Complex64::new(0.0, 0.0)];
    }
    let ks = k / scale;
    let gs = g / (scale * scale);
    let disc = (ks * ks - gs * 4.0).sqrt();
    // Pick the sign of `disc` aligned with `ks` so `ks + s` never cancels.
    let dot = ks.re * disc.re + ks.im * disc.im;
    let r1_s = if dot >= 0.0 {
        (ks + disc) * 0.5
    } else {
        (ks - disc) * 0.5
    };
    let r2_s = if r1_s.norm_sqr() > 0.0 {
        gs / r1_s
    } else {
        Complex64::new(0.0, 0.0)
    };
    let mut r1 = r1_s * scale;
    let mut r2 = r2_s * scale;
    if r2.norm_sqr() > r1.norm_sqr() {
        std::mem::swap(&mut r1, &mut r2);
    }
    [r1, r2]
}

/// Spectral radius `max(|λ₁|, |λ₂|)` of `λ² - k·λ + g = 0`.
pub fn spectral_radius(k: Complex64, g: Complex64) -> f64 {
    let [r1, r2] = quadratic_roots(k, g);
    r1.norm().max(r2.norm())
}

/// Map strictly stable AR(2) coefficients `(k, g)` (`|g| < 1`) into Schur/reflection
/// coordinates `(κ, g)` in `D × D`. Returns `None` if `|g| >= 1`.
pub fn to_schur(k: Complex64, g: Complex64) -> Option<(Complex64, Complex64)> {
    let denom = 1.0 - g.norm_sqr();
    if denom <= 1e-12 {
        return None;
    }
    let kappa = (k - g * k.conj()) / denom;
    Some((kappa, g))
}

/// Inverse Schur map: recover `(k, g)` from reflection coordinates `(κ, g)`.
///
/// Since `k - g·conj(k) = (1 - |g|²)·κ`, solving for `k` gives `k = κ + g·conj(κ)`.
pub fn from_schur(kappa: Complex64, g: Complex64) -> (Complex64, Complex64) {
    let k = kappa + g * kappa.conj();
    (k, g)
}

/// Stability-preserving convex blend between two strictly stable AR(2) modes in
/// Schur/reflection coordinates (`t` clamped to `[0, 1]`).
pub fn blend_schur(
    k1: Complex64,
    g1: Complex64,
    k2: Complex64,
    g2: Complex64,
    t: f64,
) -> Option<(Complex64, Complex64)> {
    let t = t.clamp(0.0, 1.0);
    let (kap1, g1) = to_schur(k1, g1)?;
    let (kap2, g2) = to_schur(k2, g2)?;
    let kap = kap1 * (1.0 - t) + kap2 * t;
    let g = g1 * (1.0 - t) + g2 * t;
    Some(from_schur(kap, g))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn quadratic_roots_avoids_cancellation() {
        // Huge |k| relative to |g|: naive (k - sqrt(k^2 - 4g))/2 loses precision.
        let k = Complex64::new(1e7, 0.0);
        let g = Complex64::new(1.0, 0.0);
        let [r1, r2] = quadratic_roots(k, g);
        assert!((r1 + r2 - k).norm() < 1e-6);
        assert!(((r1 * r2) - g).norm() < 1e-12);
        assert!((r2.re - 1e-7).abs() < 1e-19);
    }

    #[test]
    fn schur_roundtrip_is_exact() {
        let r1 = Complex64::from_polar(0.92, 0.8);
        let r2 = Complex64::from_polar(0.85, -1.7);
        let k = r1 + r2;
        let g = r1 * r2;
        let (kap, gs) = to_schur(k, g).expect("strictly stable");
        assert!(kap.norm() < 1.0);
        assert!(gs.norm() < 1.0);
        let (kr, gr) = from_schur(kap, gs);
        assert!((kr - k).norm() < 1e-12);
        assert!((gr - g).norm() < 1e-12);
    }

    #[test]
    fn schur_convex_blending_preserves_stability_where_cartesian_fails() {
        // Construct two strictly stable near-boundary oscillators whose Cartesian midpoint
        // escapes the unit disk, while Schur blending remains strictly inside.
        let mut seed: u64 = 0x5EED_CAFE_1234_5678;
        let mut next_f64 = || {
            seed = seed.wrapping_mul(6364136223846793005).wrapping_add(1442695040888963407);
            ((seed >> 11) as f64) / ((1u64 << 53) as f64)
        };
        let mut cartesian_unstable = 0usize;
        let trials = 2000;
        for _ in 0..trials {
            let gen_mode = |rng: &mut dyn FnMut() -> f64| {
                let r1 = Complex64::from_polar(0.85 + 0.14 * rng(), rng() * std::f64::consts::TAU);
                let r2 = Complex64::from_polar(0.85 + 0.14 * rng(), rng() * std::f64::consts::TAU);
                (r1 + r2, r1 * r2)
            };
            let (k1, g1) = gen_mode(&mut next_f64);
            let (k2, g2) = gen_mode(&mut next_f64);
            let t = 0.5;
            let (ks, gs) = blend_schur(k1, g1, k2, g2, t).expect("stable endpoints");
            assert!(
                spectral_radius(ks, gs) < 1.0,
                "Schur blend must remain strictly stable"
            );
            let kc = (k1 + k2) * 0.5;
            let gc = (g1 + g2) * 0.5;
            if spectral_radius(kc, gc) >= 1.0 {
                cartesian_unstable += 1;
            }
        }
        assert!(
            cartesian_unstable > 0,
            "expected Cartesian midpoint to escape stability on some near-boundary pairs"
        );
    }
}
