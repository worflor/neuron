// SPDX-FileCopyrightText: 2026 Woflo Labs
// SPDX-License-Identifier: GPL-3.0-or-later
// Additional permission: Neuron-Woflo Research Components Exception 1.0.
// See ../../../LICENSE.md.

//! Emergent procedural hardware visual shader codec.
//!
//! Synthesizes a precision-instrument 2.5D SDF hardware blueprint (premultiplied RGBA)
//! purely from live pipeline metadata — device kind, LED matrix dimensions, capability flags
//! (DPI, scroll stages, swappable side plate, wireless/battery, game mode, wideband haptics),
//! and optional live LED frame — with **zero hardcoded per-PID art**.
//!
//! Palette and restraint match `crates/neuron-app/ui/theme.slint`: near-black anodized relief
//! (`#070809` -> `#0c0d10` -> `#121419`), 1px hairlines (`#181b21`), provisional amber (`#f2b34a`)
//! for auto-adopted schemas, and subtle LED bloom (`0.16`) so the device's own light is the only
//! color on the chassis.

/// High-level hardware silhouette family derived from pipeline kind + capabilities.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub enum VisualKind {
    Keyboard,
    Mouse,
    Mic,
    Headset,
    Output,
    #[default]
    Generic,
}

impl VisualKind {
    /// Derive a visual family from `DeviceRow.kind` plus capability hints.
    #[must_use]
    pub fn from_metadata(kind: &str, name: &str, cap_dpi: bool, cap_haptics: bool) -> Self {
        match kind {
            "keyboard" => Self::Keyboard,
            "mouse" => Self::Mouse,
            "mic" => Self::Mic,
            "headset" => Self::Headset,
            "output" => {
                let lower = name.to_ascii_lowercase();
                if cap_haptics
                    || lower.contains("headset")
                    || lower.contains("kraken")
                    || lower.contains("blackshark")
                    || lower.contains("barracuda")
                    || lower.contains("headphone")
                    || lower.contains("ear")
                {
                    Self::Headset
                } else {
                    Self::Output
                }
            }
            _ => {
                if cap_dpi {
                    Self::Mouse
                } else {
                    Self::Generic
                }
            }
        }
    }
}

/// Pure hardware-metadata input to the procedural shader codec.
#[derive(Clone, Debug, PartialEq)]
pub struct HardwareVisualSpec {
    pub kind: VisualKind,
    pub rows: u8,
    pub cols: u8,
    pub wireless: bool,
    pub connected: bool,
    pub charging: bool,
    /// `0.0..=1.0` when battery is known; `< 0.0` when wired / unread.
    pub battery_frac: f32,
    pub cap_dpi: bool,
    pub cap_scroll: bool,
    pub cap_light: bool,
    pub cap_plate: bool,
    pub cap_game_mode: bool,
    pub cap_haptics: bool,
    /// Active swappable side plate label (e.g. `"2-button"`, `"6-button"`, `"12-button"`).
    pub plate: String,
    /// Auto-adopted / uncurated schema — draws a subtle provisional amber cadence on the rim.
    pub learned: bool,
    /// Live `Theme.accent` RGB (default `#4af2b0`).
    pub accent: [u8; 3],
    /// Deterministic hardware hash (PID/name) for ultra-subtle chamfer micro-proportioning.
    pub seed: u32,
    /// Optional live row-major LED frame (`rows * cols` RGB entries).
    pub frame: Vec<[u8; 3]>,
}

impl Default for HardwareVisualSpec {
    fn default() -> Self {
        Self {
            kind: VisualKind::Generic,
            rows: 0,
            cols: 0,
            wireless: false,
            connected: true,
            charging: false,
            battery_frac: -1.0,
            cap_dpi: false,
            cap_scroll: false,
            cap_light: false,
            cap_plate: false,
            cap_game_mode: false,
            cap_haptics: false,
            plate: String::new(),
            learned: false,
            accent: [74, 242, 176],
            seed: 0,
            frame: Vec::new(),
        }
    }
}

// ── Theme palette constants (mirrors ui/theme.slint) ─────────────────────────
const BG_VOID: [f32; 3] = [4.0 / 255.0, 5.0 / 255.0, 6.0 / 255.0];
const CHASSIS_BASE: [f32; 3] = [11.0 / 255.0, 13.0 / 255.0, 16.0 / 255.0];
const CHASSIS_HI: [f32; 3] = [28.0 / 255.0, 32.0 / 255.0, 39.0 / 255.0];
const WELL_DARK: [f32; 3] = [7.0 / 255.0, 8.0 / 255.0, 10.0 / 255.0];
const LINE_EDGE: [f32; 3] = [44.0 / 255.0, 50.0 / 255.0, 60.0 / 255.0];
const LINE_SOFT: [f32; 3] = [24.0 / 255.0, 27.0 / 255.0, 33.0 / 255.0];
const TICK_FAINT: [f32; 3] = [53.0 / 255.0, 59.0 / 255.0, 68.0 / 255.0];
const WARN_AMBER: [f32; 3] = [242.0 / 255.0, 179.0 / 255.0, 74.0 / 255.0];

