// SPDX-FileCopyrightText: 2026 Woflo Labs
// SPDX-License-Identifier: GPL-3.0-or-later
// Additional permission: Neuron-Woflo exception; see repository-root LICENSE.md.

//! Heterogeneous [`ZoneGeometry`] spatial RGB canvas resampler.
//!
//! Projects any 2D Neuron shader canvas (`src_rows × src_cols` RGB) onto any physical peripheral
//! geometry (`Single`, `Linear`, `Matrix`, or `Spatial3D`) using bilinear interpolation, so one
//! rendered lighting effect paints an entire mixed desk (Razer keyboard, WLED strip, Launchpad X
//! 8×8 pad grid, HID LampArray 3D lightbar, Art-Net DMX fixture, status beacons, DualSense
//! lightbar) coherently in one pass.

use crate::facet::ZoneGeometry;

/// Compute the mean RGB color of a frame for single-zone sinks (beacons, DualSense lightbar).
#[must_use]
pub fn mean_rgb(pixels: &[[u8; 3]]) -> [u8; 3] {
    if pixels.is_empty() {
        return [0, 0, 0];
    }
    let (mut r, mut g, mut b) = (0u64, 0u64, 0u64);
    for &[pr, pg, pb] in pixels {
        r += u64::from(pr);
        g += u64::from(pg);
        b += u64::from(pb);
    }
    let n = pixels.len() as u64;
    [(r / n) as u8, (g / n) as u8, (b / n) as u8]
}


/// Hard output pixel cap preventing multi-gigabyte OOM allocations on hostile `ZoneGeometry` dims.
pub const MAX_RESAMPLE_PIXELS: usize = 1_048_576;

/// Bilinearly sample a `src_rows × src_cols` row-major RGB canvas at normalized coordinates
/// `(u, v) ∈ [0.0, 1.0] × [0.0, 1.0]` (`u` = left→right, `v` = top→bottom).
#[must_use]
pub fn sample_bilinear(
    src: &[[u8; 3]],
    src_rows: usize,
    src_cols: usize,
    u: f32,
    v: f32,
) -> [u8; 3] {
    let Some(expected) = src_rows.checked_mul(src_cols) else {
        return [0, 0, 0];
    };
    if expected == 0 || src.len() < expected {
        return [0, 0, 0];
    }
    let u_c = if u.is_finite() { f64::from(u).clamp(0.0, 1.0) } else { 0.0 };
    let v_c = if v.is_finite() { f64::from(v).clamp(0.0, 1.0) } else { 0.0 };

    let fx = u_c * ((src_cols - 1) as f64);
    let fy = v_c * ((src_rows - 1) as f64);
    let x0 = (fx.floor() as usize).min(src_cols - 1);
    let y0 = (fy.floor() as usize).min(src_rows - 1);
    let x1 = (x0 + 1).min(src_cols - 1);
    let y1 = (y0 + 1).min(src_rows - 1);
    let tx = fx - (x0 as f64);
    let ty = fy - (y0 as f64);

    let c00 = src[y0 * src_cols + x0];
    let c10 = src[y0 * src_cols + x1];
    let c01 = src[y1 * src_cols + x0];
    let c11 = src[y1 * src_cols + x1];

    let mut out = [0u8; 3];
    for ch in 0..3 {
        let top = f64::from(c00[ch]) * (1.0 - tx) + f64::from(c10[ch]) * tx;
        let bot = f64::from(c01[ch]) * (1.0 - tx) + f64::from(c11[ch]) * tx;
        let val = top * (1.0 - ty) + bot * ty;
        out[ch] = val.round().clamp(0.0, 255.0) as u8;
    }
    out
}

