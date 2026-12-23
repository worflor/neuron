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
//! maps the open Schur stability region (`|g| < 1` and `|κ| < 1`) bijectively onto
//! the convex product of open unit disks `D × D`, so any convex combination in
//! `(κ, g)` space maps back via `k = κ + g·conj(κ)` to a strictly Schur-stable pair.

use num_complex::Complex64;

const SCHUR_EPS: f64 = 1e-12;

/// Numerically stable roots of `λ² - k·λ + g = 0` ordered so `|r₁| >= |r₂|`.
///
/// Uses coefficient scaling to avoid overflow/underflow in `k² - 4g` and chooses
/// the sign of the square root that avoids catastrophic cancellation, recovering
/// the smaller root via Vieta's identity `r₂ = g / r₁`.
///
/// Returns `[0, 0]` if either `k` or `g` is non-finite (`NaN` / `±Inf`).
#[must_use]
pub fn quadratic_roots(k: Complex64, g: Complex64) -> [Complex64; 2] {
    if !k.is_finite() || !g.is_finite() {
        return [Complex64::new(0.0, 0.0); 2];
    }

    let scale = k
        .re
        .abs()
        .max(k.im.abs())
        .max(g.re.abs().sqrt())
        .max(g.im.abs().sqrt());
    if !scale.is_finite() || scale == 0.0 {
        return [Complex64::new(0.0, 0.0); 2];
    }

    let ks = k / scale;
    let s2 = scale * scale;
    let gs = if s2 == 0.0 {
        // Subnormal scale where `scale * scale` underflows to 0 while `k` is tiny:
        // since `scale >= sqrt(|g|)`, `g` is at most O(scale²) so `g / scale²` is negligible.
        Complex64::new(0.0, 0.0)
    } else if s2.is_finite() {
        g / s2
    } else {
        (g / scale) / scale
    };

    let disc = (ks * ks - gs * 4.0).sqrt();

    // Pick the branch aligned with `ks` so `|ks ± disc|` never cancels.
    let dot = ks.re * disc.re + ks.im * disc.im;
    let r1_s = if dot >= 0.0 {
        (ks + disc) * 0.5
    } else {
        (ks - disc) * 0.5
    };

    let r1 = r1_s * scale;
    let r2 = if g == Complex64::new(0.0, 0.0) {
        Complex64::new(0.0, 0.0)
    } else if r1_s.norm_sqr() > 0.0 {
        (gs / r1_s) * scale
    } else {
        Complex64::new(0.0, 0.0)
    };

    if r2.norm_sqr() > r1.norm_sqr() {
        [r2, r1]
    } else {
        [r1, r2]
    }
}

/// Spectral radius `max(|λ₁|, |λ₂|)` of the AR(2) recurrence `λ² - k·λ + g = 0`.
/// Returns `f64::NAN` if either `k` or `g` is non-finite.
#[must_use]
pub fn spectral_radius(k: Complex64, g: Complex64) -> f64 {
    if !k.is_finite() || !g.is_finite() {
        return f64::NAN;
    }
    let [r1, r2] = quadratic_roots(k, g);
    r1.norm().max(r2.norm())
}

/// Map a strictly Schur-stable AR(2) pair `(k, g)` (`|g| < 1` and `|κ| < 1`) to
/// Schur/reflection coordinates `(κ, g)` inside the convex product of open unit disks `D × D`.
///
/// Returns `None` if `k` or `g` is non-finite, or if `(k, g)` fails the Schur-Cohn
/// strict stability conditions (`1 - |g|² <= 1e-12` or `|κ|² >= 1 - 1e-12`).
#[must_use]
pub fn to_schur(k: Complex64, g: Complex64) -> Option<(Complex64, Complex64)> {
    if !k.is_finite() || !g.is_finite() {
        return None;
    }
    let denom = 1.0 - g.norm_sqr();
    if !denom.is_finite() || denom <= SCHUR_EPS {
        return None;
    }
    let kappa = (k - g * k.conj()) / denom;
    if !kappa.is_finite() || kappa.norm_sqr() >= 1.0 - SCHUR_EPS {
        return None;
    }
    Some((kappa, g))
}

/// Exact inverse of [`to_schur`]: reconstruct `(k, g)` from Schur coordinates `(κ, g)`
/// via `k = κ + g·conj(κ)`. Caller must supply finite `(κ, g)` in `D × D`.
#[must_use]
pub fn from_schur(kappa: Complex64, g: Complex64) -> (Complex64, Complex64) {
    let k = kappa + g * kappa.conj();
    (k, g)
}

/// Stability-preserving convex blend between two strictly Schur-stable AR(2) pairs
/// `(k0, g0)` and `(k1, g1)` at parameter `t ∈ [0, 1]`.
///
/// Returns `None` if `t` is non-finite or if either endpoint is not strictly Schur-stable.
#[must_use]
pub fn blend_schur(
    k0: Complex64,
    g0: Complex64,
    k1: Complex64,
    g1: Complex64,
    t: f64,
) -> Option<(Complex64, Complex64)> {
    if !t.is_finite() {
        return None;
    }
    let (kap0, g0) = to_schur(k0, g0)?;
    let (kap1, g1) = to_schur(k1, g1)?;
    let t = t.clamp(0.0, 1.0);
    let kap = kap0 * (1.0 - t) + kap1 * t;
    let g = g0 * (1.0 - t) + g1 * t;
    let (k, g) = from_schur(kap, g);
    if !k.is_finite() || !g.is_finite() {
        return None;
    }
    Some((k, g))
}