// ── 2D SDF primitives & math ─────────────────────────────────────────────────
#[inline]
fn clamp01(x: f32) -> f32 {
    x.clamp(0.0, 1.0)
}

#[inline]
fn smoothstep(edge0: f32, edge1: f32, x: f32) -> f32 {
    if (edge1 - edge0).abs() < 1e-6 {
        return if x >= edge1 { 1.0 } else { 0.0 };
    }
    let t = clamp01((x - edge0) / (edge1 - edge0));
    t * t * (3.0 - 2.0 * t)
}

#[inline]
fn mix3(a: [f32; 3], b: [f32; 3], t: f32) -> [f32; 3] {
    let t = clamp01(t);
    [
        a[0] + (b[0] - a[0]) * t,
        a[1] + (b[1] - a[1]) * t,
        a[2] + (b[2] - a[2]) * t,
    ]
}

#[inline]
fn add3(a: [f32; 3], b: [f32; 3], scale: f32) -> [f32; 3] {
    [
        clamp01(a[0] + b[0] * scale),
        clamp01(a[1] + b[1] * scale),
        clamp01(a[2] + b[2] * scale),
    ]
}

#[inline]
fn sd_rounded_box(px: f32, py: f32, bx: f32, by: f32, r: f32) -> f32 {
    let r = r.min(bx).min(by).max(0.0);
    let qx = px.abs() - (bx - r);
    let qy = py.abs() - (by - r);
    let out_len = qx.max(0.0).hypot(qy.max(0.0));
    let in_len = qx.max(qy).min(0.0);
    out_len + in_len - r
}

#[inline]
fn sd_circle(px: f32, py: f32, r: f32) -> f32 {
    px.hypot(py) - r
}

#[inline]
fn sd_segment(px: f32, py: f32, ax: f32, ay: f32, bx: f32, by: f32) -> f32 {
    let pax = px - ax;
    let pay = py - ay;
    let bax = bx - ax;
    let bay = by - ay;
    let denom = bax * bax + bay * bay;
    let h = if denom > 1e-8 {
        clamp01((pax * bax + pay * bay) / denom)
    } else {
        0.0
    };
    (pax - bax * h).hypot(pay - bay * h)
}

#[inline]
fn sd_capsule(px: f32, py: f32, ax: f32, ay: f32, bx: f32, by: f32, r: f32) -> f32 {
    sd_segment(px, py, ax, ay, bx, by) - r
}

/// Polynomial smooth minimum for organic industrial curves.
#[inline]
fn smin(a: f32, b: f32, k: f32) -> f32 {
    let k = k.max(1e-4);
    let h = clamp01(0.5 + 0.5 * (b - a) / k);
    b * (1.0 - h) + a * h - k * h * (1.0 - h)
}

/// Parse the button count from a side-plate label like `"12-button"`, `"6-button"`, `"2-button"`.
fn parse_plate_buttons(plate: &str) -> u8 {
    let digits: String = plate.chars().take_while(char::is_ascii_digit).collect();
    match digits.parse::<u8>().ok() {
        Some(n) if n >= 10 => 12,
        Some(n) if n >= 5 => 6,
        Some(n) if n >= 1 => 2,
        _ => 2,
    }
}

/// Evaluate a deterministic resting or live LED color for cell `(row, col)`.
fn sample_led(spec: &HardwareVisualSpec, row: usize, col: usize, rows: usize, cols: usize) -> [f32; 3] {
    if !spec.cap_light {
        return [0.0, 0.0, 0.0];
    }
    if !spec.frame.is_empty() && rows > 0 && cols > 0 {
        let idx = (row * cols + col).min(spec.frame.len().saturating_sub(1));
        let rgb = spec.frame[idx];
        return [
            f32::from(rgb[0]) / 255.0,
            f32::from(rgb[1]) / 255.0,
            f32::from(rgb[2]) / 255.0,
        ];
    }
    // Resting precision-instrument glow: subtle diagonal gradient in the live accent color.
    let u = if cols > 1 { col as f32 / (cols - 1) as f32 } else { 0.5 };
    let v = if rows > 1 { row as f32 / (rows - 1) as f32 } else { 0.5 };
    let wave = 0.42 + 0.36 * (1.0 - ((u - 0.35).hypot(v - 0.45) * 0.95).clamp(0.0, 1.0));
    let scale = if spec.connected { wave * 0.55 } else { wave * 0.14 };
    [
        (f32::from(spec.accent[0]) / 255.0) * scale,
        (f32::from(spec.accent[1]) / 255.0) * scale,
        (f32::from(spec.accent[2]) / 255.0) * scale,
    ]
}