/// Project a `src_rows × src_cols` row-major RGB shader canvas onto any [`ZoneGeometry`],
/// reusing `out`'s allocation across frames.
pub fn resample_canvas_to_zone_into(
    src: &[[u8; 3]],
    src_rows: usize,
    src_cols: usize,
    dst: &ZoneGeometry,
    out: &mut Vec<[u8; 3]>,
) {
    out.clear();
    let Some(expected) = src_rows.checked_mul(src_cols) else {
        return;
    };
    if expected == 0 || src.len() < expected {
        return;
    }
    match dst {
        ZoneGeometry::Single => out.push(mean_rgb(&src[..expected])),
        ZoneGeometry::Linear { count } => {
            let n = usize::from(*count);
            if n == 0 || n > MAX_RESAMPLE_PIXELS {
                return;
            }
            out.reserve(n);
            for i in 0..n {
                let u = if n == 1 {
                    0.5
                } else {
                    (i as f32) / ((n - 1) as f32)
                };
                out.push(sample_bilinear(src, src_rows, src_cols, u, 0.5));
            }
        }
        ZoneGeometry::Matrix { rows, cols } => {
            let r_cnt = usize::from(*rows);
            let c_cnt = usize::from(*cols);
            if r_cnt == 0 || c_cnt == 0 {
                return;
            }
            let Some(total) = r_cnt.checked_mul(c_cnt) else { return; };
            if total > MAX_RESAMPLE_PIXELS {
                return;
            }
            out.reserve(total);
            for r in 0..r_cnt {
                let v = if r_cnt == 1 {
                    0.5
                } else {
                    (r as f32) / ((r_cnt - 1) as f32)
                };
                for c in 0..c_cnt {
                    let u = if c_cnt == 1 {
                        0.5
                    } else {
                        (c as f32) / ((c_cnt - 1) as f32)
                    };
                    out.push(sample_bilinear(src, src_rows, src_cols, u, v));
                }
            }
        }
        ZoneGeometry::Spatial3D {
            positions_um,
            bounds_um,
        } => {
            if positions_um.is_empty()
                || positions_um.len() > MAX_RESAMPLE_PIXELS
                || bounds_um.0 < 0
                || bounds_um.1 < 0
                || bounds_um.2 < 0
                || (bounds_um.0 == 0 && bounds_um.1 == 0 && bounds_um.2 == 0)
            {
                return;
            }
            let (bx, by, bz) = (f64::from(bounds_um.0), f64::from(bounds_um.1), f64::from(bounds_um.2));
            let n = positions_um.len();
            out.reserve(n);
            for (idx, &(x, y, z)) in positions_um.iter().enumerate() {
                let u = if bx > 0.0 {
                    (f64::from(x) / bx).clamp(0.0, 1.0)
                } else if bz > 0.0 {
                    (f64::from(z) / bz).clamp(0.0, 1.0)
                } else if n > 1 {
                    idx as f64 / (n - 1) as f64
                } else {
                    0.5
                } as f32;
                let v = if by > 0.0 {
                    (f64::from(y) / by).clamp(0.0, 1.0)
                } else if bz > 0.0 && bx > 0.0 {
                    (f64::from(z) / bz).clamp(0.0, 1.0)
                } else {
                    0.5
                } as f32;
                out.push(sample_bilinear(src, src_rows, src_cols, u, v));
            }
        }
    }
}

/// Project a `src_rows × src_cols` row-major RGB shader canvas onto any [`ZoneGeometry`].
#[must_use]
pub fn resample_canvas_to_zone(
    src: &[[u8; 3]],
    src_rows: usize,
    src_cols: usize,
    dst: &ZoneGeometry,
) -> Vec<[u8; 3]> {
    let mut out = Vec::new();
    resample_canvas_to_zone_into(src, src_rows, src_cols, dst, &mut out);
    out
}

/// One precompiled fixed-point Q8 bilinear tap (`w00 + w10 + w01 + w11 == 65536`).
/// Stores fractional `(tx, ty)` in `0..=255` instead of four `u32` weights (20 B vs 32 B,
/// −37.5% heap & L1 cache footprint per output pixel) while reconstructing exact Q8 weights.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct BilinearTapQ8 {
    pub idx: [u32; 4],
    pub tx: u8,
    pub ty: u8,
}

impl BilinearTapQ8 {
    /// Reconstruct the four exact fixed-point Q8 bilinear weights (`sum == 65536`).
    #[inline]
    #[must_use]
    pub const fn weights(&self) -> [u32; 4] {
        let tx = self.tx as u32;
        let ty = self.ty as u32;
        let itx = 256 - tx;
        let ity = 256 - ty;
        [itx * ity, tx * ity, itx * ty, tx * ty]
    }
}

/// Precompiled resampling plan for a fixed `(src_rows, src_cols, ZoneGeometry)` tuple.
/// Executes in pure integer Q8 multiply-add arithmetic with zero floats and zero coordinate math
/// per frame.
#[derive(Debug, Clone)]
pub enum ResamplePlan {
    Empty,
    SingleMean { expected: usize },
    Bilinear { expected: usize, taps: Vec<BilinearTapQ8> },
}

