// SPDX-FileCopyrightText: 2026 Woflo Labs
// SPDX-License-Identifier: GPL-3.0-or-later
// Additional permission: Neuron-Woflo Research Components Exception 1.0.
// See ../../../LICENSE.md.

//! Emergent procedural hardware visual shader codec.
//!
//! Synthesizes a precision-instrument 2.5D SDF hardware blueprint (premultiplied RGBA)
//! purely from live pipeline metadata — device kind, real millimeter dimensions (or HUTRR 84
//! `Spatial3D` micrometre bounds), LED matrix / sparse LED geometry, capability flags
//! (DPI, scroll stages, swappable side plate, ergonomic flare, rotary encoders, touch strip,
//! wireless/battery, game mode, wideband haptics), and optional live LED frame — with
//! **zero hardcoded per-PID art**.
//!
//! Palette and restraint match `crates/neuron-app/ui/theme.slint`: near-black anodized relief
//! (`#070809` -> `#0c0d10` -> `#121419`), 1px hairlines (`#181b21`), provisional amber (`#f2b34a`)
//! for auto-adopted schemas, and subtle LED bloom (`0.16`) so the device's own light is the only
//! color on the chassis.

/// High-level hardware silhouette family derived from pipeline kind + capabilities.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub enum VisualKind {
    Keyboard,
    Laptop,
    Mouse,
    Mic,
    Headset,
    Output,
    StreamDeck,
    Controller,
    SpaceMouse,
    TourBox,
    AudioInterface,
    LightMat,
    MidiDeck,
    #[default]
    Generic,
}