/// Compute shaded anodized relief for any chassis SDF `d_fn` using analytical finite-difference
/// heightfield normals and a cool studio top-left key light + subtle chamfer Fresnel rim.
fn shade_chassis<F>(
    px: f32,
    py: f32,
    aa: f32,
    bevel: f32,
    spec: &HardwareVisualSpec,
    d_fn: F,
) -> (f32, [f32; 3], f32)
where
    F: Fn(f32, f32) -> f32,
{
    let d = d_fn(px, py);
    let inside = 1.0 - smoothstep(-aa, aa, d);
    if inside <= 0.001 {
        return (d, BG_VOID, 0.0);
    }

    // Heightfield profile: flat top deck with smooth curved bevel near the perimeter.
    let eps = aa * 1.4;
    let h0 = smoothstep(0.0, bevel, -d);
    let hx = smoothstep(0.0, bevel, -d_fn(px + eps, py));
    let hy = smoothstep(0.0, bevel, -d_fn(px, py + eps));
    let gx = (hx - h0) / eps;
    let gy = (hy - h0) / eps;
    let nz = 1.85;
    let inv_len = 1.0 / (gx * gx + gy * gy + nz * nz).sqrt();
    let nx = -gx * inv_len;
    let ny = -gy * inv_len;
    let nzf = nz * inv_len;

    // Studio key light from upper-left (-0.48, -0.72, 0.50).
    let ndotl = clamp01(nx * -0.48 + ny * -0.72 + nzf * 0.50);
    // Subtle top-left bevel specular highlight.
    let spec_rim = clamp01(nx * -0.42 + ny * -0.68 + nzf * 0.60).powf(6.0) * (1.0 - h0 * 0.72);
    // Gentle vertical ambient gradient (slightly darker toward bottom edge).
    let grad = clamp01(0.52 - py * 0.25);

    let mut col = mix3(CHASSIS_BASE, CHASSIS_HI, ndotl * 0.58 + grad * 0.18 + spec_rim * 0.65);

    // 1px perimeter hairline contour (provisional dashed amber if auto-adopted / learned).
    let rim_band = 1.0 - smoothstep(0.0, aa * 1.45, d.abs());
    let edge_col = if spec.learned {
        let angle = py.atan2(px);
        let dash = if (angle * 14.0).sin() > 0.0 { 0.62 } else { 0.16 };
        mix3(LINE_EDGE, WARN_AMBER, dash)
    } else if !spec.connected {
        LINE_SOFT
    } else {
        LINE_EDGE
    };
    col = mix3(col, edge_col, rim_band * 0.9);
    (d, col, inside)
}

/// Draw subtle RF link arcs (wireless) or clean USB cable stem (wired) at `(ox, oy)`.
fn eval_link_motif(px: f32, py: f32, ox: f32, oy: f32, aa: f32, wireless: bool, accent: [f32; 3]) -> ([f32; 3], f32) {
    let lx = px - ox;
    let ly = py - oy;
    if wireless {
        let mut alpha = 0.0f32;
        if ly < 0.0 {
            let r = lx.hypot(ly);
            let angle = lx.abs().atan2(-ly);
            if angle < 0.62 {
                for &(rad, fade) in &[(0.065f32, 0.75f32), (0.115, 0.50), (0.165, 0.28)] {
                    let ring = 1.0 - smoothstep(0.0, aa * 1.35, (r - rad).abs());
                    alpha = alpha.max(ring * fade);
                }
            }
        }
        let col = mix3(LINE_EDGE, accent, 0.35);
        (col, alpha)
    } else {
        // Machined strain-relief collar + vertical cable lead.
        let collar = sd_rounded_box(lx, ly + 0.02, 0.045, 0.032, 0.012);
        let lead = sd_segment(lx, ly, 0.0, -0.05, 0.0, -0.22) - 0.012;
        let d = collar.min(lead);
        let a = 1.0 - smoothstep(-aa, aa, d);
        (LINE_EDGE, a * 0.85)
    }
}

/// Faint precision CAD corner ticks so the hardware sits on an instrument drafting plane.
fn eval_datum_ticks(px: f32, py: f32, aspect: f32, aa: f32) -> f32 {
    let mx = aspect - 0.10;
    let my = 0.84;
    let len = 0.065;
    let mut a = 0.0f32;
    for &(sx, sy) in &[(-1.0f32, -1.0f32), (1.0, -1.0), (-1.0, 1.0), (1.0, 1.0)] {
        let cx = sx * mx;
        let cy = sy * my;
        let h = sd_segment(px, py, cx, cy, cx - sx * len, cy);
        let v = sd_segment(px, py, cx, cy, cx, cy - sy * len);
        let d = h.min(v);
        a = a.max(1.0 - smoothstep(0.0, aa * 1.15, d));
    }
    a * 0.34
}