impl ResamplePlan {
    #[inline]
    fn make_tap(src_rows: usize, src_cols: usize, u: f64, v: f64) -> BilinearTapQ8 {
        let u = if u.is_finite() { u.clamp(0.0, 1.0) } else { 0.0 };
        let v = if v.is_finite() { v.clamp(0.0, 1.0) } else { 0.0 };
        let max_x = ((src_cols - 1) as u32) * 256;
        let max_y = ((src_rows - 1) as u32) * 256;
        let fx = (u * f64::from(max_x)).round() as u32;
        let fy = (v * f64::from(max_y)).round() as u32;
        let x0 = (fx >> 8) as usize;
        let y0 = (fy >> 8) as usize;
        let x1 = (x0 + 1).min(src_cols - 1);
        let y1 = (y0 + 1).min(src_rows - 1);
        BilinearTapQ8 {
            idx: [
                (y0 * src_cols + x0) as u32,
                (y0 * src_cols + x1) as u32,
                (y1 * src_cols + x0) as u32,
                (y1 * src_cols + x1) as u32,
            ],
            tx: (fx & 0xFF) as u8,
            ty: (fy & 0xFF) as u8,
        }
    }

    /// Precompile a fixed-point resampling plan for `(src_rows, src_cols)` -> `dst`.
    #[must_use]
    pub fn compile(src_rows: usize, src_cols: usize, dst: &ZoneGeometry) -> Self {
        let Some(expected) = src_rows.checked_mul(src_cols) else {
            return Self::Empty;
        };
        const MAX_Q8_AXIS: usize = (u32::MAX as usize / 256) + 1;
        if expected == 0
            || src_rows > MAX_Q8_AXIS
            || src_cols > MAX_Q8_AXIS
            || u32::try_from(expected).is_err()
        {
            return Self::Empty;
        }
        match dst {
            ZoneGeometry::Single => Self::SingleMean { expected },
            ZoneGeometry::Linear { count } => {
                let n = usize::from(*count);
                if n == 0 || n > MAX_RESAMPLE_PIXELS {
                    return Self::Empty;
                }
                let mut taps = Vec::with_capacity(n);
                for i in 0..n {
                    let u = if n == 1 { 0.5 } else { (i as f64) / ((n - 1) as f64) };
                    taps.push(Self::make_tap(src_rows, src_cols, u, 0.5));
                }
                Self::Bilinear { expected, taps }
            }
            ZoneGeometry::Matrix { rows, cols } => {
                let r_cnt = usize::from(*rows);
                let c_cnt = usize::from(*cols);
                if r_cnt == 0 || c_cnt == 0 {
                    return Self::Empty;
                }
                let Some(total) = r_cnt.checked_mul(c_cnt) else { return Self::Empty; };
                if total > MAX_RESAMPLE_PIXELS {
                    return Self::Empty;
                }
                let mut taps = Vec::with_capacity(total);
                for r in 0..r_cnt {
                    let v = if r_cnt == 1 { 0.5 } else { (r as f64) / ((r_cnt - 1) as f64) };
                    for c in 0..c_cnt {
                        let u = if c_cnt == 1 { 0.5 } else { (c as f64) / ((c_cnt - 1) as f64) };
                        taps.push(Self::make_tap(src_rows, src_cols, u, v));
                    }
                }
                Self::Bilinear { expected, taps }
            }
            ZoneGeometry::Spatial3D { positions_um, bounds_um } => {
                if positions_um.is_empty()
                    || positions_um.len() > MAX_RESAMPLE_PIXELS
                    || bounds_um.0 < 0
                    || bounds_um.1 < 0
                    || bounds_um.2 < 0
                    || (bounds_um.0 == 0 && bounds_um.1 == 0 && bounds_um.2 == 0)
                {
                    return Self::Empty;
                }
                let (bx, by, bz) = (f64::from(bounds_um.0), f64::from(bounds_um.1), f64::from(bounds_um.2));
                let n = positions_um.len();
                let taps = positions_um
                    .iter()
                    .enumerate()
                    .map(|(idx, &(x, y, z))| {
                        let u = if bx > 0.0 {
                            (f64::from(x) / bx).clamp(0.0, 1.0)
                        } else if bz > 0.0 {
                            (f64::from(z) / bz).clamp(0.0, 1.0)
                        } else if n > 1 {
                            idx as f64 / (n - 1) as f64
                        } else {
                            0.5
                        };
                        let v = if by > 0.0 {
                            (f64::from(y) / by).clamp(0.0, 1.0)
                        } else if bz > 0.0 && bx > 0.0 {
                            (f64::from(z) / bz).clamp(0.0, 1.0)
                        } else {
                            0.5
                        };
                        Self::make_tap(src_rows, src_cols, u, v)
                    })
                    .collect();
                Self::Bilinear { expected, taps }
            }
        }
    }