impl VisualKind {
    /// Derive a visual family from `DeviceRow.kind`, device name, dialect, and capability hints.
    #[must_use]
    pub fn from_metadata(kind: &str, name: &str, cap_dpi: bool, cap_haptics: bool) -> Self {
        let lower = name.to_ascii_lowercase();
        if lower.contains("stream deck") || lower.contains("loupedeck") {
            return Self::StreamDeck;
        }
        if lower.contains("spacemouse") || lower.contains("3dconnexion") {
            return Self::SpaceMouse;
        }
        if lower.contains("tourbox") {
            return Self::TourBox;
        }
        if kind == "pad" || lower.contains("dualsense") || lower.contains("xbox") || lower.contains("controller") || lower.contains("gamepad") {
            return Self::Controller;
        }
        if lower.contains("scarlett") || lower.contains("goxlr") || lower.contains("audio interface") {
            return Self::AudioInterface;
        }
        if lower.contains("firefly") || lower.contains("key light") || lower.contains("mousepad") || lower.contains("mouse mat") {
            return Self::LightMat;
        }
        if lower.contains("mpk") || lower.contains("launchpad") || lower.contains("midi") {
            return Self::MidiDeck;
        }
        if lower.contains("rog ally")
            || lower.contains("legion go")
            || lower.contains("msi claw")
            || lower.contains("ayaneo")
        {
            return Self::Controller;
        }
        if kind == "fan" || lower.contains("cooling pad") {
            return Self::LightMat;
        }
        let is_monitor_name = lower.contains("monitor")
            || lower.contains("ultragear")
            || lower.contains("odyssey")
            || lower.contains("oled")
            || lower.contains("xg27")
            || lower.contains("pg32");
        if !is_monitor_name
            && (lower.contains("blade")
            || lower.contains("zephyrus")
            || lower.contains("strix")
            || lower.contains("tuf gaming")
            || lower.contains("legion")
            || lower.contains("loq")
            || lower.contains("ideapad")
            || lower.contains("nitro")
            || lower.contains("predator")
            || lower.contains("omen")
            || lower.contains("victus")
            || lower.contains("tongfang")
            || lower.contains("clevo")
            || lower.contains("mechrevo")
            || lower.contains("thunderobot")
            || lower.contains("tuxedo")
            || lower.contains("xmg")
            || lower.contains("laptop"))
        {
            return Self::Laptop;
        }
        match kind {
            "keyboard" => Self::Keyboard,
            "mouse" => Self::Mouse,
            "mic" => Self::Mic,
            "headset" => Self::Headset,
            "output" => {
                if cap_haptics
                    || lower.contains("headset")
                    || lower.contains("kraken")
                    || lower.contains("blackshark")
                    || lower.contains("barracuda")
                    || lower.contains("arctis")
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

/// Inferred chassis surface finish derived purely from bulk density (zero per-PID tables).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub enum MaterialFinish {
    MagUltralight,
    #[default]
    BeadBlastPbt,
    CncAlSteel,
}

impl MaterialFinish {
    #[must_use]
    pub const fn label(self) -> &'static str {
        match self {
            Self::MagUltralight => "MAG-ULTRALIGHT",
            Self::BeadBlastPbt => "BEAD-BLAST PBT",
            Self::CncAlSteel => "CNC AL / STEEL",
        }
    }
}

/// Continuous hardware morphology vector computed purely from real millimeter bounds,
/// optional mass, and capability flags (zero per-PID hardcoding).
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct MorphologyDna {
    pub alpha_w: f32,
    pub alpha_h: f32,
    pub rho_mass: f32,
    pub density_g_cm3: f32,
    pub s_hump: f32,
    pub w_pinch: f32,
    pub p_waist: f32,
    pub p_palm: f32,
    pub cant_deg: f32,
    pub ergo_asymmetry: f32,
    pub finish: MaterialFinish,
    /// True iff `dims_mm` came from real measured/spec hardware bounds (never defaulted).
    pub dims_measured: bool,
    /// True iff `mass_g` came from real measured/spec mass (never defaulted).
    pub mass_measured: bool,
}

/// Pure hardware-metadata input to the procedural shader codec.
#[derive(Clone, Debug, PartialEq)]
pub struct HardwareVisualSpec {
    pub kind: VisualKind,
    pub rows: u8,
    pub cols: u8,
    /// Optional real physical outer dimensions `[width_mm, depth_mm, height_mm]` (e.g. from
    /// HUTRR 84 `Spatial3D` bounds or hardware spec). Drives exact orthographic aspect ratio.
    pub dims_mm: Option<[f32; 3]>,
    /// Optional physical mass in grams (when known from descriptor/spec). Drives density & finish.
    pub mass_g: Option<f32>,
    /// Optional normalized 2D LED coordinates `(u, v)` in `0.0..=1.0` projected from `Spatial3D`
    /// or sparse `LightingDef::leds`.
    pub sparse_leds: Vec<[f32; 2]>,
    /// Optional normalized Z-depth (`0.0..=1.0`) parallel to `sparse_leds` for 3D zone separation.
    pub sparse_led_z: Vec<f32>,
    /// Optional live normalized audio level (`0.0..=1.0`) for Mic/Output gain halo (`< 0.0` = unset).
    pub audio_level: f32,
    /// Audio mute indicator for Mic/Output rendering.
    pub muted: bool,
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
    /// Ergonomic right-hand thumb flare (mice) or asymmetric contour.
    pub ergo_flare: bool,
    /// Number of physical rotary encoders / knobs (e.g. 1 on Keychron Q1 / Aula F75, 4 on Stream Deck+, 8 on MPK Mini).
    pub rotary_count: u8,
    /// Presence of an elongated touch strip or LED adjustment bar (Stream Deck+, Wooting 80HE).
    pub has_touch_or_led_bar: bool,
    /// Active swappable side plate label (e.g. `"2-button"`, `"6-button"`, `"12-button"`).
    pub plate: String,
    /// Auto-adopted / uncurated schema — draws a subtle provisional amber cadence on the rim.
    pub learned: bool,
    /// Live `Theme.accent` RGB (default `#4af2b0`).
    pub accent: [u8; 3],
    /// Deterministic hardware hash (PID/name) for ultra-subtle chamfer micro-proportioning.
    pub seed: u32,
    /// Optional live row-major LED frame (`rows * cols` or `sparse_leds.len()` RGB entries).
    pub frame: Vec<[u8; 3]>,
}

impl Default for HardwareVisualSpec {
    fn default() -> Self {
        Self {
            kind: VisualKind::Generic,
            rows: 0,
            cols: 0,
            dims_mm: None,
            mass_g: None,
            sparse_leds: Vec::new(),
            sparse_led_z: Vec::new(),
            audio_level: -1.0,
            muted: false,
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
            ergo_flare: false,
            rotary_count: 0,
            has_touch_or_led_bar: false,
            plate: String::new(),
            learned: false,
            accent: [74, 242, 176],
            seed: 0,
            frame: Vec::new(),
        }
    }
}

impl HardwareVisualSpec {
    /// Populate `dims_mm`, `sparse_leds`, and `sparse_led_z` directly from a HUTRR 84
    /// `ZoneGeometry::Spatial3D`, handling both unsigned `[0..bounds]` and signed centered frames.
    pub fn apply_spatial_3d(&mut self, positions_um: &[(i32, i32, i32)], bounds_um: (i32, i32, i32)) {
        let bx = (bounds_um.0.max(1) as f32) / 1000.0;
        let by = (bounds_um.1.max(1) as f32) / 1000.0;
        let bz = (bounds_um.2.max(1) as f32) / 1000.0;
        self.dims_mm = Some([bx, by, bz]);

        let (mut min_x, mut max_x) = (0i32, bounds_um.0.max(1));
        let (mut min_y, mut max_y) = (0i32, bounds_um.1.max(1));
        let (mut min_z, mut max_z) = (0i32, bounds_um.2.max(1));
        let has_neg = positions_um.iter().any(|&(x, y, z)| x < 0 || y < 0 || z < 0);
        if has_neg && !positions_um.is_empty() {
            min_x = i32::MAX;
            max_x = i32::MIN;
            min_y = i32::MAX;
            max_y = i32::MIN;
            min_z = i32::MAX;
            max_z = i32::MIN;
            for &(x, y, z) in positions_um {
                min_x = min_x.min(x);
                max_x = max_x.max(x);
                min_y = min_y.min(y);
                max_y = max_y.max(y);
                min_z = min_z.min(z);
                max_z = max_z.max(z);
            }
        }
        let span_x = (max_x.saturating_sub(min_x)).max(1) as f32;
        let span_y = (max_y.saturating_sub(min_y)).max(1) as f32;
        let span_z = (max_z.saturating_sub(min_z)).max(1) as f32;

        self.sparse_leds = positions_um
            .iter()
            .map(|&(x, y, _z)| [
                clamp01(x.saturating_sub(min_x) as f32 / span_x),
                clamp01(y.saturating_sub(min_y) as f32 / span_y),
            ])
            .collect();
        self.sparse_led_z = positions_um
            .iter()
            .map(|&(_x, _y, z)| clamp01(z.saturating_sub(min_z) as f32 / span_z))
            .collect();
    }
}

#[inline]
fn lerp(a: f32, b: f32, t: f32) -> f32 {
    a + (b - a) * clamp01(t)
}

/// Compute the continuous Morphology DNA vector from physical bounds, mass, and capabilities.
#[must_use]
pub fn compute_morphology(spec: &HardwareVisualSpec) -> MorphologyDna {
    let default_dims = match spec.kind {
        VisualKind::Keyboard => [360.0, 140.0, 38.0],
        VisualKind::Laptop => [355.0, 245.0, 18.0],
        VisualKind::Mouse => {
            if spec.cap_plate || spec.ergo_flare {
                [74.0, 120.0, 42.0]
            } else {
                [63.0, 126.0, 39.0]
            }
        }
        VisualKind::StreamDeck => {
            if spec.rotary_count > 0 || spec.has_touch_or_led_bar {
                [140.0, 138.0, 110.0]
            } else {
                [118.0, 84.0, 25.0]
            }
        }
        VisualKind::Controller => [160.0, 106.0, 66.0],
        VisualKind::SpaceMouse => [77.0, 77.0, 54.0],
        VisualKind::TourBox => [116.0, 101.0, 44.0],
        VisualKind::AudioInterface => [180.0, 117.0, 47.5],
        VisualKind::LightMat => [360.0, 278.0, 4.6],
        VisualKind::MidiDeck => [318.0, 181.0, 44.0],
        VisualKind::Mic => [90.0, 90.0, 213.0],
        VisualKind::Headset => [170.0, 95.0, 200.0],
        VisualKind::Output => [110.0, 140.0, 180.0],
        VisualKind::Generic => [140.0, 110.0, 32.0],
    };

    let dims_measured = spec
        .dims_mm
        .is_some_and(|raw| raw[0].is_finite() && raw[0] > 1.0 && raw[1].is_finite() && raw[1] > 1.0 && raw[2].is_finite() && raw[2] > 1.0);
    let raw = spec.dims_mm.unwrap_or(default_dims);
    let w = if raw[0].is_finite() && raw[0] > 1.0 { raw[0] } else { default_dims[0] };
    let d = if raw[1].is_finite() && raw[1] > 1.0 { raw[1] } else { default_dims[1] };
    let h = if raw[2].is_finite() && raw[2] > 1.0 { raw[2] } else { default_dims[2] };

    let mass_measured = spec.mass_g.is_some_and(|m| m.is_finite() && m > 0.0);
    let mass_g = spec
        .mass_g
        .filter(|m| m.is_finite() && *m > 0.0)
        .unwrap_or(if spec.cap_plate { 128.0 } else { 100.0 });

    let vol_cm3 = ((w * d * h) / 1000.0).max(1.0);
    let density_g_cm3 = (mass_g / vol_cm3).clamp(0.05, 2.5);
    let alpha_w = (w / d).clamp(0.35, 4.5);
    let alpha_h = (h / d).clamp(0.01, 2.5);
    let rho_mass = clamp01((mass_g - 48.0) / (135.0 - 48.0));

    let ergo_asymmetry = if spec.ergo_flare || spec.cap_plate { 1.0 } else { 0.0 };
    let s_hump = (0.56 - 0.14 * ((alpha_h - 0.30) / 0.08) + 0.04 * ergo_asymmetry - 0.03 * rho_mass)
        .clamp(0.44, 0.63);
    let w_pinch = (0.11 + 0.08 * (1.0 - rho_mass) - 0.04 * ((alpha_w - 0.50) / 0.16))
        .clamp(0.04, 0.17);
    let p_waist = lerp(2.7, 5.1, 0.55 * rho_mass + 0.45 * ergo_asymmetry);
    let p_palm = lerp(2.2, 2.9, 0.6 * rho_mass);
    let cant_deg = ergo_asymmetry * (8.5 + 2.5 * rho_mass);

    let finish = if density_g_cm3 > 0.65 {
        MaterialFinish::CncAlSteel
    } else if density_g_cm3 < 0.22 {
        MaterialFinish::MagUltralight
    } else {
        MaterialFinish::BeadBlastPbt
    };

    MorphologyDna {
        alpha_w,
        alpha_h,
        rho_mass,
        density_g_cm3,
        s_hump,
        w_pinch,
        p_waist,
        p_palm,
        cant_deg,
        ergo_asymmetry,
        finish,
        dims_measured,
        mass_measured,
    }
}

// ── Theme palette constants (mirrors ui/theme.slint) ─────────────────────────
const BG_VOID: [f32; 3] = [4.0 / 255.0, 5.0 / 255.0, 6.0 / 255.0];
const CHASSIS_BASE: [f32; 3] = [16.0 / 255.0, 19.0 / 255.0, 24.0 / 255.0];
const CHASSIS_HI: [f32; 3] = [56.0 / 255.0, 64.0 / 255.0, 76.0 / 255.0];
const WELL_DARK: [f32; 3] = [7.0 / 255.0, 8.0 / 255.0, 10.0 / 255.0];
const LINE_EDGE: [f32; 3] = [66.0 / 255.0, 75.0 / 255.0, 90.0 / 255.0];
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
    let n = plate
        .bytes()
        .take_while(u8::is_ascii_digit)
        .fold(0u16, |acc, b| acc.saturating_mul(10).saturating_add(u16::from(b - b'0')));
    match n {
        10.. => 12,
        5..=9 => 6,
        _ => 2,
    }
}

/// Evaluate a deterministic resting or live LED color for cell `(row, col)`.
fn sample_led(spec: &HardwareVisualSpec, row: usize, col: usize, rows: usize, cols: usize) -> [f32; 3] {
    if !spec.cap_light {
        return [0.0, 0.0, 0.0];
    }
    if !spec.frame.is_empty() && rows > 0 && cols > 0 {
        let idx = row.saturating_mul(cols).saturating_add(col);
        let Some(&rgb) = spec.frame.get(idx) else {
            return [0.0, 0.0, 0.0];
        };
        return [
            f32::from(rgb[0]) / 255.0,
            f32::from(rgb[1]) / 255.0,
            f32::from(rgb[2]) / 255.0,
        ];
    }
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

fn accent_rgb(spec: &HardwareVisualSpec) -> [f32; 3] {
    [
        f32::from(spec.accent[0]) / 255.0,
        f32::from(spec.accent[1]) / 255.0,
        f32::from(spec.accent[2]) / 255.0,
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
        // Soft grounded contact shadow outside the silhouette
        let sh = if d > 0.0 && d < 0.14 { (1.0 - d / 0.14).powf(2.2) * 0.55 } else { 0.0 };
        return (d, [BG_VOID[0] * (1.0 - sh), BG_VOID[1] * (1.0 - sh), BG_VOID[2] * (1.0 - sh)], 0.0);
    }

    let dna = compute_morphology(spec);
    let eps = aa * 1.35;
    let h0 = smoothstep(0.0, bevel, -d);
    let hx = smoothstep(0.0, bevel, -d_fn(px + eps, py));
    let hy = smoothstep(0.0, bevel, -d_fn(px, py + eps));
    let gx = (hx - h0) / eps;
    let gy = (hy - h0) / eps;
    let nz = 1.55;
    let inv_len = 1.0 / (gx * gx + gy * gy + nz * nz).sqrt();
    let nx = -gx * inv_len;
    let ny = -gy * inv_len;
    let nzf = nz * inv_len;

    let (spec_pow, grain) = match dna.finish {
        MaterialFinish::CncAlSteel => (11.0f32, ((py * 240.0).sin() * 0.025)),
        MaterialFinish::MagUltralight => (3.8f32, (((px * 190.0).sin() * (py * 190.0).cos()) * 0.018)),
        MaterialFinish::BeadBlastPbt => (6.5f32, (((px * 140.0).sin() * (py * 140.0).cos()) * 0.012)),
    };
    let ndotl = clamp01(nx * -0.52 + ny * -0.70 + nzf * 0.48);
    let spec_rim = clamp01(nx * -0.44 + ny * -0.68 + nzf * 0.58).powf(spec_pow) * (1.0 - h0 * 0.65);
    let grad = clamp01(0.55 - py * 0.28 + grain);

    let mut col = mix3(CHASSIS_BASE, CHASSIS_HI, clamp01(ndotl * 0.56 + grad * 0.22 + spec_rim * 0.72));

    // Directional key-lit top-left chamfer rim vs cool recessed bottom-right shadow rim
    let rim_band = 1.0 - smoothstep(0.0, aa * 1.45, d.abs());
    let key_bias = clamp01(0.5 + (nx * -0.55 + ny * -0.75) * 0.65);
    let edge_col = if spec.learned {
        let angle = py.atan2(px);
        let dash = if (angle * 14.0).sin() > 0.0 { 0.68 } else { 0.18 };
        mix3(LINE_EDGE, WARN_AMBER, dash)
    } else if !spec.connected {
        LINE_SOFT
    } else {
        mix3(LINE_SOFT, LINE_EDGE, 0.35 + key_bias * 0.65)
    };
    col = mix3(col, edge_col, rim_band * 0.92);
    (d, col, inside)
}

/// Draw a machined rotary encoder knob with subtle knurled rim at `(kx, ky)` radius `r`.
#[allow(clippy::too_many_arguments)]
fn draw_knob(px: f32, py: f32, kx: f32, ky: f32, r: f32, aa: f32, halo: Option<[f32; 3]>, col: &mut [f32; 3]) {
    let dx = px - kx;
    let dy = py - ky;
    let d = sd_circle(dx, dy, r);
    if let Some(hcol) = halo {
        let ring = (d - 0.015).abs();
        let ra = 1.0 - smoothstep(0.0, 0.022, ring);
        if ra > 0.005 {
            *col = add3(*col, hcol, ra * 0.85);
        }
    }
    let in_knob = 1.0 - smoothstep(-aa, aa, d);
    if in_knob > 0.005 {
        let ang = dy.atan2(dx);
        let knurl = ((ang * 24.0).sin() * 0.5 + 0.5) * 0.22;
        let shade = 0.28 + 0.35 * clamp01(0.5 - dy / (r * 2.0)) + knurl;
        let kcol = mix3(WELL_DARK, CHASSIS_HI, shade);
        *col = mix3(*col, kcol, in_knob);
        let rim = 1.0 - smoothstep(0.0, aa * 1.3, d.abs());
        *col = mix3(*col, LINE_EDGE, rim * 0.8);
        // Position tick at 11 o'clock.
        let tick = sd_segment(dx, dy, -r * 0.2, -r * 0.2, -r * 0.55, -r * 0.55);
        let ta = 1.0 - smoothstep(0.0, aa * 1.2, tick);
        if ta > 0.01 {
            *col = mix3(*col, LINE_EDGE, ta * 0.85);
        }
    }
}

/// Draw a concave analog thumbstick (recessed gimbal well + grippy rubber dome, no rotary tick).
#[allow(clippy::too_many_arguments)]
fn draw_thumbstick(px: f32, py: f32, sx: f32, sy: f32, r: f32, aa: f32, col: &mut [f32; 3]) {
    let dx = px - sx;
    let dy = py - sy;
    let dist = dx.hypot(dy);
    // Recessed gimbal well surrounding the stick.
    let d_well = dist - r * 1.24;
    let in_well = 1.0 - smoothstep(-aa, aa, d_well);
    if in_well > 0.005 {
        *col = mix3(*col, WELL_DARK, in_well * 0.88);
        let well_rim = 1.0 - smoothstep(0.0, aa * 1.2, d_well.abs());
        *col = mix3(*col, LINE_SOFT, well_rim * 0.72);
    }
    // Rubber dome cap with subtle concave dish and textured outer grip ring.
    let d_cap = dist - r;
    let in_cap = 1.0 - smoothstep(-aa, aa, d_cap);
    if in_cap > 0.005 {
        let u = (dist / r).min(1.0);
        let dish = 0.20 + 0.24 * u * u + 0.14 * clamp01(0.45 - dy / (r * 2.0));
        let grip = if u > 0.72 { 0.08 * ((dx.atan2(dy) * 28.0).sin() * 0.5 + 0.5) } else { 0.0 };
        let cap_col = mix3(WELL_DARK, CHASSIS_HI, dish + grip);
        *col = mix3(*col, cap_col, in_cap);
        let inner_ring = 1.0 - smoothstep(0.0, aa * 1.4, (dist - r * 0.68).abs());
        *col = mix3(*col, LINE_SOFT, inner_ring * 0.55);
        let rim = 1.0 - smoothstep(0.0, aa * 1.25, d_cap.abs());
        *col = mix3(*col, LINE_EDGE, rim * 0.82);
    }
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
        (mix3(LINE_EDGE, accent, 0.35), alpha)
    } else {
        let collar = sd_rounded_box(lx, ly + 0.02, 0.045, 0.032, 0.012);
        let lead = sd_segment(lx, ly, 0.0, -0.05, 0.0, -0.22) - 0.012;
        let d = collar.min(lead);
        (LINE_EDGE, (1.0 - smoothstep(-aa, aa, d)) * 0.85)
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
        a = a.max(1.0 - smoothstep(0.0, aa * 1.15, h.min(v)));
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

/// Compute chassis half-width and half-height from real `dims_mm` if supplied, else fallback ratio.
fn chassis_half_extents(spec: &HardwareVisualSpec, default_ratio: f32, max_w: f32, max_h: f32) -> (f32, f32) {
    let ratio = spec
        .dims_mm
        .filter(|d| d[0] > 1.0 && d[1] > 1.0)
        .map_or(default_ratio, |d| (d[0] / d[1]).clamp(0.45, 4.5));
    let mut hw = max_h * ratio;
    let mut hh = max_h;
    if hw > max_w {
        hw = max_w;
        hh = (hw / ratio).min(max_h);
    }
    (hw, hh)
}

/// Render a keyboard (60%/75%/TKL/100%/macro pad) with real ANSI row stagger, 6.25u spacebar,
/// optional rotary encoder knob (Keychron Q1 / Aula F75 / BlackWidow V4 Pro), and LED bar.
fn eval_keyboard(px: f32, py: f32, aa: f32, spec: &HardwareVisualSpec) -> [f32; 3] {
    let rows = usize::from(spec.rows.max(1));
    let cols = usize::from(spec.cols.max(1));
    let default_ratio = (cols as f32 / rows as f32).clamp(1.2, 3.6) * 0.86;
    let max_h = if rows <= 2 { 0.30 } else { 0.56 };
    let (half_w, half_h) = chassis_half_extents(spec, default_ratio, 1.56, max_h);
    let radius = 0.068 + ((spec.seed & 0x7) as f32) * 0.004;
    let accent_f = accent_rgb(spec);

    let (d_body, mut col, inside) = shade_chassis(px, py, aa, 0.085, spec, |x, y| {
        sd_rounded_box(x, y, half_w, half_h, radius)
    });

    let (link_col, link_a) = eval_link_motif(px, py, 0.0, -half_h - 0.01, aa, spec.wireless, accent_f);
    if inside < 0.5 && link_a > 0.01 {
        col = mix3(col, link_col, link_a);
    }
    if inside < 0.99 && d_body > 0.0 && d_body < 0.16 && spec.cap_light && spec.connected {
        let glow = (1.0 - d_body / 0.16).powf(2.4) * 0.16;
        col = add3(col, accent_f, glow);
    }
    if inside <= 0.001 {
        return col;
    }

    let pad_x = 0.075;
    let pad_y = 0.075;
    let well_w = (half_w - pad_x).max(0.10);
    let well_h = (half_h - pad_y).max(0.08);
    let d_well = sd_rounded_box(px, py, well_w, well_h, 0.032);
    let in_well = 1.0 - smoothstep(-aa, aa, d_well);
    if in_well > 0.001 {
        col = mix3(col, WELL_DARK, in_well * 0.85);
        let well_rim = 1.0 - smoothstep(0.0, aa * 1.2, d_well.abs());
        col = mix3(col, LINE_SOFT, well_rim * 0.65);

        let u = (px + well_w) / (2.0 * well_w);
        let v = (py + well_h) / (2.0 * well_h);
        if (0.0..1.0).contains(&u) && (0.0..1.0).contains(&v) {
            let cell_h = (2.0 * well_h) / rows as f32;
            let r_idx = ((v * rows as f32).floor() as usize).min(rows - 1);
            let cy = -well_h + (r_idx as f32 + 0.5) * cell_h;

            // Real ANSI-style bottom-row 6.25u spacebar merge for standard >=5-row, >=14-col keyboards.
            let is_ansi_board = rows >= 5 && cols >= 14;
            let cell_w = (2.0 * well_w) / cols as f32;
            // Subtle stagger on alpha rows (rows 2, 3, 4 on 6-row or 1, 2, 3 on 5-row).
            let stagger_u = if is_ansi_board {
                let alpha_base = if rows >= 6 { 2 } else { 1 };
                if r_idx == alpha_base {
                    0.25
                } else if r_idx == alpha_base + 1 {
                    0.50
                } else if r_idx == alpha_base + 2 {
                    0.75
                } else {
                    0.0
                }
            } else {
                0.0
            };

            let c_float = u * cols as f32;
            let in_spacebar = is_ansi_board && r_idx == rows - 1 && (3.5..=9.75).contains(&c_float);
            let rotary_slots = usize::from(spec.rotary_count.min(3));
            let (cx, cap_w, c_idx) = if in_spacebar {
                let sb_cx = -well_w + 6.625 * cell_w;
                let sb_hw = (3.02 * cell_w).max(0.02);
                (sb_cx, sb_hw, 6usize.min(cols - 1))
            } else {
                // 3-neighbor search prevents staggered ANSI keycaps from clipping on cell seams.
                let base_c = (c_float - stagger_u * 0.35).floor() as isize;
                let mut best = (0.0f32, (cell_w * 0.41).max(0.008), 0usize, f32::MAX);
                for offset in -1isize..=1 {
                    let cand = (base_c + offset).clamp(0, cols.saturating_sub(1) as isize) as usize;
                    let kx = (-well_w + (cand as f32 + 0.5 + stagger_u * 0.35) * cell_w)
                        .clamp(-well_w + cell_w * 0.45, well_w - cell_w * 0.45);
                    let dist = (px - kx).abs();
                    if dist < best.3 {
                        best = (kx, (cell_w * 0.41).max(0.008), cand, dist);
                    }
                }
                (best.0, best.1, best.2)
            };

            // Skip top-right key cells occupied by rotary encoder knob(s).
            let knob_corner = rotary_slots > 0 && r_idx == 0 && c_idx >= cols.saturating_sub(rotary_slots);
            if !knob_corner {
                let cap_h = (cell_h * 0.39).max(0.008);
                let d_cap = sd_rounded_box(px - cx, py - cy, cap_w, cap_h, (cap_w.min(cap_h) * 0.25).min(0.016));
                let in_cap = 1.0 - smoothstep(-aa, aa, d_cap);
                let led = sample_led(spec, r_idx, c_idx, rows, cols);
                let led_luma = led[0].max(led[1]).max(led[2]);
                if d_cap > 0.0 && d_cap < cell_w.min(cell_h) * 0.35 && led_luma > 0.01 {
                    let b = (1.0 - d_cap / (cell_w.min(cell_h) * 0.35)).powf(2.0) * 0.45;
                    col = add3(col, led, b);
                }
                if in_cap > 0.001 {
                    let top_shade = 0.16 + 0.18 * clamp01(0.5 - (py - cy) / (cap_h * 2.0));
                    let mut cap_col = mix3(CHASSIS_BASE, CHASSIS_HI, top_shade);
                    // Crisp top-edge specular rim highlight so key rows read cleanly at 320×136.
                    let top_lip = (1.0 - smoothstep(0.0, aa * 1.35, (py - (cy - cap_h)).abs()))
                        * (1.0 - smoothstep(cap_w * 0.72, cap_w * 0.98, (px - cx).abs()));
                    cap_col = mix3(cap_col, LINE_EDGE, top_lip * 0.42);
                    if led_luma > 0.01 {
                        let legend = 1.0 - smoothstep(0.0, cap_w.min(cap_h) * 0.85, (px - cx).hypot(py - cy));
                        cap_col = add3(cap_col, led, 0.22 + legend * 0.58);
                    }
                    // Subtle centered legend pip (omitted on the 6.25u spacebar).
                    if !in_spacebar {
                        let pip_w = (cap_w * 0.24).clamp(0.004, 0.011);
                        let pip_h = (cap_h * 0.16).clamp(0.003, 0.007);
                        let d_pip = sd_rounded_box(px - cx, py - (cy - cap_h * 0.08), pip_w, pip_h, pip_h * 0.5);
                        let pip_a = 1.0 - smoothstep(-aa, aa, d_pip);
                        let pip_col = if led_luma > 0.01 { led } else { LINE_EDGE };
                        cap_col = mix3(cap_col, pip_col, pip_a * if led_luma > 0.01 { 0.55 } else { 0.26 });
                    }
                    col = mix3(col, cap_col, in_cap);
                }
            }
        }
    }

    let rotary_slots = usize::from(spec.rotary_count.min(3));
    if rotary_slots > 0 {
        let cell_w = (2.0 * well_w) / cols as f32;
        let kr = (well_h * 0.16).min(cell_w * 0.42).clamp(0.045, 0.095);
        for k in 0..rotary_slots {
            let kx = well_w - (k as f32 + 0.5) * cell_w.max(kr * 2.2);
            draw_knob(px, py, kx, -well_h + kr + 0.015, kr, aa, None, &mut col);
        }
    }

    // Optional Wooting 80HE / Huntsman LED adjustment bar anchored cleanly on upper bezel.
    if spec.has_touch_or_led_bar {
        let bx = well_w * 0.60;
        let by = -(well_h + (half_h - well_h) * 0.5);
        let d_bar = sd_rounded_box(px - bx, py - by, (well_w * 0.22).min(0.18), 0.014, 0.007);
        let ba = 1.0 - smoothstep(-aa, aa, d_bar);
        if ba > 0.01 {
            col = add3(col, accent_f, ba * 0.90);
        }
    }

    if spec.cap_game_mode {
        let pip = sd_circle(px - (half_w - 0.07), py + (half_h - 0.038), 0.014);
        let pip_a = 1.0 - smoothstep(-aa, aa, pip);
        if pip_a > 0.01 {
            col = mix3(col, accent_f, pip_a * 0.65);
        }
    }

    col
}

/// Render an ergonomic or symmetrical mouse grounded in real W/L ratio (`0.503` Viper V3 Pro
/// to `0.632` Naga V2 Pro), analytical 3D dome shading, scroll wheel, and emergent thumb plate.
fn eval_mouse(px: f32, py: f32, aa: f32, spec: &HardwareVisualSpec) -> [f32; 3] {
    let dna = compute_morphology(spec);
    let wl_ratio = dna.alpha_w.clamp(0.46, 0.68);
    let half_l = 0.60;
    let half_w = half_l * wl_ratio;

    let mouse_sdf = |x: f32, y: f32| -> f32 {
        let s = clamp01((y + half_l) / (2.0 * half_l));
        let waist = 1.0 - dna.w_pinch * (-0.5 * ((s - 0.44) / 0.15).powi(2)).exp();
        let ergo_wing = if x < 0.0 {
            dna.ergo_asymmetry * 0.085 * (-0.5 * ((s - 0.52) / 0.21).powi(2)).exp()
        } else {
            0.0
        };
        let sx = (x + ergo_wing) / waist.max(0.75);
        let front = sd_rounded_box(sx, y + 0.16, half_w * 0.96, half_l * 0.72, half_w * 0.66);
        let palm_y = -half_l + dna.s_hump * (2.0 * half_l) + 0.14;
        let palm = sd_circle(sx * (0.34 / half_w.max(0.20)), (y - palm_y) * 0.88, 0.35);
        smin(front, palm, 0.18)
    };

    let accent_f = accent_rgb(spec);
    let bevel = (0.16 + dna.alpha_h * 0.24).clamp(0.14, 0.32);
    let (d_body, mut col, inside) = shade_chassis(px, py, aa, bevel, spec, mouse_sdf);

    let (link_col, link_a) = eval_link_motif(px, py, 0.0, -half_l - 0.01, aa, spec.wireless, accent_f);
    if inside < 0.5 && link_a > 0.01 {
        col = mix3(col, link_col, link_a);
    }

    if inside < 0.99 && d_body > 0.0 && d_body < 0.14 && spec.cap_light && spec.connected {
        let led_side = sample_led(spec, 0, 2, 1, 4);
        let glow = (1.0 - d_body / 0.14).powf(2.4) * 0.24;
        col = add3(col, led_side, glow);
    }
    if inside <= 0.001 {
        return col;
    }

    // Cantilevered paddle split seam driven by MorphologyDna hump apex + crisp chamfer catchlight.
    let y_split = -half_l + (dna.s_hump * 0.76) * (2.0 * half_l);
    let seam_v = sd_segment(px, py, 0.0, -half_l * 0.94, 0.0, y_split);
    let seam_h = sd_segment(px, py, -half_w * 0.92, y_split, half_w * 0.92, y_split);
    let seam_a = (1.0 - smoothstep(0.0, aa * 1.15, seam_v.min(seam_h))) * 0.68;
    let spec_h = sd_segment(px, py - aa * 1.4, -half_w * 0.88, y_split, half_w * 0.88, y_split);
    let spec_v = sd_segment(px - aa * 1.2, py, 0.0, -half_l * 0.90, 0.0, y_split - 0.02);
    let spec_a = (1.0 - smoothstep(0.0, aa * 1.35, spec_h.min(spec_v))) * 0.30;
    col = mix3(col, LINE_EDGE, spec_a);
    col = mix3(col, WELL_DARK, seam_a);

    // Subtle rear palm ridge highlight following the hump crown.
    let ridge_y = -half_l + dna.s_hump * (2.0 * half_l) + 0.14;
    let ridge = ((px / (half_w * 0.72)).powi(2) + ((py - ridge_y) / 0.18).powi(2)).sqrt();
    let ridge_hl = (1.0 - smoothstep(0.0, 1.0, ridge)).powf(2.2) * 0.12;
    col = add3(col, CHASSIS_HI, ridge_hl);

    let wheel_y = -half_l * 0.56;
    let d_wheel = sd_rounded_box(px, py - wheel_y, 0.044, 0.112, 0.022);
    let in_wheel = 1.0 - smoothstep(-aa, aa, d_wheel);
    if in_wheel > 0.001 {
        let mut wcol = WELL_DARK;
        if spec.cap_scroll {
            let rib = ((py * 95.0).sin() * 0.5 + 0.5).powf(2.0);
            wcol = mix3(WELL_DARK, CHASSIS_HI, rib * 0.58);
        }
        let led_w = sample_led(spec, 0, 0, 1, 4);
        let wheel_rim = 1.0 - smoothstep(0.0, aa * 2.2, d_wheel.abs());
        wcol = add3(wcol, led_w, 0.35 + wheel_rim * 0.55);
        col = mix3(col, wcol, in_wheel);
    }

    // Tactile capsule DPI switch positioned directly behind the scroll wheel
    if spec.cap_dpi {
        let dpi_y = y_split + 0.048;
        let d_dpi = sd_rounded_box(px, py - dpi_y, 0.026, 0.044, 0.018);
        let dpi_a = (1.0 - smoothstep(-aa, aa, d_dpi)) * 0.65;
        col = mix3(col, WELL_DARK, dpi_a);
        let dpi_rim = (1.0 - smoothstep(0.0, aa * 1.1, d_dpi.abs())) * 0.55;
        col = mix3(col, LINE_EDGE, dpi_rim);
    }

    if spec.cap_light {
        let d_crest = sd_circle(px, py - 0.28, 0.095);
        let crest_glow = (1.0 - smoothstep(-0.04, 0.12, d_crest)) * 0.62;
        if crest_glow > 0.005 {
            let led_logo = sample_led(spec, 0, 1, 1, 4);
            col = add3(col, led_logo, crest_glow);
        }
    }

    if spec.cap_plate {
        let count = parse_plate_buttons(&spec.plate);
        let plate_x = -half_w * 0.72;
        let plate_box = sd_rounded_box(px - plate_x, py - 0.05, 0.082, 0.21, 0.035);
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
                let bx = plate_x + ((c as f32 + 0.5) / pc as f32 - 0.5) * 0.115;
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

/// Render a Stream Deck MK.2 (`3×5` LCD keys, `118×84mm`) or Stream Deck+ (`2×4` keys +
/// `77.1%` touch strip + `4` rotary encoders, `140×138mm`) / Loupedeck Live.
fn eval_streamdeck(px: f32, py: f32, aa: f32, spec: &HardwareVisualSpec) -> [f32; 3] {
    let is_plus = spec.rotary_count > 0 || spec.has_touch_or_led_bar;
    let default_ratio = if is_plus { 1.02 } else { 1.40 };
    let (hw, hh) = chassis_half_extents(spec, default_ratio, 0.88, 0.64);
    let accent_f = accent_rgb(spec);

    let (_d_body, mut col, inside) = shade_chassis(px, py, aa, 0.09, spec, |x, y| {
        sd_rounded_box(x, y, hw, hh, 0.09)
    });
    if inside <= 0.001 {
        return col;
    }

    let rows = usize::from(if spec.rows > 0 { spec.rows } else if is_plus { 2 } else { 3 });
    let cols = usize::from(if spec.cols > 0 { spec.cols } else if is_plus { 4 } else { 5 });
    let key_top = -hh + 0.10;
    let key_bot = if is_plus { 0.04 } else { hh - 0.10 };
    let kw = (hw - 0.11) * 2.0 / cols as f32;
    let kh = (key_bot - key_top) / rows as f32;

    for r in 0..rows {
        for c in 0..cols {
            let cx = -(hw - 0.11) + (c as f32 + 0.5) * kw;
            let cy = key_top + (r as f32 + 0.5) * kh;
            let d = sd_rounded_box(px - cx, py - cy, kw * 0.39, kh * 0.39, 0.028);
            let a = 1.0 - smoothstep(-aa, aa, d);
            if a > 0.01 {
                let led = sample_led(spec, r, c, rows, cols);
                let mut kcol = mix3(WELL_DARK, CHASSIS_HI, 0.25);
                kcol = add3(kcol, led, 0.62);
                col = mix3(col, kcol, a);
                let rim = 1.0 - smoothstep(0.0, aa * 1.2, d.abs());
                col = mix3(col, LINE_EDGE, rim * 0.7);
            }
        }
    }

    // 77.1%-width LCD touch strip (Stream Deck+ 108×14mm on 140mm body).
    if spec.has_touch_or_led_bar {
        let sw = hw * 0.771;
        let sy = 0.17;
        let d_strip = sd_rounded_box(px, py - sy, sw, 0.062, 0.02);
        let sa = 1.0 - smoothstep(-aa, aa, d_strip);
        if sa > 0.01 {
            let strip_col = add3(WELL_DARK, accent_f, 0.22);
            col = mix3(col, strip_col, sa);
            let rim = 1.0 - smoothstep(0.0, aa * 1.2, d_strip.abs());
            col = mix3(col, LINE_EDGE, rim * 0.8);
        }
    }

    // Bottom rotary encoders (4 dials on Stream Deck+).
    let n_knobs = usize::from(spec.rotary_count.min(6));
    if n_knobs > 0 {
        let span = (hw - 0.15) * 2.0;
        for i in 0..n_knobs {
            let kx = -(hw - 0.15) + (i as f32 + 0.5) * (span / n_knobs as f32);
            draw_knob(px, py, kx, hh - 0.18, 0.088, aa, None, &mut col);
        }
    }

    col
}

/// Render an ergonomic dual-grip gamepad (DualSense `160×106mm` or Xbox `153×102mm`).
fn eval_controller(px: f32, py: f32, aa: f32, spec: &HardwareVisualSpec) -> [f32; 3] {
    let accent_f = accent_rgb(spec);
    let pad_sdf = |x: f32, y: f32| -> f32 {
        let body = sd_rounded_box(x, y + 0.12, 0.58, 0.28, 0.22);
        let grip_l = sd_capsule(x, y, -0.44, -0.02, -0.62, 0.44, 0.16);
        let grip_r = sd_capsule(x, y, 0.44, -0.02, 0.62, 0.44, 0.16);
        smin(body, grip_l.min(grip_r), 0.14)
    };
    let (_d_body, mut col, inside) = shade_chassis(px, py, aa, 0.16, spec, pad_sdf);
    if inside <= 0.001 {
        return col;
    }

    // Center touchpad + flanking DualSense lightbars.
    let tp = sd_rounded_box(px, py + 0.20, 0.21, 0.11, 0.022);
    let tpa = 1.0 - smoothstep(-aa, aa, tp);
    if tpa > 0.01 {
        col = mix3(col, WELL_DARK, tpa * 0.78);
    }
    if spec.cap_light {
        let bar_l = sd_segment(px, py, -0.225, -0.30, -0.215, -0.10);
        let bar_r = sd_segment(px, py, 0.225, -0.30, 0.215, -0.10);
        let ba = 1.0 - smoothstep(0.0, 0.022, bar_l.min(bar_r));
        if ba > 0.01 {
            let led = sample_led(spec, 0, 0, 1, 1);
            col = add3(col, led, ba * 0.95);
        }
    }

    // Dual analog sticks (symmetrical DualSense vs asymmetric Xbox via `ergo_flare`).
    let (lsx, lsy) = if spec.ergo_flare { (-0.42, -0.14) } else { (-0.24, 0.07) };
    draw_thumbstick(px, py, lsx, lsy, 0.092, aa, &mut col);
    draw_thumbstick(px, py, 0.24, 0.07, 0.092, aa, &mut col);

    // 4 face buttons on right cluster.
    for &(ox, oy) in &[(0.44f32, -0.22f32), (0.44, -0.04), (0.35, -0.13), (0.53, -0.13)] {
        let d = sd_circle(px - ox, py - oy, 0.032);
        let a = 1.0 - smoothstep(-aa, aa, d);
        if a > 0.01 {
            col = mix3(col, LINE_EDGE, a * 0.85);
        }
    }
    // D-pad cross on left.
    let (dx, dy) = if spec.ergo_flare { (-0.25, 0.06) } else { (-0.44, -0.13) };
    let dh = sd_rounded_box(px - dx, py - dy, 0.085, 0.025, 0.008);
    let dv = sd_rounded_box(px - dx, py - dy, 0.025, 0.085, 0.008);
    let da = 1.0 - smoothstep(-aa, aa, dh.min(dv));
    if da > 0.01 {
        col = mix3(col, LINE_EDGE, da * 0.85);
    }

    // Center guide pip.
    let guide = sd_circle(px, py - 0.03, 0.026);
    let ga = 1.0 - smoothstep(-aa, aa, guide);
    if ga > 0.01 {
        col = add3(col, accent_f, ga * 0.6);
    }
    col
}

/// Render a 3Dconnexion SpaceMouse Compact (`77×77mm` stainless base + centered 6-DOF puck).
fn eval_spacemouse(px: f32, py: f32, aa: f32, spec: &HardwareVisualSpec) -> [f32; 3] {
    let accent_f = accent_rgb(spec);
    let (_d_body, mut col, inside) = shade_chassis(px, py, aa, 0.11, spec, |x, y| {
        sd_rounded_box(x, y, 0.56, 0.56, 0.14)
    });
    if inside <= 0.001 {
        return col;
    }
    // Glowing base LED ring + 6-DOF cylindrical puck.
    draw_knob(px, py, 0.0, 0.0, 0.30, aa, Some(accent_f), &mut col);
    // 2 side radial-menu buttons.
    for &sx in &[-0.45f32, 0.45f32] {
        let b = sd_rounded_box(px - sx, py, 0.038, 0.13, 0.018);
        let ba = 1.0 - smoothstep(-aa, aa, b);
        if ba > 0.01 {
            col = mix3(col, WELL_DARK, ba * 0.8);
            let rim = 1.0 - smoothstep(0.0, aa * 1.2, b.abs());
            col = mix3(col, LINE_EDGE, rim * 0.85);
        }
    }
    col
}

/// Render a TourBox Elite (`116×101mm` asymmetric creator console: Knob, Scroll, Dial, Tall/Short/D-pad).
fn eval_tourbox(px: f32, py: f32, aa: f32, spec: &HardwareVisualSpec) -> [f32; 3] {
    let (_d_body, mut col, inside) = shade_chassis(px, py, aa, 0.12, spec, |x, y| {
        sd_rounded_box(x, y, 0.66, 0.56, 0.16)
    });
    if inside <= 0.001 {
        return col;
    }
    // Top-left Knob, center-left Scroll wheel, bottom-center Dial.
    draw_knob(px, py, -0.34, -0.22, 0.145, aa, None, &mut col);
    let scroll = sd_rounded_box(px + 0.02, py + 0.18, 0.055, 0.16, 0.026);
    let sa = 1.0 - smoothstep(-aa, aa, scroll);
    if sa > 0.01 {
        col = mix3(col, WELL_DARK, sa * 0.85);
    }
    draw_knob(px, py, 0.04, 0.24, 0.165, aa, None, &mut col);
    // Right cluster: Tall, Short, Top, C1/C2 tactile buttons.
    for &(bx, by, bw, bh) in &[
        (0.32f32, -0.26f32, 0.13f32, 0.075f32),
        (0.36, -0.05, 0.11, 0.065),
        (0.34, 0.16, 0.12, 0.065),
        (-0.34, 0.18, 0.12, 0.12),
    ] {
        let d = sd_rounded_box(px - bx, py - by, bw, bh, 0.024);
        let a = 1.0 - smoothstep(-aa, aa, d);
        if a > 0.01 {
            col = mix3(col, CHASSIS_HI, a * 0.55);
            let rim = 1.0 - smoothstep(0.0, aa * 1.2, d.abs());
            col = mix3(col, LINE_EDGE, rim * 0.8);
        }
    }
    col
}

/// Render a desktop audio interface (Focusrite Scarlett 2i2 4th Gen `180×117×47.5mm` w/ Gain Halos).
fn eval_audio_interface(px: f32, py: f32, aa: f32, spec: &HardwareVisualSpec) -> [f32; 3] {
    let accent_f = accent_rgb(spec);
    let (hw, hh) = chassis_half_extents(spec, 1.54, 1.05, 0.52);
    let (_d_body, mut col, inside) = shade_chassis(px, py, aa, 0.10, spec, |x, y| {
        sd_rounded_box(x, y, hw, hh, 0.07)
    });
    if inside <= 0.001 {
        return col;
    }
    // Recessed glossy front fascia inset.
    let d_face = sd_rounded_box(px, py, hw - 0.06, hh - 0.06, 0.045);
    let in_face = 1.0 - smoothstep(-aa, aa, d_face);
    if in_face > 0.005 {
        col = mix3(col, WELL_DARK, in_face * 0.55);
        let face_rim = 1.0 - smoothstep(0.0, aa * 1.2, d_face.abs());
        col = mix3(col, LINE_SOFT, face_rim * 0.70);
    }

    // 2× XLR/TRS combo input jacks on far left.
    for &jx in &[-hw * 0.74, -hw * 0.44] {
        let d_outer = sd_circle(px - jx, py - 0.04, 0.105);
        let in_outer = 1.0 - smoothstep(-aa, aa, d_outer);
        if in_outer > 0.005 {
            col = mix3(col, WELL_DARK, in_outer * 0.90);
            let outer_rim = 1.0 - smoothstep(0.0, aa * 1.2, d_outer.abs());
            col = mix3(col, LINE_EDGE, outer_rim * 0.85);
            let d_trs = sd_circle(px - jx, py - 0.04, 0.040);
            let trs_rim = 1.0 - smoothstep(0.0, aa * 1.1, d_trs.abs());
            col = mix3(col, LINE_SOFT, trs_rim * 0.85);
            for &(ox, oy) in &[(-0.048f32, -0.028f32), (0.048, -0.028), (0.0, 0.056)] {
                let d_pin = sd_circle(px - (jx + ox), py - (0.04 + oy), 0.011);
                let pin_a = 1.0 - smoothstep(-aa, aa, d_pin);
                if pin_a > 0.01 {
                    col = mix3(col, LINE_EDGE, pin_a * 0.45);
                }
            }
        }
    }

    // 2× Dynamic Gain Halo rotary knobs (center-left).
    draw_knob(px, py, -hw * 0.12, -0.02, 0.108, aa, Some(accent_f), &mut col);
    draw_knob(px, py, hw * 0.16, -0.02, 0.108, aa, Some(accent_f), &mut col);

    // 5-dot vertical input level meter between Gain knobs and Monitor knob.
    let mx = hw * 0.36;
    for i in 0..5usize {
        let my = 0.16 - (i as f32) * 0.085;
        let d_dot = sd_circle(px - mx, py - my, 0.018);
        let da = 1.0 - smoothstep(-aa, aa, d_dot);
        if da > 0.01 {
            let dot_col = match i {
                0..=2 => accent_f,
                3 => WARN_AMBER,
                _ => [0.95, 0.30, 0.25],
            };
            let glow = if spec.connected && i < 3 { 0.85 } else { 0.28 };
            col = add3(col, dot_col, da * glow);
        }
    }

    // Large Monitor rotary knob on far right.
    draw_knob(px, py, hw * 0.66, 0.0, 0.165, aa, None, &mut col);
    col
}

/// Render a full-surface backlit mousepad (Firefly V2 Pro `360×278mm`, 15 zones) or Key Light Air (`205×205mm`).
fn eval_light_mat(px: f32, py: f32, aa: f32, spec: &HardwareVisualSpec) -> [f32; 3] {
    let (hw, hh) = chassis_half_extents(spec, 1.29, 1.08, 0.68);
    let (_d_body, mut col, inside) = shade_chassis(px, py, aa, 0.06, spec, |x, y| {
        sd_rounded_box(x, y, hw, hh, 0.055)
    });
    if inside <= 0.001 {
        return col;
    }
    // Inner glowing edge-to-edge diffuser aperture (~16mm perimeter bezel).
    let aw = (hw - 0.09).max(0.1);
    let ah = (hh - 0.09).max(0.1);
    let d_ap = sd_rounded_box(px, py, aw, ah, 0.03);
    let in_ap = 1.0 - smoothstep(-aa, aa, d_ap);
    if in_ap > 0.01 {
        let u = clamp01((px + aw) / (2.0 * aw));
        let zone = ((u * 14.0).round() as usize).min(14);
        let led = sample_led(spec, 0, zone, 1, 15);
        col = add3(col, led, in_ap * 0.42);
        let rim = 1.0 - smoothstep(0.0, aa * 1.4, d_ap.abs());
        col = add3(col, led, rim * 0.75);
    }
    col
}

/// Render a compact MIDI controller (Akai MPK Mini MK3 `318×181mm`: 25 mini-keys + 8 MPC pads + 8 knobs).
fn eval_midi_deck(px: f32, py: f32, aa: f32, spec: &HardwareVisualSpec) -> [f32; 3] {
    let (hw, hh) = chassis_half_extents(spec, 1.76, 1.26, 0.62);
    let (_d_body, mut col, inside) = shade_chassis(px, py, aa, 0.08, spec, |x, y| {
        sd_rounded_box(x, y, hw, hh, 0.06)
    });
    if inside <= 0.001 {
        return col;
    }
    // Upper-left 2×4 MPC pads.
    for r in 0..2usize {
        for c in 0..4usize {
            let cx = -hw + 0.34 + c as f32 * 0.175;
            let cy = -hh + 0.17 + r as f32 * 0.175;
            let d = sd_rounded_box(px - cx, py - cy, 0.068, 0.068, 0.014);
            let a = 1.0 - smoothstep(-aa, aa, d);
            if a > 0.01 {
                let led = sample_led(spec, r, c, 2, 4);
                col = mix3(col, add3(WELL_DARK, led, 0.55), a);
                let rim = 1.0 - smoothstep(0.0, aa * 1.2, d.abs());
                col = mix3(col, LINE_EDGE, rim * 0.75);
            }
        }
    }
    // Upper-right 2×4 endless rotary encoders.
    for r in 0..2usize {
        for c in 0..4usize {
            let kx = 0.24 + c as f32 * 0.21;
            let ky = -hh + 0.17 + r as f32 * 0.18;
            draw_knob(px, py, kx, ky, 0.062, aa, None, &mut col);
        }
    }
    // Lower half: 15 white mini-keys + black sharps.
    let key_top = 0.04;
    let key_bot = hh - 0.08;
    if py >= key_top && py <= key_bot && px.abs() <= hw - 0.08 {
        let u = (px + (hw - 0.08)) / (2.0 * (hw - 0.08));
        let k = (u * 15.0).fract();
        let is_gap = !(0.06..=0.94).contains(&k);
        let is_black = py < key_top + (key_bot - key_top) * 0.58 && !(0.22..=0.78).contains(&k);
        let kcol = if is_gap || is_black { WELL_DARK } else { mix3(CHASSIS_BASE, CHASSIS_HI, 0.72) };
        col = mix3(col, kcol, 0.92);
    }
    col
}

/// Render a studio condenser microphone (`90×90×213mm` proportions, louvers, U-yoke, 360° base RGB ring).
fn eval_mic(px: f32, py: f32, aa: f32, spec: &HardwareVisualSpec) -> [f32; 3] {
    let accent_f = accent_rgb(spec);
    let (_d_body, mut col, inside) = shade_chassis(px, py, aa, 0.16, spec, |x, y| {
        sd_rounded_box(x, y + 0.05, 0.24, 0.48, 0.22)
    });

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
    // Cylindrical depth wrap across condenser body
    let cyl_z = (1.0 - (px / 0.24).clamp(-1.0, 1.0).powi(2)).max(0.0).sqrt();
    col = mix3(WELL_DARK, col, 0.45 + cyl_z * 0.55);
    if py < 0.05 && py > -0.46 && px.abs() < 0.19 {
        let arc_y = py + (1.0 - cyl_z) * 0.028;
        let louver = ((arc_y * 78.0).sin() * 0.5 + 0.5).powf(3.0);
        col = mix3(col, WELL_DARK, louver * 0.58);
    }
    // Live audio level gain halo + mute status ring (wired from spec.audio_level & spec.muted)
    let ring_y = 0.18 + (1.0 - cyl_z) * 0.022;
    let ring = (py - ring_y).abs();
    let ring_a = 1.0 - smoothstep(0.0, 0.024, ring);
    if ring_a > 0.01 {
        let gain_boost = if spec.audio_level >= 0.0 { 0.45 + clamp01(spec.audio_level) * 0.75 } else { 0.85 };
        let led = if spec.muted {
            WARN_AMBER
        } else if spec.cap_light {
            sample_led(spec, 0, 0, 1, 1)
        } else if spec.connected {
            [accent_f[0] * 0.55, accent_f[1] * 0.55, accent_f[2] * 0.55]
        } else {
            LINE_SOFT
        };
        col = add3(col, led, ring_a * gain_boost);
    }
    col
}

/// Render a dual-cup acoustic headset (`62×45mm` oval earcup proportions + 9-zone diffuser + Sensa haptic waves).
fn eval_headset(px: f32, py: f32, aa: f32, spec: &HardwareVisualSpec) -> [f32; 3] {
    let accent_f = accent_rgb(spec);
    let headset_sdf = |x: f32, y: f32| -> f32 {
        let band_raw = sd_circle(x, y - 0.04, 0.56).abs() - 0.042;
        let band = band_raw.max(y - 0.14);
        let cup_l = sd_rounded_box(x + 0.54, y - 0.24, 0.145, 0.27, 0.12);
        let cup_r = sd_rounded_box(x - 0.54, y - 0.24, 0.145, 0.27, 0.12);
        smin(band, cup_l.min(cup_r), 0.05)
    };
    let (_d_body, mut col, inside) = shade_chassis(px, py, aa, 0.10, spec, headset_sdf);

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
    let accent_f = accent_rgb(spec);
    let (_d_body, mut col, inside) = shade_chassis(px, py, aa, 0.10, spec, |x, y| {
        sd_rounded_box(x, y, 0.36, 0.56, 0.06)
    });
    if inside <= 0.001 {
        return col;
    }
    let tweet = sd_circle(px, py + 0.22, 0.11);
    let woof = sd_circle(px, py - 0.17, 0.21);
    for (d, r_in) in [(tweet, 0.045f32), (woof, 0.075f32)] {
        let in_cone = 1.0 - smoothstep(-aa, aa, d);
        if in_cone > 0.01 {
            col = mix3(col, WELL_DARK, in_cone * 0.8);
            let rim = 1.0 - smoothstep(0.0, aa * 1.3, d.abs());
            col = mix3(col, LINE_EDGE, rim * 0.85);
            let dust = 1.0 - smoothstep(-aa, aa, d + r_in * 1.4);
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

/// Render a sleek CNC unibody gaming laptop deck (Razer Blade / ROG / Legion / Tongfang / Clevo):
/// recessed ANSI keyboard well + backlit keys + centered glass trackpad + upper display hinge lip.
fn eval_laptop(px: f32, py: f32, aa: f32, spec: &HardwareVisualSpec) -> [f32; 3] {
    let accent_f = accent_rgb(spec);
    let (hw, hh) = chassis_half_extents(spec, 1.45, 1.24, 0.72);
    let (_d_body, mut col, inside) = shade_chassis(px, py, aa, 0.08, spec, |x, y| {
        sd_rounded_box(x, y, hw, hh, 0.065)
    });
    if inside <= 0.001 {
        return col;
    }

    // Upper display hinge bevel strip along top edge.
    let hinge_y = -hh + 0.065;
    let d_hinge = sd_rounded_box(px, py - hinge_y, hw * 0.72, 0.026, 0.012);
    let in_hinge = 1.0 - smoothstep(-aa, aa, d_hinge);
    if in_hinge > 0.005 {
        col = mix3(col, WELL_DARK, in_hinge * 0.85);
        let h_rim = 1.0 - smoothstep(0.0, aa * 1.2, d_hinge.abs());
        col = mix3(col, LINE_EDGE, h_rim * 0.55);
    }

    // Recessed keyboard deck well in upper-middle half.
    let kb_cy = -hh * 0.14;
    let kb_hw = hw * 0.84;
    let kb_hh = hh * 0.42;
    let d_well = sd_rounded_box(px, py - kb_cy, kb_hw, kb_hh, 0.032);
    let in_well = 1.0 - smoothstep(-aa, aa, d_well);
    if in_well > 0.001 {
        col = mix3(col, WELL_DARK, in_well * 0.86);
        let well_rim = 1.0 - smoothstep(0.0, aa * 1.25, d_well.abs());
        col = mix3(col, LINE_SOFT, well_rim * 0.72);

        let rows = usize::from(spec.rows.clamp(1, 6));
        let cols = usize::from(spec.cols.clamp(4, 19));
        let pad = 0.025;
        let iw = (kb_hw - pad) * 2.0;
        let ih = (kb_hh - pad) * 2.0;
        let cell_w = iw / (cols as f32);
        let cell_h = ih / (rows as f32);
        let rel_x = (px + kb_hw - pad) / cell_w;
        let rel_y = (py - (kb_cy - kb_hh + pad)) / cell_h;
        if rel_x >= 0.0 && rel_x < (cols as f32) && rel_y >= 0.0 && rel_y < (rows as f32) {
            let r_idx = (rel_y.floor() as usize).min(rows - 1);
            let c_idx = (rel_x.floor() as usize).min(cols - 1);
            let cx = -kb_hw + pad + (c_idx as f32 + 0.5) * cell_w;
            let cy = (kb_cy - kb_hh + pad) + (r_idx as f32 + 0.5) * cell_h;
            let cap_w = cell_w * 0.41;
            let cap_h = cell_h * 0.39;
            let d_cap = sd_rounded_box(px - cx, py - cy, cap_w, cap_h, 0.008);
            let in_cap = 1.0 - smoothstep(-aa, aa, d_cap);
            let led = sample_led(spec, r_idx, c_idx, rows, cols);
            let led_luma = led[0].max(led[1]).max(led[2]);
            if d_cap > 0.0 && d_cap < cell_w.min(cell_h) * 0.34 && led_luma > 0.01 {
                let b = (1.0 - d_cap / (cell_w.min(cell_h) * 0.34)).powf(2.0) * 0.48;
                col = add3(col, led, b);
            }
            if in_cap > 0.001 {
                let mut cap_col = mix3(CHASSIS_BASE, CHASSIS_HI, 0.24);
                let top_lip = (1.0 - smoothstep(0.0, aa * 1.3, (py - (cy - cap_h)).abs()))
                    * (1.0 - smoothstep(cap_w * 0.72, cap_w * 0.98, (px - cx).abs()));
                cap_col = mix3(cap_col, LINE_EDGE, top_lip * 0.38);
                if led_luma > 0.01 {
                    cap_col = add3(cap_col, led, 0.42);
                }
                col = mix3(col, cap_col, in_cap);
            }
        }
    }

    // Centered precision glass trackpad in lower palm rest.
    let tp_cy = hh * 0.56;
    let d_tp = sd_rounded_box(px, py - tp_cy, hw * 0.34, hh * 0.28, 0.032);
    let in_tp = 1.0 - smoothstep(-aa, aa, d_tp);
    if in_tp > 0.005 {
        let tp_col = mix3(CHASSIS_BASE, CHASSIS_HI, 0.14 + 0.10 * clamp01(0.5 - (py - tp_cy) / (hh * 0.56)));
        col = mix3(col, tp_col, in_tp * 0.72);
        let tp_rim = 1.0 - smoothstep(0.0, aa * 1.25, d_tp.abs());
        col = mix3(col, LINE_EDGE, tp_rim * 0.65);
    }

    // Subtle lid-status / power pip on front right lip.
    let d_pip = sd_circle(px - hw * 0.82, py - (hh - 0.055), 0.015);
    let pip_a = 1.0 - smoothstep(-aa, aa, d_pip);
    if pip_a > 0.01 {
        col = add3(col, accent_f, pip_a * if spec.connected { 0.85 } else { 0.25 });
    }
    col
}

/// Render a generic / universal HID device whose form factor emerges from `(rows, cols)`, `sparse_leds`, + caps.
fn eval_generic(px: f32, py: f32, aa: f32, spec: &HardwareVisualSpec) -> [f32; 3] {
    if (spec.rows >= 2 && spec.cols >= 2) || (spec.rows >= 1 && spec.cols >= 4) {
        return eval_keyboard(px, py, aa, spec);
    }
    let accent_f = accent_rgb(spec);
    let (hw, hh) = chassis_half_extents(spec, 1.22, 0.96, 0.54);
    let (_d_body, mut col, inside) = shade_chassis(px, py, aa, 0.12, spec, |x, y| {
        sd_rounded_box(x, y, hw, hh, 0.09)
    });
    let (link_col, link_a) = eval_link_motif(px, py, 0.0, -hh - 0.01, aa, spec.wireless, accent_f);
    if inside < 0.5 && link_a > 0.01 {
        col = mix3(col, link_col, link_a);
    }
    if inside <= 0.001 {
        return col;
    }
    // If real HUTRR 84 Spatial3D / sparse LEDs are supplied, project them directly onto the chassis!
    if !spec.sparse_leds.is_empty() {
        let count = spec.sparse_leds.len();
        for (i, &[u, v]) in spec.sparse_leds.iter().enumerate() {
            let lx = (u * 2.0 - 1.0) * (hw - 0.12);
            let ly = (v * 2.0 - 1.0) * (hh - 0.12);
            let d = sd_circle(px - lx, py - ly, 0.038);
            let glow = 1.0 - smoothstep(-0.01, 0.07, d);
            if glow > 0.01 {
                let led = sample_led(spec, 0, i, 1, count);
                col = add3(col, led, glow * 0.72);
            }
        }
        return col;
    }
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
    let aa = 1.25 / (h as f32).max(1.0);
    let accent_f = accent_rgb(spec);

    for y in 0..h {
        let py = ((y as f32 + 0.5) / h as f32) * 2.0 - 1.0;
        for x in 0..w {
            let px = (((x as f32 + 0.5) / w as f32) * 2.0 - 1.0) * aspect;
            let mut col = match spec.kind {
                VisualKind::Keyboard => eval_keyboard(px, py, aa, spec),
                VisualKind::Laptop => eval_laptop(px, py, aa, spec),
                VisualKind::Mouse => eval_mouse(px, py, aa, spec),
                VisualKind::Mic => eval_mic(px, py, aa, spec),
                VisualKind::Headset => eval_headset(px, py, aa, spec),
                VisualKind::Output => eval_output(px, py, aa, spec),
                VisualKind::StreamDeck => eval_streamdeck(px, py, aa, spec),
                VisualKind::Controller => eval_controller(px, py, aa, spec),
                VisualKind::SpaceMouse => eval_spacemouse(px, py, aa, spec),
                VisualKind::TourBox => eval_tourbox(px, py, aa, spec),
                VisualKind::AudioInterface => eval_audio_interface(px, py, aa, spec),
                VisualKind::LightMat => eval_light_mat(px, py, aa, spec),
                VisualKind::MidiDeck => eval_midi_deck(px, py, aa, spec),
                VisualKind::Generic => eval_generic(px, py, aa, spec),
            };

            if !spec.sparse_leds.is_empty() && spec.kind != VisualKind::Generic {
                let count = spec.sparse_leds.len();
                for (i, &[u, v]) in spec.sparse_leds.iter().enumerate() {
                    let lx = (u * 2.0 - 1.0) * (aspect * 0.72);
                    let ly = (v * 2.0 - 1.0) * 0.62;
                    let z_scale = spec.sparse_led_z.get(i).copied().map_or(1.0, |z| lerp(0.75, 1.18, z));
                    let d = sd_circle(px - lx, py - ly, 0.030 * z_scale);
                    let glow = 1.0 - smoothstep(-0.008, 0.055, d);
                    if glow > 0.01 {
                        let led = sample_led(spec, 0, i, 1, count);
                        col = add3(col, led, glow * 0.65 * z_scale);
                    }
                }
            }
            let tick_a = eval_datum_ticks(px, py, aspect, aa);
            if tick_a > 0.005 {
                col = mix3(col, TICK_FAINT, tick_a);
            }
            if spec.battery_frac.is_finite() && spec.battery_frac >= 0.0 {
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
    fn renders_all_13_visual_kinds_without_panicking_or_blank_output() {
        let cases = [
            HardwareVisualSpec { kind: VisualKind::Keyboard, rows: 6, cols: 22, dims_mm: Some([466.0, 152.5, 44.0]), cap_light: true, cap_game_mode: true, rotary_count: 1, has_touch_or_led_bar: true, ..Default::default() },
            HardwareVisualSpec { kind: VisualKind::Laptop, rows: 6, cols: 16, dims_mm: Some([355.0, 245.0, 18.0]), cap_light: true, connected: true, ..Default::default() },
            HardwareVisualSpec { kind: VisualKind::Mouse, dims_mm: Some([75.5, 119.5, 43.5]), wireless: true, battery_frac: 0.72, cap_dpi: true, cap_scroll: true, cap_light: true, cap_plate: true, plate: "12-button".into(), ..Default::default() },
            HardwareVisualSpec { kind: VisualKind::Mic, dims_mm: Some([90.2, 90.2, 213.1]), cap_light: true, ..Default::default() },
            HardwareVisualSpec { kind: VisualKind::Headset, cap_light: true, cap_haptics: true, ..Default::default() },
            HardwareVisualSpec { kind: VisualKind::Output, ..Default::default() },
            HardwareVisualSpec { kind: VisualKind::StreamDeck, rows: 2, cols: 4, dims_mm: Some([140.0, 138.0, 110.0]), rotary_count: 4, has_touch_or_led_bar: true, cap_light: true, ..Default::default() },
            HardwareVisualSpec { kind: VisualKind::Controller, dims_mm: Some([160.0, 106.0, 66.0]), cap_light: true, ..Default::default() },
            HardwareVisualSpec { kind: VisualKind::SpaceMouse, dims_mm: Some([77.0, 77.0, 54.0]), cap_light: true, ..Default::default() },
            HardwareVisualSpec { kind: VisualKind::TourBox, dims_mm: Some([116.0, 101.0, 44.0]), ..Default::default() },
            HardwareVisualSpec { kind: VisualKind::AudioInterface, dims_mm: Some([180.0, 117.0, 47.5]), cap_light: true, ..Default::default() },
            HardwareVisualSpec { kind: VisualKind::LightMat, dims_mm: Some([360.0, 278.0, 4.6]), cap_light: true, ..Default::default() },
            HardwareVisualSpec { kind: VisualKind::MidiDeck, dims_mm: Some([318.0, 181.0, 44.0]), cap_light: true, ..Default::default() },
            HardwareVisualSpec { kind: VisualKind::Generic, rows: 3, cols: 5, cap_light: true, learned: true, ..Default::default() },
        ];

        for spec in &cases {
            let buf = render_rgba(spec, 160, 72);
            assert_eq!(buf.len(), 160 * 72 * 4);
            assert!(buf.chunks_exact(4).any(|px| px[0] > 12 || px[1] > 12 || px[2] > 14));
        }
    }

    #[test]
    fn spatial_3d_populates_dims_mm_and_sparse_leds() {
        let mut spec = HardwareVisualSpec { cap_light: true, ..Default::default() };
        spec.apply_spatial_3d(&[(10_000, 20_000, 0), (90_000, 60_000, 0)], (100_000, 80_000, 15_000));
        assert_eq!(spec.dims_mm, Some([100.0, 80.0, 15.0]));
        assert_eq!(spec.sparse_leds.len(), 2);
        let buf = render_rgba(&spec, 128, 64);
        assert_eq!(buf.len(), 128 * 64 * 4);
    }

    #[test]
    fn zero_dimensions_return_empty_buffer() {
        let spec = HardwareVisualSpec::default();
        assert!(render_rgba(&spec, 0, 64).is_empty());
        assert!(render_rgba(&spec, 64, 0).is_empty());
    }

    #[test]
    fn visual_kind_classifies_universal_hardware_families() {
        assert_eq!(VisualKind::from_metadata("device", "Elgato Stream Deck+", false, false), VisualKind::StreamDeck);
        assert_eq!(VisualKind::from_metadata("device", "3Dconnexion SpaceMouse Compact", false, false), VisualKind::SpaceMouse);
        assert_eq!(VisualKind::from_metadata("device", "TourBox Elite", false, false), VisualKind::TourBox);
        assert_eq!(VisualKind::from_metadata("device", "Sony DualSense", false, false), VisualKind::Controller);
        assert_eq!(VisualKind::from_metadata("device", "Focusrite Scarlett 2i2", false, false), VisualKind::AudioInterface);
        assert_eq!(VisualKind::from_metadata("device", "Razer Firefly V2 Pro", false, false), VisualKind::LightMat);
        assert_eq!(VisualKind::from_metadata("device", "Akai MPK Mini MK3", false, false), VisualKind::MidiDeck);
        assert_eq!(VisualKind::from_metadata("output", "Kraken V4 Pro", false, true), VisualKind::Headset);
    }

    #[test]
    fn plate_button_parser_maps_2_6_and_12_button_plates() {
        assert_eq!(parse_plate_buttons("12-button"), 12);
        assert_eq!(parse_plate_buttons("6-button"), 6);
        assert_eq!(parse_plate_buttons("2-button"), 2);
        assert_eq!(parse_plate_buttons("999-button"), 12);
        assert_eq!(parse_plate_buttons(""), 2);
    }

    #[test]
    fn compute_morphology_distinguishes_ultralight_vs_ergo_and_guards_nan() {
        let viper = HardwareVisualSpec {
            kind: VisualKind::Mouse,
            dims_mm: Some([63.9, 127.1, 39.9]),
            mass_g: Some(54.0),
            ..Default::default()
        };
        let naga = HardwareVisualSpec {
            kind: VisualKind::Mouse,
            dims_mm: Some([75.5, 119.5, 43.5]),
            mass_g: Some(134.0),
            cap_plate: true,
            ergo_flare: true,
            ..Default::default()
        };
        let d_viper = compute_morphology(&viper);
        let d_naga = compute_morphology(&naga);
        assert_eq!(d_viper.finish, MaterialFinish::MagUltralight);
        assert_eq!(d_viper.cant_deg, 0.0);
        assert!(d_viper.w_pinch > d_naga.w_pinch);
        assert!(d_naga.p_waist > d_viper.p_waist);
        assert!(d_naga.cant_deg > 8.0);

        let bad = HardwareVisualSpec {
            kind: VisualKind::Mouse,
            dims_mm: Some([f32::NAN, 0.0, -5.0]),
            mass_g: Some(f32::NAN),
            ..Default::default()
        };
        let d_bad = compute_morphology(&bad);
        assert!(d_bad.alpha_w.is_finite() && d_bad.s_hump.is_finite() && d_bad.p_waist.is_finite());
    }

    #[test]
    fn spatial_3d_signed_coordinates_normalize_without_pinning() {
        let mut spec = HardwareVisualSpec { cap_light: true, ..Default::default() };
        spec.apply_spatial_3d(&[(-50_000, -40_000, 0), (50_000, 40_000, 15_000)], (100_000, 80_000, 15_000));
        assert_eq!(spec.sparse_leds.len(), 2);
        assert_eq!(spec.sparse_led_z.len(), 2);
        assert!(spec.sparse_leds[0][0] <= 0.01);
        assert!(spec.sparse_leds[1][0] >= 0.99);
        assert!(spec.sparse_led_z[1] >= 0.99);
    }

    #[test]
    fn sample_led_short_frame_returns_off_beyond_len() {
        let spec = HardwareVisualSpec {
            cap_light: true,
            frame: vec![[255, 0, 0], [0, 255, 0]],
            ..Default::default()
        };
        assert_eq!(sample_led(&spec, 0, 0, 2, 3), [1.0, 0.0, 0.0]);
        assert_eq!(sample_led(&spec, 1, 2, 2, 3), [0.0, 0.0, 0.0]);
    }
}