/// Subtle battery gauge bar along the bottom-right datum when wireless battery is known.
fn eval_battery_bar(
    px: f32,
    py: f32,
    aspect: f32,
    aa: f32,
    frac: f32,
    charging: bool,
    accent: [f32; 3],
) -> ([f32; 3], f32) {
    if !frac.is_finite() || frac < 0.0 {
        return (BG_VOID, 0.0);
    }
    let frac = clamp01(frac);
    let bw = 0.24;
    let bh = 0.022;
    let cx = aspect - 0.14 - bw;
    let cy = 0.84;
    let track = sd_rounded_box(px - cx, py - cy, bw, bh, 0.010);
    let track_a = (1.0 - smoothstep(-aa, aa, track)) * 0.45;
    let fill_w = (bw * 2.0 * frac).max(0.01);
    let fill_cx = (cx - bw) + fill_w * 0.5;
    let fill = sd_rounded_box(px - fill_cx, py - cy, fill_w * 0.5, bh * 0.72, 0.008);
    let fill_a = 1.0 - smoothstep(-aa, aa, fill);
    let fill_col = if charging || frac > 0.25 { accent } else { WARN_AMBER };
    if fill_a > 0.01 {
        (fill_col, fill_a * 0.85)
    } else {
        (LINE_EDGE, track_a)
    }
}

/// Render a keyboard (or keypad / linear board) whose proportions emerge from `rows × cols`.
fn eval_keyboard(px: f32, py: f32, aa: f32, spec: &HardwareVisualSpec) -> [f32; 3] {
    let rows = usize::from(spec.rows.max(1));
    let cols = usize::from(spec.cols.max(1));
    let raw_ratio = (cols as f32 / rows as f32).clamp(1.2, 4.4);
    let half_h = if rows <= 2 { 0.30 } else { 0.54 };
    let half_w = (half_h * raw_ratio * 0.78).clamp(0.55, 1.56);
    let radius = 0.075 + ((spec.seed & 0x7) as f32) * 0.004;

    let (d_body, mut col, inside) = shade_chassis(px, py, aa, 0.09, spec, |x, y| {
        sd_rounded_box(x, y, half_w, half_h, radius)
    });

    // Link motif above top-center bezel.
    let accent_f = [
        f32::from(spec.accent[0]) / 255.0,
        f32::from(spec.accent[1]) / 255.0,
        f32::from(spec.accent[2]) / 255.0,
    ];
    let (link_col, link_a) = eval_link_motif(px, py, 0.0, -half_h - 0.01, aa, spec.wireless, accent_f);
    if inside < 0.5 && link_a > 0.01 {
        col = mix3(col, link_col, link_a);
    }

    // Subtle chassis drop-shadow / ambient under-glow outside the perimeter.
    if inside < 0.99 && d_body > 0.0 && d_body < 0.16 && spec.cap_light && spec.connected {
        let glow = (1.0 - d_body / 0.16).powf(2.4) * 0.14;
        col = add3(col, accent_f, glow);
    }

    if inside <= 0.001 {
        return col;
    }

    // Recessed inner keywell.
    let pad_x = 0.085;
    let pad_y = 0.085;
    let well_w = (half_w - pad_x).max(0.10);
    let well_h = (half_h - pad_y).max(0.08);
    let d_well = sd_rounded_box(px, py, well_w, well_h, 0.036);
    let in_well = 1.0 - smoothstep(-aa, aa, d_well);
    if in_well > 0.001 {
        col = mix3(col, WELL_DARK, in_well * 0.85);
        let well_rim = 1.0 - smoothstep(0.0, aa * 1.2, d_well.abs());
        col = mix3(col, LINE_SOFT, well_rim * 0.65);

        // Emergent keycap lattice directly from `rows × cols`.
        let u = (px + well_w) / (2.0 * well_w);
        let v = (py + well_h) / (2.0 * well_h);
        if (0.0..1.0).contains(&u) && (0.0..1.0).contains(&v) {
            let cell_w = (2.0 * well_w) / cols as f32;
            let cell_h = (2.0 * well_h) / rows as f32;
            let c_idx = ((u * cols as f32).floor() as usize).min(cols - 1);
            let r_idx = ((v * rows as f32).floor() as usize).min(rows - 1);
            let cx = -well_w + (c_idx as f32 + 0.5) * cell_w;
            let cy = -well_h + (r_idx as f32 + 0.5) * cell_h;
            let cap_w = (cell_w * 0.41).max(0.008);
            let cap_h = (cell_h * 0.40).max(0.008);
            let d_cap = sd_rounded_box(px - cx, py - cy, cap_w, cap_h, (cap_w.min(cap_h) * 0.25).min(0.018));
            let in_cap = 1.0 - smoothstep(-aa, aa, d_cap);
            let led = sample_led(spec, r_idx, c_idx, rows, cols);
            let led_luma = led[0].max(led[1]).max(led[2]);
            // Under-cap LED bloom in the keywell channel.
            if d_cap > 0.0 && d_cap < cell_w.min(cell_h) * 0.35 && led_luma > 0.01 {
                let b = (1.0 - d_cap / (cell_w.min(cell_h) * 0.35)).powf(2.0) * 0.45;
                col = add3(col, led, b);
            }
            if in_cap > 0.001 {
                let top_shade = 0.16 + 0.18 * clamp01(0.5 - (py - cy) / (cap_h * 2.0));
                let mut cap_col = mix3(CHASSIS_BASE, CHASSIS_HI, top_shade);
                if led_luma > 0.01 {
                    // Subtle legend/halo tint on keycap center.
                    let legend = 1.0 - smoothstep(0.0, cap_w.min(cap_h) * 0.85, (px - cx).hypot(py - cy));
                    cap_col = add3(cap_col, led, 0.22 + legend * 0.58);
                }
                col = mix3(col, cap_col, in_cap);
            }
        }
    }

    // Optional game-mode lock indicator pip on top-right bezel.
    if spec.cap_game_mode {
        let pip = sd_circle(px - (half_w - 0.08), py + (half_h - 0.042), 0.014);
        let pip_a = 1.0 - smoothstep(-aa, aa, pip);
        if pip_a > 0.01 {
            col = mix3(col, accent_f, pip_a * 0.65);
        }
    }

    col
}