/// Stability-preserving centroid of one or more strictly Schur-stable AR(2) pairs.
///
/// Maps every pair `(kᵢ, gᵢ)` into `D × D` via [`to_schur`], averages `(κ, g)`
/// componentwise (convexity of `D × D` guarantees the centroid stays strictly inside
/// `D × D`), and maps back via [`from_schur`]. Returns `None` if `pairs` is empty
/// or if any pair is not strictly Schur-stable.
#[must_use]
pub fn average_schur(pairs: &[(Complex64, Complex64)]) -> Option<(Complex64, Complex64)> {
    if pairs.is_empty() {
        return None;
    }
    let mut sum_kap = Complex64::new(0.0, 0.0);
    let mut sum_g = Complex64::new(0.0, 0.0);
    for &(k, g) in pairs {
        let (kap, g) = to_schur(k, g)?;
        sum_kap += kap;
        sum_g += g;
    }
    let inv_n = 1.0 / (pairs.len() as f64);
    let (k, g) = from_schur(sum_kap * inv_n, sum_g * inv_n);
    if !k.is_finite() || !g.is_finite() {
        return None;
    }
    Some((k, g))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn quadratic_roots_avoids_cancellation_for_tiny_g() {
        let k = Complex64::new(1e7, 0.0);
        let g = Complex64::new(1.0, 0.0);
        let [r1, r2] = quadratic_roots(k, g);
        assert!((r1.re - 1e7).abs() < 1e-6);
        assert!((r2.re - 1e-7).abs() < 1e-18, "Vieta root lost precision: {r2:?}");
    }

    #[test]
    fn quadratic_roots_handles_nan_inf_and_subnormal_scale() {
        // NaN in k with finite g must NOT be swallowed by f64::max
        let [r1, r2] = quadratic_roots(Complex64::new(f64::NAN, 0.0), Complex64::new(1.0, 0.0));
        assert_eq!(r1, Complex64::new(0.0, 0.0));
        assert_eq!(r2, Complex64::new(0.0, 0.0));
        assert!(spectral_radius(Complex64::new(f64::NAN, 0.0), Complex64::new(1.0, 0.0)).is_nan());

        // Infinity in g returns [0, 0]
        let [i1, i2] = quadratic_roots(Complex64::new(1.0, 0.0), Complex64::new(f64::INFINITY, 0.0));
        assert_eq!(i1, Complex64::new(0.0, 0.0));
        assert_eq!(i2, Complex64::new(0.0, 0.0));

        // Subnormal k where scale*scale underflows to 0 must NOT yield NaN
        let [s1, s2] = quadratic_roots(Complex64::new(1e-200, 0.0), Complex64::new(0.0, 0.0));
        assert!(s1.is_finite() && s2.is_finite());
        assert!((s1.re - 1e-200).abs() < 1e-210);
        assert_eq!(s2, Complex64::new(0.0, 0.0));
    }

    #[test]
    fn to_schur_rejects_unstable_kappa_and_non_finite() {
        // |g| = 0 < 1, but |kappa| = 5 >= 1 (root at lambda = 5) -> MUST be rejected!
        assert!(to_schur(Complex64::new(5.0, 0.0), Complex64::new(0.0, 0.0)).is_none());
        // Marginally stable / unstable boundary: k = 2, g = 0.99 -> |kappa| > 1
        assert!(to_schur(Complex64::new(2.0, 0.0), Complex64::new(0.99, 0.0)).is_none());
        // Non-finite k or g
        assert!(to_schur(Complex64::new(f64::NAN, 0.0), Complex64::new(0.0, 0.0)).is_none());
        assert!(to_schur(Complex64::new(0.0, 0.0), Complex64::new(f64::NAN, 0.0)).is_none());
        assert!(to_schur(Complex64::new(f64::INFINITY, 0.0), Complex64::new(0.0, 0.0)).is_none());
    }

    #[test]
    fn schur_roundtrip_is_exact() {
        let r1 = Complex64::from_polar(0.95, 0.7);
        let r2 = Complex64::from_polar(0.88, -1.9);
        let k = r1 + r2;
        let g = r1 * r2;
        let (kap, g_out) = to_schur(k, g).expect("strictly stable pair");
        assert!(kap.norm() < 1.0);
        assert!(g_out.norm() < 1.0);
        let (k2, g2) = from_schur(kap, g_out);
        assert!((k - k2).norm() < 1e-13);
        assert!((g - g2).norm() < 1e-13);
    }

    #[test]
    fn schur_blend_and_average_stay_strictly_stable_where_cartesian_fails() {
        let a1 = Complex64::from_polar(0.99, 0.05);
        let a2 = Complex64::from_polar(0.99, 0.08);
        let (k0, g0) = (a1 + a2, a1 * a2);

        let b1 = Complex64::from_polar(0.99, std::f64::consts::PI - 0.05);
        let b2 = Complex64::from_polar(0.99, std::f64::consts::PI - 0.08);
        let (k1, g1) = (b1 + b2, b1 * b2);

        // Non-finite t must be rejected
        assert!(blend_schur(k0, g0, k1, g1, f64::NAN).is_none());
        assert!(blend_schur(k0, g0, k1, g1, f64::INFINITY).is_none());
        assert!(blend_schur(k0, g0, k1, g1, f64::NEG_INFINITY).is_none());

        for step in 0..=20 {
            let t = f64::from(step) / 20.0;
            let (km, gm) = blend_schur(k0, g0, k1, g1, t).expect("blend must stay stable");
            let rho = spectral_radius(km, gm);
            assert!(rho < 1.0, "unstable blended pole at t={t}: rho={rho}");
        }

        let (ka, ga) = average_schur(&[(k0, g0), (k1, g1)]).expect("average must stay stable");
        assert!(spectral_radius(ka, ga) < 1.0);
        assert!(average_schur(&[]).is_none());
    }
}