    /// Execute the precompiled Q8 integer resampling plan into `out` (zero floats, zero allocs).
    pub fn apply(&self, src: &[[u8; 3]], out: &mut Vec<[u8; 3]>) {
        out.clear();
        match self {
            Self::Empty => {}
            Self::SingleMean { expected } => {
                if src.len() >= *expected {
                    out.push(mean_rgb(&src[..*expected]));
                }
            }
            Self::Bilinear { expected, taps } => {
                if src.len() < *expected {
                    return;
                }
                out.reserve(taps.len());
                for tap in taps {
                    let p00 = src[tap.idx[0] as usize];
                    let p10 = src[tap.idx[1] as usize];
                    let p01 = src[tap.idx[2] as usize];
                    let p11 = src[tap.idx[3] as usize];
                    let [w00, w10, w01, w11] = tap.weights();
                    let mut rgb = [0u8; 3];
                    for ch in 0..3 {
                        let sum = u32::from(p00[ch]) * w00
                            + u32::from(p10[ch]) * w10
                            + u32::from(p01[ch]) * w01
                            + u32::from(p11[ch]) * w11;
                        rgb[ch] = ((sum + 32_768) >> 16) as u8;
                    }
                    out.push(rgb);
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn resamples_horizontal_gradient_across_single_linear_matrix_and_spatial3d() {
        // 2x2 canvas: left column red [255,0,0], right column blue [0,0,255]
        let src = [[255, 0, 0], [0, 0, 255], [255, 0, 0], [0, 0, 255]];

        let single = resample_canvas_to_zone(&src, 2, 2, &ZoneGeometry::Single);
        assert_eq!(single, vec![[127, 0, 127]]);

        let strip = resample_canvas_to_zone(&src, 2, 2, &ZoneGeometry::Linear { count: 3 });
        assert_eq!(strip, vec![[255, 0, 0], [128, 0, 128], [0, 0, 255]]);

        let matrix = resample_canvas_to_zone(&src, 2, 2, &ZoneGeometry::Matrix { rows: 2, cols: 3 });
        assert_eq!(matrix.len(), 6);
        assert_eq!(matrix[0], [255, 0, 0]);
        assert_eq!(matrix[1], [128, 0, 128]);
        assert_eq!(matrix[2], [0, 0, 255]);

        let spatial = resample_canvas_to_zone(
            &src,
            2,
            2,
            &ZoneGeometry::Spatial3D {
                positions_um: vec![(0, 0, 0), (500, 500, 0), (1000, 1000, 0)],
                bounds_um: (1000, 1000, 100),
            },
        );
        assert_eq!(spatial, vec![[255, 0, 0], [128, 0, 128], [0, 0, 255]]);
    }

    #[test]
    fn resample_plan_q8_matches_f64_reference_within_1_lsb() {
        let src = [
            [255, 0, 0], [0, 255, 0], [0, 0, 255],
            [255, 255, 0], [0, 255, 255], [255, 0, 255],
        ];
        for geom in [
            ZoneGeometry::Single,
            ZoneGeometry::Linear { count: 7 },
            ZoneGeometry::Matrix { rows: 4, cols: 5 },
            ZoneGeometry::Spatial3D {
                positions_um: vec![(0, 0, 0), (500, 250, 0), (1000, 500, 0)],
                bounds_um: (1000, 500, 100),
            },
        ] {
            let ref_px = resample_canvas_to_zone(&src, 2, 3, &geom);
            let plan = ResamplePlan::compile(2, 3, &geom);
            let mut fast_px = Vec::new();
            plan.apply(&src, &mut fast_px);
            assert_eq!(ref_px.len(), fast_px.len());
            for (a, b) in ref_px.iter().zip(&fast_px) {
                for ch in 0..3 {
                    assert!(a[ch].abs_diff(b[ch]) <= 1, "mismatch: {a:?} vs {b:?}");
                }
            }
        }
    }
}