/// Render an ergonomic mouse with analytical dome shading, scroll wheel, optical datum,
/// and emergent swappable thumb-plate matrix (2 / 6 / 12 buttons).
fn eval_mouse(px: f32, py: f32, aa: f32, spec: &HardwareVisualSpec) -> [f32; 3] {
    // Organic ergonomic mouse silhouette via smooth-min of palm dome + front shell.
    let mouse_sdf = |x: f32, y: f32| -> f32 {
        // Subtle ergonomic thumb flare on left flank if `cap_plate` is present.
        let flare = if spec.cap_plate {
            let dy = (y - 0.06).abs();
            if x < 0.0 && dy < 0.38 {
                0.055 * (1.0 - dy / 0.38).powf(1.5)
            } else {
                0.0
            }
        } else {
            0.0
        };
        let sx = x + flare * 0.5;
        let front = sd_rounded_box(sx, y + 0.16, 0.34, 0.44, 0.24);
        let palm = sd_circle(sx * 0.94, (y - 0.18) * 0.88, 0.36);
        smin(front, palm, 0.18)
    };

    let accent_f = [
        f32::from(spec.accent[0]) / 255.0,
        f32::from(spec.accent[1]) / 255.0,
        f32::from(spec.accent[2]) / 255.0,
    ];
    let (d_body, mut col, inside) = shade_chassis(px, py, aa, 0.24, spec, mouse_sdf);

    // Link motif at nose of mouse.
    let (link_col, link_a) = eval_link_motif(px, py, 0.0, -0.61, aa, spec.wireless, accent_f);
    if inside < 0.5 && link_a > 0.01 {
        col = mix3(col, link_col, link_a);
    }

    // Subtle flank underglow if lit.
    if inside < 0.99 && d_body > 0.0 && d_body < 0.14 && spec.cap_light && spec.connected {
        let led_side = sample_led(spec, 0, 2, 1, 4);
        let glow = (1.0 - d_body / 0.14).powf(2.4) * 0.24;
        col = add3(col, led_side, glow);
    }

    if inside <= 0.001 {
        return col;
    }

    // L/R button split seam (front third).
    let seam_v = sd_segment(px, py, 0.0, -0.56, 0.0, -0.14);
    let seam_h = sd_segment(px, py, -0.32, -0.14, 0.32, -0.14);
    let seam = seam_v.min(seam_h);
    let seam_a = (1.0 - smoothstep(0.0, aa * 1.15, seam)) * 0.65;
    col = mix3(col, WELL_DARK, seam_a);

    // Milled scroll wheel (with fine detent ribs if `cap_scroll`).
    let d_wheel = sd_rounded_box(px, py + 0.35, 0.044, 0.115, 0.022);
    let in_wheel = 1.0 - smoothstep(-aa, aa, d_wheel);
    if in_wheel > 0.001 {
        let mut wcol = WELL_DARK;
        if spec.cap_scroll {
            let rib = ((py * 95.0).sin() * 0.5 + 0.5).powf(2.0);
            wcol = mix3(WELL_DARK, CHASSIS_HI, rib * 0.55);
        }
        let led_w = sample_led(spec, 0, 0, 1, 4);
        let wheel_rim = 1.0 - smoothstep(0.0, aa * 2.2, d_wheel.abs());
        wcol = add3(wcol, led_w, 0.35 + wheel_rim * 0.55);
        col = mix3(col, wcol, in_wheel);
    }

    // Optical sensor datum ring (center) when `cap_dpi` is present.
    if spec.cap_dpi {
        let ring = sd_circle(px, py - 0.03, 0.072).abs();
        let ring_a = (1.0 - smoothstep(0.0, aa * 1.1, ring)) * 0.35;
        col = mix3(col, LINE_EDGE, ring_a);
    }

    // Rear palm crest LED zone.
    if spec.cap_light {
        let d_crest = sd_circle(px, py - 0.28, 0.095);
        let crest_glow = (1.0 - smoothstep(-0.04, 0.12, d_crest)) * 0.62;
        if crest_glow > 0.005 {
            let led_logo = sample_led(spec, 0, 1, 1, 4);
            col = add3(col, led_logo, crest_glow);
        }
    }

    // Emergent swappable thumb-plate seam + button pips on the left flank.
    if spec.cap_plate {
        let count = parse_plate_buttons(&spec.plate);
        let plate_box = sd_rounded_box(px + 0.255, py - 0.05, 0.082, 0.21, 0.035);
        let plate_rim = (1.0 - smoothstep(0.0, aa * 1.2, plate_box.abs())) * 0.72;
        col = mix3(col, LINE_EDGE, plate_rim);
        let (pr, pc) = match count {
            12 => (4usize, 3usize),
            6 => (3, 2),
            _ => (2, 1),
        };
        let led_plate = sample_led(spec, 0, 3, 1, 4);
        for r in 0..pr {
            for c in 0..pc {
                let bx = -0.255 + ((c as f32 + 0.5) / pc as f32 - 0.5) * 0.115;
                let by = 0.05 + ((r as f32 + 0.5) / pr as f32 - 0.5) * 0.31;
                let pip = sd_rounded_box(px - bx, py - by, 0.015, 0.022, 0.006);
                let pa = 1.0 - smoothstep(-aa, aa, pip);
                if pa > 0.01 {
                    let pcol = add3(CHASSIS_HI, led_plate, 0.55);
                    col = mix3(col, pcol, pa * 0.9);
                }
            }
        }
    }

    col
}

/// Render a studio condenser microphone (pill grille with acoustic louvers, U-yoke, status ring).
fn eval_mic(px: f32, py: f32, aa: f32, spec: &HardwareVisualSpec) -> [f32; 3] {
    let accent_f = [
        f32::from(spec.accent[0]) / 255.0,
        f32::from(spec.accent[1]) / 255.0,
        f32::from(spec.accent[2]) / 255.0,
    ];
    // Main vertical condenser body.
    let (_d_body, mut col, inside) = shade_chassis(px, py, aa, 0.16, spec, |x, y| {
        sd_rounded_box(x, y + 0.05, 0.24, 0.48, 0.22)
    });

    // U-yoke cradle & base stand outside the capsule.
    let yoke_l = sd_capsule(px, py, -0.34, -0.02, -0.34, 0.42, 0.022);
    let yoke_r = sd_capsule(px, py, 0.34, -0.02, 0.34, 0.42, 0.022);
    let yoke_b = sd_capsule(px, py, -0.34, 0.42, 0.34, 0.42, 0.022);
    let stem = sd_capsule(px, py, 0.0, 0.42, 0.0, 0.66, 0.026);
    let foot = sd_rounded_box(px, py - 0.68, 0.28, 0.032, 0.016);
    let yoke = yoke_l.min(yoke_r).min(yoke_b).min(stem).min(foot);
    let yoke_a = 1.0 - smoothstep(-aa, aa, yoke);
    if inside < 0.5 && yoke_a > 0.01 {
        col = mix3(col, mix3(CHASSIS_BASE, LINE_EDGE, 0.55), yoke_a);
    }

    if inside <= 0.001 {
        return col;
    }

    // Upper acoustic louver grille lines.
    if py < 0.05 && py > -0.46 && px.abs() < 0.18 {
        let louver = ((py * 78.0).sin() * 0.5 + 0.5).powf(3.0);
        col = mix3(col, WELL_DARK, louver * 0.55);
    }

    // Collar status / RGB ring around lower waist.
    let ring = (py - 0.18).abs();
    let ring_a = 1.0 - smoothstep(0.0, 0.024, ring);
    if ring_a > 0.01 {
        let led = if spec.cap_light {
            sample_led(spec, 0, 0, 1, 1)
        } else if spec.connected {
            [accent_f[0] * 0.45, accent_f[1] * 0.45, accent_f[2] * 0.45]
        } else {
            LINE_SOFT
        };
        col = add3(col, led, ring_a * 0.85);
    }

    col
}

/// Render a dual-cup acoustic headset (headband arc + beveled earcups + Sensa haptic wave cues).
fn eval_headset(px: f32, py: f32, aa: f32, spec: &HardwareVisualSpec) -> [f32; 3] {
    let accent_f = [
        f32::from(spec.accent[0]) / 255.0,
        f32::from(spec.accent[1]) / 255.0,
        f32::from(spec.accent[2]) / 255.0,
    ];
    let headset_sdf = |x: f32, y: f32| -> f32 {
        // Overhead headband arc (upper semicircle).
        let band = if y < 0.12 {
            sd_circle(x, y - 0.04, 0.56).abs() - 0.042
        } else {
            1.0
        };
        let cup_l = sd_rounded_box(x + 0.54, y - 0.24, 0.145, 0.27, 0.12);
        let cup_r = sd_rounded_box(x - 0.54, y - 0.24, 0.145, 0.27, 0.12);
        band.min(cup_l).min(cup_r)
    };

    let (_d_body, mut col, inside) = shade_chassis(px, py, aa, 0.10, spec, headset_sdf);

    // Subtle wideband Sensa haptic wave arcs radiating outward from both earcups.
    if spec.cap_haptics {
        for &side in &[-1.0f32, 1.0f32] {
            let ex = (px - side * 0.68) * side;
            let ey = py - 0.24;
            if ex > 0.02 {
                let r = ex.hypot(ey);
                let ang = ey.abs().atan2(ex);
                if ang < 0.65 {
                    for &(rad, fade) in &[(0.09f32, 0.65f32), (0.16, 0.38)] {
                        let wave = (1.0 - smoothstep(0.0, aa * 1.4, (r - rad).abs())) * fade;
                        col = add3(col, accent_f, wave * 0.55);
                    }
                }
            }
        }
    }

    if inside <= 0.001 {
        return col;
    }

    // Earcup LED rings.
    if spec.cap_light {
        for (idx, &cx) in [-0.54f32, 0.54f32].iter().enumerate() {
            let ring = sd_rounded_box(px - cx, py - 0.24, 0.085, 0.18, 0.075).abs();
            let ra = 1.0 - smoothstep(0.0, 0.022, ring);
            if ra > 0.01 {
                let led = sample_led(spec, 0, idx, 1, 2);
                col = add3(col, led, ra * 0.85);
            }
        }
    }

    col
}

/// Render an audio output / speaker monitor silhouette (dual acoustic driver enclosure).
fn eval_output(px: f32, py: f32, aa: f32, spec: &HardwareVisualSpec) -> [f32; 3] {
    let accent_f = [
        f32::from(spec.accent[0]) / 255.0,
        f32::from(spec.accent[1]) / 255.0,
        f32::from(spec.accent[2]) / 255.0,
    ];
    let (_d_body, mut col, inside) = shade_chassis(px, py, aa, 0.10, spec, |x, y| {
        sd_rounded_box(x, y, 0.36, 0.56, 0.06)
    });
    if inside <= 0.001 {
        return col;
    }
    // Tweeter (upper) + woofer (lower) concentric acoustic cones.
    let tweet = sd_circle(px, py + 0.22, 0.11);
    let woof = sd_circle(px, py - 0.17, 0.21);
    for (d, r_in) in [(tweet, 0.045f32), (woof, 0.075f32)] {
        let in_cone = 1.0 - smoothstep(-aa, aa, d);
        if in_cone > 0.01 {
            col = mix3(col, WELL_DARK, in_cone * 0.8);
            let rim = 1.0 - smoothstep(0.0, aa * 1.3, d.abs());
            col = mix3(col, LINE_EDGE, rim * 0.85);
            let dust = 1.0 - smoothstep(-aa, aa, d + (r_in * 1.4));
            col = mix3(col, CHASSIS_HI, dust * 0.45);
        }
    }
    let pip = sd_circle(px, py - 0.47, 0.016);
    let pa = 1.0 - smoothstep(-aa, aa, pip);
    if pa > 0.01 && spec.connected {
        col = add3(col, accent_f, pa * 0.75);
    }
    col
}

/// Render a generic / universal HID device whose form factor emerges from `(rows, cols)` + caps.
fn eval_generic(px: f32, py: f32, aa: f32, spec: &HardwareVisualSpec) -> [f32; 3] {
    // If it has a real multi-cell LED/key matrix, reuse the emergent deck geometry!
    if (spec.rows >= 2 && spec.cols >= 2) || (spec.rows >= 1 && spec.cols >= 4) {
        return eval_keyboard(px, py, aa, spec);
    }
    let accent_f = [
        f32::from(spec.accent[0]) / 255.0,
        f32::from(spec.accent[1]) / 255.0,
        f32::from(spec.accent[2]) / 255.0,
    ];
    let (_d_body, mut col, inside) = shade_chassis(px, py, aa, 0.12, spec, |x, y| {
        sd_rounded_box(x, y, 0.56, 0.46, 0.09)
    });
    let (link_col, link_a) = eval_link_motif(px, py, 0.0, -0.47, aa, spec.wireless, accent_f);
    if inside < 0.5 && link_a > 0.01 {
        col = mix3(col, link_col, link_a);
    }
    if inside <= 0.001 {
        return col;
    }
    // Precision concentric encoder / status module ring in center.
    let outer = sd_circle(px, py, 0.24).abs();
    let inner = sd_circle(px, py, 0.12).abs();
    let ring_a = (1.0 - smoothstep(0.0, aa * 1.3, outer)).max((1.0 - smoothstep(0.0, aa * 1.2, inner)) * 0.65);
    if ring_a > 0.01 {
        let led = if spec.cap_light {
            sample_led(spec, 0, 0, 1, 1)
        } else {
            LINE_EDGE
        };
        col = mix3(col, add3(LINE_EDGE, led, 0.65), ring_a * 0.85);
    }
    col
}

/// Rasterize the emergent procedural hardware visual into a premultiplied `RGBA8` buffer
/// (`width * height * 4` bytes). Safe for any `width`/`height` (returns empty if zero).
#[must_use]
pub fn render_rgba(spec: &HardwareVisualSpec, width: u32, height: u32) -> Vec<u8> {
    let (w, h) = (width as usize, height as usize);
    if w == 0 || h == 0 {
        return Vec::new();
    }
    let mut out = vec![0u8; w * h * 4];
    let aspect = w as f32 / h as f32;
    let aa = 2.2 / (h as f32).max(1.0);
    let accent_f = [
        f32::from(spec.accent[0]) / 255.0,
        f32::from(spec.accent[1]) / 255.0,
        f32::from(spec.accent[2]) / 255.0,
    ];

    for y in 0..h {
        let py = ((y as f32 + 0.5) / h as f32) * 2.0 - 1.0;
        for x in 0..w {
            let px = (((x as f32 + 0.5) / w as f32) * 2.0 - 1.0) * aspect;
            let mut col = match spec.kind {
                VisualKind::Keyboard => eval_keyboard(px, py, aa, spec),
                VisualKind::Mouse => eval_mouse(px, py, aa, spec),
                VisualKind::Mic => eval_mic(px, py, aa, spec),
                VisualKind::Headset => eval_headset(px, py, aa, spec),
                VisualKind::Output => eval_output(px, py, aa, spec),
                VisualKind::Generic => eval_generic(px, py, aa, spec),
            };

            // Layer ultra-faint drafting datum ticks and optional wireless battery bar.
            let tick_a = eval_datum_ticks(px, py, aspect, aa);
            if tick_a > 0.005 {
                col = mix3(col, TICK_FAINT, tick_a);
            }
            if spec.battery_frac >= 0.0 {
                let (bcol, ba) = eval_battery_bar(px, py, aspect, aa, spec.battery_frac, spec.charging, accent_f);
                if ba > 0.005 {
                    col = mix3(col, bcol, ba);
                }
            }

            let idx = (y * w + x) * 4;
            out[idx] = (clamp01(col[0]) * 255.0).round() as u8;
            out[idx + 1] = (clamp01(col[1]) * 255.0).round() as u8;
            out[idx + 2] = (clamp01(col[2]) * 255.0).round() as u8;
            out[idx + 3] = 255;
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn renders_all_visual_kinds_without_panicking_or_blank_output() {
        let cases = [
            HardwareVisualSpec {
                kind: VisualKind::Keyboard,
                rows: 6,
                cols: 22,
                cap_light: true,
                cap_game_mode: true,
                ..Default::default()
            },
            HardwareVisualSpec {
                kind: VisualKind::Mouse,
                wireless: true,
                battery_frac: 0.72,
                cap_dpi: true,
                cap_scroll: true,
                cap_light: true,
                cap_plate: true,
                plate: "12-button".into(),
                ..Default::default()
            },
            HardwareVisualSpec {
                kind: VisualKind::Mic,
                cap_light: true,
                ..Default::default()
            },
            HardwareVisualSpec {
                kind: VisualKind::Headset,
                cap_light: true,
                cap_haptics: true,
                ..Default::default()
            },
            HardwareVisualSpec {
                kind: VisualKind::Output,
                ..Default::default()
            },
            HardwareVisualSpec {
                kind: VisualKind::Generic,
                rows: 3,
                cols: 5,
                cap_light: true,
                learned: true,
                ..Default::default()
            },
        ];

        for spec in &cases {
            let buf = render_rgba(spec, 160, 72);
            assert_eq!(buf.len(), 160 * 72 * 4);
            // Must contain non-void chassis pixels (not a flat void rectangle).
            assert!(buf.chunks_exact(4).any(|px| px[0] > 12 || px[1] > 12 || px[2] > 14));
        }
    }

    #[test]
    fn zero_dimensions_return_empty_buffer() {
        let spec = HardwareVisualSpec::default();
        assert!(render_rgba(&spec, 0, 64).is_empty());
        assert!(render_rgba(&spec, 64, 0).is_empty());
    }

    #[test]
    fn visual_kind_classifies_haptic_headset_vs_generic_output() {
        assert_eq!(
            VisualKind::from_metadata("output", "Kraken V4 Pro", false, true),
            VisualKind::Headset
        );
        assert_eq!(
            VisualKind::from_metadata("output", "Studio Monitors", false, false),
            VisualKind::Output
        );
        assert_eq!(
            VisualKind::from_metadata("device", "Unknown HID", true, false),
            VisualKind::Mouse
        );
    }

    #[test]
    fn plate_button_parser_maps_2_6_and_12_button_plates() {
        assert_eq!(parse_plate_buttons("12-button"), 12);
        assert_eq!(parse_plate_buttons("6-button"), 6);
        assert_eq!(parse_plate_buttons("2-button"), 2);
        assert_eq!(parse_plate_buttons(""), 2);
    }
}
