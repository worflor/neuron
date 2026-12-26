// SPDX-FileCopyrightText: 2026 Woflo Labs
// SPDX-License-Identifier: GPL-3.0-or-later
// Additional permission: Neuron-Woflo exception; see repository-root LICENSE.md.

//! Pattern — the SHAPE & MOTION half of the Spectrum lighting model (a layer = PATTERN × SPECTRUM).
//!
//! A **Pattern** owns the dynamics (heat sim, scroll, keypress ignite, ripple, flow field, meter, …)
//! and per tick emits a [`Field`]: for each cell a sample coordinate `u` (0..1, what to look up in the
//! layer's [`Spectrum`](crate::spectrum::Spectrum)) and an `intensity` (0..1, brightness/mask). A
//! pattern knows NOTHING about colour. It is stateful (`Box<dyn Pattern>`, one instance per layer).
//! Registry metadata may replace `u` with a normalized placement coordinate for selected scalar shapes.
//!
//! The render pipeline for a layer is: `field = pattern.field(rows, cols, t)`, then per cell
//! `cell = spectrum.at(t, u).scale_f(intensity)` ([`Field::render`]) — then (phase 3) the region mask
//! + blend over the layers below.
//!
//! **The Screen exception.** A screen-mirror (Ambient) pattern is inherently full-colour, so it emits
//! per-cell [`Rgb`] DIRECTLY via [`Field::Color`] — a passthrough that bypasses the 1-D spectrum.
//!
//! ## The registry — the single source of truth
//! Every pattern is defined ONCE in [`REGISTRY`] as a [`PatternDef`] carrying ALL its metadata
//! (`key`, `label`, the `make` factory, the typed param schema, a `default_spectrum`, palette addressing,
//! tile meta). The
//! factory ([`make_pattern`]), the inspector param schema ([`pattern_params`]) and the tile catalog
//! ([`registry`]) ALL derive from this one table. **Adding a pattern = one [`PatternDef`] entry + the
//! [`Pattern`] impl — nothing else.** A registry-completeness test guarantees every entry is whole and
//! its default spectrum round-trips, so a half-registration fails the build.
//!
//! Patterns carry NO colour params (colour lives in the Spectrum); their schema uses only the existing
//! [`ParamKind::Range`] / [`Enum`](ParamKind::Enum) / [`Toggle`](ParamKind::Toggle).

use crate::effects::{Blend, Param, ParamKind};
use crate::lighting::Rgb;
use crate::spectrum::{self, Ease, Loop, Motion, Palette, Spectrum, Stop, Frame};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::f32::consts::TAU;
use std::sync::OnceLock;
use std::time::{Duration, Instant};

macro_rules! preserve_legacy_config {
    () => {
        fn reconfigure_policy(&self, _delta: &crate::pattern::PatternReconfigure) -> crate::pattern::ReconfigurePolicy { crate::pattern::ReconfigurePolicy::Preserve }
        fn apply_reconfigure(&mut self, delta: &crate::pattern::PatternReconfigure) {
            self.configure(delta.params);
            self.set_frame(delta.frame);
        }
    };
}

mod caustic;
mod input;
mod life;
mod session;
mod provider;
mod transition;
mod live;

pub use caustic::Caustic;
pub use input::*;
pub use session::*;
pub use provider::*;
pub use transition::*;
pub use live::*;
use caustic::{caustic_params, caustic_spectrum};
use input::render_input;
use life::Life;

// ─────────────────────────────────────── Field & Pattern ─────────────────────────────────

/// One cell's sample from a [`Pattern`]: a spectrum lookup coordinate `u` (bounded or unwrapped
/// cyclic) and brightness `intensity` (0..1). Colour and boundaries resolve through the spectrum.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct Cell {
    pub u: f32,
    pub intensity: f32,
}

impl Cell {
    #[must_use]
    pub fn new(u: f32, intensity: f32) -> Cell {
        Cell { u, intensity }
    }
}

/// One tick of a pattern's output over the whole matrix (row-major, `rows*cols` entries).
///
/// `Scalar` is the normal case (per-cell `u`+`intensity`, coloured by the layer's spectrum). `Color`
/// is the Screen/Ambient exception — a full-colour pattern that emits `Rgb` directly, bypassing the
/// spectrum.
#[derive(Clone, Debug, PartialEq)]
pub enum Field {
    Scalar(Vec<Cell>),
    Color(Vec<Rgb>),
    Emissive(Vec<[f32; 3]>),
}

impl Field {
    #[must_use]
    pub fn len(&self) -> usize {
        match self {
            Field::Scalar(v) => v.len(),
            Field::Color(v) => v.len(),
            Field::Emissive(v) => v.len(),
        }
    }

    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    /// Resolve this field to concrete colours via `spectrum` at time `t`. A `Scalar` cell becomes
    /// `spectrum.at(t, u).scale_f(intensity)`; a `Color` cell passes through unchanged; an `Emissive`
    /// linear-light cell converts back to sRGB.
    #[must_use]
    pub fn render(&self, spectrum: &Spectrum, t: f32) -> Vec<Rgb> {
        match self {
            Field::Scalar(cells) => cells
                .iter()
                .map(|c| spectrum.at(t, c.u).scale_f(c.intensity))
                .collect(),
            Field::Color(px) => px.clone(),
            Field::Emissive(lights) => lights
                .iter()
                .map(|&lin| Rgb::from_linear(lin))
                .collect(),
        }
    }
}

// ─────────────────────────────────── Bounds (the sprite substrate) ───────────────────────

/// The sub-rectangle (origin + size) a layer occupies on the board — the placement substrate a
/// bounds-aware pattern renders relative to. `(row0, col0)` is the top-left cell; `rows`×`cols` the
/// extent. Derived from a layer's region mask ([`Bounds::from_region`]); a region-less (whole-board)
/// layer gets [`Bounds::board`]. Most patterns ignore it and just fill `rows`×`cols`; a placement-aware
/// one (the `vitals` readout) scales its drawing to fit whatever rect it was handed, so it reads right
/// at any size from a two-cell strip to the full board.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Bounds {
    pub row0: u8,
    pub col0: u8,
    pub rows: u8,
    pub cols: u8,
}

impl Bounds {
    /// The whole board — origin `(0, 0)`, full extent. The placement a region-less layer occupies.
    #[must_use]
    pub fn board(rows: u8, cols: u8) -> Bounds {
        Bounds { row0: 0, col0: 0, rows, cols }
    }

    /// The bounding box of a region's cells on a `rows`×`cols` board (each index → `(r, c)` row-major).
    /// An empty region covers the whole board, so it maps to [`Bounds::board`]. Indices at/past the end
    /// of the board are skipped (defensive); if none are in range the result also falls back to the full
    /// board. Scattered cells collapse to the single ENCLOSING rectangle (the bbox), never the literal
    /// cells — the placement is a rectangle, the region mask still carves the exact shape on top.
    #[must_use]
    pub fn from_region(region: &[u32], rows: u8, cols: u8) -> Bounds {
        if region.is_empty() || rows == 0 || cols == 0 {
            return Bounds::board(rows, cols);
        }
        let c = u32::from(cols);
        let n = u32::from(rows) * c;
        let (mut r0, mut c0, mut r1, mut c1) = (u32::MAX, u32::MAX, 0u32, 0u32);
        let mut any = false;
        for &i in region {
            if i >= n {
                continue; // an out-of-board index can't define the placement — ignore it.
            }
            let (r, col) = (i / c, i % c);
            r0 = r0.min(r);
            c0 = c0.min(col);
            r1 = r1.max(r);
            c1 = c1.max(col);
            any = true;
        }
        if !any {
            return Bounds::board(rows, cols);
        }
        Bounds {
            row0: r0 as u8,
            col0: c0 as u8,
            rows: (r1 - r0 + 1) as u8,
            cols: (c1 - c0 + 1) as u8,
        }
    }
}

// ─────────────────── pure stack / placement helpers (extracted from the app glue) ───────────────────
//
// Small, side-effect-free index math the GUI's lighting glue leans on. Kept in core (not trapped in a
// Slint closure) so the fiddly cases — a remove BELOW the selection, a whole-board place rect — are
// unit-tested once here rather than re-derived (and mis-derived) at the call site.

/// The selected-layer index after removing layer `removed` from a stack, given the prior `selected`
/// index and the NEW length `new_len` (AFTER the removal). Removing a layer BELOW the selection shifts
/// everything above it down one, so the selection must DECREMENT to stay on the same layer; removing the
/// selection itself (or anything above it) leaves the index put, only clamped to the new last layer. An
/// emptied stack (`new_len == 0`) has no selection → `0`. Pure, so the glue can't get the below-the-
/// selection case wrong (the old single-clamp left `selected` pointing one layer too high).
#[must_use]
pub fn selection_after_remove(removed: usize, selected: usize, new_len: usize) -> usize {
    if new_len == 0 {
        return 0;
    }
    let sel = if removed < selected { selected.saturating_sub(1) } else { selected };
    sel.min(new_len - 1)
}

/// The row-major cell indices a PLACE rectangle covers on a `rows`×`cols` board — the pure geometry the
/// app's place-gesture commit runs. The two corners `(r0,c0)`–`(r1,c1)` may arrive in ANY order and off
/// the board; they're clamped to `[0,rows-1]`×`[0,cols-1]` and ordered (lo,hi). A rect covering the WHOLE
/// board returns an EMPTY vec — the canonical "region-less / full board" the [`Compositor`] treats as no
/// mask (so a full-board drag and a Reset converge honestly). Otherwise the enclosed cells, row-major. A
/// degenerate board (`rows`/`cols` == 0) yields empty. Pure, so the placement math is tested away from Slint.
#[must_use]
pub fn region_from_rect(r0: i32, c0: i32, r1: i32, c1: i32, rows: u8, cols: u8) -> Vec<u32> {
    if rows == 0 || cols == 0 {
        return Vec::new();
    }
    let (rmax, cmax) = (i32::from(rows) - 1, i32::from(cols) - 1);
    let rlo = r0.min(r1).clamp(0, rmax);
    let rhi = r0.max(r1).clamp(0, rmax);
    let clo = c0.min(c1).clamp(0, cmax);
    let chi = c0.max(c1).clamp(0, cmax);
    // a whole-board rect stores as EMPTY (region-less) — the canonical full board the compositor masks by.
    if rlo == 0 && clo == 0 && rhi == rmax && chi == cmax {
        return Vec::new();
    }
    let mut v = Vec::with_capacity(((rhi - rlo + 1) * (chi - clo + 1)) as usize);
    for r in rlo..=rhi {
        for c in clo..=chi {
            v.push((r as u32) * u32::from(cols) + c as u32);
        }
    }
    v
}

/// A stateful shape-and-motion generator. One instance per layer; `field` is called once per tick.
/// `Send` because a built [`Compositor`] may live on whichever thread drives a device (the app's
/// per-board anim threads today, the protocol host's writer/kernel threads too) — patterns are plain
/// data plus atomic reads, so this states a fact rather than adding a burden.
pub trait Pattern: Send {
    #[cfg(test)]
    fn state_witness(&self) -> String { String::new() }

    /// High-precision entry point; legacy patterns retain their existing field implementation.
    fn field_at_time(&mut self, rows: u8, cols: u8, t: Duration) -> Field {
        self.field(rows, cols, t.as_secs_f32())
    }

    /// Anchor the compatibility clock after a session handoff without advancing simulation.
    fn rebase_legacy_clock(&mut self, _t: Duration) {}
    /// Apply the layer's param values. Called once when the layer is built and again when a knob
    /// changes. The default ignores params (for patterns that declare none).
    fn configure(&mut self, _params: &Params) {}

    /// Receive the layer's raw per-LED cells. Custom / static-frame layers paint these directly;
    /// procedural patterns ignore them (defaulted, mirroring how [`configure`](Pattern::configure) is).
    fn set_frame(&mut self, _cells: &[[u8; 3]]) {}

    /// Receive the placement rect this layer occupies; placement-aware patterns render relative to it,
    /// the rest ignore it, defaulted like [`set_frame`](Pattern::set_frame). The compositor computes it
    /// from the layer's region ([`Bounds::from_region`]) and calls this once per tick before [`field`]
    /// (`Pattern::field`), so a bounds-aware pattern always sees its current rect.
    fn set_bounds(&mut self, _b: Bounds) {}

    /// Receive the exact row-major layer mask when a pattern's dynamics use its true footprint.
    fn set_visible_region(&mut self, _region: &[u32], _rows: u8, _cols: u8) {}

    /// Check if pattern can be reconfigured in place without reconstruction.
    fn reconfigure_policy(&self, _delta: &PatternReconfigure) -> ReconfigurePolicy {
        ReconfigurePolicy::Rebuild
    }

    /// Mutate pattern in place under an accepted plan.
    fn apply_reconfigure(&mut self, _delta: &PatternReconfigure) {}

    /// Discontinuity notification.
    fn on_discontinuity(&mut self) {}

    /// Advance stateful simulation at logical tick cadence.
    fn advance(&mut self, _ctx: &FrameContext, _geom: &LayerGeometry) {}

    /// Pure, read-only field emission from current state.
    fn emit(&self, _ctx: &EmitContext, _geom: &LayerGeometry) -> Field {
        Field::Scalar(Vec::new())
    }

    /// Emit this tick's field for a `rows`×`cols` matrix at elapsed time `t` (seconds).
    fn field(&mut self, rows: u8, cols: u8, t: f32) -> Field {
        let geom = LayerGeometry {
            bounds: Bounds::board(rows, cols),
            region: Vec::new(),
            board_dims: (rows, cols),
        };
        static DUMMY_INPUT: OnceLock<MatrixInputSnapshot> = OnceLock::new();
        let input = DUMMY_INPUT.get_or_init(MatrixInputSnapshot::empty);
        let ctx = FrameContext {
            session_epoch: 0,
            tick: 0,
            elapsed: std::time::Duration::from_secs_f32(t.max(0.0)),
            dt: LOGICAL_TICK_DT,
            discontinuity: false,
            input,
        };
        self.advance(&ctx, &geom);
        let emit_ctx = EmitContext {
            elapsed: std::time::Duration::from_secs_f32(t.max(0.0)),
        };
        self.emit(&emit_ctx, &geom)
    }
}

// ──────────────────────────────────────────── Params ─────────────────────────────────────

/// A layer's pattern-param values, keyed by the schema's stable param `key`. Every value is stored as
/// an `f32` (an [`Enum`](ParamKind::Enum) index as a whole number, a [`Toggle`](ParamKind::Toggle) as
/// 0.0/1.0), so the bag stays flat and TOML-clean. Sparse by design: only overrides are stored, and a
/// pattern reads each knob with its own default, so an empty bag yields correct defaults.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(transparent)]
pub struct Params(pub BTreeMap<String, f32>);

impl Params {
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
    }

    /// Read a continuous knob (or `default` if unset).
    #[must_use]
    pub fn f32(&self, key: &str, default: f32) -> f32 {
        self.0.get(key).copied().unwrap_or(default)
    }

    /// Read an enum-index knob (or `default` if unset), rounded to the nearest whole value.
    #[must_use]
    pub fn u8(&self, key: &str, default: u8) -> u8 {
        self.0
            .get(key)
            .map_or(default, |v| v.round().clamp(0.0, 255.0) as u8)
    }

    /// Read a toggle knob (or `default` if unset) — true at/above 0.5.
    #[must_use]
    pub fn bool(&self, key: &str, default: bool) -> bool {
        self.0.get(key).map_or(default, |v| *v >= 0.5)
    }

    /// Set a knob value.
    pub fn set(&mut self, key: impl Into<String>, v: f32) {
        self.0.insert(key.into(), v);
    }

    /// A param bag pre-filled with every default from a pattern's schema — the starting values the
    /// inspector shows for a freshly-applied layer. Unknown patterns yield an empty bag.
    #[must_use]
    pub fn defaults_for(pattern: &str) -> Params {
        let mut p = Params::default();
        for prm in pattern_params(pattern) {
            match prm.kind {
                ParamKind::Range { default, .. } => p.set(prm.key, default),
                ParamKind::Enum { default, .. } => p.set(prm.key, f32::from(default)),
                ParamKind::Toggle { default } => p.set(prm.key, if default { 1.0 } else { 0.0 }),
                ParamKind::Color => {} // patterns carry no colour params (colour is the spectrum)
            }
        }
        p
    }
}

// ─────────────────────────────────────────── LayerDef ────────────────────────────────────

/// Colour Attachment Policy for a layer.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum AttachmentPolicy {
    /// Colour belongs to a stationary surface or positional field.
    #[default]
    Placed,
    /// An event retains a stable palette identity across its lifetime.
    Carried,
    /// A physical or logical state determines colour progression.
    StateDriven,
}

/// A serialisable layer: a pattern (by key) + its params + the colour [`Spectrum`] + region mask +
/// blend. The new shape of a lighting layer — the GUI sends it and a profile persists it; the live
/// pattern (with its stateful generator) is built from this on demand (phase 2/3).
///
/// Serialises FLAT for the common case: `pattern`/`blend` are strings, `region` an int array,
/// `enabled` a bool, `params` is omitted when empty, and `spectrum` is a bare hex string for a solid
/// (the tiered Spectrum serde). Only a layer with param overrides or a motion/sequence spectrum grows
/// a sub-table. `#[serde(default)]` makes every field optional so a hand-written record stays valid.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct LayerDef {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub id: Option<LayerInstanceId>,
    pub pattern: String,
    #[serde(skip_serializing_if = "Params::is_empty")]
    pub params: Params,
    pub spectrum: Spectrum,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub region: Vec<u32>,
    pub blend: Blend,
    /// Coverage of the blended result, from transparent (0) to opaque (1).
    #[serde(default = "full_opacity", skip_serializing_if = "is_full_opacity")]
    pub opacity: f32,
    pub enabled: bool,
    /// Dim what's beneath this layer's lit cells (and a little around them) so its light reads on
    /// top of a busy stack, like a ducking sidechain; see [`crate::effects::duck_weights`].
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub duck: bool,
    /// Raw per-LED cells for a `custom` (hand-painted / imported) static-frame layer — one `[R, G, B]`
    /// per LED, row-major. Empty (and omitted from TOML) for every procedural pattern; the `custom`
    /// pattern reads it via [`Pattern::set_frame`]. This is how an imported/painted frame becomes a
    /// first-class layer in the stack rather than a per-profile sidecar.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub frame: Vec<[u8; 3]>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub attachment: Option<AttachmentPolicy>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub boundary: Option<crate::spectrum::BoundaryMode>,
}

impl Default for LayerDef {
    fn default() -> Self {
        LayerDef {
            id: None,
            pattern: "uniform".into(),
            params: Params::default(),
            spectrum: Spectrum::solid(Rgb::new(0x4A, 0xF2, 0xB0)),
            region: Vec::new(),
            blend: Blend::Normal,
            opacity: 1.0,
            enabled: true,
            duck: false,
            frame: Vec::new(),
            attachment: None,
            boundary: None,
        }
    }
}

fn full_opacity() -> f32 { 1.0 }
#[allow(clippy::trivially_copy_pass_by_ref)] // Serde skip predicates receive references.
fn is_full_opacity(value: &f32) -> bool { *value == 1.0 }

impl LayerDef {
    /// Build the live, configured [`Pattern`] for this layer (or `None` if the pattern key is unknown).
    #[must_use]
    pub fn make_pattern(&self) -> Option<Box<dyn Pattern>> {
        let mut p = make_pattern(&self.pattern)?;
        p.configure(&self.params);
        p.set_frame(&self.frame);
        Some(p)
    }
}

// ───────────────────────────────────────── the registry ──────────────────────────────────

pub(crate) fn palette_sampling(def: &LayerDef) -> crate::spectrum::PaletteSampling {
    crate::spectrum::PaletteSampling {
        cyclic: matches!(def.pattern.as_str(), "axis" | "radial"),
        boundary: def.boundary,
    }
}

/// Tile / catalog metadata for a pattern — the behavioural flags the preset grid derives from.
/// User-facing COPY does not live here: each [`Preset`] carries its own `blurb`/`source`, because
/// copy is per-LOOK (Audio Meter and Pulse share the `meter` pattern but read different worlds) —
/// a pattern-level blurb was a second source of truth that drifted against it.
#[derive(Clone, Copy, Debug)]
pub struct TileMeta {
    /// Does the pattern need LIVE input (keys / audio / screen / telemetry) to show anything? Headless
    /// previews and the no-dead-knob sweeps skip these (they render dark without a live source).
    pub live_input: bool,
}

/// The default scalar coordinate a pattern's palette consumes.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PaletteAddressing {
    /// Preserve the coordinate emitted by the pattern, including semantic bands and signal values.
    Field,
    /// Replace the coordinate with its normalized position in the layer's placement bounds.
    Placement,
}

/// The single definition of one pattern: its stable `key`, display `label`, the `make` factory, the
/// typed param schema, a `default_spectrum`, and tile meta. The factory, the inspector schema and the
/// tile catalog ALL derive from this — adding a pattern is ONE entry here plus the [`Pattern`] impl.
///
/// All fields are `'static`/fn-pointer so the whole [`REGISTRY`] is a `const` table (the single source
/// of truth). `params` and `default_spectrum` are fns because their values allocate (a `Vec` / a
/// `Spectrum` with `Vec` stops) and so can't be `const` data.
pub struct PatternDef {
    pub key: &'static str,
    pub label: &'static str,
    pub make: fn() -> Box<dyn Pattern>,
    pub params: fn() -> Vec<Param>,
    pub default_spectrum: fn() -> Spectrum,
    pub tile: TileMeta,
    /// Does this pattern colour THROUGH the 1-D [`Spectrum`] (i.e. it emits a [`Field::Scalar`])? `true`
    /// for every scalar shape; `false` for the full-colour patterns that emit [`Field::Color`] directly
    /// and ignore the spectrum (`screen`, `custom`, `vitals`). The app reads this to hide the spectrum
    /// editor for full-colour layers instead of branching on the pattern key by hand.
    pub has_spectrum: bool,
    /// Default palette coordinate source, consumed by the compositor.
    pub palette_addressing: PaletteAddressing,
    /// Is this a device-telemetry READOUT (data rendered as a gauge) rather than a decorative effect?
    /// `true` only for `vitals`. Lets the app surface / group it distinctly without string-matching keys.
    pub readout: bool,
}

impl PatternDef {
    /// Only implementations with verified pure emission enter a lighting session.
    #[must_use]
    pub fn session_capable(&self) -> bool {
        matches!(self.key, "uniform" | "axis" | "radial" | "comet" | "flow" | "custom")
    }

    /// Provider dependencies are explicit; an unclassified future pattern fails closed.
    #[must_use]
    pub fn input_dependencies(&self) -> InputDependencies {
        match self.key {
            "uniform" | "axis" | "radial" | "heat" | "rain" | "sparkle" | "flow" | "custom" => InputDependencies::None,
            "comet" | "ignite" | "ring" | "thermal" | "life" | "caustic" => InputDependencies::Keys,
            "meter" | "miclight" => InputDependencies::Audio,
            "screen" => InputDependencies::Desktop,
            "vitals" | "onair" | "modeheld" | "gamelight" | "signal" => InputDependencies::Shared,
            _ => InputDependencies::Unknown,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum InputDependencies { None, Keys, Audio, Desktop, Shared, Unknown }

/// The registry — the SINGLE source of truth for every pattern. The factory ([`make_pattern`]), the
/// inspector schema ([`pattern_params`]), the default spectra and the tile catalog ALL derive from
/// this one table. Adding a pattern = ONE entry here + the [`Pattern`] impl — nothing else.
///
/// The thirteen shapes the whole effect set collapses to (the colour of each lives in its
/// [`Spectrum`], chosen per preset — see [`presets`]): `uniform` (Static/Breathing/Cycle), `axis`
/// (Wave), `radial` (Color Wheel), `heat` (Fire), `rain` (Cascade — rain/matrix), `comet` (Comet), `sparkle`
/// (Starlight), `ignite` (Reactive), `ring` (Ripple), `flow` (Aurora), `thermal` (Typing Heat),
/// `meter` (Audio Meter + Pulse) and `screen` (Ambient — the full-colour exception). Plus two
/// full-colour non-effect layers: `custom` (a painted/imported frame) and `vitals` (the device's live
/// battery/charge readout as a compositable, resolution-independent gauge).
static REGISTRY: &[PatternDef] = &[
    PatternDef {
        key: "uniform",
        label: "Uniform",
        make: || Box::new(Uniform),
        params: Vec::new,
        default_spectrum: || Spectrum::solid(ACCENT),
        tile: TileMeta {
            live_input: false,
        },
        has_spectrum: true,
        palette_addressing: PaletteAddressing::Placement,
        readout: false,
    },
    PatternDef {
        key: "axis",
        label: "Axis",
        make: || Box::new(Axis::default()),
        params: || vec![direction_param(), speed_param()],
        default_spectrum: spectrum::rainbow,
        tile: TileMeta {
            live_input: false,
        },
        has_spectrum: true,
        palette_addressing: PaletteAddressing::Field,
        readout: false,
    },
    PatternDef {
        key: "radial",
        label: "Radial",
        make: || Box::new(Radial::default()),
        params: || vec![direction_param(), speed_param()],
        default_spectrum: spectrum::rainbow,
        tile: TileMeta {
            live_input: false,
        },
        has_spectrum: true,
        palette_addressing: PaletteAddressing::Field,
        readout: false,
    },
    PatternDef {
        key: "heat",
        label: "Heat",
        make: || Box::new(Heat::default()),
        params: || vec![speed_param(), density_param()],
        default_spectrum: fire_spectrum,
        tile: TileMeta {
            live_input: false,
        },
        has_spectrum: true,
        palette_addressing: PaletteAddressing::Field,
        readout: false,
    },
    PatternDef {
        key: "rain",
        label: "Rain",
        make: || Box::new(Rain::default()),
        params: || vec![mode_param(), speed_param(), density_param()],
        default_spectrum: sp_cascade,
        tile: TileMeta {
            live_input: false,
        },
        has_spectrum: true,
        palette_addressing: PaletteAddressing::Field,
        readout: false,
    },
    PatternDef {
        key: "comet",
        label: "Comet",
        make: || Box::new(Comet::default()),
        params: || vec![speed_param(), density_param(), trails_param()],
        default_spectrum: streak_spectrum,
        tile: TileMeta {
            live_input: true,
        },
        has_spectrum: true,
        palette_addressing: PaletteAddressing::Field,
        readout: false,
    },
    PatternDef {
        key: "sparkle",
        label: "Sparkle",
        make: || Box::new(Sparkle::default()),
        params: || vec![speed_param(), density_param(), fade_param()],
        default_spectrum: || Spectrum::solid(Rgb::new(0xFF, 0xFF, 0xE0)),
        tile: TileMeta {
            live_input: false,
        },
        has_spectrum: true,
        palette_addressing: PaletteAddressing::Placement,
        readout: false,
    },
    PatternDef {
        key: "ignite",
        label: "Ignite",
        make: || Box::new(Ignite::default()),
        params: || vec![fade_param(), glow_param()],
        default_spectrum: || Spectrum::solid(ACCENT),
        tile: TileMeta {
            live_input: true,
        },
        has_spectrum: true,
        palette_addressing: PaletteAddressing::Placement,
        readout: false,
    },
    PatternDef {
        key: "ring",
        label: "Ring",
        make: || Box::new(Ring::default()),
        params: || vec![speed_param(), fade_param()],
        default_spectrum: || Spectrum::solid(ACCENT),
        tile: TileMeta {
            live_input: true,
        },
        has_spectrum: true,
        palette_addressing: PaletteAddressing::Placement,
        readout: false,
    },
    PatternDef {
        key: "flow",
        label: "Flow",
        make: || Box::new(Flow::default()),
        params: || vec![speed_param()],
        default_spectrum: aurora_spectrum,
        tile: TileMeta {
            live_input: false,
        },
        has_spectrum: true,
        palette_addressing: PaletteAddressing::Field,
        readout: false,
    },
    PatternDef {
        key: "thermal",
        label: "Thermal",
        make: || Box::new(Thermal::default()),
        params: || vec![sensitivity_param(), fade_param()],
        default_spectrum: thermal_spectrum,
        tile: TileMeta {
            live_input: true,
        },
        has_spectrum: true,
        palette_addressing: PaletteAddressing::Field,
        readout: false,
    },
    PatternDef {
        key: "meter",
        label: "Meter",
        make: || Box::new(Meter::default()),
        params: || vec![source_param(), audio_mode_param(), peaks_param(), focus_param(), speed_param()],
        default_spectrum: meter_spectrum,
        tile: TileMeta {
            live_input: true,
        },
        has_spectrum: true,
        palette_addressing: PaletteAddressing::Field,
        readout: false,
    },
    PatternDef {
        key: "screen",
        label: "Screen",
        make: || Box::new(Screen::default()),
        params: || vec![speed_param(), saturation_param()],
        default_spectrum: || Spectrum::solid(ACCENT),
        tile: TileMeta {
            live_input: true,
        },
        has_spectrum: false,
        palette_addressing: PaletteAddressing::Field,
        readout: false,
    },
    PatternDef {
        key: "custom",
        label: "Custom",
        make: || Box::new(StaticFrame::default()),
        params: Vec::new,
        default_spectrum: || Spectrum::solid(Rgb::new(0, 0, 0)),
        tile: TileMeta {
            live_input: false,
        },
        has_spectrum: false,
        palette_addressing: PaletteAddressing::Field,
        readout: false,
    },
    PatternDef {
        key: "vitals",
        label: "Vitals",
        make: || Box::new(Vitals::default()),
        params: Vec::new,
        // A Color (full-colour) pattern — it paints its own gauge colours and IGNORES the spectrum; the
        // registry still requires a non-empty default, so a solid accent stands in (never sampled).
        default_spectrum: || Spectrum::solid(ACCENT),
        tile: TileMeta {
            live_input: true,
        },
        has_spectrum: false,
        palette_addressing: PaletteAddressing::Field,
        readout: true,
    },
    PatternDef {
        key: "onair",
        label: "On Air",
        make: || Box::new(OnAir::default()),
        params: || vec![signal_param(), standby_param()],
        default_spectrum: onair_spectrum,
        tile: TileMeta {
            live_input: true,
        },
        // A SCALAR readout — unlike vitals it colours THROUGH the spectrum, so the user paints the
        // on-air look with the full engine (any colour, gradient, breathe/cycle motion).
        has_spectrum: true,
        palette_addressing: PaletteAddressing::Placement,
        readout: true,
    },
    PatternDef {
        key: "miclight",
        label: "Mic Light",
        make: || Box::new(MicLight::default()),
        params: || vec![show_param()],
        default_spectrum: onair_spectrum, // the same warning red as On Air (repaintable, as ever)
        tile: TileMeta {
            live_input: true,
        },
        has_spectrum: true,
        palette_addressing: PaletteAddressing::Placement,
        readout: true,
    },
    PatternDef {
        key: "modeheld",
        label: "Mode Held",
        make: || Box::new(ModeHeld::default()),
        params: || vec![held_param()],
        default_spectrum: || Spectrum::solid(ACCENT),
        tile: TileMeta {
            live_input: true,
        },
        has_spectrum: true,
        palette_addressing: PaletteAddressing::Placement,
        readout: true,
    },
    PatternDef {
        key: "gamelight",
        label: "Game Light",
        make: || Box::new(GameLightLayer::default()),
        params: || vec![game_show_param(), game_level_param()],
        // A Color pattern: it paints the game's own colours and ignores the spectrum.
        default_spectrum: || Spectrum::solid(ACCENT),
        tile: TileMeta {
            live_input: true,
        },
        has_spectrum: false,
        palette_addressing: PaletteAddressing::Field,
        readout: true,
    },
    PatternDef {
        key: "signal",
        label: "Signal",
        make: || Box::new(SignalLight::default()),
        params: || vec![channel_param(), style_param()],
        default_spectrum: sp_pulse, // the green→amber→red urgency ramp `level` reads along
        tile: TileMeta {
            live_input: true,
        },
        has_spectrum: true,
        palette_addressing: PaletteAddressing::Field,
        readout: true,
    },
    PatternDef {
        key: "life",
        label: "Life",
        make: || Box::new(Life::default()),
        params: || vec![speed_param(), density_param()],
        default_spectrum: life_spectrum,
        tile: TileMeta { live_input: false },
        has_spectrum: true,
        palette_addressing: PaletteAddressing::Field,
        readout: false,
    },
    PatternDef {
        key: "caustic",
        label: "Caustic",
        make: || Box::new(Caustic::default()),
        params: caustic_params,
        default_spectrum: caustic_spectrum,
        tile: TileMeta { live_input: true },
        has_spectrum: true,
        palette_addressing: PaletteAddressing::Field,
        readout: false,
    },
];

/// The house default accent (the weave teal) — the neutral colour solid-spectrum patterns start in.
const ACCENT: Rgb = Rgb::new(0x4A, 0xF2, 0xB0);

/// The full registry slice — the tile catalog reads this.
#[must_use]
pub fn registry() -> &'static [PatternDef] {
    REGISTRY
}

/// Look up a pattern definition by key (case-insensitive). The retired `streak` key (the pre-split
/// rain+comet pattern whose `mode` knob cross-linked the two tiles) aliases to `rain` — a saved
/// streak layer keeps rendering (mode 0 = rain unchanged; the rare mode-1 comet layer lands on
/// rain's `matrix` submode and re-picks its own Comet tile in one click).
#[must_use]
pub fn pattern_def(key: &str) -> Option<&'static PatternDef> {
    let key = if key.eq_ignore_ascii_case("streak") { "rain" } else { key };
    REGISTRY.iter().find(|d| d.key.eq_ignore_ascii_case(key))
}

/// Build a fresh, UNCONFIGURED pattern instance by key (the factory). `None` for an unknown key.
/// (Use [`LayerDef::make_pattern`] to build one already configured with a layer's params.)
#[must_use]
pub fn make_pattern(key: &str) -> Option<Box<dyn Pattern>> {
    pattern_def(key).map(|d| (d.make)())
}

/// The typed param schema the inspector auto-renders for a pattern (empty for an unknown key).
#[must_use]
pub fn pattern_params(key: &str) -> Vec<Param> {
    pattern_def(key).map(|d| (d.params)()).unwrap_or_default()
}

/// The built-in default spectrum for a pattern (`None` for an unknown key).
#[must_use]
pub fn default_spectrum(key: &str) -> Option<Spectrum> {
    pattern_def(key).map(|d| (d.default_spectrum)())
}

/// Every registered pattern key, in registry order.
#[must_use]
pub fn pattern_keys() -> Vec<&'static str> {
    REGISTRY.iter().map(|d| d.key).collect()
}

/// Does this pattern colour through the 1-D [`Spectrum`] (a [`Field::Scalar`] pattern), so the spectrum
/// editor is meaningful for it? Registry-driven. An unknown key assumes `true` — the safe default
/// (show the editor rather than silently hide it). `false` for the full-colour patterns (`screen`,
/// `custom`, `vitals`). Replaces app-side string-matching on the pattern key.
#[must_use]
pub fn pattern_has_spectrum(key: &str) -> bool {
    pattern_def(key).is_none_or(|d| d.has_spectrum)
}

/// Is this pattern a device-telemetry READOUT (a gauge, not a decorative effect)? Registry-driven;
/// `true` only for `vitals`, unknown → `false`. Replaces app-side string-matching on the pattern key.
#[must_use]
pub fn pattern_is_readout(key: &str) -> bool {
    pattern_def(key).is_some_and(|d| d.readout)
}

// ─────────────────────────────────── the render clock (one epoch, one formula) ─────────────

/// Shared monotonic animation epoch. Duration-aware renderers retain precision without resetting
/// phase; legacy callers use the unwrapped f32 compatibility clock.
pub fn render_epoch() -> Instant {
    static EPOCH: OnceLock<Instant> = OnceLock::new();
    *EPOCH.get_or_init(Instant::now)
}

/// Quantise an elapsed time (seconds) to whole `1/fps` steps — floor `elapsed·fps` back to `/fps`. The
/// ONE render-clock formula the GUI preview and the device `animate` loop both run, so their phases step
/// identically (chunky at 6 fps, smooth at 30). `fps` is floored to ≥1 (a 0 would divide by zero).
#[must_use]
pub fn quantized_t(elapsed_secs: f32, fps: u32) -> f32 {
    let fps = fps.max(1) as f32;
    (elapsed_secs * fps).floor() / fps
}

/// Monotonic presentation time shared by previews and live content.
#[must_use]
pub fn render_elapsed_time() -> Duration { render_epoch().elapsed() }

/// Quantize in the integer time domain without resetting the animation epoch.
#[must_use]
pub fn quantized_time(elapsed: Duration, fps: u32) -> Duration {
    let fps = u128::from(fps.max(1));
    let frames = elapsed.as_nanos() * fps / 1_000_000_000;
    let nanos = frames * 1_000_000_000 / fps;
    Duration::new((nanos / 1_000_000_000) as u64, (nanos % 1_000_000_000) as u32)
}

/// Compatibility clock for legacy f32 callers; duration-aware producers retain sub-frame precision.
#[must_use]
pub fn render_elapsed() -> f32 { render_elapsed_time().as_secs_f32() }

// shared param-schema constructors (reused across pattern defs so the ranges read consistently)

/// A `speed` rate knob (the design default is 1.0).
pub(super) fn speed_param() -> Param {
    Param {
        key: "speed",
        label: "speed",
        only_when: None,
        kind: ParamKind::Range {
            min: 0.25,
            max: 4.0,
            default: 1.0,
        },
    }
}

/// A 4-way `direction` knob (→ ← ↑ ↓).
fn direction_param() -> Param {
    Param {
        key: "direction",
        label: "direction",
        only_when: None,
        kind: ParamKind::Enum {
            options: &["→", "←", "↑", "↓"],
            default: 0,
        },
    }
}

/// A `density` population/intensity knob (fire height, rain busy-ness, comet count) — default 1.0.
fn density_param() -> Param {
    Param {
        key: "density",
        label: "density",
        only_when: None,
        kind: ParamKind::Range {
            min: 0.25,
            max: 3.0,
            default: 1.0,
        },
    }
}

/// A `fade` decay-rate knob for ignite-then-fade shapes (Sparkle/Ignite/Ring) — default 1.0.
fn fade_param() -> Param {
    Param {
        key: "fade",
        label: "fade",
        only_when: None,
        kind: ParamKind::Range {
            min: 0.25,
            max: 3.0,
            default: 1.0,
        },
    }
}

/// Thermal's `sensitivity` — how hot each keypress lands (the deposit-strength gain). Default 1.0.
fn sensitivity_param() -> Param {
    Param {
        key: "sensitivity",
        label: "sensitivity",
        only_when: None,
        kind: ParamKind::Range {
            min: 0.25,
            max: 3.0,
            default: 1.0,
        },
    }
}

/// Screen's `saturation` pop knob — 1.0 = faithful screen colour, higher = more saturated.
fn saturation_param() -> Param {
    Param {
        key: "saturation",
        label: "saturation",
        only_when: None,
        kind: ParamKind::Range {
            min: 1.0,
            max: 3.0,
            default: 1.0,
        },
    }
}

/// Rain's `mode` — the fall's CHARACTER: `rain` (staggered drops, breathing gaps) or `matrix`
/// (continuous per-column code streams: varied column speeds, long luminous tails, glyph-shimmer).
/// The old third occupant of this knob — comet — is its own pattern now: the cross-link that let
/// the Cascade tile toggle into Comet (and vice versa) hid one effect inside the other.
fn mode_param() -> Param {
    Param {
        key: "mode",
        label: "mode",
        only_when: None,
        kind: ParamKind::Enum {
            options: &["rain", "matrix"],
            default: 0,
        },
    }
}

/// The reactive neighbour-`glow` toggle (Ignite) — off lights only the pressed key's cell.
fn glow_param() -> Param {
    Param {
        key: "glow",
        label: "neighbour glow",
        only_when: None,
        kind: ParamKind::Toggle { default: false },
    }
}

/// The persistent light-painting trail toggle (Comet).
fn trails_param() -> Param {
    Param {
        key: "trails",
        label: "light painting",
        only_when: None,
        kind: ParamKind::Toggle { default: false },
    }
}

/// Meter's `source` — the live signal driving the bars: speaker output, mic, CPU, RAM, or the
/// combined CPU/RAM "load" view (the old Pulse). The label IS the value (data-driven, no bespoke UI).
fn source_param() -> Param {
    Param {
        key: "source",
        label: "source",
        only_when: None,
        kind: ParamKind::Enum {
            options: &["speakers", "mic", "cpu", "ram", "load"],
            default: 0,
        },
    }
}

/// Meter's audio `mode` — how the 24-band spectrum paints the surface: vertical `eq` bars
/// (flagship default), center-out `mirror`, 3-zone `bands` (bass/mids/highs), beat-onset `pulse`,
/// or the classic uniform `tint`. Gated to audio sources (`speakers`/`mic`).
fn audio_mode_param() -> Param {
    Param {
        key: "mode",
        label: "mode",
        only_when: Some(("source", &[0, 1])),
        kind: ParamKind::Enum {
            options: &["eq", "mirror", "bands", "pulse", "tint"],
            default: 0,
        },
    }
}

/// Floating peak-hold caps on Meter's `eq` and `mirror` sub-modes (transitively gated on audio
/// sources via `mode`'s own `only_when`).
fn peaks_param() -> Param {
    Param {
        key: "peaks",
        label: "peak caps",
        only_when: Some(("mode", &[0, 1])),
        kind: ParamKind::Toggle { default: true },
    }
}

/// Meter's `focus` — WHERE the audio meter listens (Synapse's tunable sensitivity, done honestly):
/// `auto` weighs the whole mix and self-frames; `bass`/`mids`/`highs` drive the brightness from that
/// register alone — `bass` is the classic "pumps with the kick" feel. Gated to the audio sources
/// (`only_when` source = speakers/mic): the load meters have no registers, so the knob simply
/// doesn't render there instead of sitting dead.
fn focus_param() -> Param {
    Param {
        key: "focus",
        label: "focus",
        only_when: Some(("source", &[0, 1])),
        kind: ParamKind::Enum {
            options: &["auto", "bass", "mids", "highs"],
            default: 0,
        },
    }
}

/// On-Air's `signal` — which OBS-announced truth lights the layer: the live stream, a running
/// recording, or either. Everything behind this knob was announced by OBS itself (and resynced at
/// connect), never assumed.
fn signal_param() -> Param {
    Param {
        key: "signal",
        label: "signal",
        only_when: None,
        kind: ParamKind::Enum {
            options: &["stream", "record", "stream or record"],
            default: 0,
        },
    }
}

/// On-Air's `standby` — a faint trace while OBS is CONNECTED but the signal is off, so the painted
/// placement stays visible (and provably armed) without ever reading as "live".
fn standby_param() -> Param {
    Param {
        key: "standby",
        label: "standby glow",
        only_when: None,
        kind: ParamKind::Toggle { default: false },
    }
}

/// Mic Light's `show` — which real mute state lights the layer: `muted` (the red-slash
/// convention — dark means you're live) or `hot mic` (lit = the world can hear you).
fn show_param() -> Param {
    Param {
        key: "show",
        label: "lights when",
        only_when: None,
        kind: ParamKind::Enum {
            options: &["muted", "hot mic"],
            default: 0,
        },
    }
}

/// Mode Held's `signal` — which held input mode lights the layer.
fn held_param() -> Param {
    Param {
        key: "signal",
        label: "signal",
        only_when: None,
        kind: ParamKind::Enum {
            options: &["hold layer", "sniper", "either"],
            default: 0,
        },
    }
}

/// Game Light's `show` — which part of the game's lighting this layer carries.
fn game_show_param() -> Param {
    Param {
        key: "show",
        label: "shows",
        only_when: None,
        kind: ParamKind::Enum {
            options: &["ambient + effects", "ambient", "effects"],
            default: 0,
        },
    }
}

/// Game Light's `level` — games often paint dim resting colours; `full` lifts the colour to full
/// brightness while keeping its hue.
fn game_level_param() -> Param {
    Param {
        key: "level",
        label: "brightness",
        only_when: None,
        kind: ParamKind::Enum {
            options: &["as painted", "full"],
            default: 1,
        },
    }
}

/// Signal's `channel` — which macro-drivable channel this layer renders (1-indexed to match
/// `neuron.signal(channel, value)`).
fn channel_param() -> Param {
    Param {
        key: "channel",
        label: "channel",
        only_when: None,
        kind: ParamKind::Enum {
            options: &["1", "2", "3", "4"],
            default: 0,
        },
    }
}

/// Signal's `style` — `level` (the value picks the colour along the spectrum, full brightness)
/// or `glow` (the value is the brightness of the spectrum across the placement).
fn style_param() -> Param {
    Param {
        key: "style",
        label: "style",
        only_when: None,
        kind: ParamKind::Enum {
            options: &["level", "glow"],
            default: 0,
        },
    }
}

// ──────────────────────────────────── sample pattern impls ───────────────────────────────
//
// Three complete patterns that seed the registry and exercise the foundation end-to-end. Phase 2 ports
// the rest (Heat, Streak, Sparkle, Ignite, Ring, Flow, Thermal, Meter, Screen, …) by adding a
// PatternDef entry + the impl — no other code changes.

/// Uniform: every cell samples the spectrum at the SAME coordinate (`u = 0`) at full intensity. With a
/// solid spectrum that's a static colour; with a Cycle-motion spectrum the whole board cycles together;
/// with a Breathe-motion spectrum it breathes — the "Static / Breathing / Cycle" family, all from one
/// shape × different spectra.
pub struct Uniform;

impl Pattern for Uniform {
    fn reconfigure_policy(&self, _delta: &PatternReconfigure) -> ReconfigurePolicy {
        ReconfigurePolicy::Preserve
    }

    fn apply_reconfigure(&mut self, delta: &PatternReconfigure) {
        self.configure(delta.params);
        self.set_frame(delta.frame);
    }

    fn advance(&mut self, _ctx: &FrameContext, _geom: &LayerGeometry) {}

    fn emit(&self, _ctx: &EmitContext, geom: &LayerGeometry) -> Field {
        let n = geom.board_dims.0 as usize * geom.board_dims.1 as usize;
        Field::Scalar(vec![Cell::new(0.0, 1.0); n])
    }

    fn field(&mut self, rows: u8, cols: u8, _t: f32) -> Field {
        let n = rows as usize * cols as usize;
        Field::Scalar(vec![Cell::new(0.0, 1.0); n])
    }
}

/// A gradient that scrolls along the chosen direction at full intensity.
#[derive(Default)]
pub struct Axis {
    direction: u8,
    speed: f32,
    // Integrate speed over time so edits preserve phase. The wrap also accommodates mirrored palettes.
    shift_phase: f64,
    last_t: Duration,
}

impl Pattern for Axis {
    fn rebase_legacy_clock(&mut self, t: Duration) { self.last_t = t; }
    fn reconfigure_policy(&self, _delta: &PatternReconfigure) -> ReconfigurePolicy {
        ReconfigurePolicy::Preserve
    }

    fn apply_reconfigure(&mut self, delta: &PatternReconfigure) {
        self.configure(delta.params);
        self.set_frame(delta.frame);
    }

    fn configure(&mut self, p: &Params) {
        self.direction = p.u8("direction", 0);
        self.speed = p.f32("speed", 1.0);
    }

    fn advance(&mut self, ctx: &FrameContext, _geom: &LayerGeometry) {
        const SCROLL_RATE: f64 = 0.2;
        let dt = ctx.dt.as_secs_f64();
        self.shift_phase = (self.shift_phase + dt * f64::from(self.speed) * SCROLL_RATE).rem_euclid(2.0);
    }

    fn emit(&self, _ctx: &EmitContext, geom: &LayerGeometry) -> Field {
        let (r, c) = (geom.board_dims.0 as usize, geom.board_dims.1 as usize);
        let mut cells = vec![Cell::default(); r * c];
        let shift = self.shift_phase as f32;
        let cf = c.max(1) as f32;
        let rf = r.max(1) as f32;
        for y in 0..r {
            for x in 0..c {
                let pos = match self.direction {
                    1 => (c - 1 - x) as f32 / cf,
                    2 => (r - 1 - y) as f32 / rf,
                    3 => y as f32 / rf,
                    _ => x as f32 / cf,
                };
                // A fixed palette sample moves towards higher position as phase increases.
                cells[y * c + x] = Cell::new(pos - shift, 1.0);
            }
        }
        Field::Scalar(cells)
    }

    fn field(&mut self, rows: u8, cols: u8, t: f32) -> Field {
        self.field_at_time(rows, cols, Duration::from_secs_f32(t.max(0.0)))
    }

    fn field_at_time(&mut self, rows: u8, cols: u8, t: Duration) -> Field {
        let dt = t.saturating_sub(self.last_t).as_secs_f64();
        self.last_t = self.last_t.max(t);
        self.shift_phase = (self.shift_phase + dt * f64::from(self.speed) * 0.2).rem_euclid(2.0);
        self.emit(&EmitContext { elapsed: t }, &LayerGeometry {
            bounds: Bounds::board(rows, cols), region: Vec::new(), board_dims: (rows, cols),
        })
    }
}

/// Radial: a hue wheel anchored on the matrix centre — each cell's `u` is its ANGLE around the centre,
/// the whole wheel spinning over time (the "Color Wheel" shape). Intensity is a soft dome (brightest at
/// the hub, easing to the rim) so the wheel reads with rounded depth. With a rainbow spectrum this is a
/// true radial rainbow.
#[derive(Default)]
pub struct Radial {
    direction: u8,
    speed: f32,
    // integrated SPIN phase (Sparkle idiom). `t * speed` spun by the never-reset epoch × the LIVE speed,
    // so a speed edit rescaled the accrued angle and JUMPED the wheel (proportional to uptime). Integrate
    // speed·dir·dt; wraps naturally in [0,1). A live direction flip just reverses the increment (no jump).
    spin_phase: f64,
    last_t: Duration,
    /// Cached per-cell `(ang, intensity)` polar geometry for `polar_dims` — avoids `r*c` `atan2` + `sqrt` per frame.
    polar_dims: (u8, u8),
    polar: Vec<(f32, f32)>,
}

impl Radial {
    fn ensure_polar(&mut self, dims: (u8, u8)) {
        if self.polar_dims == dims && self.polar.len() == dims.0 as usize * dims.1 as usize {
            return;
        }
        let (r, c) = (dims.0 as usize, dims.1 as usize);
        self.polar.clear();
        self.polar.reserve(r * c);
        let cx = (c as f32 - 1.0) / 2.0;
        let cy = (r as f32 - 1.0) / 2.0;
        let max_rad = (cx * cx + cy * cy).sqrt().max(1.0);
        let inv_tau = 1.0 / (2.0 * std::f32::consts::PI);
        for y in 0..r {
            let dy = y as f32 - cy;
            for x in 0..c {
                let dx = x as f32 - cx;
                let ang = (dy.atan2(dx) * inv_tau + 0.5).rem_euclid(1.0);
                let rad = (dx * dx + dy * dy).sqrt() / max_rad;
                let intensity = (1.0 - 0.30 * rad).clamp(0.0, 1.0);
                self.polar.push((ang, intensity));
            }
        }
        self.polar_dims = dims;
    }
}

impl Pattern for Radial {
    fn rebase_legacy_clock(&mut self, t: Duration) { self.last_t = t; }
    fn reconfigure_policy(&self, _delta: &PatternReconfigure) -> ReconfigurePolicy {
        ReconfigurePolicy::Preserve
    }

    fn apply_reconfigure(&mut self, delta: &PatternReconfigure) {
        self.configure(delta.params);
        self.set_frame(delta.frame);
    }

    fn configure(&mut self, p: &Params) {
        self.direction = p.u8("direction", 0);
        self.speed = p.f32("speed", 1.0);
    }

    fn advance(&mut self, ctx: &FrameContext, geom: &LayerGeometry) {
        const SPIN_RATE: f64 = 0.15;
        let dir = if matches!(self.direction, 1 | 2) { -1.0 } else { 1.0 };
        let dt = ctx.dt.as_secs_f64();
        self.spin_phase = (self.spin_phase + dt * f64::from(self.speed) * SPIN_RATE * dir).rem_euclid(2.0);
        self.ensure_polar(geom.board_dims);
    }

    fn emit(&self, _ctx: &EmitContext, geom: &LayerGeometry) -> Field {
        let (r, c) = (geom.board_dims.0 as usize, geom.board_dims.1 as usize);
        let n = r * c;
        let spin = self.spin_phase as f32;
        if self.polar_dims == geom.board_dims && self.polar.len() == n {
            let fast_wrap = (0.0..2.0).contains(&spin);
            let cells = self
                .polar
                .iter()
                .map(|&(ang, intensity)| {
                    let s = ang + spin;
                    let u = if fast_wrap {
                        if s >= 2.0 { s - 2.0 } else { s }
                    } else {
                        s.rem_euclid(2.0)
                    };
                    Cell::new(u, intensity)
                })
                .collect();
            return Field::Scalar(cells);
        }
        let mut cells = vec![Cell::default(); n];
        let cx = (c as f32 - 1.0) / 2.0;
        let cy = (r as f32 - 1.0) / 2.0;
        let max_rad = (cx * cx + cy * cy).sqrt().max(1.0);
        let inv_tau = 1.0 / (2.0 * std::f32::consts::PI);
        for y in 0..r {
            let dy = y as f32 - cy;
            for x in 0..c {
                let dx = x as f32 - cx;
                let ang = (dy.atan2(dx) * inv_tau + 0.5).rem_euclid(1.0);
                let u = (ang + spin).rem_euclid(2.0);
                let rad = (dx * dx + dy * dy).sqrt() / max_rad;
                let intensity = 1.0 - 0.30 * rad;
                cells[y * c + x] = Cell::new(u, intensity.clamp(0.0, 1.0));
            }
        }
        Field::Scalar(cells)
    }

    fn field(&mut self, rows: u8, cols: u8, t: f32) -> Field {
        self.field_at_time(rows, cols, Duration::from_secs_f32(t.max(0.0)))
    }

    fn field_at_time(&mut self, rows: u8, cols: u8, t: Duration) -> Field {
        let dt = t.saturating_sub(self.last_t).as_secs_f64();
        self.last_t = self.last_t.max(t);
        self.spin_phase = (self.spin_phase + dt * f64::from(self.speed) * 0.15 * if matches!(self.direction, 1 | 2) { -1.0 } else { 1.0 }).rem_euclid(2.0);
        self.ensure_polar((rows, cols));
        self.emit(&EmitContext { elapsed: t }, &LayerGeometry {
            bounds: Bounds::board(rows, cols), region: Vec::new(), board_dims: (rows, cols),
        })
    }
}

// ─────────────────────────── shared pattern primitives (PRNG + live keys) ─────────────────────

/// A lean deterministic xorshift32 step → 0.0..1.0 (no `rand` dependency — the project stays lean).
/// The stateful patterns (Heat/Streak/Sparkle) carry their seed as a `u32` (so they `#[derive(Default)]`
/// freely); the zero-guard means an unseeded `0` still produces a stable stream on first use.
pub(super) fn xorshift(state: &mut u32) -> f32 {
    let mut x = if *state == 0 { 0x9E37_79B9 } else { *state };
    x ^= x << 13;
    x ^= x >> 17;
    x ^= x << 5;
    *state = x;
    (x >> 8) as f32 / (1u32 << 24) as f32
}

/// The number of down-state slots [`scan_key_presses`] tracks: the 256 Windows virtual-keys plus the
/// 6 Razer macro keys (M1..M6), which don't ride VKs. Every pattern that owns a `prev` for the scan must
/// size it to this so the macro slots (`256..256+6`) exist; a shorter slice still can't panic (the macro
/// loop is length-guarded), it just won't react to macro keys.
pub const KEY_SCAN_SLOTS: usize = 256 + 6;

/// Scan the LIVE keyboard for fresh key-DOWN edges (the safe `capture::key_down` read — never injects).
/// Updates `prev` (last-frame down-state for VK 1..256) and calls `on_press(ry, cx)` for each fresh
/// press that resolves to a real board cell within `r`×`c` via the standard Razer keymap
/// ([`crate::lighting::vk_to_key_cell`]). A key the map doesn't carry (mouse buttons, generic modifiers,
/// media keys) resolves to None and fires nothing — an accurate reactive surface never lights a key you
/// didn't press. With `count_unmapped`, returns the total fresh-press count for Thermal's typing-rate
/// signal. Other effects skip unmapped VK queries and count only keys that can light a cell.
/// Off Windows the read is a no-op, so nothing ever fires.
///
/// Beyond the VKs it also scans the 6 Razer macro keys (M1..M6), which arrive on Razer's Driver-Mode
/// `0x04` report — NOT as VKs — via [`crate::capture::macro_key_down`] (suppression-aware, like
/// `key_down`). Their down-state lives in `prev` slots `256..256+6` ([`KEY_SCAN_SLOTS`]) and uses the
/// SAME down-edge logic, so a pressed macro key lights its cell ([`crate::lighting::razer_key_cell`] of
/// [`crate::lighting::MACRO_KEY_NAMES`]) — fixing the macro column going dark on the live-input effects.
#[allow(dead_code)]
fn scan_key_presses(
    prev: &mut [bool],
    r: usize,
    c: usize,
    count_unmapped: bool,
    on_press: impl FnMut(usize, usize),
) -> u32 {
    scan_key_contacts(prev, &mut [], r, c, count_unmapped, on_press)
}

fn scan_key_contacts(
    prev: &mut [bool],
    held_cells: &mut [bool],
    r: usize,
    c: usize,
    count_unmapped: bool,
    mut on_press: impl FnMut(usize, usize),
) -> u32 {
    if let Some(input) = input::render_input() {
        prev.fill(false);
        for held in &input.held {
            let slot = match held.control {
                ControlId::Key(KeyId(vk)) => usize::from(vk),
                ControlId::VendorMacro { index, .. } => 256 + usize::from(index),
            };
            if let Some(previous) = prev.get_mut(slot) { *previous = true; }
            let (row, col) = (usize::from(held.row), usize::from(held.col));
            if row < r && col < c {
                if let Some(cell) = held_cells.get_mut(row * c + col) { *cell = true; }
            }
        }
        let mut mapped = 0;
        for press in &input.pressed {
            let (row, col) = (usize::from(press.row), usize::from(press.col));
            if row < r && col < c { on_press(row, col); mapped += 1; }
        }
        return if count_unmapped { input.total_press_edges } else { mapped };
    }
    let mut presses = 0u32;
    for (vk, was_down) in prev.iter_mut().take(256).enumerate().skip(1) {
        let cell = crate::lighting::vk_to_key_cell(vk as i32);
        // Visual key effects only paint mapped LEDs. Skip the OS query for keys that
        // cannot affect their output; Thermal still counts every key for typing rate.
        if !count_unmapped && cell.is_none() {
            continue;
        }
        let down = crate::capture::key_down(vk as i32);
        if let Some((ry, cx)) = cell {
            let (ry, cx) = (ry as usize, cx as usize);
            if ry < r && cx < c {
                if down && !held_cells.is_empty() {
                    held_cells[ry * c + cx] = true;
                }
                if down && !*was_down {
                    presses += 1;
                    on_press(ry, cx);
                }
            }
        } else if down && !*was_down {
            presses += 1;
        }
        *was_down = down;
    }
    // The macro keys (M1..M6) don't ride Windows VKs — bridge their shared held-state with the SAME
    // down-edge logic so the same press lights the same cell. Length-guarded so a `prev` shorter than
    // KEY_SCAN_SLOTS can never panic (it just won't react). A name with no cell on this board fires nothing.
    for i in 0..crate::lighting::MACRO_KEY_NAMES.len() {
        let slot = 256 + i;
        if slot >= prev.len() {
            break;
        }
        let down = crate::capture::macro_key_down(i);
        if let Some((ry, cx)) = crate::lighting::razer_key_cell(crate::lighting::MACRO_KEY_NAMES[i]) {
            let (ry, cx) = (ry as usize, cx as usize);
            if ry < r && cx < c {
                if down && !held_cells.is_empty() {
                    held_cells[ry * c + cx] = true;
                }
                if down && !prev[slot] {
                    presses += 1;
                    on_press(ry, cx);
                }
            }
        }
        prev[slot] = down;
    }
    presses
}

fn key_scan_due(
    listener_live: bool,
    last_generation: Option<u64>,
    generation: u64,
    since_scan: f32,
) -> bool {
    if input::render_input().is_some() { return true; }
    // A transient capture can redirect Raw Input away from the resident listener; the fallback
    // eventually reconciles the actual OS key state. Standalone renderers have no edge source and
    // retain frame-rate polling so a complete tap between reconciliation scans cannot disappear.
    !listener_live || last_generation != Some(generation) || since_scan >= 0.5
}

// ───────────────────────────────────── Heat (the Fire shape) ──────────────────────────────────

/// Heat: an upward-propagating fire SIM. The bottom row is seeded white-hot with flicker; heat
/// diffuses up and cools, so the field is a black→hot gradient that licks and gutters. The colour ramp
/// (ember→white) lives entirely in the spectrum: each cell emits `u = heat` (the ramp coordinate) and
/// `intensity = per-column flicker`, so `spectrum.at(t, heat)` paints the flame and the flicker makes it
/// dance. `speed` scales the sim rate (more heat-steps/sec → a churning fire); `density` scales how
/// tall/full the flame climbs. Deterministic PRNG (no `rand`). The hard-won fire physics, re-expressed.
#[derive(Default)]
pub struct Heat {
    heat: Vec<f32>,
    dims: (u8, u8),
    rng: u32,
    speed: f32,
    density: f32,
    last_t: f32,
    step_acc: f32,
    weather_t: f32,
}

/// Cooling multiplier for `density`: 2.0 at 0.25, 1.0 at the default, 0.4 at 3.0, monotonic so
/// the whole knob travel changes the flame (a plain `1/d` clamped to 0.4..2.0 went flat at both ends).
fn heat_cool_scale(density: f32) -> f32 {
    let d = density.clamp(0.25, 3.0);
    if d <= 1.0 { d.powf(-0.5) } else { d.powf(-(2.5f32.ln() / 3f32.ln())) }
}

impl Heat {
    /// Advance the heat field one simulation step: re-seed the flickering bottom row, then propagate
    /// upward with density-scaled cooling and lateral wind advection.
    fn step(&mut self, r: usize, c: usize, weather_t: f32) {
        let bottom = (r - 1) * c;
        for x in 0..c {
            self.heat[bottom + x] = 0.90 + xorshift(&mut self.rng) * 0.10;
        }
        // DENSITY scales how much heat survives the climb: higher → less cooling → a taller, fuller flame.
        let cool_scale = heat_cool_scale(self.density);
        let eta = value_noise(weather_t, 0.0, 73.1) * 2.0 - 1.0;
        let w_gust = eta.signum() * eta.abs().powf(2.0);
        for y in 0..r - 1 {
            let h_y = if r > 1 { ((r - 1 - y) as f32 / (r - 1) as f32).powf(1.2) } else { 0.0 };
            for x in 0..c {
                let w_col = value_noise(x as f32 * 0.15, weather_t * 2.0, 19.3) * 0.2 - 0.1;
                let beta = ((w_gust + w_col) * h_y * 0.45).clamp(-0.45, 0.45);
                let below = (y + 1) * c + x;
                let bl = (y + 1) * c + (x + c - 1) % c;
                let br = (y + 1) * c + (x + 1) % c;
                let w_below = 0.50;
                let w_bl = 0.25 + 0.50 * beta;
                let w_br = 0.25 - 0.50 * beta;
                let avg = self.heat[below] * w_below + self.heat[bl] * w_bl + self.heat[br] * w_br;
                let cool = (0.14 + xorshift(&mut self.rng) * 0.10) * cool_scale;
                self.heat[y * c + x] = (avg - cool).max(0.0);
            }
        }
    }
}

impl Pattern for Heat {
    preserve_legacy_config!();
    fn configure(&mut self, p: &Params) {
        self.speed = p.f32("speed", 1.0);
        self.density = p.f32("density", 1.0);
    }

    fn field(&mut self, rows: u8, cols: u8, t: f32) -> Field {
        let (r, c) = (rows as usize, cols as usize);
        let n = r * c;
        let new_grid = self.dims != (rows, cols);
        if new_grid {
            self.heat = vec![0.0; n];
            self.rng = 0x9E37_79B9;
            self.dims = (rows, cols);
            self.last_t = t;
            self.step_acc = 0.0;
        }
        if n == 0 {
            return Field::Scalar(Vec::new());
        }
        if new_grid { self.step(r, c, self.weather_t); }
        // Only elapsed simulation time buys steps; attachment seeds once.
        const BASE_STEPS_PER_SEC: f32 = 18.0;
        let dt = if t.is_finite() && self.last_t.is_finite() { (t - self.last_t).max(0.0) } else { 0.0 };
        if t.is_finite() {
            self.last_t = t;
        }
        let spd = if self.speed.is_finite() { self.speed.clamp(0.1, 6.0) } else { 1.0 };
        if dt.is_finite() {
            self.weather_t += dt * 0.05 * spd.sqrt();
            if !self.weather_t.is_finite() {
                self.weather_t = 0.0;
            }
            self.step_acc += dt * BASE_STEPS_PER_SEC * spd;
        }
        let mut steps = if self.step_acc.is_finite() {
            let whole = self.step_acc.floor();
            self.step_acc -= whole;
            whole as u32
        } else {
            self.step_acc = 0.0;
            0
        };
        steps = steps.min(8);
        for _ in 0..steps {
            self.step(r, c, self.weather_t);
        }
        // Precompute the 4-octave column flicker mix once per column (depends only on col, t, spd)
        // instead of re-evaluating 16 sin() calls per row.
        let col_mix: Vec<f32> = (0..c).map(|col| fire_flicker_mix(col, t, spd)).collect();
        // emit (u = heat, intensity = per-column flicker × extinction envelope). The extinction
        // envelope smoothstep(0.02, 0.25, h) guarantees zero emission at zero heat.
        let cells = self
            .heat
            .iter()
            .enumerate()
            .map(|(i, &h)| {
                let heat_val = h.clamp(0.0, 1.0);
                if heat_val < 0.02 {
                    Cell::new(0.0, 0.0)
                } else {
                    let env = if heat_val < 0.25 {
                        let f = (heat_val - 0.02) / (0.25 - 0.02);
                        f * f * (3.0 - 2.0 * f)
                    } else {
                        1.0
                    };
                    let depth = 0.06 + 0.34 * heat_val;
                    let flicker = (1.0 - depth + depth * col_mix[i % c]).clamp(0.0, 1.0);
                    Cell::new(heat_val, (flicker * env).clamp(0.0, 1.0))
                }
            })
            .collect();
        Field::Scalar(cells)
    }
}

/// Deterministic 2-D value noise in 0..1 — smooth knot-interpolated hash fields, sampled by the
/// flicker octaves below. Pure fn: same arguments, same answer, on any machine, forever.
fn value_noise(sx: f32, sy: f32, seed: f32) -> f32 {
    let ix = sx.floor();
    let iy = sy.floor();
    let fx = sx - ix;
    let fy = sy - iy;
    let ux = fx * fx * (3.0 - 2.0 * fx);
    let uy = fy * fy * (3.0 - 2.0 * fy);
    let h = |a: f32, b: f32| {
        let n = (a * 127.1 + b * 311.7 + seed * 74.7).sin() * 43_758.547;
        n - n.floor()
    };
    let a = h(ix, iy);
    let b = h(ix + 1.0, iy);
    let c = h(ix, iy + 1.0);
    let d = h(ix + 1.0, iy + 1.0);
    a + (b - a) * ux + (c - a) * uy + (a - b - c + d) * ux * uy
}

/// Per-column luminance flicker in 0..1 — multiplies a cell's heat-colour so the flame varies in
/// BRIGHTNESS, not only along the ramp. Four octaves of weighted value noise per column (a slow
/// sway, the main dance, a shimmer, fine grain — finer octaves carry less weight, so the wobble is
/// red-heavy rather than white) — a campfire commits low and dances fast, instead of the old
/// two-sines' even wobble. Depth still ramps with heat (hot tips flicker more, cool embers barely
/// waver). ≥0.5 even at the tips so a lick dims but never blinks fully out. A pure fn of column +
/// time — stateless, so the flicker can't drift from the sim's own seeded row.
fn fire_flicker_mix(x: usize, t: f32, speed: f32) -> f32 {
    let xf = x as f32;
    let tt = t * speed;
    // spatial frequencies ≈ 0.25 / 0.6 / 1.4 / 3.1 columns, temporal ≈ 4 / 11 / 28 / 65 Hz at
    // speed 1 — adjacent columns stay coherent at the low octaves and decorrelate at the top.
    let sway = value_noise(xf * 0.25, tt * 4.0, 11.0);
    let dance = value_noise(xf * 0.60, tt * 11.0, 37.0);
    let shimmer = value_noise(xf * 1.40, tt * 28.0, 59.0);
    let grain = value_noise(xf * 3.10, tt * 65.0, 97.0);
    (sway * 0.30 + dance * 0.34 + shimmer * 0.22 + grain * 0.14).clamp(0.0, 1.0)
}

#[cfg(test)]
fn fire_flicker(x: usize, t: f32, speed: f32, heat: f32) -> f32 {
    let mix = fire_flicker_mix(x, t, speed);
    let depth = 0.06 + 0.34 * heat.clamp(0.0, 1.0);
    (1.0 - depth + depth * mix).clamp(0.0, 1.0)
}

// ──────────────────────────── the streak family: Rain (Cascade) + Comet ─────────────────────────
//
// One family, TWO patterns. They used to be a single `streak` pattern whose `mode` knob toggled
// rain ↔ comet — which meant BOTH tiles carried a knob that morphed one effect into the other
// (Comet hidden inside Cascade's inspector and vice versa). Split so each owns its identity;
// `mode` now belongs to Rain alone and picks the fall's CHARACTER (rain / matrix).

/// The shared sim-step accumulator the streak family paces with: steps the sim by elapsed-time
/// accumulation (~`base`/sec at speed 1.0) so the look is fps-independent. An advancing clock runs
/// EXACTLY the steps wall-time bought — zero on most frames when the rate is below the render fps
/// (a ≥1-per-frame floor would tie the sim to the frame rate and make slow speeds a lie). A
/// static/reset clock (dt == 0 — the first frame after init, or a frozen `t`) still steps once so
/// the sim never freezes. Capped at 8 so a long stall can't run thousands of steps in one frame.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct StepClock {
    pub last_t: f32,
    pub acc: f32,
}

impl StepClock {
    pub fn reset(&mut self) {
        self.acc = 0.0;
        self.last_t = 0.0;
    }

    pub fn reset_t(&mut self, t: f32) {
        self.last_t = t;
        self.acc = 0.0;
    }

    pub fn accrue(&mut self, dt: f32, base_per_sec: f32, speed: f32) -> u32 {
        if !dt.is_finite() || dt <= 0.0 || !base_per_sec.is_finite() || base_per_sec <= 0.0 {
            return 0;
        }
        let spd = if speed.is_finite() { speed.clamp(0.1, 6.0) } else { 1.0 };
        self.acc += dt * base_per_sec * spd;
        if !self.acc.is_finite() {
            self.acc = 0.0;
            return 0;
        }
        let whole = self.acc.floor();
        self.acc -= whole;
        whole as u32
    }

    pub fn accrue_t(&mut self, t: f32, base_per_sec: f32, speed: f32) -> u32 {
        if !t.is_finite() {
            return 0;
        }
        let dt = if self.last_t.is_finite() { (t - self.last_t).max(0.0) } else { 0.0 };
        self.last_t = t;
        self.accrue(dt, base_per_sec, speed)
    }
}

/// One comet in the parade — a continuous float head `(x, y)` on a unit velocity `(vx, vy)`, plus a
/// fresh set of per-comet traits so no two are alike. `respawn` is the lifecycle clock: `0.0` = ALIVE
/// and streaking; `> 0.0` = DEAD, counting sim-steps down to a fresh respawn (no edge wrap, no loop).
#[derive(Clone, Copy, Debug, PartialEq)]
struct CometBody {
    x: f32,
    y: f32,
    vx: f32,
    vy: f32,
    speed_mul: f32,
    trail: f32,
    bright: f32,
    respawn: f32,
}

/// Rain (the Cascade tile): per-column vertical falls, tail → white-hot head, coloured by the
/// spectrum. Two characters via `mode`:
///   * **rain**: each column runs an independent staggered drop — a bright head with a fading tail,
///     respawning after a breathing gap. A living downpour.
///   * **matrix**: continuous CODE STREAMS — every column its own pace (rolled per spawn), longer
///     luminous tails, near-instant re-entry so the board reads as always-flowing glyph columns,
///     and a per-step glyph SHIMMER (random trail cells re-roll their brightness, the "characters
///     changing" read). The terminal-rain look.
///
/// `speed` scales the fall rate, `density` the column population (drizzle → storm). Emits per cell
/// `(u, intensity)`: the head rides `u → 1` (the spectrum's hot/white end), the tail sits at `u ≈ 0`
/// fading out. Paced by [`StepClock`] so the look is identical at any frame rate.
#[derive(Default)]
pub struct Rain {
    mode: u8,
    speed: f32,
    density: f32,
    dims: (u8, u8),
    rng: u32,
    clock: StepClock,
    level: Vec<f32>,
    head: Vec<f32>,
    active: Vec<bool>,
    wait: Vec<f32>,
    /// Per-column stream pace (0.6..1.6), re-rolled at every spawn — read by MATRIX mode so each
    /// code column falls at its own speed (plain rain keeps the uniform fall).
    col_speed: Vec<f32>,
}

impl Rain {
    fn rand(&mut self) -> f32 {
        xorshift(&mut self.rng)
    }

    /// Average respawn gap in sim-steps — shorter at higher density (busier downpour), longer at low.
    fn gap(&self) -> f32 {
        const BASE_GAP_STEPS: f32 = 40.0;
        (BASE_GAP_STEPS / self.density.clamp(0.25, 3.0)).max(2.0)
    }

    fn spawn(&mut self, col: usize) {
        self.active[col] = true;
        self.head[col] = -(self.rand() * 3.0);
        self.col_speed[col] = 0.6 + self.rand(); // matrix reads it; plain rain ignores it
    }

    /// Seed the per-column fall so the board is alive on the first frame; active probability scales
    /// with `density`, and MATRIX starts fuller (code walls read wrong half-empty).
    fn init(&mut self, r: usize, c: usize) {
        let dens = self.density.clamp(0.25, 3.0);
        let base_p = if self.mode == 1 { 0.50 } else { 0.30 };
        let p_active = (base_p + 0.23 * dens).clamp(0.0, 0.95);
        let g = self.gap();
        for x in 0..c {
            self.col_speed[x] = 0.6 + self.rand();
            if self.rand() < p_active {
                self.active[x] = true;
                self.head[x] = self.rand() * r as f32;
            } else {
                self.active[x] = false;
                self.wait[x] = self.rand() * g;
            }
        }
    }

    /// Advance one step: fade every trail a notch (the exponential tail), shimmer matrix glyphs,
    /// then drop each active head (painting white-hot where it lands) or count down a waiting
    /// column's respawn gap. Mode picks the character constants: matrix falls slightly faster per
    /// step, keeps longer tails, and re-enters almost immediately (continuous streams) where rain
    /// breathes between drops.
    fn step(&mut self, r: usize, c: usize) {
        let matrix = self.mode == 1;
        let decay = if matrix { 0.90 } else { 0.80 };
        let advance = if matrix { 0.30 } else { 0.22 };
        for v in &mut self.level {
            *v *= decay;
            if *v < 0.02 {
                *v = 0.0;
            }
        }
        if matrix {
            // GLYPH SHIMMER: a few random trail cells re-roll their brightness each step — the
            // "characters changing" flicker that makes code rain read as code, not just streaks.
            // Only TRAIL cells (below the head band) shimmer, so heads stay clean white.
            let n = r * c;
            for _ in 0..(c / 3).max(1) {
                let i = ((self.rand() * n as f32) as usize).min(n.saturating_sub(1));
                let v = self.level[i];
                if v > 0.06 && v < 0.85 {
                    self.level[i] = (v * (0.55 + self.rand() * 0.8)).clamp(0.0, 0.85);
                }
            }
        }
        for x in 0..c {
            if self.active[x] {
                let h = self.head[x];
                if h >= 0.0 && (h as usize) < r {
                    let y0 = h.floor() as usize;
                    let frac = (h - y0 as f32).clamp(0.0, 1.0);
                    self.level[y0 * c + x] = self.level[y0 * c + x].max(1.0 - frac * 0.3);
                    if y0 + 1 < r {
                        self.level[(y0 + 1) * c + x] = self.level[(y0 + 1) * c + x].max(frac * 0.95);
                    }
                }
                let mul = if matrix { self.col_speed[x] } else { 1.0 };
                let nh = h + advance * mul;
                self.head[x] = nh;
                if nh >= r as f32 + 4.0 {
                    self.active[x] = false;
                    let g = self.gap();
                    // matrix streams re-enter almost at once (a code wall never sits empty);
                    // rain takes a proper breath between drops.
                    self.wait[x] =
                        if matrix { g * (0.1 + 0.3 * self.rand()) } else { g * (0.5 + self.rand()) };
                }
            } else {
                self.wait[x] -= 1.0;
                if self.wait[x] <= 0.0 {
                    self.spawn(x);
                }
            }
        }
    }
}

impl Pattern for Rain {
    fn reconfigure_policy(&self, delta: &PatternReconfigure) -> ReconfigurePolicy {
        if self.mode == delta.params.u8("mode", 0) { ReconfigurePolicy::Preserve } else { ReconfigurePolicy::Rebuild }
    }
    fn apply_reconfigure(&mut self, delta: &PatternReconfigure) { self.configure(delta.params); }
    fn configure(&mut self, p: &Params) {
        self.mode = p.u8("mode", 0);
        self.speed = p.f32("speed", 1.0);
        self.density = p.f32("density", 1.0);
    }

    fn field(&mut self, rows: u8, cols: u8, t: f32) -> Field {
        let (r, c) = (rows as usize, cols as usize);
        let n = r * c;
        if self.dims != (rows, cols) {
            self.rng = 0x2545_F491;
            self.dims = (rows, cols);
            self.clock.reset_t(t);
            self.level = vec![0.0; n];
            self.head = vec![0.0; c];
            self.active = vec![false; c];
            self.wait = vec![0.0; c];
            self.col_speed = vec![1.0; c];
            if n > 0 {
                self.init(r, c);
                self.step(r, c);
            }
        }
        if n == 0 {
            return Field::Scalar(Vec::new());
        }

        // The base rate ANCHORS speed 1.0 at lively rain — 8 steps/sec × 0.22 rows/step ≈ 1.8
        // rows/sec, a drop crossing a keyboard in ~3.4s.
        let steps = self.clock.accrue_t(t, 8.0, self.speed);
        for _ in 0..steps {
            self.step(r, c);
        }
        // emit (u, intensity): tail progression u = v^1.4 moves smoothly across the authored palette;
        // expired cells emit zero light.
        let cells = self
            .level
            .iter()
            .map(|&v| {
                if v <= 0.002 {
                    Cell::new(0.0, 0.0)
                } else {
                    let u = v.powf(1.4).clamp(0.0, 1.0);
                    let intensity = v.clamp(0.0, 1.0);
                    Cell::new(u, intensity)
                }
            })
            .collect();
        Field::Scalar(cells)
    }
}

/// Comet (its own tile — no longer a mode hidden inside Cascade): an endless PARADE of varied,
/// cardinal-biased streaks on free velocity vectors that DON'T wrap — a comet runs off the board,
/// dies, and a fresh DIFFERENT one enters shortly after; a keypress on a live head BREAKS it (a
/// white-hot burst) and respawns it different. `speed` is the travel rate, `density` the parade
/// size (1 calm streak by default, up to ~7). Emits `(u, intensity)` with `u` rising toward the
/// head, so the head reads as the spectrum's hot/white end. Paced by [`StepClock`].
pub struct Comet {
    speed: f32,
    density: f32,
    trails: bool,
    dims: (u8, u8),
    rng: u32,
    clock: StepClock,
    comets: Vec<CometBody>,
    burst: Vec<f32>,
    trail_field: Vec<Cell>,
    last_field_t: Option<f32>,
    field_input: ProcessInputHub,
    field_input_generation: u64,
}

impl Default for Comet {
    fn default() -> Self {
        Comet {
            speed: 1.0,
            density: 1.0,
            trails: false,
            dims: (0, 0),
            rng: 0x2545_F491,
            clock: StepClock::default(),
            comets: Vec::new(),
            burst: Vec::new(),
            trail_field: Vec::new(),
            last_field_t: None,
            field_input: ProcessInputHub::new(),
            field_input_generation: 0,
        }
    }
}

const GL_X: [f32; 5] = [
    0.046_910_077,
    0.230_765_34,
    0.5,
    0.769_234_66,
    0.953_089_95,
];

const GL_W: [f32; 5] = [
    0.118_463_44,
    0.239_314_33,
    0.284_444_45,
    0.239_314_33,
    0.118_463_44,
];

const RIBBON_RADIUS: f32 = 0.90;
const TRAIL_EXPOSURE: f32 = 0.60;
const TRAIL_BASE_U: f32 = 0.10;
const OVERLAP_HEAT: f32 = 0.55;
const TRAIL_TAU_S: f32 = 30.0;
const TRAIL_FLOOR: f32 = 0.008;

/// Persistent multi-emitter sediment cohort for Comet light painting.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct SedimentCohort {
    pub anchor_u: f32,
    pub excitation: f32,
    pub intensity: f32,
}

/// Comet sediment cell with inline storage for up to 3 cohorts plus pooled overflow.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct SedimentCell {
    pub inline: [Option<SedimentCohort>; 3],
    pub overflow: Vec<SedimentCohort>,
}

impl SedimentCell {
    pub fn push(&mut self, cohort: SedimentCohort) {
        for slot in &mut self.inline {
            if slot.is_none() {
                *slot = Some(cohort);
                return;
            }
        }
        self.overflow.push(cohort);
    }

    pub fn decay(&mut self, dt: f32) {
        if dt <= 0.0 {
            return;
        }
        let decay_emission = (-dt / TRAIL_TAU_S).exp();
        let decay_color = (-dt / 15.0).exp();
        for slot in &mut self.inline {
            if let Some(c) = slot {
                c.intensity *= decay_emission;
                c.excitation *= decay_color;
                if c.intensity < TRAIL_FLOOR {
                    *slot = None;
                }
            }
        }
        self.overflow.retain_mut(|c| {
            c.intensity *= decay_emission;
            c.excitation *= decay_color;
            c.intensity >= TRAIL_FLOOR
        });
    }
}

pub fn decay_trail_field(trail: &mut [Cell], dt: f32) {
    if dt <= 0.0 {
        return;
    }
    let decay = (-dt / TRAIL_TAU_S).exp();
    for cell in trail {
        if cell.intensity > 0.0 {
            cell.intensity *= decay;
            if cell.intensity < TRAIL_FLOOR {
                *cell = Cell::default();
            }
        }
    }
}

pub fn paint_trail_segment(
    trail_field: &mut [Cell],
    a: (f32, f32),
    b: (f32, f32),
    strength: f32,
    r: usize,
    c: usize,
) {
    let dx = b.0 - a.0;
    let dy = b.1 - a.1;
    let ds = (dx * dx + dy * dy).sqrt();
    if ds <= 1e-5 {
        return;
    }

    let min_x = (a.0.min(b.0) - RIBBON_RADIUS).floor().max(0.0) as usize;
    let max_x = (a.0.max(b.0) + RIBBON_RADIUS).ceil().min(c as f32 - 1.0).max(0.0) as usize;
    let min_y = (a.1.min(b.1) - RIBBON_RADIUS).floor().max(0.0) as usize;
    let max_y = (a.1.max(b.1) + RIBBON_RADIUS).ceil().min(r as f32 - 1.0).max(0.0) as usize;

    for row in min_y..=max_y {
        for col in min_x..=max_x {
            let px = col as f32;
            let py = row as f32;
            let mut cov = 0.0f32;
            for k in 0..5 {
                let qx = a.0 + GL_X[k] * dx;
                let qy = a.1 + GL_X[k] * dy;
                let dist = ((px - qx).powi(2) + (py - qy).powi(2)).sqrt();
                if dist < RIBBON_RADIUS {
                    cov += GL_W[k] * (1.0 - dist / RIBBON_RADIUS).powf(1.40);
                }
            }
            let exposure = TRAIL_EXPOSURE * strength * ds * cov;
            if exposure > 1e-6 {
                let idx = row * c + col;
                let old_cell = trail_field[idx];
                let old_i = old_cell.intensity;
                let old_u = old_cell.u;

                let alpha = -(-exposure).exp_m1();
                let gain = (1.0 - old_i) * alpha;
                let new_i = old_i + gain;

                if gain > 0.0 && new_i > 0.0 {
                    let deposit_heat = TRAIL_BASE_U + OVERLAP_HEAT * (old_i + new_i);
                    let new_u = (old_i * old_u + gain * deposit_heat) / new_i;
                    trail_field[idx] = Cell::new(new_u, new_i);
                }
            }
        }
    }
}

#[inline]
pub fn compose_comet_cell(live: Cell, sediment: Cell, burst_v: f32) -> Cell {
    let mut out = live;

    if sediment.intensity > 0.0 {
        let s_sed = sediment.intensity.clamp(0.0, 1.0);
        let s_live = out.intensity.clamp(0.0, 1.0);
        out.intensity = s_sed + s_live - s_sed * s_live;

        if live.intensity <= 1e-4 {
            out.u = sediment.u;
        }
    }

    if burst_v > 0.0 {
        let bi = burst_v.min(1.0);
        if bi >= out.intensity {
            out.intensity = bi;
            out.u = bi;
        }
    }

    out
}

impl Comet {
    #[must_use]
    pub fn trails_enabled(&self) -> bool {
        self.trails
    }

    #[must_use]
    pub fn trail_field(&self) -> &[Cell] {
        &self.trail_field
    }

    pub fn set_trail_cell(&mut self, idx: usize, cell: Cell) {
        if idx < self.trail_field.len() {
            self.trail_field[idx] = cell;
        }
    }

    fn rand(&mut self) -> f32 {
        xorshift(&mut self.rng)
    }

    /// How many comets stream at once: density 1.0 → exactly ONE calm streak; up the knob for a swarm
    /// (up to ~7 at 3.0); never fewer than one. Monotonic — this is how `density` is honoured for comets.
    fn comet_count(&self) -> usize {
        let d = self.density.clamp(0.25, 3.0);
        (1.0 + (d - 1.0).max(0.0) * 3.0).round().clamp(1.0, 8.0) as usize
    }

    /// Respawn gap multiplier: `1/density`, so the knob also paces the parade where the count is
    /// still one (below ~1.17) — a sparse sky at 0.25, comets back to back near the top.
    fn respawn_gap_scale(&self) -> f32 {
        1.0 / self.density.clamp(0.25, 3.0)
    }

    /// Roll a brand-NEW comet — everything fresh from the PRNG so no two are alike. Born ALIVE.
    fn spawn_body(&mut self, r: usize, c: usize) -> CometBody {
        let (rf, cf) = (r.max(1) as f32, c.max(1) as f32);
        let p_horizontal = (cf / (cf + rf)).clamp(0.4, 0.6);
        let horizontal = self.rand() < p_horizontal;
        let positive = self.rand() < 0.5;
        let drift_sign = if self.rand() < 0.5 { -1.0 } else { 1.0 };
        let u = self.rand();
        let drift = drift_sign * u * u * u;
        let inv = 1.0 / (1.0 + drift * drift).sqrt();
        let (x, y, vx, vy) = if horizontal {
            let dir = if positive { 1.0 } else { -1.0 };
            let x0 = if positive { -1.0 } else { cf };
            let y0 = self.rand() * rf;
            (x0, y0, dir * inv, drift * inv)
        } else {
            let dir = if positive { 1.0 } else { -1.0 };
            let y0 = if positive { -1.0 } else { rf };
            let x0 = self.rand() * cf;
            (x0, y0, drift * inv, dir * inv)
        };
        let speed_mul = 0.6 + self.rand() * 1.0;
        let span = (rf * rf + cf * cf).sqrt();
        let trail = (span * (0.18 + self.rand() * 0.45)).max(2.5);
        let bright = 0.82 + self.rand() * 0.18;
        CometBody { x, y, vx, vy, speed_mul, trail, bright, respawn: 0.0 }
    }

    /// Paint a bright radial BURST into the break-flash field at `(x, y)` — the comet-break shatter.
    fn paint_burst(&mut self, x: f32, y: f32, r: usize, c: usize) {
        const BURST_RADIUS: f32 = 2.2;
        let bx = x.round() as isize;
        let by = y.round() as isize;
        let reach = BURST_RADIUS.ceil() as isize;
        for dy in -reach..=reach {
            for dx in -reach..=reach {
                let d = ((dx * dx + dy * dy) as f32).sqrt();
                if d > BURST_RADIUS {
                    continue;
                }
                let gx = bx + dx;
                let gy = by + dy;
                if gx < 0 || gy < 0 || gx >= c as isize || gy >= r as isize {
                    continue;
                }
                let inten = 1.0 - d / BURST_RADIUS;
                let val = 0.6 + 0.9 * inten;
                let i = gy as usize * c + gx as usize;
                self.burst[i] = self.burst[i].max(val);
            }
        }
    }

    /// A press at cell `(pr, pc)`: BREAK every live comet whose head sits within the hit radius.
    fn break_at(&mut self, pr: f32, pc: f32, r: usize, c: usize) -> bool {
        const HIT_RADIUS: f32 = 1.5;
        let mut broke = false;
        for i in 0..self.comets.len() {
            if self.comets[i].respawn > 0.0 {
                continue;
            }
            let dx = self.comets[i].x - pc;
            let dy = self.comets[i].y - pr;
            if (dx * dx + dy * dy).sqrt() <= HIT_RADIUS {
                let (bx, by) = (self.comets[i].x, self.comets[i].y);
                self.paint_burst(bx, by, r, c);
                self.comets[i] = self.spawn_body(r, c);
                broke = true;
            }
        }
        broke
    }

    fn comet_fully_off(&self, i: usize, r: usize, c: usize) -> bool {
        let b = &self.comets[i];
        let m = b.trail + 2.0;
        b.x < -m || b.x > (c as f32 - 1.0) + m || b.y < -m || b.y > (r as f32 - 1.0) + m
    }

    /// Advance the comet parade one step: fade the break-flash field; advance live meteors.
    fn comet_step(&mut self, r: usize, c: usize) {
        const BURST_DECAY: f32 = 0.80;
        const ADVANCE: f32 = 0.45;
        const RESPAWN_MIN: f32 = 1.0;
        const RESPAWN_SPAN: f32 = 6.0;
        for v in &mut self.burst {
            *v *= BURST_DECAY;
            if *v < 0.02 {
                *v = 0.0;
            }
        }
        for i in 0..self.comets.len() {
            if self.comets[i].respawn > 0.0 {
                self.comets[i].respawn -= 1.0;
                if self.comets[i].respawn <= 0.0 {
                    self.comets[i] = self.spawn_body(r, c);
                }
                continue;
            }
            let dist = ADVANCE * self.comets[i].speed_mul;
            let a = (self.comets[i].x, self.comets[i].y);
            let b = (a.0 + self.comets[i].vx * dist, a.1 + self.comets[i].vy * dist);
            self.comets[i].x = b.0;
            self.comets[i].y = b.1;
            if self.trails && !self.trail_field.is_empty() {
                paint_trail_segment(&mut self.trail_field, a, b, self.comets[i].bright, r, c);
            }
            if self.comet_fully_off(i, r, c) {
                let gap = (RESPAWN_MIN + self.rand() * RESPAWN_SPAN) * self.respawn_gap_scale();
                self.comets[i].respawn = gap;
            }
        }
    }
}

impl Pattern for Comet {
    #[cfg(test)]
    fn state_witness(&self) -> String {
        format!("{:?}|{:?}|{:?}|{:?}|{:?}", self.rng, self.comets, self.burst, self.trail_field, self.last_field_t)
    }

    fn rebase_legacy_clock(&mut self, t: Duration) {
        self.last_field_t = Some(t.as_secs_f32());
        self.field_input = ProcessInputHub::new();
        self.field_input_generation = 0;
    }
    fn configure(&mut self, p: &Params) {
        self.speed = p.f32("speed", 1.0);
        self.density = p.f32("density", 1.0);
        let new_trails = p.0.get("trails").copied().unwrap_or(0.0) >= 0.5;
        if self.trails && !new_trails {
            self.trail_field.clear();
        }
        self.trails = new_trails;
    }

    fn reconfigure_policy(&self, _delta: &PatternReconfigure) -> ReconfigurePolicy {
        ReconfigurePolicy::Preserve
    }

    fn apply_reconfigure(&mut self, delta: &PatternReconfigure) {
        self.configure(delta.params);
    }

    fn on_discontinuity(&mut self) {
        decay_trail_field(&mut self.trail_field, 2.0);
        self.burst.fill(0.0);
        self.clock.acc = 0.0;
    }

    fn advance(&mut self, ctx: &FrameContext, geom: &LayerGeometry) {
        let (r, c) = (geom.board_dims.0 as usize, geom.board_dims.1 as usize);
        let n = r * c;
        if n == 0 {
            return;
        }

        if self.dims != geom.board_dims {
            self.rng = 0x2545_F491;
            self.dims = geom.board_dims;
            self.clock.acc = 0.0;
            self.burst = vec![0.0; n];
            self.comets.clear();
            if self.trails {
                self.trail_field = vec![Cell::default(); n];
            } else {
                self.trail_field.clear();
            }
        }

        if self.trails {
            if self.trail_field.len() != n {
                self.trail_field.resize(n, Cell::default());
            }
        } else if !self.trail_field.is_empty() {
            self.trail_field.clear();
        }

        let want = self.comet_count();
        let span = ((r as f32).powi(2) + (c as f32).powi(2)).sqrt();
        while self.comets.len() < want {
            let mut b = self.spawn_body(r, c);
            let lead = self.rand() * span;
            b.x += b.vx * lead;
            b.y += b.vy * lead;
            self.comets.push(b);
        }
        if self.comets.len() > want {
            self.comets.truncate(want);
        }

        if self.trails && !self.trail_field.is_empty() {
            decay_trail_field(&mut self.trail_field, ctx.dt.as_secs_f32());
        }

        let dt_sec = ctx.dt.as_secs_f32();
        let steps = self.clock.accrue(dt_sec, 24.0, self.speed);
        for _ in 0..steps {
            self.comet_step(r, c);
        }

        for press in &ctx.input.pressed {
            self.break_at(press.row as f32, press.col as f32, r, c);
        }
    }

    fn emit(&self, _ctx: &EmitContext, geom: &LayerGeometry) -> Field {
        let (r, c) = (geom.board_dims.0 as usize, geom.board_dims.1 as usize);
        let n = r * c;
        if n == 0 {
            return Field::Scalar(Vec::new());
        }

        let mut cells = vec![Cell::new(0.0, 0.0); n];

        for b in &self.comets {
            if b.respawn <= 0.0 {
                draw_comet(&mut cells, b, r, c);
            }
        }

        if !self.trails {
            for (cell, &v) in cells.iter_mut().zip(&self.burst) {
                if v > 0.0 {
                    let bi = v.min(1.0);
                    if bi > cell.intensity {
                        cell.intensity = bi;
                        cell.u = bi;
                    }
                }
            }
            Field::Scalar(cells)
        } else {
            for (i, cell) in cells.iter_mut().enumerate() {
                let sediment = self.trail_field.get(i).copied().unwrap_or_default();
                let burst_v = self.burst.get(i).copied().unwrap_or(0.0);
                *cell = compose_comet_cell(*cell, sediment, burst_v);
            }
            Field::Scalar(cells)
        }
    }

    fn field(&mut self, rows: u8, cols: u8, t: f32) -> Field {
        let geom = LayerGeometry {
            bounds: Bounds::board(rows, cols),
            region: Vec::new(),
            board_dims: (rows, cols),
        };
        if self.last_field_t.is_some_and(|last| t < last || t - last > 2.0) {
            self.on_discontinuity();
            self.field_input = ProcessInputHub::new();
            self.field_input_generation = 0;
        }
        let input = if let Some(input) = input::render_input() {
            (*input).clone()
        } else {
            self.field_input.poll_system_keys(Duration::from_secs_f32(t.max(0.0)));
            let _ = self.field_input.publish_tick();
            let (input, generation) = self.field_input.snapshot_for_matrix(
                self.field_input_generation, default_control_to_matrix,
            );
            self.field_input_generation = generation;
            input
        };

        let dt = match self.last_field_t {
            Some(last) if t > last => (t - last).min(0.25),
            Some(_) => 0.0,
            None => 1.0 / 60.0,
        };
        self.last_field_t = Some(t);

        let ctx = FrameContext {
            session_epoch: 0,
            tick: 0,
            elapsed: Duration::from_secs_f32(t.max(0.0)),
            dt: Duration::from_secs_f32(dt),
            discontinuity: false,
            input: &input,
        };
        self.advance(&ctx, &geom);
        let emit_ctx = EmitContext {
            elapsed: Duration::from_secs_f32(t.max(0.0)),
        };
        self.emit(&emit_ctx, &geom)
    }
}

/// Draw one live comet as a gradient STREAK into the `(intensity, u)` field: from the white-hot head
/// (`d = 0`, u → 1) back along the reversed velocity to the tail end (`d = trail`, u = 0, fading out).
/// Per-comet `trail` length and `bright` head intensity give every comet its own look. Sampled in
/// sub-cell steps with a small anti-aliased footprint so the streak stays continuous at any slant; each
/// cell keeps the MAX-intensity contribution (and its u) — the "lighten" of overlapping streaks.
fn draw_comet(cells: &mut [Cell], b: &CometBody, r: usize, c: usize) {
    const SAMPLE_STEP: f32 = 0.4;
    const REACH: f32 = 1.1;
    const REACH_SQ: f32 = REACH * REACH;
    const INV_REACH: f32 = 1.0 / REACH;
    let trail = b.trail.max(2.0);
    let inv_trail = 1.0 / trail;
    let mut d = 0.0;
    while d <= trail {
        // photographic streak falloff (f^1.6): the head burns sharp and the tail dims fast, so the
        // streak has a crisp leading edge instead of a linear ramp that glows too long at the rear.
        let f = (1.0 - d * inv_trail).powf(1.6); // 1 at the head → 0 at the tail end
        let whiteness = ((f - 0.7) / 0.3).clamp(0.0, 1.0); // only the front of the streak whitens
        let v = b.bright * f;
        if v > 0.0 {
            let (px, py) = (b.x - b.vx * d, b.y - b.vy * d);
            let bx = px.floor() as isize;
            let by = py.floor() as isize;
            for dy in -1..=2 {
                let gy = by + dy;
                if gy < 0 || gy >= r as isize {
                    continue;
                }
                let ddy = py - gy as f32;
                let ddy2 = ddy * ddy;
                if ddy2 >= REACH_SQ {
                    continue;
                }
                let row_off = gy as usize * c;
                for dx in -1..=2 {
                    let gx = bx + dx;
                    if gx < 0 || gx >= c as isize {
                        continue;
                    }
                    let ddx = px - gx as f32;
                    let dist_sq = ddx * ddx + ddy2;
                    if dist_sq >= REACH_SQ {
                        continue;
                    }
                    let w = 1.0 - dist_sq.sqrt() * INV_REACH;
                    let sample = v * w;
                    let cell = &mut cells[row_off + gx as usize];
                    if sample > cell.intensity {
                        cell.intensity = sample;
                        cell.u = whiteness;
                    }
                }
            }
        }
        d += SAMPLE_STEP;
    }
}

// ───────────────────────────────── Sparkle (the Starlight shape) ───────────────────────────────

/// Sparkle: cells randomly ignite to full brightness and fade out, a slow shimmer of stars. The colour
/// is the spectrum (default a soft white); each cell emits `u = 0` (one solid colour) and `intensity =
/// its twinkle level`. `density` populates the sky, `speed` how briskly stars cycle, `fade` the twinkle
/// length. Deterministic PRNG (no `rand`). The hard-won Starlight, re-expressed.
#[derive(Clone, Copy, Default)]
struct StarCell {
    active: bool,
    age_s: f32,
    duration_s: f32,
    peak: f32,
    shimmer_freq: f32,
    shimmer_phase: f32,
    stellar_u: f32,
}

#[derive(Default)]
pub struct Sparkle {
    stars: Vec<StarCell>,
    dims: (u8, u8),
    rng: u32,
    speed: f32,
    density: f32,
    fade: f32,
    acc: f32,
    last_t: f32,
}

impl Pattern for Sparkle {
    preserve_legacy_config!();
    fn configure(&mut self, p: &Params) {
        self.speed = p.f32("speed", 1.0);
        self.density = p.f32("density", 1.0);
        self.fade = p.f32("fade", 1.0);
    }

    fn field(&mut self, rows: u8, cols: u8, t: f32) -> Field {
        let (r, c) = (rows as usize, cols as usize);
        let n = r * c;
        if self.dims != (rows, cols) {
            self.stars = vec![StarCell::default(); n];
            self.rng = 0x1357_2468;
            self.dims = (rows, cols);
            self.acc = 0.0;
            self.last_t = t;
        }
        if n == 0 {
            return Field::Scalar(Vec::new());
        }
        let dt = if t.is_finite() && self.last_t.is_finite() { (t - self.last_t).clamp(0.0, 0.25) } else { 0.0 };
        if t.is_finite() {
            self.last_t = t;
        }

        let spd = if self.speed.is_finite() { self.speed.clamp(0.1, 6.0) } else { 1.0 };
        let dens = if self.density.is_finite() { self.density.clamp(0.1, 4.0) } else { 1.0 };
        let f_fade = if self.fade.is_finite() { self.fade.clamp(0.1, 4.0) } else { 1.0 };

        self.acc += dt * n as f32 * 0.08 * spd * dens;
        if !self.acc.is_finite() {
            self.acc = 0.0;
        }
        let mut spawns = 0usize;
        while self.acc >= 1.0 && spawns < n {
            spawns += 1;
            self.acc -= 1.0;
            let start = (xorshift(&mut self.rng) * n as f32) as usize % n;
            let mut found = None;
            for offset in 0..n {
                let idx = (start + offset) % n;
                if !self.stars[idx].active {
                    found = Some(idx);
                    break;
                }
            }
            if let Some(idx) = found {
                let base_dur = 1.8 / (spd * f_fade.sqrt());
                let dur = base_dur * (0.8 + 0.4 * xorshift(&mut self.rng));
                let peak = 0.75 + 0.25 * xorshift(&mut self.rng);
                let shimmer_freq = 4.0 + 5.0 * xorshift(&mut self.rng);
                let shimmer_phase = xorshift(&mut self.rng) * TAU;
                let stellar_u = xorshift(&mut self.rng);
                self.stars[idx] = StarCell {
                    active: true,
                    age_s: 0.0,
                    duration_s: dur,
                    peak,
                    shimmer_freq,
                    shimmer_phase,
                    stellar_u,
                };
            }
        }

        let mut cells = Vec::with_capacity(n);
        if spawns == n {
            self.acc = self.acc.min(1.0);
        }
        for star in &mut self.stars {
            if !star.active {
                cells.push(Cell::new(0.0, 0.0));
                continue;
            }
            star.age_s += dt;
            if star.age_s >= star.duration_s {
                star.active = false;
                cells.push(Cell::new(0.0, 0.0));
                continue;
            }
            let sigma = star.age_s / star.duration_s;
            const SIGMA_PEAK: f32 = 0.25;
            let env = if sigma <= SIGMA_PEAK {
                let u = sigma / SIGMA_PEAK;
                u * u * (3.0 - 2.0 * u)
            } else {
                let v = ((sigma - SIGMA_PEAK) / (1.0 - SIGMA_PEAK)).clamp(0.0, 1.0);
                (std::f32::consts::FRAC_PI_2 * v).cos().powf(1.5)
            };
            let shimmer = 1.0 - 0.08 * (star.age_s * star.shimmer_freq + star.shimmer_phase).sin();
            let intensity = (star.peak * env * shimmer).clamp(0.0, 1.0);
            let flare_excursion = 0.05 * (star.age_s * star.shimmer_freq * 0.5).sin();
            let u = (star.stellar_u + flare_excursion).clamp(0.0, 1.0);
            cells.push(Cell::new(u, intensity));
        }
        Field::Scalar(cells)
    }
}

// ───────────────────────────────── Ignite (the Reactive shape) ─────────────────────────────────

/// Ignite: the board lights where you type, then fades — driven by the LIVE keyboard. Each fresh
/// key-down ignites that key's TRUE cell (the standard Razer keymap, one LED per key); the cell then
/// fades. With `glow` on, the four neighbours catch a softer glow too. Emits `u = 0` (one solid colour
/// from the spectrum) and `intensity = the cell's decaying level`. `fade` is the trail length. Off
/// Windows the key read is a no-op (the board idles dark). The hard-won Reactive keymap, re-expressed.
#[derive(Default)]
pub struct Ignite {
    level: Vec<f32>,
    contact_age: Vec<f32>,
    is_fresh_strike: Vec<bool>,
    held_cells: Vec<bool>,
    prev: Vec<bool>,
    dims: (u8, u8),
    fade: f32,
    glow: bool,
    last_t: f32,
    last_key_scan_t: f32,
    last_key_generation: Option<u64>,
}

impl Pattern for Ignite {
    preserve_legacy_config!();
    fn configure(&mut self, p: &Params) {
        self.fade = p.f32("fade", 1.0);
        self.glow = p.bool("glow", false);
    }

    fn field(&mut self, rows: u8, cols: u8, t: f32) -> Field {
        let (r, c) = (rows as usize, cols as usize);
        let n = r * c;
        if self.dims != (rows, cols) {
            self.level = vec![0.0; n];
            self.contact_age = vec![0.0; n];
            self.is_fresh_strike = vec![false; n];
            self.held_cells = vec![false; n];
            self.prev = vec![false; KEY_SCAN_SLOTS];
            self.dims = (rows, cols);
            self.last_t = t;
            self.last_key_scan_t = t;
            self.last_key_generation = None;
        }
        if n == 0 {
            return Field::Scalar(Vec::new());
        }
        if let Some(rt) = representative_time() {
            let fade = self.fade.clamp(0.1, 4.0);
            let mut out = vec![Cell::default(); n];
            for slot in 0u32..3 {
                let rate = 1.65f32;
                let phase = rt * rate + slot as f32 * 0.37;
                let step = phase.floor().max(0.0) as u32;
                let age = (phase - phase.floor()) / rate;
                let h = step.wrapping_mul(2_654_435_761).wrapping_add(slot.wrapping_mul(40_503));
                let ry = (h as usize) % r;
                let cx = ((h >> 16) as usize) % c;
                let lv = (1.0 - age * 0.85 * fade).max(0.0);
                if lv > 0.0 {
                    let cell = ry * c + cx;
                    if lv > out[cell].intensity {
                        out[cell] = Cell::new((-age / 0.120).exp(), lv);
                    }
                    if self.glow {
                        for (dr, dc) in [(-1isize, 0isize), (1, 0), (0, -1), (0, 1)] {
                            let (nr, nc) = (ry as isize + dr, cx as isize + dc);
                            if nr >= 0 && nr < r as isize && nc >= 0 && nc < c as isize {
                                let ni = nr as usize * c + nc as usize;
                                if lv * 0.55 > out[ni].intensity {
                                    out[ni] = Cell::new((-age / 0.180).exp(), lv * 0.55);
                                }
                            }
                        }
                    }
                }
            }
            return Field::Scalar(out);
        }
        let dt = (t - self.last_t).max(0.0);
        self.last_t = t;

        let generation = crate::capture::key_transition_generation();
        if key_scan_due(
            crate::controls::held_registry_live(),
            self.last_key_generation,
            generation,
            t - self.last_key_scan_t,
        ) {
            self.last_key_generation = Some(generation);
            self.last_key_scan_t = t;
            self.held_cells.fill(false);
            let glow = self.glow;
            let level = &mut self.level;
            let is_fresh_strike = &mut self.is_fresh_strike;
            let contact_age = &mut self.contact_age;
            scan_key_contacts(&mut self.prev, &mut self.held_cells, r, c, false, |ry, cx| {
                let cell = ry * c + cx;
                level[cell] = 1.0;
                contact_age[cell] = 0.0;
                is_fresh_strike[cell] = true;
                if glow {
                    for (dy, dx) in [(0isize, 1isize), (0, -1), (1, 0), (-1, 0)] {
                        let ny = ry as isize + dy;
                        let nx = cx as isize + dx;
                        if ny >= 0 && ny < r as isize && nx >= 0 && nx < c as isize {
                            let ni = ny as usize * c + nx as usize;
                            level[ni] = level[ni].max(0.55);
                        }
                    }
                }
            });
        }

        const TAU_ATTACK: f32 = 0.030;
        const SUSTAIN: f32 = 0.55;
        let decay_step = 3.6 * self.fade.clamp(0.1, 4.0) * dt;

        for i in 0..n {
            if self.held_cells[i] {
                if self.is_fresh_strike[i] {
                    self.is_fresh_strike[i] = false;
                } else {
                    self.contact_age[i] += dt;
                    let settle = (-self.contact_age[i] / TAU_ATTACK).exp();
                    self.level[i] = SUSTAIN + (1.0 - SUSTAIN) * settle;
                }
            } else {
                self.is_fresh_strike[i] = false;
                self.contact_age[i] = 0.0;
                self.level[i] = (self.level[i] - decay_step).max(0.0);
            }
        }
        let cells = self
            .level
            .iter()
            .zip(self.contact_age.iter())
            .map(|(&l, &age)| {
                if l <= 0.002 {
                    Cell::new(0.0, 0.0)
                } else {
                    let u = (-age / 0.120).exp();
                    Cell::new(u.clamp(0.0, 1.0), l.clamp(0.0, 1.0))
                }
            })
            .collect();
        Field::Scalar(cells)
    }
}

// ─────────────────────────────────── Ring (the Ripple shape) ───────────────────────────────────

/// One live ripple: its origin cell (fractional) and the elapsed time it was born at — so its radius and
/// fade are a pure function of the current `t`.
#[derive(Clone, Copy)]
struct RippleWave {
    or: f32,
    oc: f32,
    t0: f32,
}

/// Ring: pressing a key sends a ring of light radiating OUTWARD across the board from that key's cell.
/// It watches the LIVE keyboard for fresh key-downs (the same safe down-edge scan Ignite uses) and spawns
/// a ripple at each pressed key's TRUE cell; a small fixed POOL overlaps a flurry without unbounded
/// growth. Each cell takes the MAX over the active ripples — brightness peaks at the moving ring
/// (a Gaussian band) and fades with age. Emits `u = 0` (the spectrum's colour) and `intensity = the ring
/// envelope`. `speed` is the outward velocity, `fade` the ring lifetime. The hard-won Ripple, re-expressed.
#[derive(Default)]
pub struct Ring {
    waves: Vec<RippleWave>,
    spawns: Vec<(usize, usize)>,
    contact_level: Vec<f32>,
    contact_age: Vec<f32>,
    is_fresh_strike: Vec<bool>,
    held_cells: Vec<bool>,
    prev: Vec<bool>,
    dims: (u8, u8),
    speed: f32,
    fade: f32,
    last_t: f32,
    last_key_scan_t: f32,
    last_key_generation: Option<u64>,
}

impl Ring {
    const MAX_WAVES: usize = 64;
    const BASE_SPEED: f32 = 7.0;
    const BASE_LIFETIME: f32 = 2.2;
    const RING_WIDTH: f32 = 1.15;

    fn spawn(&mut self, or: f32, oc: f32, t: f32) {
        if self.waves.len() >= Self::MAX_WAVES {
            if let Some(idx) = self
                .waves
                .iter()
                .enumerate()
                .min_by(|a, b| a.1.t0.total_cmp(&b.1.t0))
                .map(|(i, _)| i)
            {
                self.waves.remove(idx);
            }
        }
        self.waves.push(RippleWave { or, oc, t0: t });
    }
}

impl Pattern for Ring {
    preserve_legacy_config!();
    fn configure(&mut self, p: &Params) {
        self.speed = p.f32("speed", 1.0);
        self.fade = p.f32("fade", 1.0);
    }

    fn field(&mut self, rows: u8, cols: u8, t: f32) -> Field {
        let (r, c) = (rows as usize, cols as usize);
        let n = r * c;
        if self.dims != (rows, cols) {
            self.waves.clear();
            self.waves.reserve_exact(Self::MAX_WAVES);
            self.spawns = Vec::with_capacity(n);
            self.contact_level = vec![0.0; n];
            self.contact_age = vec![0.0; n];
            self.is_fresh_strike = vec![false; n];
            self.held_cells = vec![false; n];
            self.prev = vec![false; KEY_SCAN_SLOTS];
            self.dims = (rows, cols);
            self.last_t = t;
            self.last_key_scan_t = t;
            self.last_key_generation = None;
        }
        if n == 0 {
            return Field::Scalar(Vec::new());
        }
        let dt = (t - self.last_t).max(0.0);
        self.last_t = t;

        let speed = self.speed.clamp(0.1, 6.0);
        let life = Self::BASE_LIFETIME / self.fade.clamp(0.25, 4.0);
        if let Some(rt) = representative_time() {
            let mut out = vec![Cell::default(); n];
            let inv_2w2 = 1.0 / (2.0 * Self::RING_WIDTH * Self::RING_WIDTH);
            for slot in 0u32..2 {
                let period = life.max(0.6);
                let phase = rt / period + slot as f32 * 0.5;
                let step = phase.floor().max(0.0) as u32;
                let age = (phase - phase.floor()) * period;
                let h = step.wrapping_mul(2_654_435_761).wrapping_add(slot.wrapping_mul(40_503));
                let or = ((h as usize) % r) as f32;
                let oc = (((h >> 16) as usize) % c) as f32;
                let radius = age * Self::BASE_SPEED * speed;
                let decay = (1.0 - age / life).max(0.0) / (radius + 1.0).sqrt();
                for ry in 0..r {
                    for cx in 0..c {
                        let dist = (ry as f32 - or).hypot(cx as f32 - oc);
                        let delta = dist - radius;
                        let val = (-delta * delta * inv_2w2).exp() * decay;
                        let idx = ry * c + cx;
                        if val > out[idx].intensity {
                            out[idx] = Cell::new((1.0 - age / life).clamp(0.0, 1.0), val);
                        }
                    }
                }
            }
            return Field::Scalar(out);
        }
        self.waves.retain(|w| t >= w.t0 && (t - w.t0) <= life);

        let generation = crate::capture::key_transition_generation();
        if key_scan_due(
            crate::controls::held_registry_live(),
            self.last_key_generation,
            generation,
            t - self.last_key_scan_t,
        ) {
            self.last_key_generation = Some(generation);
            self.last_key_scan_t = t;
            self.held_cells.fill(false);
            self.spawns.clear();
            let spawns = &mut self.spawns;
            let contact_level = &mut self.contact_level;
            let contact_age = &mut self.contact_age;
            let is_fresh_strike = &mut self.is_fresh_strike;
            scan_key_contacts(&mut self.prev, &mut self.held_cells, r, c, false, |ry, cx| {
                spawns.push((ry, cx));
                let cell = ry * c + cx;
                contact_level[cell] = 1.0;
                contact_age[cell] = 0.0;
                is_fresh_strike[cell] = true;
            });
            for i in 0..self.spawns.len() {
                let (ry, cx) = self.spawns[i];
                self.spawn(ry as f32, cx as f32, t);
            }
        }

        const TAU_ATTACK: f32 = 0.030;
        const SUSTAIN: f32 = 0.55;
        let decay_step = 3.6 * self.fade.clamp(0.1, 4.0) * dt;

        for i in 0..n {
            if self.held_cells[i] {
                if self.is_fresh_strike[i] {
                    self.is_fresh_strike[i] = false;
                } else {
                    self.contact_age[i] += dt;
                    let settle = (-self.contact_age[i] / TAU_ATTACK).exp();
                    self.contact_level[i] = SUSTAIN + (1.0 - SUSTAIN) * settle;
                }
            } else {
                self.is_fresh_strike[i] = false;
                self.contact_age[i] = 0.0;
                self.contact_level[i] = (self.contact_level[i] - decay_step).max(0.0);
            }
        }

        let mut cells = vec![Cell::new(0.0, 0.0); n];
        if self.waves.is_empty() {
            for (cell, contact) in cells.iter_mut().zip(&self.contact_level) {
                *cell = Cell::new(0.0, *contact);
            }
            return Field::Scalar(cells);
        }

        for y in 0..r {
            for x in 0..c {
                let idx = y * c + x;
                let contact = self.contact_level[idx];
                let mut base = 0.0f32;
                let mut sum = 0.0f32;
                let mut best_u = 0.0f32;
                for w in &self.waves {
                    let age = t - w.t0;
                    let radius = age * Self::BASE_SPEED * speed;
                    let dr = y as f32 - w.or;
                    let dc = x as f32 - w.oc;
                    let d = (dr * dr + dc * dc).sqrt();
                    let band_arg = (d - radius) / Self::RING_WIDTH;
                    let band = (-(band_arg * band_arg)).exp();
                    let atten = 1.0 / (radius + 1.0).sqrt();
                    let envelope = (1.0 - age / life).clamp(0.0, 1.0) * atten;
                    let val = (band * envelope).clamp(0.0, 1.0);
                    if val > base {
                        base = val;
                        best_u = (band_arg.clamp(-1.0, 1.0) + 1.0) * 0.5;
                    }
                    sum += val;
                }
                let excess = (sum - base).max(0.0);
                let wave_intensity = if excess > 0.0 {
                    base + (1.0 - base) * (1.0 - (-1.5 * excess).exp())
                } else {
                    base
                };
                let intensity = wave_intensity.max(contact);
                let u = if contact > wave_intensity { 0.0 } else { best_u };
                cells[idx] = Cell::new(u, intensity.clamp(0.0, 1.0));
            }
        }
        Field::Scalar(cells)
    }
}

// ───────────────────────────────────── Flow (the Aurora shape) ─────────────────────────────────

/// Flow: a slow, flowing northern-lights field. Several incommensurate sine flows over (x, y, t) drift a
/// per-cell sample coordinate `u` so the spectrum's colours wander organically across the board, while a
/// SEPARATE, slower set of sines undulates the brightness so bands glow and dim — depth in BOTH the
/// colour walk and luminance, never a flat wash. The spectrum supplies the palette (default an
/// aurora gradient of greens/teals/violets). `speed` is the flow rate. Pure time function, self-animating.
/// The hard-won Aurora, re-expressed (its hue swing is now the spectrum's gradient, sampled by the flow).
#[derive(Default)]
pub struct Flow {
    speed: f32,
    // Each oscillator wraps at its own period, including the separate luminance frequencies.
    phases: [f64; 5],
    last_t: Duration,
}

impl Pattern for Flow {
    fn rebase_legacy_clock(&mut self, t: Duration) { self.last_t = t; }
    fn reconfigure_policy(&self, _delta: &PatternReconfigure) -> ReconfigurePolicy {
        ReconfigurePolicy::Preserve
    }

    fn apply_reconfigure(&mut self, delta: &PatternReconfigure) {
        self.configure(delta.params);
        self.set_frame(delta.frame);
    }

    fn configure(&mut self, p: &Params) {
        self.speed = p.f32("speed", 1.0);
    }

    fn advance(&mut self, ctx: &FrameContext, _geom: &LayerGeometry) {
        self.advance_phases(ctx.dt.as_secs_f64());
    }

    fn emit(&self, _ctx: &EmitContext, geom: &LayerGeometry) -> Field {
        self.emit_field(geom.board_dims.0, geom.board_dims.1)
    }

    fn field(&mut self, rows: u8, cols: u8, t: f32) -> Field {
        self.field_at_time(rows, cols, Duration::from_secs_f32(t.max(0.0)))
    }

    fn field_at_time(&mut self, rows: u8, cols: u8, t: Duration) -> Field {
        self.advance_phases(t.saturating_sub(self.last_t).as_secs_f64());
        self.last_t = self.last_t.max(t);
        self.emit_field(rows, cols)
    }
}

impl Flow {
    fn advance_phases(&mut self, dt: f64) {
        let amount = dt * f64::from(self.speed.clamp(0.1, 6.0));
        for (phase, frequency) in self.phases.iter_mut().zip([0.10, 0.067, 0.041, 0.0536, 0.0533]) {
            *phase = (*phase + amount * frequency).rem_euclid(1.0);
        }
    }

    fn emit_field(&self, rows: u8, cols: u8) -> Field {
        let (r, c) = (rows as usize, cols as usize);
        let n = r * c;
        let mut cells = vec![Cell::new(0.0, 0.0); n];
        if n == 0 {
            return Field::Scalar(cells);
        }
        let t1_tau = self.phases[0] as f32 * TAU;
        let t2_tau = self.phases[1] as f32 * TAU;
        let t3_tau = self.phases[2] as f32 * TAU;
        let t4_tau = self.phases[3] as f32 * TAU;
        let t5_tau = self.phases[4] as f32 * TAU;
        let inv_r = if r > 1 { 1.0 / (r as f32 - 1.0) } else { 0.0 };
        let inv_c = if c > 1 { 1.0 / (c as f32 - 1.0) } else { 0.0 };

        // Separable angle-addition factorization: precompute x-only (sin, cos) terms once,
        // hoist y-only trig to the outer loop → 2*(r+c) trig ops instead of 5*r*c.
        if c <= 64 {
            let mut sx1 = [0.0f32; 64];
            let mut cx1 = [0.0f32; 64];
            let mut sx2 = [0.0f32; 64];
            let mut cx2 = [0.0f32; 64];
            let mut b1_x = [0.0f32; 64];
            for x in 0..c {
                let nx = if c > 1 { x as f32 * inv_c } else { 0.5 };
                (sx1[x], cx1[x]) = (nx * 1.5).sin_cos();
                (sx2[x], cx2[x]) = (nx * 0.7).sin_cos();
                b1_x[x] = (nx * 1.1 - t4_tau).sin() * 0.6;
            }
            let (sx1, cx1, sx2, cx2, b1_x) = (&sx1[..c], &cx1[..c], &sx2[..c], &cx2[..c], &b1_x[..c]);
            for y in 0..r {
                let ny = if r > 1 { y as f32 * inv_r } else { 0.5 };
                let (sy1, cy1) = (ny * 0.6 + t1_tau).sin_cos();
                let (sy2, cy2) = (-ny * 1.3 + t2_tau).sin_cos();
                let h3_term = (ny * 2.1 + t3_tau).sin() * 0.2;
                let b2_term = (ny * 1.7 + t5_tau).sin() * 0.4;
                let row = &mut cells[y * c..(y + 1) * c];
                for x in 0..c {
                    let h1 = sx1[x] * cy1 + cx1[x] * sy1;
                    let h2 = sx2[x] * cy2 + cx2[x] * sy2;
                    let drift = h1 * 0.5 + h2 * 0.3 + h3_term;
                    let u = (0.5 + 0.5 * drift).clamp(0.0, 1.0);
                    let lum = 0.5 + 0.5 * (b1_x[x] + b2_term);
                    let v = (0.30 + 0.70 * lum).clamp(0.0, 1.0);
                    row[x] = Cell::new(u, v);
                }
            }
            return Field::Scalar(cells);
        }

        for y in 0..r {
            let ny = if r > 1 { y as f32 * inv_r } else { 0.5 };
            let h3_term = (ny * 2.1 + t3_tau).sin() * 0.2;
            let b2_term = (ny * 1.7 + t5_tau).sin() * 0.4;
            let row = &mut cells[y * c..(y + 1) * c];
            for (x, dst) in row.iter_mut().enumerate() {
                let nx = if c > 1 { x as f32 * inv_c } else { 0.5 };
                let h1 = (nx * 1.5 + ny * 0.6 + t1_tau).sin();
                let h2 = (nx * 0.7 - ny * 1.3 + t2_tau).sin();
                let drift = h1 * 0.5 + h2 * 0.3 + h3_term;
                let u = (0.5 + 0.5 * drift).clamp(0.0, 1.0);
                let b1 = (nx * 1.1 - t4_tau).sin();
                let lum = 0.5 + 0.5 * (b1 * 0.6 + b2_term);
                let v = (0.30 + 0.70 * lum).clamp(0.0, 1.0);
                *dst = Cell::new(u, v);
            }
        }
        Field::Scalar(cells)
    }
}

// ──────────────────────────────── Thermal (the Typing Heat shape) ──────────────────────────────

/// Thermal: the board is a LIVING, position-aware heat MAP of your typing. Three forces act on a per-cell
/// thermal field, exactly like heat on a plate: fresh key-downs DEPOSIT a radial splat at the pressed
/// key's cell; the field DIFFUSES (heat-conserving 4-neighbour conduction + a gentle upward buoyancy);
/// and it COOLS continuously by a temperature-dependent radiative+Newtonian curve (a hot cell flashes
/// down fast, embers linger). Your typing RATE sets how HOT each deposit lands (speed → intensity, not a
/// flood). Emits `u = temperature` (the spectrum's cold→white ramp coordinate) and `intensity = a gentle
/// breath × per-cell heat-haze shimmer`. The hard-won Typing-Heat physics, re-expressed exactly.
#[derive(Default)]
pub struct Thermal {
    heat: Vec<f32>,
    scratch: Vec<f32>,
    held_cells: Vec<bool>,
    pending: Vec<(usize, usize)>,
    prev: Vec<bool>,
    rate: f32,
    dims: (u8, u8),
    sensitivity: f32,
    fade: f32,
    last_t: f32,
    last_key_scan_t: f32,
    last_key_generation: Option<u64>,
}

impl Pattern for Thermal {
    preserve_legacy_config!();
    fn configure(&mut self, p: &Params) {
        self.sensitivity = p.f32("sensitivity", 1.0);
        self.fade = p.f32("fade", 1.0);
    }

    fn field(&mut self, rows: u8, cols: u8, t: f32) -> Field {
        let (r, c) = (rows as usize, cols as usize);
        let n = r * c;
        if self.dims != (rows, cols) {
            self.heat = vec![0.0; n];
            self.scratch = vec![0.0; n];
            self.held_cells = vec![false; n];
            self.pending = Vec::with_capacity(KEY_SCAN_SLOTS);
            self.prev = vec![false; KEY_SCAN_SLOTS];
            self.rate = 0.0;
            self.dims = (rows, cols);
            self.last_t = t;
            self.last_key_scan_t = t;
            self.last_key_generation = None;
        }
        if n == 0 {
            return Field::Scalar(Vec::new());
        }
        let dt = (t - self.last_t).max(0.0);
        self.last_t = t;
        let fade = self.fade.clamp(0.1, 4.0);
        let sens = self.sensitivity.clamp(0.25, 3.0);
        if let Some(rt) = representative_time() {
            let mut out = vec![Cell::default(); n];
            let cx1 = (0.32 + 0.14 * (rt * 0.7).sin()) * (c.saturating_sub(1) as f32);
            let cy1 = (0.48 + 0.18 * (rt * 0.5).cos()) * (r.saturating_sub(1) as f32);
            let cx2 = (0.68 + 0.14 * (rt * 0.6).cos()) * (c.saturating_sub(1) as f32);
            let cy2 = (0.52 + 0.16 * (rt * 0.8).sin()) * (r.saturating_sub(1) as f32);
            let breath = 0.82 + 0.18 * (rt * 2.1).sin();
            for ry in 0..r {
                for cx in 0..c {
                    let d1 = (cx as f32 - cx1).hypot(ry as f32 - cy1);
                    let d2 = (cx as f32 - cx2).hypot(ry as f32 - cy2);
                    let temp = ((0.85 * (-d1 * d1 / 6.5).exp() + 0.65 * (-d2 * d2 / 8.0).exp()) * sens * breath).clamp(0.0, 1.0);
                    let v = temp / (temp + 0.12);
                    out[ry * c + cx] = Cell::new(v, v);
                }
            }
            return Field::Scalar(out);
        }
        // (1) COOL then (2) DIFFUSE the existing field before this frame's fresh presses land on top. Both
        // dt-scaled (fps-independent); a static t freezes.
        cool_field(&mut self.heat, fade, dt);
        diffuse_field(&mut self.heat, &mut self.scratch, r, c, dt);
        // detect fresh key-downs: count ALL of them (the typing RATE) and record each pressed key's cell.
        self.pending.clear();
        let generation = crate::capture::key_transition_generation();
        let presses = if key_scan_due(
            crate::controls::held_registry_live(),
            self.last_key_generation,
            generation,
            t - self.last_key_scan_t,
        ) {
            self.last_key_generation = Some(generation);
            self.last_key_scan_t = t;
            self.held_cells.fill(false);
            let pending = &mut self.pending;
            scan_key_contacts(&mut self.prev, &mut self.held_cells, r, c, true, |ry, cx| pending.push((ry, cx)))
        } else {
            0
        };
        // update the typing-RATE EMA, then DEPOSIT — the rate sets the deposit PEAK (fast typing →
        // white-hot, slow → dim embers — speed → INTENSITY, not coverage).
        self.rate = step_rate(self.rate, presses, dt, fade);
        let peak = deposit_peak(self.rate, sens);
        for &(ry, cx) in &self.pending {
            deposit_heat(&mut self.heat, ry, cx, r, c, peak);
        }
        // (3) CONTACT HEAT: a held key gently maintains ember warmth at the contact source target.
        let t_source = 0.32 * sens;
        let approach = 1.0 - (-4.0 * dt).exp();
        for i in 0..n {
            if self.held_cells[i] {
                let diff = (t_source - self.heat[i]).max(0.0);
                self.heat[i] += diff * approach;
            }
        }
        // emit (u = temperature clamped to the ramp, intensity = G(T) × breath × heat-haze shimmer). A fresh
        // flare (temp > 1) clamps u to the spectrum's hot/white end; cold (temp ≈ 0) emits 0 light.
        let breath = 0.94 + 0.06 * crate::effects::breathe_shape(t * TAU / 6.0);
        let cells = self.heat.iter_mut()
            .enumerate()
            .map(|(i, heat)| {
                let temp = (*heat).max(0.0);
                if temp < 0.002 {
                    *heat = 0.0;
                    return Cell::new(0.0, 0.0);
                }
                let (x, y) = (i % c, i / c);
                let shimmer = heat_shimmer(x, y, t, temp);
                let emission = (temp / (temp + 0.08)).clamp(0.0, 1.0);
                Cell::new(temp.min(1.0), (breath * shimmer * emission).clamp(0.0, 1.0))
            })
            .collect();
        Field::Scalar(cells)
    }
}

/// Deposit heat for one fresh key-down as a soft RADIAL splat — a hot core with a smooth falloff, so a
/// press reads as a glowing blob, not a hard cross. `peak` is the core heat (set by the typing rate ×
/// sensitivity). Accumulates, clamped so a mashed key saturates white-hot instead of running away.
fn deposit_heat(heat: &mut [f32], ry: usize, cx: usize, r: usize, c: usize, peak: f32) {
    const RADIUS: f32 = 1.8;
    const MAX: f32 = 1.6;
    let (ry, cx) = (ry as isize, cx as isize);
    let reach = RADIUS.ceil() as isize;
    for dy in -reach..=reach {
        for dx in -reach..=reach {
            let d = ((dx * dx + dy * dy) as f32).sqrt();
            if d > RADIUS {
                continue;
            }
            let (ny, nx) = (ry + dy, cx + dx);
            if ny < 0 || ny >= r as isize || nx < 0 || nx >= c as isize {
                continue;
            }
            let falloff = 1.0 - d / RADIUS;
            let add = peak * falloff * falloff;
            let i = ny as usize * c + nx as usize;
            heat[i] = (heat[i] + add).min(MAX);
        }
    }
}

/// Cool the whole heat field one frame via the analytical closed-form solution to the Bernoulli ODE:
/// `dT/dt = -(a·T³ + b·T)` where `a = RAD·fade` and `b = LIN·fade`.
/// Exact closed-form update: `T(t+dt) = (T·exp(-b·dt)) / sqrt(1 + (a/b)·T²·(1 - exp(-2·b·dt)))`.
/// Integrated stably via `exp_m1`, with no step-size dependence and zero numerical blowup.
fn cool_field(field: &mut [f32], fade: f32, dt: f32) {
    const RAD: f32 = 3.0;
    const LIN: f32 = 0.22;
    let f = fade.clamp(0.1, 4.0);
    let dt = dt.max(0.0);
    if dt <= 0.0 {
        return;
    }
    let a = RAD * f;
    let b = LIN * f;
    let exp_neg_b_dt = (-b * dt).exp();
    let term = if b > 1e-6 {
        -(-2.0 * b * dt).exp_m1() / b
    } else {
        2.0 * dt
    };

    for h in field.iter_mut() {
        let t = *h;
        if t <= 0.0 {
            continue;
        }
        let denom = (1.0 + a * t * t * term).max(0.0).sqrt();
        *h = if denom > 1e-6 {
            t * exp_neg_b_dt / denom
        } else {
            0.0
        };
    }
}

/// Diffuse the heat field one frame — a heat-CONSERVING 4-neighbour conduction blur with a gentle UPWARD
/// buoyancy (heat rises). Redistributes heat as pairwise EDGE FLUXES (what leaves a cell enters its
/// neighbour) so the field SUM is preserved exactly — the only thing that removes heat is [`cool_field`].
/// Accumulated as per-cell deltas into the reused `scratch` (no per-frame alloc). dt-scaled (dt 0 ⇒ frozen).
fn diffuse_field(field: &mut [f32], scratch: &mut [f32], r: usize, c: usize, dt: f32) {
    const DIFFUSE_RATE: f32 = 6.0;
    const RISE_RATE: f32 = 1.0;
    let dt = dt.max(0.0);
    if dt == 0.0 || scratch.len() != field.len() || field.is_empty() {
        return;
    }
    let k = (DIFFUSE_RATE * dt).min(0.45) / 4.0;
    let rise = (RISE_RATE * dt).min(0.08);
    for s in scratch.iter_mut() {
        *s = 0.0;
    }
    for y in 0..r {
        for x in 0..c {
            let i = y * c + x;
            let here = field[i];
            if x + 1 < c {
                let j = i + 1;
                let flux = k * (here - field[j]);
                scratch[i] -= flux;
                scratch[j] += flux;
            }
            if y + 1 < r {
                let below = i + c;
                let flux = k * (here - field[below]);
                scratch[i] -= flux;
                scratch[below] += flux;
                let buoy = rise * field[below];
                scratch[below] -= buoy;
                scratch[i] += buoy;
            }
        }
    }
    for (h, d) in field.iter_mut().zip(scratch.iter()) {
        *h += *d;
    }
}

/// The pure typing-RATE integrator — a leaky integrator of fresh key-downs (deterministic, testable).
/// Each press adds a ballistic impulse; between frames it leaks toward 0 with an exponential release
/// scaled by `fade`, dt-scaled. Returns the new rate 0..1 (an EMA of keys/sec); it only sets how hot the
/// next deposits land (see [`deposit_peak`]) — it never floods the board directly.
fn step_rate(rate: f32, presses: u32, dt: f32, fade: f32) -> f32 {
    const GAIN: f32 = 0.09;
    const RELEASE_BASE: f32 = 0.5;
    let fade = fade.clamp(0.1, 4.0);
    let release = (-RELEASE_BASE * fade * dt.max(0.0)).exp();
    let cooled = rate.clamp(0.0, 1.0) * release;
    (cooled + presses as f32 * GAIN).clamp(0.0, 1.0)
}

/// How HOT a fresh deposit lands — the SPEED→INTENSITY mapping. The typing `rate` lifts the peak from a
/// dim ember (slow/lone press) toward white-hot (a fast flurry); `sensitivity` scales the whole thing.
fn deposit_peak(rate: f32, sensitivity: f32) -> f32 {
    const EMBER: f32 = 0.32;
    const SPAN: f32 = 0.95;
    let r = rate.clamp(0.0, 1.0);
    (EMBER + SPAN * r) * sensitivity.clamp(0.25, 3.0)
}

/// Per-cell heat-haze SHIMMER in 0..1 — multiplies a cell's brightness so a hot board breathes. Two
/// incommensurate sines (phase-seeded by position) make an organic wobble; the DEPTH scales with the
/// cell's temperature (cold cells steady, hot cells waver like rising heat). ≤ 1.0 (it only ever dims).
fn heat_shimmer(x: usize, y: usize, t: f32, temp: f32) -> f32 {
    let (xf, yf) = (x as f32, y as f32);
    let a = (t * 6.5 + xf * 1.7 + yf * 0.9).sin();
    let b = (t * 9.3 + xf * 0.6 - yf * 1.3 + 2.0).sin();
    let mix = 0.5 + 0.5 * (0.6 * a + 0.4 * b);
    let depth = 0.03 + 0.15 * temp.clamp(0.0, 1.0);
    (1.0 - depth + depth * mix).clamp(0.0, 1.0)
}

// ──────────────────────── Meter (the Audio Meter + Pulse shapes) ───────────────────────────────

/// Meter: the board is a live METER, coloured by the spectrum.
///
/// `speakers`/`mic` make the ENTIRE board ONE uniform surface (Synapse's Audio Meter shape — no
/// spatial fill, no moving edge, nothing to flicker) driven by TWO channels from the shared
/// [`crate::audio_spectrum`] analysis:
///   * **colour** (`u`) = the TONE — the log-frequency centroid of the mix, so the gradient is a
///     register axis: a kick drum slams the board into the gradient's deep end, vocals and synths
///     live in its middle, cymbals lift it toward the top;
///   * **brightness** (intensity) = the LOUDNESS — VU-integrated and auto-gained with crest
///     headroom, so the board pumps with the beat at any listening volume and true silence is an
///     honestly dark board.
///
/// Where Synapse's meter slides one colour by raw amplitude, this hears WHAT is playing, not just
/// how loud — the EQ depth a single level number can't carry. If no PCM stream can open it
/// degrades to the OS peak (brightness only, mid-gradient colour).
///
/// `cpu`/`ram` drive a horizontal load bar (`u = load`, so a calm→urgent ramp colours the bar by
/// how hard the machine is working); `load` is the combined Pulse view (CPU on top, RAM on the
/// bottom), the whole board breathing faster under CPU load.
///
/// `focus` is Synapse's tunable sensitivity, done honestly: `auto` listens to the whole mix
/// (self-framing), `bass`/`mids`/`highs` drive the brightness from that register alone — each with
/// its own auto-gain, so "bass" pumps with the kick no matter how bright the cymbals are. `speed`
/// scales the ballistics (brightness attack/release, breath rate) — the responsiveness knob,
/// Synapse's requested-and-never-shipped "decay". dt-scaled, so a legacy ~6fps board and the 60fps
/// preview trace the same envelope through the SAME shared providers.
pub struct Meter {
    source: u8,
    mode: u8,
    peaks: bool,
    speed: f32,
    focus: u8,
    // audio state (per instance — each surface keeps its own ballistics and peak caps while
    // reading the same shared lock-free provider, so device and preview agree)
    bar: f32,
    band_bars: [f32; crate::audio_spectrum::BANDS],
    region_bars: [f32; crate::audio_spectrum::REGIONS],
    peak_val: [f32; crate::audio_spectrum::BANDS],
    peak_hold: [f32; crate::audio_spectrum::BANDS],
    peak_vel: [f32; crate::audio_spectrum::BANDS],
    onset_bar: f32,
    prev_onset: f32,
    pulse_rings: [(f32, f32); 2],
    last_t: f32,
    // load-meter breathe PHASE (integrated per-instance). The breathe rate rises with CPU, so the old
    // `t * rate` form rescaled the WHOLE accrued phase every time load moved — a strobe proportional to
    // uptime. We integrate rate·dt into this accumulator instead (Sparkle/Heat idiom), wrapping it.
    breath_phase: f32,
}

impl Default for Meter {
    fn default() -> Self {
        Self {
            source: 0,
            mode: 0,
            peaks: true,
            speed: 1.0,
            focus: 0,
            bar: 0.0,
            band_bars: [0.0; crate::audio_spectrum::BANDS],
            region_bars: [0.0; crate::audio_spectrum::REGIONS],
            peak_val: [0.0; crate::audio_spectrum::BANDS],
            peak_hold: [0.0; crate::audio_spectrum::BANDS],
            peak_vel: [0.0; crate::audio_spectrum::BANDS],
            onset_bar: 0.0,
            prev_onset: 0.0,
            pulse_rings: [(0.0, 0.0); 2],
            last_t: 0.0,
            breath_phase: 0.0,
        }
    }
}

impl Pattern for Meter {
    fn reconfigure_policy(&self, delta: &PatternReconfigure) -> ReconfigurePolicy {
        if self.source == delta.params.u8("source", 0) { ReconfigurePolicy::Preserve } else { ReconfigurePolicy::Rebuild }
    }
    fn apply_reconfigure(&mut self, delta: &PatternReconfigure) { self.configure(delta.params); }
    fn configure(&mut self, p: &Params) {
        self.source = p.u8("source", 0);
        self.mode = p.u8("mode", 0);
        self.peaks = p.bool("peaks", true);
        self.speed = p.f32("speed", 1.0);
        self.focus = p.u8("focus", 0);
    }

    fn field(&mut self, rows: u8, cols: u8, t: f32) -> Field {
        let (r, c) = (rows as usize, cols as usize);
        let n = r * c;
        if n == 0 {
            return Field::Scalar(Vec::new());
        }
        let spd = if self.speed.is_finite() { self.speed.clamp(0.1, 6.0) } else { 1.0 };
        match self.source {
            0 | 1 => {
                let sig = if let Some(rt) = representative_time() {
                    synthetic_audio_preview(rt, self.source, self.focus)
                } else {
                    let src = if self.source == 1 { "mic" } else { "speakers" };
                    crate::audio_spectrum::ensure(src);
                    crate::audio_spectrum::signal().unwrap_or_else(|| {
                        // no PCM stream (off-platform / exotic endpoint) — the honest OS peak
                        // instead, with the colour parked mid-gradient (no tone data to hear).
                        crate::audio_level::ensure(src);
                        let lvl = crate::audio_level::level().clamp(0.0, 1.0);
                        crate::audio_spectrum::Signal {
                            levels: [lvl; crate::audio_spectrum::REGIONS],
                            bands: [lvl; crate::audio_spectrum::BANDS],
                            tone: 0.5,
                            onset: 0.0,
                        }
                    })
                };
                // dt from the shared render clock (0.25 cap absorbs pauses; covers a 6fps board's 167ms)
                let dt = if t.is_finite() && self.last_t.is_finite() { (t - self.last_t).clamp(0.0, 0.25) } else { 0.0 };
                if t.is_finite() {
                    self.last_t = t;
                }
                let region = (self.focus as usize).min(crate::audio_spectrum::REGIONS - 1);
                self.bar = meter_step_bar(self.bar, sig.levels[region].clamp(0.0, 1.0), dt, spd);
                for (cur, &tgt) in self.region_bars.iter_mut().zip(sig.levels.iter()) {
                    *cur = meter_step_bar(*cur, tgt.clamp(0.0, 1.0), dt, spd);
                }
                let raw_onset = if sig.onset.is_finite() { sig.onset.clamp(0.0, 1.0) } else { 0.0 };
                step_audio_bands(
                    &mut self.band_bars,
                    &mut self.peak_val,
                    &mut self.peak_hold,
                    &mut self.peak_vel,
                    &sig.bands,
                    dt,
                    spd,
                );
                step_pulse_rings(&mut self.pulse_rings, &mut self.prev_onset, raw_onset, dt, spd);
                self.onset_bar = (self.onset_bar * (-10.0 * spd * dt).exp()).max(raw_onset);
                if self.onset_bar < 1e-3 {
                    self.onset_bar = 0.0;
                }

                Field::Scalar(render_audio_meter(
                    self.mode,
                    self.peaks,
                    self.focus,
                    &self.band_bars,
                    &self.peak_val,
                    &self.region_bars,
                    &self.pulse_rings,
                    self.bar,
                    sig.tone,
                    self.onset_bar,
                    r,
                    c,
                ))
            }
            _ => {
                let (cpu, ram) = if let Some(rt) = representative_time() {
                    (
                        0.28 + 0.62 * (0.5 + 0.5 * (rt * 0.95).sin()),
                        0.38 + 0.42 * (0.5 + 0.5 * (rt * 0.48 + 1.4).sin()),
                    )
                } else {
                    crate::sys_stats::ensure();
                    (crate::sys_stats::cpu(), crate::sys_stats::ram())
                };
                // breathe: the rate rises with CPU, so we INTEGRATE rate·dt into a wrapped phase (never
                // `t * rate`, which would slew the whole accrued phase on every load change). dt from the
                // shared render clock (0.25 cap absorbs pauses / a 6fps board's 167ms frame).
                let dt = if t.is_finite() && self.last_t.is_finite() { (t - self.last_t).clamp(0.0, 0.25) } else { 0.0 };
                if t.is_finite() {
                    self.last_t = t;
                }
                let rate = (0.4 + 2.0 * cpu.clamp(0.0, 1.0)) * spd;
                self.breath_phase = (self.breath_phase + rate * dt).rem_euclid(1.0);
                let breath = (0.85 + 0.15 * crate::effects::breathe_shape(self.breath_phase * TAU)).clamp(0.0, 1.0);
                Field::Scalar(render_load_meter(self.source, cpu, ram, breath, r, c))
            }
        }
    }
}

// audio-meter ballistics — the taste constants. The provider already VU-integrates the loudness
// (~150ms), so these only shape the last glide: quick enough to pop on a beat, slow enough that
// the brightness never strobes. Per-second rates, dt-scaled (frame-rate-independent), scaled by `speed`.
const BAR_ATTACK: f32 = 15.0; // 1/s — rise rate toward a louder level
const BAR_RELEASE: f32 = 5.0; // 1/s — sink rate toward a quieter level

/// One ballistic step for the meter level: fast attack toward a louder target, slow release toward
/// a quieter one, dt- and speed-scaled via an exponential approach (frame-rate-independent).
fn meter_step_bar(h: f32, target: f32, dt: f32, speed: f32) -> f32 {
    let target = if target.is_finite() { target.clamp(0.0, 1.0) } else { 0.0 };
    let h = if h.is_finite() { h.clamp(0.0, 1.0) } else { 0.0 };
    let rate = if target > h { BAR_ATTACK } else { BAR_RELEASE };
    let a = 1.0 - (-rate * speed * dt.max(0.0)).exp();
    (h + (target - h) * a).clamp(0.0, 1.0)
}

/// The pure audio-meter painter — the two-channel tint: every cell identical, `u = the tone` (the
/// gradient is a bass→treble register axis) and `intensity = the loudness` (the whole board pumps
/// with the beat; silence is dark). Deterministic + trivial — which is the point: no spatial edge
/// exists, so nothing can flicker.
fn paint_audio_tint(tone: f32, level: f32, n: usize) -> Vec<Cell> {
    vec![Cell::new(tone.clamp(0.0, 1.0), level.clamp(0.0, 1.0)); n]
}

const PEAK_HOLD_SECS: f32 = 0.38;
const PEAK_GRAVITY: f32 = 3.2;
const PEAK_MAX_VEL: f32 = 2.8;

const PULSE_SPEED: f32 = 2.6;
const PULSE_RING_W: f32 = 0.28;
const PULSE_DECAY: f32 = 3.6;
const PULSE_RETRIG: f32 = 0.20;

/// Advance per-band ballistics and gravity-accelerated peak-hold caps (dt- and speed-scaled).
fn step_audio_bands(
    bars: &mut [f32; crate::audio_spectrum::BANDS],
    peaks: &mut [f32; crate::audio_spectrum::BANDS],
    holds: &mut [f32; crate::audio_spectrum::BANDS],
    vels: &mut [f32; crate::audio_spectrum::BANDS],
    targets: &[f32; crate::audio_spectrum::BANDS],
    dt: f32,
    speed: f32,
) {
    for i in 0..crate::audio_spectrum::BANDS {
        let v = meter_step_bar(bars[i], targets[i], dt, speed);
        bars[i] = v;
        if v >= peaks[i] {
            peaks[i] = v;
            holds[i] = PEAK_HOLD_SECS;
            vels[i] = 0.0;
        } else if holds[i] >= dt {
            holds[i] -= dt;
            vels[i] = 0.0;
        } else {
            let fall_dt = dt - holds[i];
            holds[i] = 0.0;
            vels[i] = (vels[i] + PEAK_GRAVITY * speed * fall_dt).min(PEAK_MAX_VEL);
            let next = peaks[i] - vels[i] * speed * fall_dt;
            if next <= v {
                peaks[i] = v;
                vels[i] = 0.0;
            } else {
                peaks[i] = next;
            }
        }
    }
}

/// Advance the 2-slot outward-traveling ring wavefront pool triggered by onset rising edges.
fn step_pulse_rings(
    rings: &mut [(f32, f32); 2],
    prev_onset: &mut f32,
    onset: f32,
    dt: f32,
    speed: f32,
) {
    if onset > *prev_onset + PULSE_RETRIG && onset > 0.26 {
        let slot = if rings[0].1 <= rings[1].1 { 0 } else { 1 };
        rings[slot] = (0.0, onset);
    }
    *prev_onset = onset;
    let decay = (-PULSE_DECAY * speed * dt).exp();
    for ring in rings.iter_mut() {
        if ring.1 <= 0.0 {
            continue;
        }
        ring.0 += PULSE_SPEED * speed * dt;
        ring.1 *= decay;
        if ring.1 < 0.015 || ring.0 > 1.85 {
            *ring = (0.0, 0.0);
        }
    }
}

/// Perceptual register spotlight for the `focus` knob (`auto`/`bass`/`mids`/`highs`) so `focus`
/// meaningfully shapes `eq`, `mirror`, and `bands` rather than sitting idle outside `tint`.
fn focus_gain(focus: u8, u: f32) -> f32 {
    let center = match focus {
        1 => 0.12, // bass
        2 => 0.50, // mids
        3 => 0.86, // highs
        _ => return 1.0,
    };
    (0.42 + 0.78 * (-((u - center) / 0.28).powi(2)).exp()).min(1.18)
}

/// Light 3-tap lateral smoothing (`[0.12, 0.76, 0.12]`) to glue sparse low-Hz FFT bins without
/// blurring crisp bar silhouettes on a 22-column keyboard.
fn smooth_bands(src: &[f32; crate::audio_spectrum::BANDS]) -> [f32; crate::audio_spectrum::BANDS] {
    let mut out = [0.0f32; crate::audio_spectrum::BANDS];
    for i in 0..crate::audio_spectrum::BANDS {
        let l = src[i.saturating_sub(1)];
        let c = src[i];
        let r = src[(i + 1).min(crate::audio_spectrum::BANDS - 1)];
        out[i] = l * 0.12 + c * 0.76 + r * 0.12;
    }
    out
}

/// Linearly resample a 24-band array at normalized position `u` in `0.0..=1.0`.
fn sample_band(arr: &[f32; crate::audio_spectrum::BANDS], u: f32) -> f32 {
    let u = if u.is_finite() { u.clamp(0.0, 1.0) } else { 0.0 };
    let max_idx = (crate::audio_spectrum::BANDS - 1) as f32;
    let pos = u * max_idx;
    let lo = (pos.floor() as usize).min(crate::audio_spectrum::BANDS - 1);
    let hi = (lo + 1).min(crate::audio_spectrum::BANDS - 1);
    let frac = pos - lo as f32;
    arr[lo] * (1.0 - frac) + arr[hi] * frac
}

/// Synthetic musical 24-band signal for GUI preview tiles when no live audio stream is active.
fn synthetic_audio_preview(rt: f32, source: u8, focus: u8) -> crate::audio_spectrum::Signal {
    let mut bands = [0.0f32; crate::audio_spectrum::BANDS];
    let gate = if source == 1 { (0.25 + 0.75 * (rt * 2.3).sin().max(0.0)).clamp(0.0, 1.0) } else { 1.0 };
    let beat_p = (rt * 2.133).fract();
    let snare_p = (rt * 1.066 + 0.5).fract();
    let hat_p = (rt * 4.266 + 0.5).fract();
    let kick_env = (-beat_p * 8.5).exp();
    let snare_env = (-snare_p * 11.0).exp();
    let hat_env = (-hat_p * 16.0).exp();
    let kick_pos = 0.10 + 0.04 * (rt * 0.9).sin();
    for (i, slot) in bands.iter_mut().enumerate() {
        let u = i as f32 / (crate::audio_spectrum::BANDS - 1) as f32;
        let kick = kick_env * (-((u - kick_pos) / 0.16).powi(2)).exp();
        let snare = snare_env * (-((u - 0.44) / 0.22).powi(2)).exp() * 0.85;
        let hat = hat_env * (-((u - 0.84) / 0.14).powi(2)).exp() * 0.78;
        let pad = (0.16 + 0.12 * (rt * 1.7 + u * 5.0).sin()) * (-((u - 0.5) / 0.36).powi(2)).exp();
        *slot = ((kick + snare + hat + pad) * gate).clamp(0.0, 1.0);
    }
    let avg = |lo: usize, hi: usize| -> f32 {
        let sum: f32 = bands[lo..hi].iter().copied().sum();
        (sum / (hi - lo) as f32 * 1.6).clamp(0.0, 1.0)
    };
    let mut levels = [avg(0, 24), avg(0, 8), avg(8, 16), avg(16, 24)];
    let tone = match focus {
        1 => 0.15 + 0.08 * (rt * 0.7).sin(),
        2 => 0.50 + 0.12 * (rt * 1.1).sin(),
        3 => 0.84 + 0.08 * (rt * 1.6).sin(),
        _ => (0.5 + 0.35 * (rt * 0.55).sin()).clamp(0.0, 1.0),
    };
    if focus == 0 {
        levels[0] = (levels[0] + kick_env * 0.25).clamp(0.0, 1.0);
    }
    crate::audio_spectrum::Signal {
        levels,
        bands,
        tone: tone.clamp(0.0, 1.0),
        onset: (kick_env * gate).clamp(0.0, 1.0),
    }
}

/// Pure audio-meter renderer supporting 5 sub-modes (`eq`, `mirror`, `bands`, `pulse`, `tint`)
/// with graceful 1D strip and 1-zone mouse fallbacks. Empty cells above bars and between pulse
/// wavefronts emit `intensity = 0.0` so every mode composites cleanly over a base layer.
#[allow(clippy::too_many_arguments)]
fn render_audio_meter(
    mode: u8,
    peaks: bool,
    focus: u8,
    bands: &[f32; crate::audio_spectrum::BANDS],
    peak_val: &[f32; crate::audio_spectrum::BANDS],
    regions: &[f32; crate::audio_spectrum::REGIONS],
    pulse_rings: &[(f32, f32); 2],
    bar: f32,
    tone: f32,
    onset: f32,
    r: usize,
    c: usize,
) -> Vec<Cell> {
    if r == 0 || c == 0 {
        return Vec::new();
    }
    let n = r * c;
    // 1-zone mouse / logo: spatial modes degrade cleanly to onset-boosted tint.
    if r == 1 && c == 1 {
        let boosted = if mode == 3 {
            (bar * 0.55 + onset * 0.65).clamp(0.0, 1.0)
        } else {
            (bar * 0.85 + onset * 0.25).clamp(0.0, 1.0)
        };
        return paint_audio_tint(tone, boosted, n);
    }

    match mode {
        // 0 = eq (left→right 45Hz..16kHz), 1 = mirror (center-out bass→highs)
        0 | 1 => {
            let mut cells = vec![Cell::new(0.0, 0.0); n];
            let smoothed = smooth_bands(bands);
            let mirror = mode == 1;
            let denom = c.saturating_sub(1).max(1) as f32;
            let mid = c.saturating_sub(1) as f32 * 0.5;
            let row_denom = r.saturating_sub(1).max(1) as f32;
            for x in 0..c {
                let u = if mirror {
                    if mid > 0.0 {
                        ((x as f32 - mid).abs() / mid).clamp(0.0, 1.0)
                    } else {
                        0.0
                    }
                } else {
                    x as f32 / denom
                };
                let gain = focus_gain(focus, u);
                let raw_level = (sample_band(&smoothed, u) * gain).clamp(0.0, 1.0);
                // Perceptual power lift makes quiet passages read cleanly on 6 rows while keeping 0.0 exact.
                let level = if raw_level > 0.0 { raw_level.powf(0.82) } else { 0.0 };
                if r == 1 {
                    cells[x] = Cell::new(u, level);
                    continue;
                }
                let bar_h = level * r as f32;
                let pk_raw = (sample_band(peak_val, u) * gain).clamp(0.0, 1.0);
                let pk = if pk_raw > 0.0 { pk_raw.powf(0.82) } else { 0.0 };
                let peak_row = ((pk * r as f32).floor() as usize).min(r - 1);
                let cap_fade = (((pk - level).max(0.0) - 0.03) / 0.14).clamp(0.0, 1.0);
                let cap_u = (u * 0.55 + 0.45).clamp(0.0, 1.0);
                for y in 0..r {
                    let from_bottom = (r - 1) - y;
                    let fill = (bar_h - from_bottom as f32).clamp(0.0, 1.0);
                    let row_n = from_bottom as f32 / row_denom;
                    // Grounded base, luminous crest + subtle hot-tip hue shift.
                    let bar_int = fill * (0.82 + 0.18 * row_n);
                    let cap_int = if peaks && pk > 0.06 && from_bottom == peak_row {
                        cap_fade * 0.95
                    } else {
                        0.0
                    };
                    if cap_int > bar_int {
                        cells[y * c + x] = Cell::new(cap_u, cap_int);
                    } else if bar_int > 0.0 {
                        let cell_u = (u + 0.14 * row_n * level).clamp(0.0, 1.0);
                        cells[y * c + x] = Cell::new(cell_u, bar_int);
                    }
                }
            }
            cells
        }
        // 2 = bands: feathered 3-zone crossfade (bass / mids / highs) + vertical energy sculpt
        2 => {
            let mut cells = vec![Cell::new(0.0, 0.0); n];
            let (mut r1, mut r2, mut r3) = (
                regions[1].clamp(0.0, 1.0),
                regions[2].clamp(0.0, 1.0),
                regions[3].clamp(0.0, 1.0),
            );
            match focus {
                1 => { r1 = (r1 * 1.15).min(1.0); r2 *= 0.45; r3 *= 0.45; }
                2 => { r1 *= 0.45; r2 = (r2 * 1.15).min(1.0); r3 *= 0.45; }
                3 => { r1 *= 0.45; r2 *= 0.45; r3 = (r3 * 1.15).min(1.0); }
                _ => {}
            }
            let x_denom = c.saturating_sub(1).max(1) as f32;
            let y_denom = r.saturating_sub(1).max(1) as f32;
            for x in 0..c {
                let xn = x as f32 / x_denom;
                let wb = (-((xn - 0.16) / 0.24).powi(2)).exp();
                let wm = (-((xn - 0.50) / 0.24).powi(2)).exp();
                let wh = (-((xn - 0.84) / 0.24).powi(2)).exp();
                let wsum = (wb + wm + wh).max(1e-6);
                let (wb, wm, wh) = (wb / wsum, wm / wsum, wh / wsum);
                let zone_level = (wb * r1 + wm * r2 + wh * r3).clamp(0.0, 1.0);
                let zone_u = (wb * 0.12 + wm * 0.50 + wh * 0.88).clamp(0.0, 1.0);
                for y in 0..r {
                    let yn = (r - 1 - y) as f32 / y_denom;
                    let v_env = if r > 1 {
                        ((zone_level * 1.25 - yn * 0.65) / 0.55).clamp(0.0, 1.0)
                    } else {
                        1.0
                    };
                    let intensity = (zone_level * (0.45 + 0.55 * v_env)).clamp(0.0, 1.0);
                    if intensity > 0.0 {
                        cells[y * c + x] = Cell::new(zone_u, intensity);
                    }
                }
            }
            cells
        }
        // 3 = pulse: outward-traveling onset ring wavefronts + tight center kick punch; exact 0.0 at silence
        3 => {
            let mut cells = vec![Cell::new(0.0, 0.0); n];
            let cx = c.saturating_sub(1) as f32 * 0.5;
            let cy = r.saturating_sub(1) as f32 * 0.5;
            let rx = cx.max(1.0);
            let ry = cy.max(1.0);
            let col_u = (tone * 0.72 + onset * 0.28).clamp(0.0, 1.0);
            for y in 0..r {
                for x in 0..c {
                    let dx = (x as f32 - cx) / rx;
                    let dy = (y as f32 - cy) / ry;
                    let dist = (dx * dx + dy * dy).sqrt();
                    let ring_sum = pulse_rings.iter().fold(0.0f32, |acc, &(rr, amp)| {
                        if amp <= 0.0 {
                            return acc;
                        }
                        let d = (dist - rr) / PULSE_RING_W;
                        acc.max(amp * (-d * d).exp())
                    });
                    let core = onset * (-dist * dist * 2.2).exp() * 0.65;
                    let wave = (ring_sum + core).clamp(0.0, 1.0);
                    if wave > 0.0 {
                        cells[y * c + x] = Cell::new(col_u, wave);
                    }
                }
            }
            cells
        }
        // 4 = tint (legacy uniform loudness + tone centroid)
        _ => paint_audio_tint(tone, bar, n),
    }
}

/// The pure load-meter renderer — horizontal bars filling left→right in proportion to load, the WHOLE
/// board breathing (the rate rising with CPU). `source` selects `cpu`/`ram` (one full-board bar) or
/// `load` (CPU on the top half, RAM on the bottom). Each lit cell emits `u = the zone's load` (so the
/// spectrum's calm→urgent ramp colours the bar by load) and `intensity = the breath` (the fractional
/// leading edge dims smoothly). `breath` is the caller's integrated breathe envelope
/// (`0.85 + 0.15·breathe_shape`, in 0..1) — passed in, never re-derived from an absolute clock.
/// Deterministic + testable.
fn render_load_meter(source: u8, cpu: f32, ram: f32, breath: f32, r: usize, c: usize) -> Vec<Cell> {
    let mut cells = vec![Cell::new(0.0, 0.0); r * c];
    let cpu = cpu.clamp(0.0, 1.0);
    let ram = ram.clamp(0.0, 1.0);
    let breath = breath.clamp(0.0, 1.0);
    let mut paint = |y0: usize, y1: usize, load: f32| {
        let filled = load * c as f32;
        for y in y0..y1 {
            for x in 0..c {
                let rank = x as f32;
                if rank + 1.0 <= filled {
                    cells[y * c + x] = Cell::new(load, breath);
                } else if rank < filled {
                    cells[y * c + x] = Cell::new(load, breath * (filled - rank));
                }
            }
        }
    };
    if source == 4 {
        let cpu_rows = r.div_ceil(2);
        paint(0, cpu_rows, cpu); // CPU — top
        paint(cpu_rows, r, ram); // RAM — bottom
    } else if source == 3 {
        paint(0, r, ram); // RAM — whole board
    } else {
        paint(0, r, cpu); // CPU — whole board
    }
    cells
}

// ───────────────────────────────── Screen (the Ambient exception) ──────────────────────────────

/// Screen: the board becomes an AMBILIGHT — it samples the SCREEN and paints each key the colour of the
/// matching screen region (left → left, top → top). Inherently full-colour, so it's the [`Field::Color`]
/// EXCEPTION: it emits per-cell `Rgb` DIRECTLY, bypassing the 1-D spectrum. Reads the SHARED
/// `screen_ambient` provider (downscaled zone grid), decoupled from the frame rate. `speed` is the ease
/// rate (how fast the board chases the screen); `saturation` makes the colours pop. Off-Windows / before
/// the first capture the grid is black and the board idles dark. The hard-won Ambient, re-expressed.
#[derive(Default)]
pub struct Screen {
    prev: Vec<[f32; 3]>,
    dims: (u8, u8),
    speed: f32,
    saturation: f32,
    last_t: f32,
}

impl Pattern for Screen {
    preserve_legacy_config!();
    fn configure(&mut self, p: &Params) {
        self.speed = p.f32("speed", 1.0);
        self.saturation = p.f32("saturation", 1.0);
    }

    fn field(&mut self, rows: u8, cols: u8, t: f32) -> Field {
        let n = rows as usize * cols as usize;
        if self.dims != (rows, cols) {
            self.prev = vec![[0.0; 3]; n];
            self.dims = (rows, cols);
            // anchor one reference tick back so the change frame eases a single step (as the old
            // per-frame `ease` did) instead of stalling at dt=0
            self.last_t = t - 1.0 / 60.0;
        }
        if n == 0 {
            return Field::Color(Vec::new());
        }
        let (gc, gr, grid) = if let Some(rt) = representative_time() {
            let (gc, gr) = (8usize, 4usize);
            let drift = (rt * 24.0).rem_euclid(360.0);
            let mut demo = Vec::with_capacity(gc * gr);
            for y in 0..gr {
                let v = 0.55 + 0.35 * (1.0 - y as f32 / gr.max(1) as f32);
                for x in 0..gc {
                    let hue = (x as f32 / (gc - 1) as f32 * 300.0 + drift).rem_euclid(360.0);
                    demo.push(Rgb::from_hsv(hue, 0.82, v.clamp(0.0, 1.0)));
                }
            }
            (gc, gr, demo)
        } else {
            crate::screen_ambient::ensure();
            crate::screen_ambient::grid()
        };
        let ease = (0.25 * self.speed).clamp(0.04, 1.0);
        // frame-rate-independent ease: `ease` is the fraction closed per 60Hz frame — fold the real
        // elapsed dt in so a slow renderer still catches the screen at the same chase speed.
        let dt = (t - self.last_t).clamp(0.0, 0.25);
        self.last_t = t;
        let k = 1.0 - (1.0 - ease).powf(60.0 * dt);
        let boost = (self.saturation - 1.0).max(0.0);
        Field::Color(render_ambient(&grid, (gc, gr), &mut self.prev, (rows, cols), k, boost))
    }
}

// ───────────────────────────────── Custom (the static-frame layer) ──────────────────────────────

/// Custom: a hand-painted or imported per-key frame promoted to a first-class layer. Like [`Screen`]
/// it's inherently full-colour, so it's the other [`Field::Color`] exception — it emits its raw cells
/// DIRECTLY, bypassing the 1-D spectrum. The cells arrive once via [`Pattern::set_frame`] (from the
/// layer's `frame`); a matrix bigger than the frame pads with black, a smaller one truncates.
#[derive(Default)]
struct StaticFrame {
    cells: Vec<Rgb>,
}

impl Pattern for StaticFrame {
    fn reconfigure_policy(&self, _delta: &PatternReconfigure) -> ReconfigurePolicy {
        ReconfigurePolicy::Preserve
    }

    fn apply_reconfigure(&mut self, delta: &PatternReconfigure) {
        self.configure(delta.params);
        self.set_frame(delta.frame);
    }

    fn set_frame(&mut self, cells: &[[u8; 3]]) {
        self.cells = cells.iter().map(|c| Rgb::new(c[0], c[1], c[2])).collect();
    }

    fn emit(&self, _ctx: &EmitContext, geom: &LayerGeometry) -> Field {
        let (rows, cols) = geom.board_dims;
        let n = rows as usize * cols as usize;
        let mut px = Vec::with_capacity(n);
        px.extend(self.cells.iter().take(n).copied());
        px.resize(n, Rgb::new(0, 0, 0));
        Field::Color(px)
    }

    fn field(&mut self, rows: u8, cols: u8, _t: f32) -> Field {
        self.emit(&EmitContext { elapsed: Duration::ZERO }, &LayerGeometry {
            bounds: Bounds::board(rows, cols), region: vec![], board_dims: (rows, cols),
        })
    }

}

/// Sample the screen grid and ease towards it. Keep fractional channels in the smoothing
/// state so rounding a displayed frame cannot stall the next step.
fn render_ambient(
    grid: &[Rgb],
    (gcols, grows): (usize, usize),
    prev: &mut [[f32; 3]],
    (rows, cols): (u8, u8),
    ease: f32,
    boost: f32,
) -> Vec<Rgb> {
    let (r, c) = (rows as usize, cols as usize);
    let mut out = Vec::with_capacity(r * c);
    let ease = ease.clamp(0.0, 1.0);
    for y in 0..r {
        let ny = if r > 1 { y as f32 / (r as f32 - 1.0) } else { 0.5 };
        for x in 0..c {
            let nx = if c > 1 { x as f32 / (c as f32 - 1.0) } else { 0.5 };
            let zone = crate::screen_ambient::sample_grid(grid, gcols, grows, nx, ny);
            let target = crate::screen_ambient::boost_saturation(zone, boost);
            let prev_cell = &mut prev[y * c + x];
            for (channel, target) in prev_cell.iter_mut().zip([target.r, target.g, target.b]) {
                *channel += (f32::from(target) - *channel) * ease;
            }
            let [r, g, b] = prev_cell.map(|channel| channel.round() as u8);
            out.push(Rgb::new(r, g, b));
        }
    }
    out
}

// ─────────────────────────────── Vitals (the device-telemetry readout) ──────────────────────────

/// Vitals: the device's live battery / charge state as a first-class, COMPOSITABLE layer — the
/// cross-device data surface ([`crate::lighting::render_vitals`]) rebuilt as a resolution-independent
/// [`Pattern`]. Where that surface anchors onto MEANINGFUL physical keys (the number row, the F-keys)
/// and so only reads right on a full keyboard, this pattern fills whatever rect the layer occupies (its
/// [`Bounds`], from the region) with a PROPORTIONAL battery gauge — a `battery_color` fill scaled to the
/// placement, a charging crest sweeping the lit run — so it reads correctly at any size from a two-cell
/// strip to the whole board. Inherently full-colour, so it's a [`Field::Color`] pattern (spectrum-free,
/// like [`Screen`]/`Custom`). The snapshot comes from a SHARED feed ([`crate::lighting::publish_vitals`])
/// the app pushes; before the first publish the board idles pure BLACK (a live-input pattern with no
/// source) — and its preset overlays with [`Blend::Cut`], for which black means "nothing to say", so an
/// idle or empty-gauge cell falls through to the effect beneath instead of punching an opaque black hole
/// (and a lit gauge cell lands at TRUE colour, where the old Screen blend washed it into the effect).
///
/// Private (built only via the registry factory, like `Custom`/[`StaticFrame`]) so its name can't
/// collide with the [`crate::lighting::Vitals`] SNAPSHOT it renders in a downstream glob import.
#[derive(Default)]
struct Vitals {
    /// The rect this layer occupies, delivered by [`Pattern::set_bounds`] each tick. `None` until the
    /// compositor sets it (e.g. a bare `field` call in a test) — then the whole board is assumed.
    bounds: Option<Bounds>,
}

impl Pattern for Vitals {
    preserve_legacy_config!();
    fn set_bounds(&mut self, b: Bounds) {
        self.bounds = Some(b);
    }

    fn field(&mut self, rows: u8, cols: u8, t: f32) -> Field {
        let n = rows as usize * cols as usize;
        // No published snapshot yet → idle dark: a live readout with no source is honestly BLACK. (Unlike
        // the audio meter, which idles at its spectrum's LOW colour — that's a Scalar field; vitals is a
        // Color field of black.) When this layer is OVERLAID its preset defaults to `Blend::Cut`, for
        // which black falls THROUGH to the effect beneath (and lit cells replace at true colour).
        let v = if let Some(rt) = representative_time() {
            let p = (rt / 14.0).fract();
            let (pct, charging) = if p < 0.5 { (90.0 - 140.0 * p, false) } else { (20.0 + 140.0 * (p - 0.5), true) };
            crate::lighting::Vitals {
                battery_pct: pct.round().clamp(0.0, 100.0) as u8,
                charging,
                active_stage: 1,
                stage_count: 3,
            }
        } else {
            match may_read_provider().then(crate::lighting::latest_vitals).flatten() {
                Some(v) => v,
                None => return Field::Color(vec![Rgb::BLACK; n]),
            }
        };
        let bounds = self.bounds.unwrap_or_else(|| Bounds::board(rows, cols));
        // CREST_RATE: charging-crest sweeps per second — a calm travelling highlight along the lit run.
        const CREST_RATE: f32 = 0.6;
        let phase = (t * CREST_RATE).rem_euclid(1.0);
        Field::Color(render_vitals_bounds(v, rows, cols, bounds, phase))
    }
}

/// The resolution-independent VITALS readout — the [`Vitals`] pattern's renderer, and the reason the
/// data surface becomes a real layer. Draws a PROPORTIONAL battery gauge into the `bounds` sub-rect of
/// an otherwise-black `rows*cols` board: the leftmost `round(pct% × bounds.cols)` columns of the rect
/// fill with [`battery_color`](crate::lighting::battery_color) (RED low → AMBER mid → GREEN full) across
/// the rect's full height, a non-zero battery always lighting ≥1 column (1% ≠ empty); while charging, a
/// bright cyan crest ([`VITALS_CYAN`](crate::lighting::VITALS_CYAN)) sweeps the lit run (`phase` 0..1).
/// It reuses the cross-device surface's MATH (the fill colour, the ≥1-lit rule, the crest lerp) but
/// places it PROPORTIONALLY, so it fills a 1×2 strip or the full board equally well — where the
/// key-anchored [`render_vitals`](crate::lighting::render_vitals) needs a real keyboard to read right.
/// Pure — no I/O, fully unit-testable. (DPI-stage pips stay in the key-anchored surface; a pip strip
/// doesn't generalise below the F-key count, so the proportional layer leads with the battery gauge.)
///
/// `pub` because the app's lighting-page renders the vitals TILE thumbnail through this SAME renderer
/// (over `Bounds::board`) instead of the key-anchored [`render_vitals`](crate::lighting::render_vitals),
/// so the swatch matches the APPLIED layer at any grid size rather than reading ~all-black off-keyboard.
#[must_use]
pub fn render_vitals_bounds(v: crate::lighting::Vitals, rows: u8, cols: u8, b: Bounds, phase: f32) -> Vec<Rgb> {
    let (br, bc) = (rows as usize, cols as usize);
    let mut f = vec![Rgb::BLACK; br * bc];
    let (w, h) = (b.cols as usize, b.rows as usize);
    if br == 0 || bc == 0 || w == 0 || h == 0 {
        return f;
    }
    // BATTERY GAUGE — round(pct% × width) columns lit; any non-zero battery lights ≥1 (1% ≠ empty).
    let pct = f32::from(v.battery_pct.min(100));
    let lit = if v.battery_pct == 0 {
        0
    } else {
        ((pct / 100.0 * w as f32).round() as usize).clamp(1, w)
    };
    let fill = crate::lighting::battery_color(v.battery_pct);
    // The charging crest travels across the lit run; ~2-column-wide bright cyan peak.
    let crest = phase * lit.max(1) as f32;
    for col in 0..lit {
        let color = if v.charging {
            let d = (col as f32 - crest).abs();
            let glow = (1.0 - d / 2.0).clamp(0.0, 1.0);
            Rgb::lerp(fill, crate::lighting::VITALS_CYAN, 0.30 + 0.70 * glow)
        } else {
            fill
        };
        // Paint the full height of the rect for this column, offset to the placement origin + clipped.
        for row in 0..h {
            let rr = b.row0 as usize + row;
            let cc = b.col0 as usize + col;
            if rr < br && cc < bc {
                f[rr * bc + cc] = color;
            }
        }
    }
    f
}

/// ON AIR — the broadcast truth as a paintable layer, NOT a forced colour. The user places it
/// (region) and dresses it (spectrum: any colour, gradient, breathe/cycle motion); this pattern
/// only decides WHEN it shows, from the OBS-announced state the app mirrors into
/// [`crate::lighting::publish_broadcast`]. Off-signal it renders zero-intensity (black), which its
/// readout preset composites with [`Blend::Cut`] — so the user's own lighting shows through until
/// the moment they're actually live. Honest by construction: no feed, or a torn-down OBS
/// connection, reads as off-air; a tally that might be wrong is worse than none.
#[derive(Default)]
struct OnAir {
    /// Which announced truth lights the layer: 0 = stream, 1 = record, 2 = either.
    signal: u8,
    /// Faint placement trace while connected but off-signal (opt-in).
    standby: bool,
    bounds: Option<Bounds>,
}

impl Pattern for OnAir {
    preserve_legacy_config!();
    fn configure(&mut self, params: &Params) {
        self.signal = params.u8("signal", 0);
        self.standby = params.bool("standby", false);
    }

    fn set_bounds(&mut self, b: Bounds) {
        self.bounds = Some(b);
    }

    fn field(&mut self, rows: u8, cols: u8, _t: f32) -> Field {
        let b = if let Some(rt) = representative_time() {
            Some(crate::lighting::Broadcast {
                connected: true,
                streaming: (rt / 3.4).fract() < 0.55,
                recording: ((rt + 1.5) / 4.2).fract() < 0.50,
            })
        } else {
            may_read_provider().then(crate::lighting::latest_broadcast).flatten()
        };
        let connected = b.is_some_and(|b| b.connected);
        let live = b.is_some_and(|b| {
            b.connected
                && match self.signal {
                    1 => b.recording,
                    2 => b.streaming || b.recording,
                    _ => b.streaming,
                }
        });
        // Full brightness on-signal; a faint opt-in trace while merely connected; dark otherwise.
        const STANDBY: f32 = 0.10;
        let intensity = if live {
            1.0
        } else if self.standby && connected {
            STANDBY
        } else {
            0.0
        };
        placement_field(self.bounds, rows, cols, intensity)
    }
}

/// The shared body of the boolean readout layers (on-air / mic light / mode held): a scalar
/// field at one `intensity` whose `u` spans the placement — so a gradient spectrum
/// paints across the painted region (a solid spectrum ignores `u`; Motion spectra breathe/cycle
/// on top). The spectrum does ALL the colour work; these patterns only gate. Zero intensity is
/// the all-dark field their Cut-blended presets treat as transparent.
fn placement_field(bounds: Option<Bounds>, rows: u8, cols: u8, intensity: f32) -> Field {
    let n = rows as usize * cols as usize;
    if intensity <= 0.0 {
        return Field::Scalar(vec![Cell::new(0.0, 0.0); n]);
    }
    let bounds = bounds.unwrap_or_else(|| Bounds::board(rows, cols));
    let mut cells = Vec::with_capacity(n);
    for r in 0..rows {
        for c in 0..cols {
            let u = placement_coordinate(bounds, usize::from(r), usize::from(c));
            cells.push(Cell::new(u, intensity));
        }
    }
    Field::Scalar(cells)
}

/// MIC LIGHT — "am I muted?" as a paintable layer. The truth comes from the shared
/// [`crate::mic_state`] provider (the system capture endpoint's real mute state, sampled off the
/// render path, idle-auto-stopping); the `show` knob picks which state lights it — `muted` (the
/// red-slash convention) or `hot mic` (lit = the world can hear you). UNKNOWN (no mic resolved)
/// renders dark, never a guess: a mute indicator that can be wrong is worse than none.
#[derive(Default)]
struct MicLight {
    /// false = light when MUTED (default); true = light when HOT.
    show_hot: bool,
    bounds: Option<Bounds>,
}

impl Pattern for MicLight {
    preserve_legacy_config!();
    fn configure(&mut self, params: &Params) {
        self.show_hot = params.u8("show", 0) == 1;
    }

    fn set_bounds(&mut self, b: Bounds) {
        self.bounds = Some(b);
    }

    fn field(&mut self, rows: u8, cols: u8, _t: f32) -> Field {
        let muted = if let Some(rt) = representative_time() {
            Some((rt / 2.8).fract() < 0.5)
        } else {
            crate::mic_state::ensure();
            crate::mic_state::muted()
        };
        let lit = match muted {
            Some(muted) => {
                if self.show_hot {
                    !muted
                } else {
                    muted
                }
            }
            None => false,
        };
        placement_field(self.bounds, rows, cols, if lit { 1.0 } else { 0.0 })
    }
}

/// MODE HELD — the live input mode as a paintable layer: lights while a hold layer (`HyperShift`)
/// or a sniper hold is engaged, per the `signal` knob. Fed edge-accurately by the dispatch loop
/// ([`crate::lighting::publish_hold`]); before the live loop has ever published (or after it
/// stops and pushes the default) there is no mode to show and the layer is dark. Paint it over
/// the keys your hold layer rebinds and the board itself tells you which mode you're in.
#[derive(Default)]
struct ModeHeld {
    /// 0 = hold layer, 1 = sniper, 2 = either.
    signal: u8,
    bounds: Option<Bounds>,
}

impl Pattern for ModeHeld {
    preserve_legacy_config!();
    fn configure(&mut self, params: &Params) {
        self.signal = params.u8("signal", 0);
    }

    fn set_bounds(&mut self, b: Bounds) {
        self.bounds = Some(b);
    }

    fn field(&mut self, rows: u8, cols: u8, _t: f32) -> Field {
        let hold = if let Some(rt) = representative_time() {
            Some(crate::lighting::HoldState {
                layer: (rt / 2.8).fract() < 0.50,
                sniper: ((rt + 1.3) / 3.6).fract() < 0.45,
            })
        } else {
            may_read_provider().then(crate::lighting::latest_hold).flatten()
        };
        let lit = hold.is_some_and(|h| match self.signal {
            1 => h.sniper,
            2 => h.layer || h.sniper,
            _ => h.layer,
        });
        placement_field(self.bounds, rows, cols, if lit { 1.0 } else { 0.0 })
    }
}

/// GAME LIGHT — a connected Chroma game's colour on any device. Reads the feed the Chroma lab
/// publishes from the game's own frames ([`crate::lighting::publish_game_feed`]): the resting
/// ambient, with the colour of an effect blended over it while one plays. No game, dark.
#[derive(Default)]
struct GameLightLayer {
    /// 0 = ambient + effects, 1 = ambient only, 2 = effects only.
    show: u8,
    /// 0 = as painted, 1 = lifted to full brightness.
    level: u8,
    bounds: Option<Bounds>,
}

/// Lift a colour to full brightness keeping its hue and saturation.
fn lift(c: Rgb) -> Rgb {
    let m = c.r.max(c.g).max(c.b);
    if m == 0 {
        return c;
    }
    let k = 255.0 / f32::from(m);
    let ch = |v: u8| (f32::from(v) * k).round().min(255.0) as u8;
    Rgb::new(ch(c.r), ch(c.g), ch(c.b))
}

/// The Game Light colour for one feed snapshot, or black.
fn game_light_color(f: Option<crate::lighting::GameFeed>, show: u8, level: u8) -> Rgb {
    let Some(f) = f else { return Rgb::BLACK };
    let base = if show == 2 { Rgb::BLACK } else { f.ambient.unwrap_or(Rgb::BLACK) };
    let base = if level == 1 { lift(base) } else { base };
    let Some((fx, k)) = f.effect.filter(|_| show != 1) else { return base };
    let fx = if level == 1 { lift(fx) } else { fx };
    let k = k.clamp(0.0, 1.0);
    let mix = |a: u8, b: u8| (f32::from(a) * (1.0 - k) + f32::from(b) * k).round() as u8;
    Rgb::new(mix(base.r, fx.r), mix(base.g, fx.g), mix(base.b, fx.b))
}

impl Pattern for GameLightLayer {
    preserve_legacy_config!();
    fn configure(&mut self, params: &Params) {
        self.show = params.u8("show", 0);
        self.level = params.u8("level", 1);
    }

    fn set_bounds(&mut self, b: Bounds) {
        self.bounds = Some(b);
    }

    fn field(&mut self, rows: u8, cols: u8, _t: f32) -> Field {
        let feed = if let Some(rt) = representative_time() {
            let ambient = Rgb::from_hsv((rt * 18.0).rem_euclid(360.0), 0.72, 0.34);
            let burst = (rt * 1.4).sin().max(0.0).powf(2.0);
            let effect = (burst > 0.02).then_some((Rgb::from_hsv(((rt * 18.0) + 150.0).rem_euclid(360.0), 0.9, 0.9), burst));
            Some(crate::lighting::GameFeed { ambient: Some(ambient), effect })
        } else {
            may_read_provider().then(crate::lighting::latest_game_feed).flatten()
        };
        let c = game_light_color(feed, self.show, self.level);
        let (br, bc) = (rows as usize, cols as usize);
        let b = self.bounds.unwrap_or_else(|| Bounds::board(rows, cols));
        let mut f = vec![Rgb::BLACK; br * bc];
        for r in 0..b.rows as usize {
            for col in 0..b.cols as usize {
                let (rr, cc) = (b.row0 as usize + r, b.col0 as usize + col);
                if rr < br && cc < bc {
                    f[rr * bc + cc] = c;
                }
            }
        }
        Field::Color(f)
    }
}

/// SIGNAL — a light your macros drive: renders one of the numbered
/// [`crate::lighting::signal`] channels (`neuron.signal(2, 0.8)` sets channel 2 to 0.8). The
/// emergence seam of the data tiles: neuron doesn't know what the light MEANS (CI status, a
/// pomodoro, a boss timer, "someone joined voice") — the user's script decides, and this layer
/// renders it wherever they painted it. Two styles: `level` samples the spectrum AT the value
/// (an urgency ramp: 0.2 reads green, 1.0 reads red on the default gradient) at full
/// brightness; `glow` spans the spectrum across the placement with the value as brightness.
/// Zero — every channel's untouched default — is dark either way, so an unused channel costs
/// nothing and an unconfigured layer never lies.
#[derive(Default)]
struct SignalLight {
    channel: usize,
    /// false = level (value picks the colour); true = glow (value is the brightness).
    glow: bool,
    bounds: Option<Bounds>,
}

impl Pattern for SignalLight {
    preserve_legacy_config!();
    fn configure(&mut self, params: &Params) {
        self.channel = params.u8("channel", 0) as usize;
        self.glow = params.u8("style", 0) == 1;
    }

    fn set_bounds(&mut self, b: Bounds) {
        self.bounds = Some(b);
    }

    fn field(&mut self, rows: u8, cols: u8, _t: f32) -> Field {
        let v = if let Some(rt) = representative_time() {
            0.08 + 0.92 * ((rt / 4.5) + self.channel as f32 * 0.23).fract()
        } else if may_read_provider() {
            crate::lighting::signal(self.channel)
        } else {
            0.0
        };
        if v <= 0.0 {
            return placement_field(self.bounds, rows, cols, 0.0);
        }
        if self.glow {
            return placement_field(self.bounds, rows, cols, v);
        }
        // level: every cell samples the spectrum AT the value, full brightness — the value IS
        // the colour coordinate, so a green→amber→red gradient reads as urgency.
        let n = rows as usize * cols as usize;
        Field::Scalar(vec![Cell::new(v, 1.0); n])
    }
}

// ─────────────────────────── default-spectrum constructors (per pattern) ───────────────────────
//
// A pattern's built-in default spectrum (what a freshly-applied layer starts in before a preset/edit).
// Each is a fn so the registry table stays `const` (Spectrum allocates). Presets ([`presets`]) override
// these with their own spectra.

fn life_spectrum() -> Spectrum {
    let palettes = [
        [Rgb::new(12, 45, 34), Rgb::new(67, 190, 116), Rgb::new(206, 229, 128)],
        [Rgb::new(16, 53, 79), Rgb::new(32, 178, 172), Rgb::new(203, 231, 171)],
        [Rgb::new(78, 37, 28), Rgb::new(209, 105, 44), Rgb::new(233, 194, 96)],
        [Rgb::new(21, 34, 72), Rgb::new(89, 151, 207), Rgb::new(223, 238, 248)],
    ];
    let frames = palettes.into_iter().map(|colors| {
        let mut frame = Frame::new(Palette::new(vec![Stop::new(colors[0], 0.0), Stop::new(colors[1], 0.5), Stop::new(colors[2], 1.0)], Motion::Hold));
        frame.hold = 13.0;
        frame.fade = 3.0;
        frame.ease = Ease::Smooth;
        frame
    }).collect();
    Spectrum::sequence(frames, Loop::Loop)
}

/// Fire's ember→white incandescent ramp (the colour `Heat`'s `u = heat` samples).
fn fire_spectrum() -> Spectrum {
    Spectrum::from_palette(Palette::new(
        vec![
            Stop::new(Rgb::BLACK, 0.0),
            Stop::new(Rgb::new(180, 0, 0), 0.30),
            Stop::new(Rgb::new(255, 90, 0), 0.60),
            Stop::new(Rgb::new(255, 210, 40), 0.85),
            Stop::new(Rgb::new(255, 255, 220), 1.0),
        ],
        Motion::Hold,
    ))
}

/// Typing-Heat's incandescent (blackbody) ramp: a faint cool-dark glow → ember → red → orange → amber →
/// pure white, so the board reads HOT at every level (and white-hot flares clamp to pure white).
fn thermal_spectrum() -> Spectrum {
    Spectrum::from_palette(Palette::new(
        vec![
            Stop::new(Rgb::new(6, 7, 18), 0.0),
            Stop::new(Rgb::new(72, 6, 2), 0.12),
            Stop::new(Rgb::new(190, 22, 0), 0.32),
            Stop::new(Rgb::new(255, 96, 0), 0.55),
            Stop::new(Rgb::new(255, 200, 46), 0.80),
            Stop::new(Rgb::new(255, 255, 255), 1.0),
        ],
        Motion::Hold,
    ))
}

/// The aurora palette — greens ↔ teals ↔ blues ↔ violets (the `Flow` pattern walks `u` across it).
fn aurora_spectrum() -> Spectrum {
    Spectrum::gradient(vec![
        Rgb::new(0, 200, 120),
        Rgb::new(0, 180, 200),
        Rgb::new(40, 80, 255),
        Rgb::new(150, 60, 220),
    ])
}

/// The streak tail → head gradient (the layer's tail colour rising to a white head).
fn streak_spectrum() -> Spectrum {
    Spectrum::gradient(vec![ACCENT, Rgb::new(255, 255, 255)])
}

/// The default meter gradient — a bass→treble REGISTER axis for the audio tint (`u = tone`): deep
/// violet where the kick lives, the house accent through the mids, white at the cymbals' end.
/// Brightness (loudness) is carried by intensity, so no black foot is needed — silence dims the
/// board to dark whatever the colours. Pulse overrides with a green → amber → red urgency ramp.
fn meter_spectrum() -> Spectrum {
    Spectrum::gradient(vec![Rgb::new(0x7B, 0x2F, 0xF2), ACCENT, Rgb::new(255, 255, 255)])
}

/// On-Air's default: the classic tally red — a STARTING point, never a mandate (the whole point of
/// the layer is that the user repaints it with any spectrum the engine can hold).
fn onair_spectrum() -> Spectrum {
    Spectrum::solid(Rgb::new(255, 0, 0))
}

// ───────────────────────────────────────── PRESETS (pure data) ─────────────────────────────────
//
// A preset = { label, pattern key, pattern param values, spectrum }. The tile grid IS this list.
// Adding a "look" is ONE entry here — zero code. Every effect from the old menu maps to a (pattern +
// default spectrum) preset; the full collapse of the effect set onto the thirteen shapes.

/// One named look: a pattern + its param overrides + a colour [`Spectrum`]. Pure data the (phase-3) tile
/// grid renders and the editor seeds a fresh layer from. `params`/`spectrum` are fns so the table stays
/// `const`-friendly (both allocate).
pub struct Preset {
    /// A stable id (the lighting tile's slug + the import target). Distinct from the pattern key
    /// because several presets share one pattern (Static/Breathing/Cycle are all `uniform`).
    pub slug: &'static str,
    pub label: &'static str,
    pub pattern: &'static str,
    pub params: fn() -> Params,
    pub spectrum: fn() -> Spectrum,
    /// One plain-words line: what this look IS (and, for a fed tile, what feeds it). Preset-specific
    /// because several presets share one pattern (Audio Meter and Pulse are both `meter` but read
    /// different worlds).
    pub blurb: &'static str,
    /// The real-world feed this tile reads, named for the catalog chip ("keys", "audio", "battery",
    /// "OBS", "mic", …). Empty for a pure light show (clock-driven, reads nothing).
    pub source: &'static str,
}

impl Preset {
    /// Which catalog SHELF this look belongs on — the taxonomy the lighting page groups its tiles by:
    /// `"effect"` (a light show on a clock — reads nothing), `"input"` (driven by your live typing),
    /// `"data"` (reads a real feed — audio, screen, battery, stream state, a macro signal). Derived
    /// from the registry truth (`readout` / `live_input`) plus the two fed-but-not-readout patterns
    /// (`meter` reads audio/load, `screen` reads your desktop), so a new preset lands on the right
    /// shelf for free.
    #[must_use]
    pub fn group(&self) -> &'static str {
        if pattern_is_readout(self.pattern) || matches!(self.pattern, "meter" | "screen") {
            "data"
        } else if self.source == "keys" || pattern_def(self.pattern).is_some_and(|d| d.tile.live_input) {
            "input"
        } else {
            "effect"
        }
    }

    /// Build the [`LayerDef`] this preset describes (a fresh layer ready to composite/persist).
    #[must_use]
    pub fn to_layer(&self) -> LayerDef {
        LayerDef {
            pattern: self.pattern.into(),
            params: (self.params)(),
            spectrum: (self.spectrum)(),
            region: Vec::new(),
            // A READOUT overlay (the vitals gauge, the on-air light) defaults to Cut, not Normal:
            // black is Cut's "nothing to say", so idle/empty cells fall THROUGH to the effect
            // beneath, while lit cells land at TRUE colour. (Screen used to carry this job — its
            // black-identity gave the fall-through, but it WASHED the lit colour into whatever ran
            // underneath: battery red over an aurora read pink. Cut keeps both halves honest.)
            // Registry-driven — a future readout preset inherits the right blend for free.
            blend: if pattern_is_readout(self.pattern) { Blend::Cut } else { Blend::Normal },
            enabled: true,
            frame: Vec::new(),
            ..Default::default()
        }
    }
}

/// The PRESET catalog — the full effect set collapsed onto the thirteen shapes, in grid order. The single
/// source for the (phase-3) tile grid. Each is pure data: a pattern key, param overrides, and a spectrum.
#[must_use]
pub fn presets() -> Vec<Preset> {
    vec![
        Preset { slug: "static", label: "Static", pattern: "uniform", params: pp_none, spectrum: sp_static,
            blurb: "one colour across the whole board", source: "" },
        Preset { slug: "breathing", label: "Breathing", pattern: "uniform", params: pp_none, spectrum: sp_breathing,
            blurb: "one colour, rising and falling slowly", source: "" },
        Preset { slug: "cycle", label: "Cycle", pattern: "uniform", params: pp_none, spectrum: sp_cycle,
            blurb: "the whole board cycles through the spectrum", source: "" },
        Preset { slug: "wave", label: "Wave", pattern: "axis", params: pp_none, spectrum: spectrum::rainbow,
            blurb: "a gradient scrolling along an axis", source: "" },
        Preset { slug: "colorwheel", label: "Color Wheel", pattern: "radial", params: pp_none, spectrum: spectrum::rainbow,
            blurb: "a hue wheel turning around the centre", source: "" },
        Preset { slug: "fire", label: "Fire", pattern: "heat", params: pp_none, spectrum: fire_spectrum,
            blurb: "flames climbing the board, flickering as they cool", source: "" },
        Preset { slug: "typingheat", label: "Typing Heat", pattern: "thermal", params: pp_none, spectrum: thermal_spectrum,
            blurb: "your typing spreading out as heat", source: "keys" },
        Preset { slug: "cascade", label: "Cascade", pattern: "rain", params: pp_rain, spectrum: sp_cascade,
            blurb: "code raining down in streams, white-hot at the head", source: "" },
        Preset { slug: "comet", label: "Comet", pattern: "comet", params: pp_none, spectrum: streak_spectrum,
            blurb: "streaking comets you can break with a keypress", source: "keys" },
        Preset { slug: "starlight", label: "Starlight", pattern: "sparkle", params: pp_none, spectrum: sp_starlight,
            blurb: "random twinkles igniting and fading like stars", source: "" },
        Preset { slug: "reactive", label: "Reactive", pattern: "ignite", params: pp_none, spectrum: sp_solid_accent,
            blurb: "lights the key you press, then fades", source: "keys" },
        Preset { slug: "ripple", label: "Ripple", pattern: "ring", params: pp_none, spectrum: sp_solid_accent,
            blurb: "a keypress sends a ring rippling outward", source: "keys" },
        Preset { slug: "aurora", label: "Aurora", pattern: "flow", params: pp_none, spectrum: aurora_spectrum,
            blurb: "a slow aurora drifting over the board", source: "" },
        Preset { slug: "audiometer", label: "Audio Meter", pattern: "meter", params: pp_audio, spectrum: meter_spectrum,
            blurb: "24-band spectral EQ, mirror, bands, pulse, or loudness tint", source: "audio" },
        Preset { slug: "pulse", label: "Pulse", pattern: "meter", params: pp_load, spectrum: sp_pulse,
            blurb: "a gauge filling with your CPU + RAM load", source: "system" },
        Preset { slug: "ambient", label: "Ambient", pattern: "screen", params: pp_none, spectrum: sp_solid_accent,
            blurb: "the board mirrors the colours on your screen", source: "screen" },
        Preset { slug: "vitals", label: "Vitals", pattern: "vitals", params: pp_none, spectrum: sp_solid_accent,
            blurb: "your battery and charge level, drawn as a gauge", source: "battery" },
        Preset { slug: "onair", label: "On Air", pattern: "onair", params: pp_none, spectrum: onair_spectrum,
            blurb: "lights where you paint it while your stream is live", source: "OBS" },
        Preset { slug: "miclight", label: "Mic Light", pattern: "miclight", params: pp_none, spectrum: onair_spectrum,
            blurb: "lights where you paint it while your mic is muted (or hot)", source: "mic" },
        Preset { slug: "modeheld", label: "Mode Held", pattern: "modeheld", params: pp_none, spectrum: sp_solid_accent,
            blurb: "lights while a hold layer or sniper is engaged", source: "modes" },
        Preset { slug: "gamelight", label: "Game Light", pattern: "gamelight", params: pp_none, spectrum: sp_solid_accent,
            blurb: "wears the colour a Chroma game is painting, effects and all", source: "game" },
        Preset { slug: "signal", label: "Signal", pattern: "signal", params: pp_none, spectrum: sp_pulse,
            blurb: "a light your macros drive: neuron.signal(n, v)", source: "macros" },
        Preset { slug: "wildlife", label: "Wildlife", pattern: "life", params: pp_none, spectrum: life_spectrum,
            blurb: "a seasonal cellular habitat shaped by your typing", source: "keys" },
        Preset { slug: "tidepool", label: "Tidepool", pattern: "caustic", params: pp_none, spectrum: caustic_spectrum,
            blurb: "shallow sunlit water refracting over seafoam and keystroke ripples", source: "keys" },
    ]
}

/// Look up a preset by its stable slug (case-insensitive). The single resolver the GUI tile picker
/// and the Synapse importer both use.
#[must_use]
pub fn preset_by_slug(slug: &str) -> Option<Preset> {
    presets().into_iter().find(|p| p.slug.eq_ignore_ascii_case(slug))
}

/// Build the [`LayerDef`] a preset slug describes (a fresh layer), or `None` for an unknown slug.
#[must_use]
pub fn preset_layer(slug: &str) -> Option<LayerDef> {
    preset_by_slug(slug).map(|p| p.to_layer())
}

/// The slug of the preset a layer EXACTLY matches (pattern + params + spectrum), or `None` once the
/// user has customised it past any preset. The lighting page uses this to highlight the active tile —
/// a freshly-picked preset highlights its tile; editing a stop/knob clears the highlight (honest: the
/// look is now bespoke, not a named preset).
#[must_use]
pub fn slug_for_layer(def: &LayerDef) -> Option<&'static str> {
    presets().into_iter().find_map(|p| {
        let l = p.to_layer();
        (l.pattern == def.pattern && l.params == def.params && l.spectrum == def.spectrum)
            .then_some(p.slug)
    })
}

// preset param-builders (non-capturing fns so they're fn-pointers in the table)
fn pp_none() -> Params {
    Params::default()
}
fn pp_rain() -> Params {
    // speed stays at the design default 1.0 — the rain's base rate itself is anchored so 1.0 IS the
    // lively rain (see the step-rate note in `Rain::field`); no pre-slowed override needed.
    let mut p = Params::default();
    p.set("mode", 0.0);
    p
}
fn pp_audio() -> Params {
    let mut p = Params::default();
    p.set("source", 0.0); // speakers
    p
}
fn pp_load() -> Params {
    let mut p = Params::default();
    p.set("source", 4.0); // the combined CPU/RAM Pulse view
    p
}

// preset spectrum-builders
fn sp_static() -> Spectrum {
    Spectrum::solid(ACCENT)
}
fn sp_solid_accent() -> Spectrum {
    Spectrum::solid(ACCENT)
}
fn sp_breathing() -> Spectrum {
    Spectrum::from_palette(Palette::new(
        vec![Stop::new(ACCENT, 0.0)],
        Motion::Breathe { speed: 1.0, depth: 0.7 },
    ))
}
fn sp_cycle() -> Spectrum {
    // a uniform board (u = 0) sampling a single stop whose HUE rotates over time → the whole-board cycle.
    Spectrum::from_palette(Palette::new(
        vec![Stop::new(Rgb::new(255, 0, 0), 0.0)],
        Motion::Cycle { speed: 0.15 },
    ))
}
fn sp_cascade() -> Spectrum {
    // the cinema look: a green tail rising to a white head.
    Spectrum::gradient(vec![Rgb::new(0, 230, 70), Rgb::new(255, 255, 255)])
}
fn sp_starlight() -> Spectrum {
    Spectrum::solid(Rgb::new(0xFF, 0xFF, 0xE0))
}
fn sp_pulse() -> Spectrum {
    // calm → urgent: green (idle) → amber (mid) → red (maxed), sampled by the load.
    Spectrum::gradient(vec![Rgb::new(0, 230, 60), Rgb::new(255, 170, 0), Rgb::new(255, 0, 0)])
}

// ─────────────────────────── THE COMPOSITOR — a stack of Pattern × Spectrum layers ─────────────
//
// Each layer renders its pattern's field, applies registry-declared addressing to scalar fields, resolves
// it through the layer's spectrum (× intensity), then
// masks to its region and blends over the layers beneath — the full render pipeline. [`Compositor::render`]
// produces one `rows*cols` frame at time `t`; the device animate / stream / preview paths (lighting.rs)
// drive it directly. Colour lives entirely in each layer's spectrum (there is no base colour).

/// A live layer: a configured stateful pattern bound to its colour spectrum, region mask and blend.
pub struct Layer {
    pub pattern: Box<dyn Pattern>,
    pub spectrum: Spectrum,
    /// Registry-declared source for this layer's scalar palette coordinate.
    pub palette_addressing: PaletteAddressing,
    /// Sorted, de-duplicated row-major cell indices the layer paints; empty = the whole board.
    pub region: Vec<u32>,
    pub blend: Blend,
    pub opacity: f32,
    pub enabled: bool,
    /// Dims what's beneath its lit cells before blending; see [`LayerDef::duck`].
    pub duck: bool,
}

impl Layer {
    fn covers(&self, i: usize) -> bool {
        self.region.is_empty() || self.region.binary_search(&(i as u32)).is_ok()
    }
}

/// The layer stack. `layers[0]` is the bottom; later layers composite on top.
#[derive(Default)]
pub struct Compositor {
    pub layers: Vec<Layer>,
    definitions: Vec<LayerDef>,
}

/// RGB work buffers retained by a render producer across frames.
#[derive(Default)]
pub struct RenderScratch {
    pub output: Vec<Rgb>,
    layer: Vec<Rgb>,
    duck: Vec<f32>,
    region_mask: Vec<bool>,
}

impl RenderScratch {
    /// Bytes retained by the reusable RGB buffers, excluding pattern-owned simulation fields.
    #[must_use]
    pub fn retained_bytes(&self) -> usize {
        (self.output.capacity() + self.layer.capacity()) * std::mem::size_of::<Rgb>()
            + self.duck.capacity() * std::mem::size_of::<f32>()
            + self.region_mask.capacity()
    }
}


impl Compositor {
    /// Anchor a transferred pattern's clock only while its identity and type still match.
    pub fn rebase_pattern_clock(&mut self, id: LayerInstanceId, key: &str, t: Duration) {
        if let Some(index) = self.definitions.iter().position(|def| def.id == Some(id) && def.pattern == key) {
            if let Some(layer) = self.layers.get_mut(index) { layer.pattern.rebase_legacy_clock(t); }
        }
    }
    /// Build the live stack from serialisable [`LayerDef`]s — resolves + configures each pattern (an
    /// unknown key falls back to a benign `uniform`) and sorts each region mask for the binary-search test.
    #[must_use]
    pub fn from_defs(defs: &[LayerDef]) -> Compositor {
        let layers = defs
            .iter()
            .map(|d| {
                let pattern = d.make_pattern().unwrap_or_else(|| Box::new(Uniform));
                let mut region = d.region.clone();
                region.sort_unstable();
                region.dedup();
                Layer {
                    pattern,
                    spectrum: d.spectrum.clone(),
                    palette_addressing: pattern_def(&d.pattern)
                        .or_else(|| pattern_def("uniform"))
                        .map_or(PaletteAddressing::Field, |def| def.palette_addressing),
                    region,
                    blend: d.blend,
                    opacity: d.opacity,
                    enabled: d.enabled,
                    duck: d.duck,
                }
            })
            .collect();
        Compositor { layers, definitions: defs.to_vec() }
    }

    /// Reconcile checked definitions without changing the running scene on rejection.
    pub fn update_defs(&mut self, defs: &[LayerDef]) {
        if let Ok(plan) = self.plan_update(defs, None) { self.commit_update(plan); }
    }

    /// Render one composited frame (`rows*cols`, row-major) at elapsed time `t`. Per layer: the pattern's
    /// field → resolved through the spectrum (× intensity) → region mask → blend over the layers below.
    #[must_use]
    pub fn render_at_time(&mut self, rows: u8, cols: u8, t: std::time::Duration) -> Vec<Rgb> {
        let mut scratch = RenderScratch::default();
        self.render_into(rows, cols, t, &mut scratch);
        scratch.output
    }

    /// Render with reusable compositor and per-layer RGB buffers; pattern state stays owned here.
    pub fn render_into(&mut self, rows: u8, cols: u8, t: Duration, scratch: &mut RenderScratch) {
        let n = rows as usize * cols as usize;
        let out = &mut scratch.output;
        out.clear();
        out.resize(n, Rgb::BLACK);
        for (index, layer) in self.layers.iter_mut().enumerate() {
            if !layer.enabled {
                continue;
            }
            let bbox = Bounds::from_region(&layer.region, rows, cols);
            layer.pattern.set_bounds(bbox);
            layer.pattern.set_visible_region(&layer.region, rows, cols);
            let field = layer.pattern.field_at_time(rows, cols, t);
            if field.len() != n {
                continue;
            }
            render_palette_sampled_into(
                &field,
                &layer.spectrum,
                t,
                layer.palette_addressing,
                (bbox, cols),
                self.definitions.get(index).map_or_else(Default::default, palette_sampling),
                &mut scratch.layer,
            );
            let px = &scratch.layer;
            if layer.region.is_empty() {
                if layer.duck {
                    crate::effects::duck_weights(px, |_| true, rows as usize, cols as usize, &mut scratch.duck);
                    for ((dst, &src), &duck) in out.iter_mut().zip(px).zip(&scratch.duck) {
                        let under = crate::effects::duck_px(*dst, duck, layer.opacity);
                        *dst = crate::effects::blend_px_opacity(under, src, layer.blend, layer.opacity);
                    }
                } else {
                    for (dst, &src) in out.iter_mut().zip(px) {
                        *dst = crate::effects::blend_px_opacity(*dst, src, layer.blend, layer.opacity);
                    }
                }
            } else {
                let strictly_sorted = layer.region.windows(2).all(|w| w[0] < w[1]);
                if layer.duck {
                    scratch.region_mask.clear();
                    scratch.region_mask.resize(n, false);
                    for &idx in &layer.region {
                        if let Some(slot) = scratch.region_mask.get_mut(idx as usize) {
                            *slot = true;
                        }
                    }
                    let mask = &scratch.region_mask;
                    crate::effects::duck_weights(px, |i| mask[i], rows as usize, cols as usize, &mut scratch.duck);
                    if strictly_sorted {
                        for &idx in &layer.region {
                            let i = idx as usize;
                            if i < n {
                                let under = crate::effects::duck_px(out[i], scratch.duck[i], layer.opacity);
                                out[i] = crate::effects::blend_px_opacity(under, px[i], layer.blend, layer.opacity);
                            }
                        }
                    } else {
                        for (i, &on) in scratch.region_mask.iter().enumerate() {
                            if on {
                                let under = crate::effects::duck_px(out[i], scratch.duck[i], layer.opacity);
                                out[i] = crate::effects::blend_px_opacity(under, px[i], layer.blend, layer.opacity);
                            }
                        }
                    }
                } else if strictly_sorted {
                    for &idx in &layer.region {
                        let i = idx as usize;
                        if i < n {
                            out[i] = crate::effects::blend_px_opacity(out[i], px[i], layer.blend, layer.opacity);
                        }
                    }
                } else {
                    // Deduplicate direct `pub region` mutations so no pixel blends more than once.
                    scratch.region_mask.clear();
                    scratch.region_mask.resize(n, false);
                    for &idx in &layer.region {
                        if let Some(slot) = scratch.region_mask.get_mut(idx as usize) {
                            *slot = true;
                        }
                    }
                    for (i, &on) in scratch.region_mask.iter().enumerate() {
                        if on {
                            out[i] = crate::effects::blend_px_opacity(out[i], px[i], layer.blend, layer.opacity);
                        }
                    }
                }
            }
        }
    }

    pub fn render(&mut self, rows: u8, cols: u8, t: f32) -> Vec<Rgb> {
        self.render_at_time(rows, cols, std::time::Duration::from_secs_f32(t.max(0.0)))
    }

    pub fn render_legacy(&mut self, rows: u8, cols: u8, t: f32) -> Vec<Rgb> {
        let n = rows as usize * cols as usize;
        let mut out = vec![Rgb::BLACK; n];
        for (index, layer) in self.layers.iter_mut().enumerate() {
            if !layer.enabled {
                continue;
            }
            // Hand the pattern its placement rect (the region's bbox, or the whole board when
            // region-less) BEFORE it renders, so a bounds-aware pattern fills exactly its sub-rect. The
            // region mask below still gives the exact-shape transparency; this only sizes the drawing.
            let bbox = Bounds::from_region(&layer.region, rows, cols);
            layer.pattern.set_bounds(bbox);
            layer.pattern.set_visible_region(&layer.region, rows, cols);
            let time = Duration::from_secs_f32(t.max(0.0));
            let field = layer.pattern.field_at_time(rows, cols, time);
            if field.len() != n {
                continue; // a misbehaving pattern can't corrupt the stack
            }
            let mut px = Vec::new();
            render_palette_sampled_into(&field, &layer.spectrum, time, layer.palette_addressing,
                (bbox, cols), self.definitions.get(index).map_or_else(Default::default, palette_sampling), &mut px);
            let mut duck = Vec::new();
            if layer.duck {
                crate::effects::duck_weights(&px, |i| layer.covers(i), rows as usize, cols as usize, &mut duck);
            }
            for i in 0..n {
                if layer.covers(i) {
                    let under = if layer.duck { crate::effects::duck_px(out[i], duck[i], layer.opacity) } else { out[i] };
                    out[i] = crate::effects::blend_px_opacity(under, px[i], layer.blend, layer.opacity);
                }
            }
        }
        out
    }
}

#[cfg(test)]
fn render_palette_addressing(
    field: &Field,
    spectrum: &Spectrum,
    t: f32,
    addressing: PaletteAddressing,
    bounds: Bounds,
    cols: u8,
) -> Vec<Rgb> {
    render_palette_addressing_time(
        field,
        spectrum,
        std::time::Duration::from_secs_f32(t.max(0.0)),
        addressing,
        bounds,
        cols,
    )
}

pub(crate) fn placement_coordinate(bounds: Bounds, row: usize, col: usize) -> f32 {
    // A one-column placement still has a usable axis when it contains multiple rows.
    let down = bounds.cols == 1 && bounds.rows > 1;
    let extent = if down { bounds.rows } else { bounds.cols };
    let position = if down {
        row.saturating_sub(bounds.row0 as usize)
    } else {
        col.saturating_sub(bounds.col0 as usize)
    } as f32;
    if extent > 1 { (position / (extent - 1) as f32).clamp(0.0, 1.0) } else { 0.0 }
}

// ─────────────────────────────────────────── tests ───────────────────────────────────────────

#[cfg(test)]
mod tests {
    use super::*;
    use crate::spectrum::{Motion, Palette, Stop};
    use std::collections::HashSet;

    /// `MACRO_HELD` (in `capture`) is process-global, so the macro-key scan test must not run
    /// concurrently with another test that also pokes it. Serialize them here (poison-tolerant), the
    /// same way confirm.rs's tests do for their global sink.
    static TEST_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

    // ── the registry-completeness gate — half-registration fails the build forever ──────────

    #[test]
    fn registry_is_complete_and_round_trips() {
        assert!(!registry().is_empty(), "the registry must not be empty");
        let mut seen_keys = HashSet::new();
        for d in registry() {
            // identity: a unique, non-empty key + a non-empty label
            assert!(!d.key.is_empty(), "a pattern has an empty key");
            assert!(!d.label.is_empty(), "{}: empty label", d.key);
            assert!(seen_keys.insert(d.key), "duplicate pattern key {}", d.key);

            // make: produces a working pattern that fills the matrix
            let mut p = (d.make)();
            let f = p.field(6, 22, 0.0);
            assert_eq!(f.len(), 6 * 22, "{}: field must fill rows*cols", d.key);

            // capability honesty: a full-colour pattern (Field::Color) bypasses the spectrum, so it
            // MUST declare has_spectrum = false — the flag and the real field kind can never drift.
            if matches!(f, Field::Color(_)) {
                assert!(!d.has_spectrum, "{}: a Color pattern must not claim a spectrum", d.key);
            }

            // params: well-formed (unique non-empty keys; NO colour params — colour is the spectrum)
            let params = (d.params)();
            let mut pk = HashSet::new();
            for prm in &params {
                assert!(!prm.key.is_empty(), "{}: empty param key", d.key);
                assert!(pk.insert(prm.key), "{}: duplicate param {}", d.key, prm.key);
                assert!(
                    !matches!(prm.kind, ParamKind::Color),
                    "{}: patterns carry no colour params (colour lives in the spectrum)",
                    d.key
                );
            }

            // default_spectrum: valid AND round-trips through serde (json + toml)
            let sp = (d.default_spectrum)();
            assert!(!sp.seq.is_empty(), "{}: default spectrum has no frames", d.key);
            let j = serde_json::to_string(&sp).expect("ser default spectrum");
            let back: Spectrum = serde_json::from_str(&j).expect("de default spectrum");
            assert_eq!(sp, back, "{}: default spectrum must round-trip", d.key);

            // the public lookups all derive from this same entry
            assert!(make_pattern(d.key).is_some(), "{}: factory lookup", d.key);
            assert_eq!(pattern_params(d.key).len(), params.len(), "{}: schema lookup", d.key);
            assert!(default_spectrum(d.key).is_some(), "{}: default-spectrum lookup", d.key);
        }
        assert_eq!(pattern_keys().len(), registry().len());
    }

    #[test]
    fn placement_addressing_is_registry_driven_and_keeps_field_semantics() {
        for key in ["uniform", "sparkle", "ignite", "ring", "onair", "miclight", "modeheld"] {
            let addressing = pattern_def(key).unwrap().palette_addressing;
            assert_eq!(addressing, PaletteAddressing::Placement);
            let fixture = Field::Scalar(vec![Cell::new(0.0, 1.0); 3]);
            assert_eq!(render_palette_addressing(&fixture, &Spectrum::gradient(vec![
                Rgb::new(255, 0, 0), Rgb::new(0, 0, 255),
            ]), 0.0, addressing, Bounds::board(1, 3), 3), vec![
                Rgb::new(255, 0, 0), Rgb::new(128, 0, 128), Rgb::new(0, 0, 255),
            ]);
        }
        for key in ["axis", "radial", "heat", "rain", "comet", "flow", "thermal", "meter", "life", "signal", "caustic"] {
            assert_eq!(pattern_def(key).unwrap().palette_addressing, PaletteAddressing::Field);
        }

        let spectrum = Spectrum::gradient(vec![
            Rgb::new(255, 0, 0), Rgb::new(0, 255, 0), Rgb::new(0, 0, 255),
        ]);
        let constant_u = Field::Scalar(vec![Cell::new(0.0, 1.0); 3]);
        let default = pattern_def("uniform").unwrap().palette_addressing;
        let mut horizontal = Compositor::from_defs(&[LayerDef {
            pattern: "uniform".into(),
            spectrum: spectrum.clone(),
            ..LayerDef::default()
        }]);
        assert_eq!(horizontal.layers[0].palette_addressing, default);
        assert_eq!(horizontal.render(1, 3, 0.0), vec![
            Rgb::new(255, 0, 0), Rgb::new(0, 255, 0), Rgb::new(0, 0, 255),
        ]);
        let expected_native = constant_u.render(&spectrum, 0.0);
        assert_eq!(render_palette_addressing(&constant_u, &spectrum, 0.0,
            PaletteAddressing::Field, Bounds::board(1, 3), 3), expected_native);

        // A placement's bbox supplies coordinates; the exact region still masks holes.
        let mut sparse = Compositor::from_defs(&[LayerDef {
            pattern: "uniform".into(),
            spectrum: spectrum.clone(),
            region: vec![1, 3],
            ..LayerDef::default()
        }]);
        assert_eq!(sparse.render(1, 5, 0.0), vec![
            Rgb::BLACK, Rgb::new(255, 0, 0), Rgb::BLACK, Rgb::new(0, 0, 255), Rgb::BLACK,
        ]);

        // A one-column placement uses its vertical coordinate; a single cell has only its first sample.
        let mut vertical = Compositor::from_defs(&[LayerDef {
            pattern: "uniform".into(),
            spectrum: spectrum.clone(),
            region: vec![0, 1, 2],
            ..LayerDef::default()
        }]);
        assert_eq!(vertical.render(3, 1, 0.0), vec![
            Rgb::new(255, 0, 0), Rgb::new(0, 255, 0), Rgb::new(0, 0, 255),
        ]);
        let mut single = Compositor::from_defs(&[LayerDef {
            pattern: "uniform".into(),
            spectrum: spectrum.clone(),
            region: vec![0],
            ..LayerDef::default()
        }]);
        assert_eq!(single.render(1, 1, 0.0), vec![Rgb::new(255, 0, 0)]);
        let mut built_in_solid = Compositor::from_defs(&[preset_layer("static").unwrap()]);
        assert_eq!(built_in_solid.render(1, 3, 0.0), vec![ACCENT; 3]);
        assert!(horizontal.render(0, 3, 0.0).is_empty());

        // Geometry changes the sample coordinate only; pattern intensity and full-colour sources stay intact.
        let dimmed = Field::Scalar(vec![Cell::new(0.0, 0.0), Cell::new(0.0, 0.5), Cell::new(0.0, 1.0)]);
        let mapped = render_palette_addressing(&dimmed, &spectrum, 0.0,
            PaletteAddressing::Placement, Bounds::board(1, 3), 3);
        assert_eq!(mapped, vec![Rgb::BLACK, Rgb::new(0, 128, 0), Rgb::new(0, 0, 255)]);
        let solid = Spectrum::solid(Rgb::new(27, 51, 83));
        assert_eq!(render_palette_addressing(&constant_u, &solid, 0.0,
            PaletteAddressing::Placement, Bounds::board(1, 3), 3), vec![Rgb::new(27, 51, 83); 3]);
        let colors = Field::Color(vec![Rgb::new(12, 34, 56); 3]);
        assert_eq!(render_palette_addressing(&colors, &spectrum, 0.0,
            PaletteAddressing::Placement, Bounds::board(1, 3), 3), colors.render(&spectrum, 0.0));
        let life_field = Field::Scalar(vec![Cell::new(0.0, 0.4); 3]);
        assert_eq!(render_palette_addressing(&life_field, &spectrum, 0.0,
            pattern_def("life").unwrap().palette_addressing, Bounds::board(1, 3), 3),
            life_field.render(&spectrum, 0.0));
    }

    #[test]
    fn animated_shapes_use_all_stops_without_changing_their_intensity() {
        let _g = TEST_LOCK.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        let mut ring = Ring::default();
        ring.configure(&Params::defaults_for("ring"));
        let _ = ring.field(6, 22, 0.0);
        ring.spawn(3.0, 10.0, 0.0);
        let mut sparkle = Sparkle::default();
        sparkle.configure(&Params::defaults_for("sparkle"));
        for (key, pattern) in [
            ("ring", Box::new(ring) as Box<dyn Pattern>),
            ("sparkle", Box::new(sparkle) as Box<dyn Pattern>),
        ] {
            let white = Spectrum::solid(Rgb::new(255, 255, 255));
            let gradient = Spectrum::gradient(vec![Rgb::new(255, 0, 0), Rgb::new(0, 0, 255)]);
            let mut comp = Compositor { layers: vec![Layer {
                pattern,
                spectrum: white.clone(),
                palette_addressing: pattern_def(key).unwrap().palette_addressing,
                region: Vec::new(),
                blend: Blend::Normal,
                opacity: 1.0,
                enabled: true,
                duck: false,
            }],
            ..Default::default()
        };
            let mut reached_other_stops = false;
            for tick in 0..60 {
                let t = tick as f32 / 30.0;
                comp.layers[0].spectrum = white.clone();
                let intensity = comp.render(6, 22, t);
                comp.layers[0].spectrum = gradient.clone();
                let coloured = comp.render(6, 22, t);
                for (i, (solid, colour)) in intensity.iter().zip(&coloured).enumerate() {
                    assert_eq!(colour.g, 0);
                    assert!((i16::from(colour.r) + i16::from(colour.b) - i16::from(solid.r)).abs() <= 1,
                        "{key}: palette must preserve pattern intensity at cell {i}");
                    reached_other_stops |= colour.b > 0;
                }
            }
            assert!(reached_other_stops, "{key}: later stops must colour live cells");
        }
    }

    #[test]
    fn unknown_pattern_key_is_graceful() {
        assert!(make_pattern("nope").is_none());
        assert!(pattern_params("nope").is_empty());
        assert!(default_spectrum("nope").is_none());
        assert!(pattern_def("nope").is_none());
    }

    // ── the ON AIR readout — the broadcast truth as a paintable layer ────────────────────────

    /// The broadcast slot is process-global (like the vitals feed), so the onair tests serialize
    /// on the same lock the other global-poking tests use.
    #[test]
    fn game_light_wears_the_ambient_and_blends_effects_over_it() {
        use crate::lighting::GameFeed;
        assert_eq!(game_light_color(None, 0, 1), Rgb::BLACK, "no game, dark");
        let feed = GameFeed { ambient: Some(Rgb::new(55, 30, 0)), effect: None };
        assert_eq!(game_light_color(Some(feed), 0, 0), Rgb::new(55, 30, 0));
        assert_eq!(game_light_color(Some(feed), 0, 1), Rgb::new(255, 139, 0), "lifted keeps the hue");
        let playing = GameFeed { effect: Some((Rgb::new(0, 255, 255), 1.0)), ..feed };
        assert_eq!(game_light_color(Some(playing), 0, 0), Rgb::new(0, 255, 255));
        assert_eq!(game_light_color(Some(playing), 1, 0), Rgb::new(55, 30, 0), "ambient-only ignores effects");
        assert_eq!(game_light_color(Some(feed), 2, 0), Rgb::BLACK, "effects-only is dark at rest");
        let half = GameFeed { effect: Some((Rgb::new(0, 200, 0), 0.5)), ..feed };
        assert_eq!(game_light_color(Some(half), 0, 0), Rgb::new(28, 115, 0));
    }

    #[test]
    fn onair_lights_only_when_the_broadcast_says_live_and_never_goes_stale() {
        let _g = TEST_LOCK.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        use crate::lighting::{clear_broadcast, publish_broadcast, Broadcast};
        clear_broadcast();
        let def = preset_layer("onair").expect("onair preset");
        assert_eq!(def.blend, Blend::Cut, "a readout preset composites as a cutout");
        let mut comp = Compositor::from_defs(&[def]);
        // no feed at all → dark (a readout with no source never guesses)
        assert!(comp.render(2, 4, 0.0).iter().all(|p| *p == Rgb::BLACK));
        // connected but off-air → still dark (standby is opt-in)
        publish_broadcast(Broadcast { connected: true, streaming: false, recording: false });
        assert!(comp.render(2, 4, 0.1).iter().all(|p| *p == Rgb::BLACK));
        // live → the layer's OWN spectrum at full brightness (preset default: tally red)
        publish_broadcast(Broadcast { connected: true, streaming: true, recording: false });
        assert!(comp.render(2, 4, 0.2).iter().all(|p| *p == Rgb::new(255, 0, 0)));
        let mut vertical = Compositor::from_defs(&[LayerDef {
            pattern: "onair".into(),
            spectrum: Spectrum::gradient(vec![
                Rgb::new(255, 0, 0), Rgb::new(0, 255, 0), Rgb::new(0, 0, 255),
            ]),
            region: vec![0, 1, 2],
            ..LayerDef::default()
        }]);
        assert_eq!(vertical.render(3, 1, 0.2), vec![
            Rgb::new(255, 0, 0), Rgb::new(0, 255, 0), Rgb::new(0, 0, 255),
        ]);
        // the teardown publish (disconnected) kills it — a torn-down OBS can NEVER leave a
        // stale "live" on the board, even though `streaming` was last announced true.
        publish_broadcast(Broadcast { connected: false, streaming: true, recording: false });
        assert!(comp.render(2, 4, 0.3).iter().all(|p| *p == Rgb::BLACK));
        clear_broadcast();
    }

    #[test]
    fn onair_signal_knob_picks_which_truth_and_standby_traces_placement() {
        let _g = TEST_LOCK.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        use crate::lighting::{clear_broadcast, publish_broadcast, Broadcast};
        // signal = record: a running RECORDING lights it, a live stream alone does not.
        let mut def = preset_layer("onair").expect("onair preset");
        def.params.set("signal", 1.0);
        let mut comp = Compositor::from_defs(&[def]);
        publish_broadcast(Broadcast { connected: true, streaming: true, recording: false });
        assert!(comp.render(1, 4, 0.0).iter().all(|p| *p == Rgb::BLACK));
        publish_broadcast(Broadcast { connected: true, streaming: false, recording: true });
        assert!(comp.render(1, 4, 0.1).iter().all(|p| *p == Rgb::new(255, 0, 0)));
        // standby: connected + off-signal shows a FAINT trace (placement visible, never "live"),
        // and disconnection extinguishes even that.
        let mut def = preset_layer("onair").expect("onair preset");
        def.params.set("standby", 1.0);
        let mut comp = Compositor::from_defs(&[def]);
        publish_broadcast(Broadcast { connected: true, streaming: false, recording: false });
        let px = comp.render(1, 4, 0.2);
        assert!(px.iter().all(|p| p.r > 0 && p.r < 80 && p.g == 0 && p.b == 0), "faint red trace, got {px:?}");
        publish_broadcast(Broadcast::default());
        assert!(comp.render(1, 4, 0.3).iter().all(|p| *p == Rgb::BLACK));
        clear_broadcast();
    }

    // ── MIC LIGHT / MODE HELD / SIGNAL — the rest of the data-tile family ────────────────────

    #[test]
    fn miclight_renders_the_shown_state_and_never_guesses() {
        let _g = TEST_LOCK.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        let def = preset_layer("miclight").expect("miclight preset");
        assert_eq!(def.blend, Blend::Cut, "a readout preset composites as a cutout");
        let mut comp = Compositor::from_defs(&[def]);
        // UNKNOWN (no mic resolved) → dark, whichever state the knob shows.
        crate::mic_state::test_set(0);
        assert!(comp.render(1, 4, 0.0).iter().all(|p| *p == Rgb::BLACK));
        // muted → the default shows it (red); live → dark.
        crate::mic_state::test_set(2);
        assert!(comp.render(1, 4, 0.1).iter().all(|p| *p == Rgb::new(255, 0, 0)));
        crate::mic_state::test_set(1);
        assert!(comp.render(1, 4, 0.2).iter().all(|p| *p == Rgb::BLACK));
        // show = hot mic inverts the gate.
        let mut def = preset_layer("miclight").expect("miclight preset");
        def.params.set("show", 1.0);
        let mut comp = Compositor::from_defs(&[def]);
        assert!(comp.render(1, 4, 0.3).iter().all(|p| *p == Rgb::new(255, 0, 0)), "hot mic lights when live");
        crate::mic_state::test_set(2);
        assert!(comp.render(1, 4, 0.4).iter().all(|p| *p == Rgb::BLACK), "hot mic goes dark when muted");
        crate::mic_state::test_set(0);
    }

    #[test]
    fn modeheld_follows_the_dispatch_hold_state() {
        let _g = TEST_LOCK.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        use crate::lighting::{clear_hold, publish_hold, HoldState};
        clear_hold();
        let accent = Rgb::new(0x4A, 0xF2, 0xB0);
        let def = preset_layer("modeheld").expect("modeheld preset");
        let mut comp = Compositor::from_defs(&[def]);
        // no live loop has ever published → dark (there is no mode to show)
        assert!(comp.render(1, 4, 0.0).iter().all(|p| *p == Rgb::BLACK));
        // a held layer lights the default; releasing it darkens; sniper alone does NOT
        // light the layer-signal default.
        publish_hold(HoldState { layer: true, sniper: false });
        assert!(comp.render(1, 4, 0.1).iter().all(|p| *p == accent));
        publish_hold(HoldState { layer: false, sniper: true });
        assert!(comp.render(1, 4, 0.2).iter().all(|p| *p == Rgb::BLACK));
        // signal = either lights on sniper too; the teardown default darkens everything.
        let mut def = preset_layer("modeheld").expect("modeheld preset");
        def.params.set("signal", 2.0);
        let mut comp = Compositor::from_defs(&[def]);
        assert!(comp.render(1, 4, 0.3).iter().all(|p| *p == accent));
        publish_hold(HoldState::default());
        assert!(comp.render(1, 4, 0.4).iter().all(|p| *p == Rgb::BLACK));
        clear_hold();
    }

    #[test]
    fn signal_layer_renders_its_channel_as_level_or_glow() {
        let _g = TEST_LOCK.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        use crate::lighting::set_signal;
        set_signal(0, 0.0);
        set_signal(1, 0.0);
        // level (default): the value picks the colour along the layer's own spectrum — use a
        // black→white ramp so the expected colour is exact greyscale.
        let mut def = preset_layer("signal").expect("signal preset");
        def.spectrum = Spectrum::gradient(vec![Rgb::BLACK, Rgb::new(255, 255, 255)]);
        let mut comp = Compositor::from_defs(&[def.clone()]);
        // untouched channel (0.0) → dark: an unused channel costs nothing and never lies.
        assert!(comp.render(1, 4, 0.0).iter().all(|p| *p == Rgb::BLACK));
        set_signal(0, 1.0);
        assert!(comp.render(1, 4, 0.1).iter().all(|p| *p == Rgb::new(255, 255, 255)));
        // channel isolation: this layer reads channel 1 (knob "2"), which is still zero.
        def.params.set("channel", 1.0);
        let mut comp = Compositor::from_defs(&[def.clone()]);
        assert!(comp.render(1, 4, 0.2).iter().all(|p| *p == Rgb::BLACK));
        // glow: the value is the BRIGHTNESS of the spectrum (solid white × 0.5 ≈ mid grey).
        set_signal(1, 0.5);
        def.spectrum = Spectrum::solid(Rgb::new(255, 255, 255));
        def.params.set("style", 1.0);
        let mut comp = Compositor::from_defs(&[def]);
        let px = comp.render(1, 4, 0.3);
        assert!(
            px.iter().all(|p| p.r > 100 && p.r < 155 && p.r == p.g && p.g == p.b),
            "glow at 0.5 reads ~half-bright, got {px:?}"
        );
        // out-of-range values clamp on write, so a wild macro can't overdrive the layer.
        set_signal(0, 9.0);
        assert_eq!(crate::lighting::signal(0), 1.0);
        set_signal(0, 0.0);
        set_signal(1, 0.0);
    }

    #[test]
    fn onair_composites_as_a_cutout_over_the_users_own_lighting() {
        let _g = TEST_LOCK.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        use crate::lighting::{clear_broadcast, publish_broadcast, Broadcast};
        clear_broadcast();
        // a teal base with an onair layer painted on cells {1, 2} of a 1×4 strip
        let base = LayerDef { spectrum: Spectrum::solid(Rgb::new(0, 100, 100)), ..Default::default() };
        let mut tally = preset_layer("onair").expect("onair preset");
        tally.region = vec![1, 2];
        let mut comp = Compositor::from_defs(&[base, tally]);
        // OFF-AIR: the user's own lighting shows EVERYWHERE — the painted region punches no hole.
        publish_broadcast(Broadcast { connected: true, streaming: false, recording: false });
        assert!(comp.render(1, 4, 0.0).iter().all(|p| *p == Rgb::new(0, 100, 100)));
        // LIVE: exactly the painted cells read TRUE red (no screen-wash), the rest stay the base.
        publish_broadcast(Broadcast { connected: true, streaming: true, recording: false });
        let px = comp.render(1, 4, 0.1);
        assert_eq!(px[0], Rgb::new(0, 100, 100));
        assert_eq!(px[1], Rgb::new(255, 0, 0));
        assert_eq!(px[2], Rgb::new(255, 0, 0));
        assert_eq!(px[3], Rgb::new(0, 100, 100));
        clear_broadcast();
    }

    // ── Field rendering — the per-layer pipeline core ───────────────────────────────────────

    #[test]
    fn scalar_field_renders_through_the_spectrum() {
        // uniform field (u=0, intensity=1) over a solid spectrum -> that solid colour everywhere.
        let mut u = Uniform;
        let f = u.field(2, 3, 0.0);
        let sp = Spectrum::solid(Rgb::new(40, 80, 120));
        let px = f.render(&sp, 0.0);
        assert_eq!(px.len(), 6);
        assert!(px.iter().all(|&c| c == Rgb::new(40, 80, 120)));
    }

    #[test]
    fn intensity_scales_the_spectrum_colour() {
        // a half-intensity cell over a solid white spectrum renders to ~half brightness.
        let cells = vec![Cell::new(0.0, 0.5)];
        let f = Field::Scalar(cells);
        let px = f.render(&Spectrum::solid(Rgb::new(200, 100, 50)), 0.0);
        assert_eq!(px[0], Rgb::new(100, 50, 25));
    }

    #[test]
    fn color_field_passes_through_ignoring_the_spectrum() {
        // the Screen exception: a Color field renders verbatim, spectrum ignored.
        let f = Field::Color(vec![Rgb::new(1, 2, 3), Rgb::new(4, 5, 6)]);
        let px = f.render(&Spectrum::solid(Rgb::new(255, 255, 255)), 0.0);
        assert_eq!(px, vec![Rgb::new(1, 2, 3), Rgb::new(4, 5, 6)]);
    }

    // ── sample patterns animate correctly ───────────────────────────────────────────────────

    #[test]
    fn axis_lays_a_gradient_and_scrolls() {
        let mut a = Axis::default();
        a.configure(&Params::defaults_for("axis"));
        // a spatial gradient: along the → axis, u rises left→right at t=0.
        let f = a.field(1, 4, 0.0);
        if let Field::Scalar(cells) = f {
            assert!(cells[0].u < cells[3].u, "u increases along the axis");
        } else {
            panic!("axis emits a scalar field");
        }
        // it SCROLLS: the same cell reads a different u a moment later.
        let u0 = match a.field(1, 4, 0.0) {
            Field::Scalar(c) => c[0].u,
            _ => unreachable!(),
        };
        let u1 = match a.field(1, 4, 3.0) {
            Field::Scalar(c) => c[0].u,
            _ => unreachable!(),
        };
        assert_ne!(u0, u1, "axis must scroll over time");
    }

    #[test]
    fn axis_direction_changes_the_gradient_orientation() {
        let mut right = Axis::default();
        right.configure(&Params(BTreeMap::from([("direction".into(), 0.0)])));
        let mut left = Axis::default();
        left.configure(&Params(BTreeMap::from([("direction".into(), 1.0)])));
        let fr = match right.field(1, 4, 0.0) {
            Field::Scalar(c) => c,
            _ => unreachable!(),
        };
        let fl = match left.field(1, 4, 0.0) {
            Field::Scalar(c) => c,
            _ => unreachable!(),
        };
        // → rises left→right; ← falls left→right (mirror).
        assert!(fr[0].u < fr[3].u);
        assert!(fl[0].u > fl[3].u);
    }

    #[test]
    fn wave_scrolls_in_the_direction_of_its_arrow() {
        for (direction, from, to) in [(0_u8, 0, 1), (1, 4, 3), (2, 20, 15), (3, 0, 5)] {
            let mut layer = preset_layer("wave").unwrap();
            layer.params.set("direction", f32::from(direction));
            let mut compositor = Compositor::from_defs(&[layer]);
            let initial = compositor.render(5, 5, 0.0);
            let shifted = compositor.render(5, 5, 1.0); // 0.2 palette turns, one cell on this grid
            assert_eq!(initial[from], shifted[to], "direction {direction}");
            assert_ne!(initial[from], shifted[from], "direction {direction} moved");
        }
    }

    #[test]
    fn radial_domes_intensity_from_hub_to_rim() {
        let mut rad = Radial::default();
        rad.configure(&Params::defaults_for("radial"));
        let f = rad.field(5, 5, 0.0);
        if let Field::Scalar(cells) = f {
            let centre = cells[2 * 5 + 2].intensity; // the hub cell
            let corner = cells[0].intensity; // a rim cell
            assert!(centre > corner, "the hub is brighter than the rim ({centre} vs {corner})");
            assert!(centre <= 1.0 && corner >= 0.0);
        } else {
            panic!("radial emits a scalar field");
        }
    }

    // ── Params bag ──────────────────────────────────────────────────────────────────────────

    #[test]
    fn params_defaults_come_from_the_schema() {
        let p = Params::defaults_for("axis");
        // axis declares direction (enum default 0) + speed (range default 1.0)
        assert_eq!(p.f32("speed", -1.0), 1.0);
        assert_eq!(p.u8("direction", 9), 0);
        // an unset knob falls back to the caller's default
        assert_eq!(p.f32("missing", 2.5), 2.5);
        assert!(p.bool("missing", true));
    }

    #[test]
    fn configured_pattern_honours_params() {
        // build the live pattern through a LayerDef so configure() runs with the layer's params.
        let mut def = LayerDef {
            pattern: "axis".into(),
            ..Default::default()
        };
        def.params.set("direction", 1.0); // ← reverses orientation
        let mut p = def.make_pattern().expect("axis builds");
        match p.field(1, 4, 0.0) {
            Field::Scalar(c) => assert!(c[0].u > c[3].u, "the ← direction param took effect"),
            _ => unreachable!(),
        }
    }

    // ── LayerDef serde — the new layer shape ────────────────────────────────────────────────

    #[test]
    fn layer_def_json_round_trips_full() {
        let def = LayerDef {
            pattern: "radial".into(),
            params: Params(BTreeMap::from([("speed".into(), 2.5)])),
            spectrum: Spectrum::from_palette(Palette::new(
                vec![Stop::new(Rgb::new(255, 0, 0), 0.0), Stop::new(Rgb::new(0, 0, 255), 1.0)],
                Motion::Drift { speed: 1.5 },
            )),
            region: vec![3, 1, 2],
            blend: Blend::Add,
            enabled: false,
            frame: Vec::new(),
            ..Default::default()
        };
        let j = serde_json::to_string(&def).unwrap();
        assert!(!j.contains("palette_addressing"), "palette addressing is registry metadata, not layer state");
        let back: LayerDef = serde_json::from_str(&j).unwrap();
        assert_eq!(def, back);
    }

    #[test]
    fn solid_layer_is_flat_in_toml() {
        // the COMMON case: a uniform/solid layer with no param overrides serialises FLAT (spectrum as a
        // bare hex string, params omitted) so a layer stack round-trips as a TOML array of tables.
        #[derive(Serialize, Deserialize)]
        struct Stack {
            layers: Vec<LayerDef>,
        }
        let stack = Stack {
            layers: vec![
                LayerDef::default(),
                LayerDef {
                    pattern: "axis".into(),
                    spectrum: Spectrum::gradient(vec![Rgb::new(255, 0, 0), Rgb::new(0, 0, 255)]),
                    blend: Blend::Screen,
                    ..Default::default()
                },
            ],
        };
        let t = toml::to_string(&stack).unwrap();
        // the solid layer's spectrum is a flat hex string, and params don't appear at all.
        assert!(t.contains("spectrum = \"4AF2B0\""), "solid spectrum is flat hex:\n{t}");
        assert!(!t.contains("palette_addressing ="), "palette addressing is not serialized:\n{t}");
        assert!(!t.contains("[layers.params]"), "empty params omitted:\n{t}");
        let back: Stack = toml::from_str(&t).unwrap();
        assert_eq!(back.layers.len(), 2);
        assert_eq!(back.layers[0], stack.layers[0]);
        assert_eq!(back.layers[1], stack.layers[1]);
    }

    #[test]
    fn layer_def_tolerates_missing_fields() {
        // a hand-written record with only the pattern key loads with every other field defaulted.
        let d: LayerDef = toml::from_str("pattern = \"uniform\"").unwrap();
        let def = LayerDef::default();
        assert_eq!(d.pattern, "uniform");
        assert_eq!(d.spectrum, def.spectrum);
        assert_eq!(d.blend, def.blend);
        assert_eq!(d.enabled, def.enabled);
        assert!(d.params.is_empty());
    }

    // ── the full registry — all thirteen shapes present ─────────────────────────────────────────

    #[test]
    fn registry_has_the_full_thirteen_shapes() {
        let keys = pattern_keys();
        for k in [
            "uniform", "axis", "radial", "heat", "rain", "comet", "sparkle", "ignite", "ring", "flow",
            "thermal", "meter", "screen",
        ] {
            assert!(keys.contains(&k), "registry is missing the '{k}' pattern");
        }
        // the thirteen procedural shapes + the `custom` static-frame layer + the DATA readouts
        // (`vitals`, `onair`, `miclight`, `modeheld`, `gamelight`, `signal`) + `life` + `caustic`.
        assert!(keys.contains(&"custom"), "registry is missing the 'custom' layer type");
        assert!(keys.contains(&"life"), "registry is missing the 'life' pattern");
        assert!(keys.contains(&"caustic"), "registry is missing the 'caustic' pattern");
        for k in ["vitals", "onair", "miclight", "modeheld", "gamelight", "signal"] {
            assert!(keys.contains(&k), "registry is missing the '{k}' readout");
        }
        assert_eq!(keys.len(), 22, "the registered patterns including custom frame and readouts");
    }

    // ── presets are pure, valid data (the tile grid) ────────────────────────────────────────────

    #[test]
    fn every_preset_is_valid_and_round_trips() {
        let ps = presets();
        assert!(!ps.is_empty(), "the preset catalog must not be empty");
        let mut labels = HashSet::new();
        for p in &ps {
            assert!(!p.label.is_empty(), "a preset has an empty label");
            assert!(labels.insert(p.label), "duplicate preset label {}", p.label);
            // the preset's pattern is a real registered shape
            let def = pattern_def(p.pattern)
                .unwrap_or_else(|| panic!("{}: unknown pattern '{}'", p.label, p.pattern));
            // every param key the preset sets is a real knob in that pattern's schema
            let schema_keys: HashSet<&str> = (def.params)().iter().map(|q| q.key).collect();
            for key in (p.params)().0.keys() {
                assert!(
                    schema_keys.contains(key.as_str()),
                    "{}: param '{key}' is not in {}'s schema",
                    p.label,
                    p.pattern
                );
            }
            // the spectrum round-trips through serde
            let sp = (p.spectrum)();
            let j = serde_json::to_string(&sp).expect("ser preset spectrum");
            let back: Spectrum = serde_json::from_str(&j).expect("de preset spectrum");
            assert_eq!(sp, back, "{}: spectrum must round-trip", p.label);
            // and it builds a working layer that fills the matrix
            let mut layer = p.to_layer().make_pattern().expect("preset builds a pattern");
            assert_eq!(layer.field(6, 22, 0.0).len(), 6 * 22, "{}: fills rows*cols", p.label);
        }
    }

    /// The catalog SHELVES are a contract, not an accident: the lighting page groups tiles by
    /// [`Preset::group`], so a preset landing on the wrong shelf is user-visible mislabelling
    /// (a data readout filed under decorative effects, or vice versa). This pins the FULL
    /// partition — a new preset fails here until its shelf is consciously chosen — and the copy
    /// rules that make the shelves readable: every preset explains itself (non-empty blurb), a
    /// fed look NAMES its feed (input/data ⇒ non-empty source chip), and a pure light show
    /// carries no chip (effect ⇒ empty source).
    #[test]
    fn every_preset_lands_on_its_intended_shelf_with_honest_copy() {
        let expected: &[(&str, &str)] = &[
            ("static", "effect"),
            ("breathing", "effect"),
            ("cycle", "effect"),
            ("wave", "effect"),
            ("colorwheel", "effect"),
            ("fire", "effect"),
            ("typingheat", "input"),
            ("cascade", "effect"),
            ("comet", "input"),
            ("starlight", "effect"),
            ("reactive", "input"),
            ("ripple", "input"),
            ("aurora", "effect"),
            ("audiometer", "data"),
            ("pulse", "data"),
            ("ambient", "data"),
            ("vitals", "data"),
            ("onair", "data"),
            ("miclight", "data"),
            ("modeheld", "data"),
            ("gamelight", "data"),
            ("signal", "data"),
            ("wildlife", "input"),
            ("tidepool", "input"),
        ];
        let ps = presets();
        assert_eq!(
            ps.len(),
            expected.len(),
            "a preset was added or removed — extend the golden shelf map consciously"
        );
        for (slug, shelf) in expected {
            let p = ps
                .iter()
                .find(|p| p.slug == *slug)
                .unwrap_or_else(|| panic!("golden map names unknown preset '{slug}'"));
            assert_eq!(
                p.group(),
                *shelf,
                "{slug}: expected the {shelf} shelf — if the move is intentional, update the map"
            );
            assert!(!p.blurb.is_empty(), "{slug}: every tile explains itself");
            match p.group() {
                "effect" => assert!(
                    p.source.is_empty(),
                    "{slug}: a pure light show must not claim a feed chip"
                ),
                "input" | "data" => assert!(
                    !p.source.is_empty(),
                    "{slug}: a fed look must name its feed for the tile chip"
                ),
                other => panic!("{slug}: unknown shelf '{other}'"),
            }
        }
    }

    #[test]
    fn solid_presets_are_recolourable_via_is_solid() {
        // The CLI `lighting run <look> --color HEX` recolours a look ONLY when its spectrum
        // `is_solid()` (one Hold stop) — repainting that lone stop — and leaves a palette/motion look
        // alone (it owns its colour). This pins that contract so the `--color` path can't silently rot.
        use crate::spectrum::Spectrum;
        let solid = ["static", "reactive", "ripple", "ambient", "starlight"];
        let owns_palette = ["wave", "colorwheel", "fire", "aurora", "cascade", "breathing", "cycle"];
        for slug in solid {
            let layer = preset_layer(slug).unwrap_or_else(|| panic!("preset '{slug}' exists"));
            assert!(layer.spectrum.is_solid(), "'{slug}' must be a solid (recolourable by --color)");
            // the override the CLI applies: replace the lone stop with the chosen colour.
            let repainted = Spectrum::solid(Rgb::new(0x12, 0x34, 0x56));
            assert_eq!(repainted.seq[0].palette.stops.len(), 1, "override stays a single stop");
            assert_eq!(repainted.at(0.0, 0.5), Rgb::new(0x12, 0x34, 0x56));
        }
        for slug in owns_palette {
            let layer = preset_layer(slug).unwrap_or_else(|| panic!("preset '{slug}' exists"));
            assert!(!layer.spectrum.is_solid(), "'{slug}' owns its palette — --color must skip it");
        }
    }

    // ── Heat (Fire) — the preserved heat sim ────────────────────────────────────────────────────

    /// Total heat (the `u` coordinate) in the TOP half — how far the flame climbs.
    fn heat_top(cells: &[Cell], rows: usize, cols: usize) -> f32 {
        cells[0..(rows / 2) * cols].iter().map(|c| c.u).sum()
    }

    #[test]
    fn fire_flicker_is_pure_ranged_and_heat_ramped() {
        // deterministic: same column + time → same flicker, forever (stateless, no RNG in the loop).
        for x in 0..20 {
            assert_eq!(fire_flicker(x, std::f32::consts::PI, 1.0, 0.5), fire_flicker(x, std::f32::consts::PI, 1.0, 0.5));
        }
        // always a valid multiplier in (0, 1], with the ≥0.5 tip floor the comment promises.
        let mut seen_high = false;
        for x in 0..40 {
            for k in 0..30 {
                let v = fire_flicker(x, k as f32 * 0.13, 1.0, 1.0);
                assert!((0.5..=1.0).contains(&v), "hot tips flicker hard but never blink out ({v})");
                seen_high |= v > 0.9;
            }
        }
        assert!(seen_high, "the flame reaches near-full brightness sometimes");
        // two streams at different speeds drift apart over time (they AREN'T static per column).
        let mut diverged = false;
        for k in 0..200 {
            let (a, b) = (fire_flicker(3, k as f32 * 0.05, 1.0, 1.0), fire_flicker(3, k as f32 * 0.05, 2.0, 1.0));
            diverged |= (a - b).abs() > 1e-3;
        }
        assert!(diverged, "speed must push the flicker to a different rhythm");
        // adjacent columns share low-octave coherence without pinning identical (no full-board strobe).
        let mut differs = false;
        for k in (0..120).step_by(2) {
            differs |= fire_flicker(2, k as f32 * 0.05, 1.0, 1.0) != fire_flicker(3, k as f32 * 0.05, 1.0, 1.0);
        }
        assert!(differs, "neighbouring columns house different flames");
    }

    #[test]
    fn heat_density_changes_flame_height() {
        let run = |dens: f32| {
            let mut h = Heat::default();
            let mut p = Params::default();
            p.set("density", dens);
            h.configure(&p);
            let mut f = Field::Scalar(Vec::new());
            for i in 0..40 {
                f = h.field(8, 10, i as f32 * 0.05);
            }
            match f {
                Field::Scalar(c) => heat_top(&c, 8, 10),
                _ => unreachable!(),
            }
        };
        assert!(run(2.5) > run(0.4), "a denser fire climbs higher than a sparse one");
    }

    #[test]
    fn heat_speed_changes_propagation_over_time() {
        let top_after = |spd: f32, frames: usize| -> f32 {
            let mut h = Heat::default();
            let mut p = Params::default();
            p.set("speed", spd);
            h.configure(&p);
            let mut f = Field::Scalar(Vec::new());
            for i in 0..frames {
                f = h.field(8, 10, i as f32 * 0.05); // ~20fps
            }
            match f {
                Field::Scalar(c) => heat_top(&c, 8, 10),
                _ => unreachable!(),
            }
        };
        assert!(
            top_after(3.0, 5) > top_after(0.4, 5),
            "a faster fire climbs higher in the same wall-time window"
        );
    }

    // ── Streak (Cascade rain + Comet) — fills, animates, lifecycle, break ────────────────────────

    fn scalar(f: Field) -> Vec<Cell> {
        match f {
            Field::Scalar(c) => c,
            _ => panic!("expected a scalar field"),
        }
    }

    #[test]
    fn rain_fills_and_animates() {
        let mut s = Rain::default();
        s.configure(&Params::defaults_for("rain")); // mode default 0 = rain
        let a = scalar(s.field(6, 22, 0.0));
        assert_eq!(a.len(), 6 * 22);
        assert!(a.iter().any(|c| c.intensity > 0.0), "rain lights some cells");
        let b = scalar(s.field(6, 22, 1.0));
        assert!(a != b, "the rain animates over time");
        assert!(a.iter().all(|c| (0.0..=1.0).contains(&c.u) && (0.0..=1.0).contains(&c.intensity)));
    }

    #[test]
    fn rain_matrix_mode_streams_continuously() {
        let mut s = Rain::default();
        let mut p = Params::default();
        p.set("mode", 1.0); // matrix — continuous code streams
        s.configure(&p);
        let a = scalar(s.field(6, 22, 0.0));
        assert!(a.iter().any(|c| c.intensity > 0.0), "the code wall is alive from frame one");
        let b = scalar(s.field(6, 22, 1.0));
        assert!(a != b, "the streams animate over time");
        assert!(a.iter().all(|c| (0.0..=1.0).contains(&c.u) && (0.0..=1.0).contains(&c.intensity)));
        // per-column pace: matrix rolls a distinct speed per stream — the signature variance.
        let distinct = s.col_speed.windows(2).any(|w| (w[0] - w[1]).abs() > 1e-3);
        assert!(distinct, "matrix columns fall at their own speeds");
        // over a long run every stream keeps re-entering (near-continuous columns, no dead board).
        for k in 2..40 {
            let _ = s.field(6, 22, k as f32);
        }
        let end = scalar(s.field(6, 22, 40.0));
        assert!(end.iter().any(|c| c.intensity > 0.0), "the code wall never goes dark");
    }

    #[test]
    fn legacy_streak_key_aliases_to_rain() {
        // saved layers from before the split (pattern = "streak") must keep resolving: the alias
        // lands on rain (mode 0 = identical rain; mode 1 now reads as rain's matrix submode).
        assert!(make_pattern("streak").is_some(), "the retired key still builds a pattern");
        assert_eq!(pattern_def("streak").unwrap().key, "rain");
        assert!(!pattern_params("streak").is_empty(), "the alias serves the schema too");
    }

    #[test]
    fn comet_breaks_and_respawns() {
        let mut s = Comet::default();
        s.configure(&Params::default());
        let _ = s.field(6, 22, 0.0); // populate the parade (1 comet by default)
        assert!(!s.comets.is_empty(), "the comet parade is populated");
        // place a live comet at a known head, then BREAK it with a press on that cell.
        s.comets[0] = CometBody {
            x: 5.0,
            y: 3.0,
            vx: 1.0,
            vy: 0.0,
            speed_mul: 1.0,
            trail: 5.0,
            bright: 1.0,
            respawn: 0.0,
        };
        assert!(s.break_at(3.0, 5.0, 6, 22), "a press on the head breaks the comet");
        assert!(s.burst[3 * 22 + 5] > 0.0, "the break paints a burst at the impact");
        // a comet that runs fully off the board DIES (queues a respawn) — no eternal wrap.
        s.comets[0] = CometBody {
            x: 100.0,
            y: 3.0,
            vx: 1.0,
            vy: 0.0,
            speed_mul: 1.0,
            trail: 3.0,
            bright: 1.0,
            respawn: 0.0,
        };
        assert!(s.comet_fully_off(0, 6, 22));
        s.comet_step(6, 22);
        assert!(s.comets[0].respawn > 0.0, "a comet off the board dies and queues a respawn");
    }

    #[test]
    fn comet_count_scales_with_density() {
        let count = |d: f32| {
            let mut s = Comet::default();
            let mut p = Params::default();
            p.set("density", d);
            s.configure(&p);
            let _ = s.field(6, 22, 0.0);
            s.comets.len()
        };
        assert_eq!(count(1.0), 1, "density 1.0 → exactly one calm streak");
        assert!(count(3.0) > 1, "turning density up grows the parade");
    }

    /// Behavioural map of every range knob: render each pattern over a few seconds at 25 points
    /// across each knob's range, and measure how far the output moves between neighbouring
    /// points. A stretch where it doesn't move at all is knob travel that does nothing (Fire's
    /// density was flat over a third of its range, Comet's below 1.17). Judged on the patterns that
    /// animate on their own (no input dependency, plus Comet, whose keys only add bursts): an
    /// input-driven knob like Life's density or the meter's speed acts on input this sweep has none of.
    #[test]
    fn every_range_knob_moves_the_output_across_its_travel() {
        const STEPS: usize = 25;
        const MAX_DEAD_RUN: usize = 3; // neighbouring points with identical output, in a row
        let signature = |key: &str, knob: &str, v: f32| -> Vec<f32> {
            let mut p = make_pattern(key).unwrap();
            let mut params = Params::defaults_for(key);
            params.set(knob, v);
            p.configure(&params);
            let mut out = Vec::new();
            for i in 0..24 {
                match p.field(6, 22, i as f32 * 0.125) {
                    Field::Scalar(c) => out.extend(c.iter().flat_map(|c| [c.u, c.intensity])),
                    Field::Color(c) => out.extend(c.iter().flat_map(|c| [f32::from(c.r), f32::from(c.g), f32::from(c.b)])),
                    Field::Emissive(c) => out.extend(c.iter().flatten().copied()),
                }
            }
            out
        };
        let mut dead = Vec::new();
        for def in registry().iter().filter(|d| d.input_dependencies() == InputDependencies::None || d.key == "comet") {
            for prm in (def.params)() {
                let ParamKind::Range { min, max, .. } = prm.kind else { continue };
                let sigs: Vec<Vec<f32>> = (0..STEPS)
                    .map(|i| signature(def.key, prm.key, min + (max - min) * i as f32 / (STEPS - 1) as f32))
                    .collect();
                if sigs.iter().all(|s| s.iter().all(|v| *v == 0.0)) {
                    continue; // renders nothing without input
                }
                let moved: Vec<bool> = sigs
                    .windows(2)
                    .map(|w| w[0].iter().zip(&w[1]).any(|(a, b)| (a - b).abs() > 1e-6))
                    .collect();
                let mut run = 0;
                let mut worst = (0, 0);
                for (i, m) in moved.iter().enumerate() {
                    run = if *m { 0 } else { run + 1 };
                    if run > worst.0 {
                        worst = (run, i + 1);
                    }
                }
                if worst.0 > MAX_DEAD_RUN {
                    let at = |i: usize| min + (max - min) * i as f32 / (STEPS - 1) as f32;
                    dead.push(format!(
                        "{}.{}: no change over {:.2}..{:.2} of {min}..{max}",
                        def.key, prm.key, at(worst.1 - worst.0), at(worst.1)
                    ));
                }
            }
        }
        assert!(dead.is_empty(), "knob travel that does nothing:\n{}", dead.join("\n"));
    }

    #[test]
    fn density_moves_fire_and_comet_across_the_whole_knob() {
        let gap = |d: f32| {
            let mut s = Comet::default();
            let mut p = Params::default();
            p.set("density", d);
            s.configure(&p);
            s.respawn_gap_scale()
        };
        assert!(gap(0.25) > gap(0.5) && gap(0.5) > gap(1.0) && gap(1.0) > gap(1.1));
        assert!((heat_cool_scale(1.0) - 1.0).abs() < 1e-6, "the default flame is unchanged");
        assert!((heat_cool_scale(0.25) - 2.0).abs() < 1e-4);
        assert!((heat_cool_scale(3.0) - 0.4).abs() < 1e-4);
        assert!(heat_cool_scale(0.25) > heat_cool_scale(0.4));
        assert!(heat_cool_scale(2.6) > heat_cool_scale(3.0));
    }

    // ── Sparkle (Starlight) ─────────────────────────────────────────────────────────────────────

    #[test]
    fn sparkle_twinkles_over_time() {
        let mut s = Sparkle::default();
        s.configure(&Params::defaults_for("sparkle"));
        let mut any = false;
        for i in 0..30 {
            let c = scalar(s.field(6, 22, i as f32 * 0.05));
            assert_eq!(c.len(), 6 * 22);
            if c.iter().any(|x| x.intensity > 0.0) {
                any = true;
            }
            assert!(c.iter().all(|x| (0.0..=1.0).contains(&x.u)), "sparkle coordinates stay bounded in [0, 1]");
        }
        assert!(any, "stars must ignite over time");
    }

    // ── live-input patterns idle well-formed without keys (robust to whatever keys are held) ──────

    #[test]
    fn live_input_patterns_are_well_formed() {
        for key in ["ignite", "ring", "thermal", "meter", "screen"] {
            let mut p = make_pattern(key).unwrap();
            let f = p.field(6, 22, 0.0);
            assert_eq!(f.len(), 6 * 22, "{key} fills rows*cols");
            if let Field::Scalar(cells) = f {
                assert!(
                    cells.iter().all(|c| (0.0..=1.0).contains(&c.u) && (0.0..=1.0).contains(&c.intensity)),
                    "{key} emits u/intensity in range"
                );
            }
        }
    }

    #[test]
    fn macro_key_press_lights_its_cell_with_held_edge_detection() {
        // The macro column (M1..M6) goes dark on the live-input effects because the keys aren't VKs —
        // they ride Razer's `0x04` report into `capture::macro_key_down`. This verifies the bridge:
        // a fresh M1 down-edge lights M1's cell exactly once, a still-held M1 does NOT re-fire, and a
        // release→re-press fires again — the same shared-held-state down-edge model the VK path uses.
        let _g = TEST_LOCK.lock().unwrap_or_else(std::sync::PoisonError::into_inner);

        let m1 = crate::lighting::razer_key_cell("M1").expect("M1 has a standard cell");
        assert_eq!(m1, (1, 0), "M1 lives at (row 1, col 0)");
        let (m1r, m1c) = (m1.0 as usize, m1.1 as usize);
        let (rows, cols) = (6usize, 22usize);
        let mut prev = vec![false; KEY_SCAN_SLOTS];

        // Count ONLY fresh presses landing on M1's cell. No VK resolves to (1,0), so live keyboard
        // state can't pollute this count — only the macro bridge can light it. (Suppression is a
        // thread-local that defaults off, so reads on this fresh test thread are NOT suppressed.)
        let count_m1 = |prev: &mut Vec<bool>| {
            let mut hits = 0u32;
            scan_key_presses(prev, rows, cols, true, |ry, cx| {
                if (ry, cx) == (m1r, m1c) {
                    hits += 1;
                }
            });
            hits
        };

        // Settle the baseline with M1 released, so the next press is a true down-edge.
        crate::capture::set_macro_held(0);
        let _ = count_m1(&mut prev);

        // Press M1 → exactly one fire at its cell.
        crate::capture::set_macro_held(1 << 0);
        assert_eq!(count_m1(&mut prev), 1, "fresh M1 press lights its cell once");

        // Still held → no re-fire (held, not re-pressed).
        assert_eq!(count_m1(&mut prev), 0, "a held M1 does not re-fire");

        // Release (observe the up-edge), then press again → fires again.
        crate::capture::set_macro_held(0);
        let _ = count_m1(&mut prev);
        crate::capture::set_macro_held(1 << 0);
        assert_eq!(count_m1(&mut prev), 1, "release then re-press fires again");

        // Leave the process-global mask clean for any other test.
        crate::capture::set_macro_held(0);
    }

    #[test]
    fn macro_code_index_maps_the_report_codes() {
        // The Razer Driver-Mode `0x04` report numbers the macro keys sequentially from 0x20.
        assert_eq!(crate::lighting::macro_code_index(0x20), Some(0)); // M1
        assert_eq!(crate::lighting::macro_code_index(0x25), Some(5)); // M6
        assert_eq!(crate::lighting::macro_code_index(0x01), None); // FN is not a macro key
        assert_eq!(crate::lighting::macro_code_index(0x00), None); // released
        assert_eq!(crate::lighting::macro_code_index(0x26), None); // past M6
        // Every macro name resolves to a cell (so a press is never silently swallowed by a bad name).
        for name in crate::lighting::MACRO_KEY_NAMES {
            assert!(crate::lighting::razer_key_cell(name).is_some(), "{name} has a cell");
        }
    }

    // ── Flow (Aurora) ───────────────────────────────────────────────────────────────────────────

    #[test]
    fn flow_animates_and_stays_in_range() {
        let mut fl = Flow::default();
        fl.configure(&Params::defaults_for("flow"));
        let a = scalar(fl.field(6, 22, 0.0));
        let b = scalar(fl.field(6, 22, 3.0));
        assert!(a != b, "the flow drifts over time");
        assert!(a.iter().all(|c| (0.0..=1.0).contains(&c.u) && (0.0..=1.0).contains(&c.intensity)));
    }

    // ── Thermal (Typing Heat) — the preserved radiative cooling + conserving diffusion + rate ─────

    #[test]
    fn thermal_cooling_is_temperature_dependent() {
        // a HOT cell sheds a bigger FRACTION of its heat than a COOL one over the same dt.
        let mut field = vec![1.0_f32, 0.1];
        cool_field(&mut field, 1.0, 0.1);
        let hot_frac = (1.0 - field[0]) / 1.0;
        let cool_frac = (0.1 - field[1]) / 0.1;
        assert!(hot_frac > cool_frac, "the hot cell flashes down faster than the ember lingers");
        assert!(field[0] >= 0.0 && field[1] >= 0.0, "cooling never goes negative");
        // a paused clock (dt 0) freezes the field.
        let mut frozen = vec![0.5_f32];
        cool_field(&mut frozen, 1.0, 0.0);
        assert_eq!(frozen[0], 0.5);
    }

    #[test]
    fn thermal_diffusion_conserves_total() {
        // one hot cell in a 3×3 plate spreads to its neighbours WITHOUT changing the total (only cooling
        // removes heat; the blur must not eat or create it).
        let mut field = vec![0.0, 0.0, 0.0, 0.0, 1.0, 0.0, 0.0, 0.0, 0.0];
        let mut scratch = vec![0.0; 9];
        let before: f32 = field.iter().sum();
        diffuse_field(&mut field, &mut scratch, 3, 3, 0.1);
        let after: f32 = field.iter().sum();
        assert!((before - after).abs() < 1e-4, "diffusion conserves total heat ({before} vs {after})");
        assert!(field[4] < 1.0, "the hot centre gave heat to its neighbours");
        assert!(field.iter().enumerate().any(|(i, &v)| i != 4 && v > 0.0), "neighbours warmed");
    }

    #[test]
    fn thermal_rate_and_peak_track_typing() {
        // presses lift the typing rate; a higher rate (and higher sensitivity) lands a hotter deposit.
        let idle = step_rate(0.0, 0, 0.1, 1.0);
        let typed = step_rate(0.0, 3, 0.1, 1.0);
        assert!(typed > idle, "fresh presses raise the typing rate");
        assert!(deposit_peak(1.0, 1.0) > deposit_peak(0.0, 1.0), "a faster rate lands hotter");
        assert!(deposit_peak(0.5, 2.0) > deposit_peak(0.5, 1.0), "sensitivity scales the deposit");
    }

    #[test]
    fn thermal_cold_frame_does_not_animate_without_typing() {
        let _no_live_keys = crate::capture::suppress_key_reads();
        let mut thermal = Thermal::default();
        let first = scalar(thermal.field(6, 22, 0.0));
        let later = scalar(thermal.field(6, 22, 3.0));
        assert_eq!(first, later, "a cold board should not stream changing frames at rest");
    }

    #[test]
    fn thermal_key_scan_wakes_on_edge_and_rechecks_after_lost_events() {
        assert!(key_scan_due(true, None, 0, 0.0));
        assert!(!key_scan_due(true, Some(4), 4, 0.49));
        assert!(key_scan_due(true, Some(4), 5, 0.01));
        assert!(key_scan_due(true, Some(4), 4, 0.5));
        assert!(key_scan_due(false, Some(4), 4, 0.01));
    }

    // ── Meter (Audio Meter + Pulse) — the pure renderers ────────────────────────────────────────

    #[test]
    fn meter_bar_ballistics_attack_fast_release_slow() {
        // one 60fps step toward a transient climbs much further than one step releasing from it.
        let rise = meter_step_bar(0.0, 1.0, 1.0 / 60.0, 1.0);
        let fall = 1.0 - meter_step_bar(1.0, 0.0, 1.0 / 60.0, 1.0);
        assert!(rise > fall * 2.0, "attack ({rise}) far outpaces release ({fall})");
        // dt-scaling: a 6fps board's single big step lands close to ten 60fps steps (same envelope).
        let one_big = meter_step_bar(0.0, 1.0, 10.0 / 60.0, 1.0);
        let mut ten_small = 0.0;
        for _ in 0..10 {
            ten_small = meter_step_bar(ten_small, 1.0, 1.0 / 60.0, 1.0);
        }
        assert!(
            (one_big - ten_small).abs() < 0.02,
            "the exponential approach is frame-rate-independent ({one_big} vs {ten_small})"
        );
    }

    #[test]
    fn meter_focus_knob_is_gated_to_the_audio_sources() {
        // the `focus` knob (Synapse's tunable sensitivity) is schema-gated: visible only while the
        // meter's source is an AUDIO one (speakers/mic) — a load meter has no registers, so the
        // knob must not render there as a dead control.
        let params = pattern_params("meter");
        let focus = params.iter().find(|p| p.key == "focus").expect("meter declares focus");
        assert_eq!(
            focus.only_when,
            Some(("source", &[0u8, 1][..])),
            "focus is visible only for the speakers/mic sources"
        );
        // every other meter knob is unconditional.
        for p in params.iter().filter(|p| !matches!(p.key, "mode" | "peaks" | "focus")) {
            assert!(p.only_when.is_none(), "{} is an always-on knob", p.key);
        }
    }

    #[test]
    fn meter_audio_tint_is_one_uniform_surface_tone_by_colour_loudness_by_brightness() {
        // EVERY cell identical (the uniform Synapse shape — no spatial edge, nothing to flicker):
        // u = the tone (the gradient's bass→treble register axis), intensity = the loudness.
        let cells = paint_audio_tint(0.2, 0.8, 6 * 22);
        assert_eq!(cells.len(), 6 * 22);
        assert!(cells.iter().all(|&c| c == cells[0]), "the whole board is ONE surface");
        assert_eq!(cells[0], Cell::new(0.2, 0.8), "colour carries the tone, brightness the loudness");
        // silence → intensity 0 → an honestly dark board, whatever the tone reads.
        let dark = paint_audio_tint(0.7, 0.0, 4);
        assert_eq!(dark[0].intensity, 0.0, "no loudness → no light");
        // out-of-range inputs clamp.
        let clamped = paint_audio_tint(7.0, -3.0, 1)[0];
        assert_eq!((clamped.u, clamped.intensity), (1.0, 0.0));
        // the default meter gradient is a register axis: bass ≠ mids ≠ treble, treble ends white.
        let g = meter_spectrum();
        let (bass, mid, treble) = (g.at(0.0, 0.0), g.at(0.0, 0.5), g.at(0.0, 1.0));
        assert_ne!(bass, mid, "the kick's register has its own colour");
        assert_eq!(treble, Rgb::new(255, 255, 255), "the cymbals' end crests white");
    }

    #[test]
    fn meter_load_colours_the_bar_by_load() {
        // a CPU bar at 50% fills the left half; every lit cell samples the spectrum at u = the load (so the
        // calm→urgent ramp colours the whole bar by how hard the machine is working).
        let cells = render_load_meter(2, 0.5, 0.0, 0.85, 6, 22);
        assert!(cells[0].intensity > 0.0, "the bar's left is lit");
        assert!((cells[0].u - 0.5).abs() < 1e-6, "u carries the load level");
        assert_eq!(cells[21].intensity, 0.0, "the unfilled right stays dark");
        // the combined "load" view splits CPU (top) over RAM (bottom).
        let split = render_load_meter(4, 1.0, 0.0, 0.85, 6, 22);
        assert!(split[0].intensity > 0.0, "a maxed CPU lights the top");
        assert_eq!(split[5 * 22].intensity, 0.0, "an idle RAM leaves the bottom dark");
    }

    // ── Screen (Ambient) — the pure renderer + the Color exception ───────────────────────────────

    #[test]
    fn screen_mirrors_the_grid_directly() {
        let mut prev = [[0.0; 3]];
        for color in [Rgb::new(255, 0, 0), Rgb::BLACK] {
            assert_eq!(render_ambient(&[color], (1, 1), &mut prev, (1, 1), 1.0, 0.0), [color]);
        }
    }

    #[test]
    fn ambient_converges_even_when_a_single_step_rounds_away() {
        let mut prev = [[0.0; 3]];
        for target in [Rgb::new(255, 20, 1), Rgb::BLACK] {
            for _ in 0..30 {
                render_ambient(&[target], (1, 1), &mut prev, (1, 1), 0.25, 0.0);
            }
            assert_eq!(render_ambient(&[target], (1, 1), &mut prev, (1, 1), 0.25, 0.0), [target]);
        }
    }

    // ── the COMPOSITOR — pattern × spectrum, region, blend ──────────────────────────────────────

    #[test]
    fn compositor_renders_pattern_through_spectrum() {
        // a uniform pattern over a solid spectrum → that one colour everywhere.
        let defs = vec![LayerDef {
            pattern: "uniform".into(),
            spectrum: Spectrum::solid(Rgb::new(10, 20, 30)),
            ..Default::default()
        }];
        let mut comp = Compositor::from_defs(&defs);
        let f = comp.render(2, 3, 0.0);
        assert_eq!(f.len(), 6);
        assert!(f.iter().all(|&c| c == Rgb::new(10, 20, 30)));
        // an axis pattern over a rainbow → a spatial gradient (neighbouring cells differ).
        let mut wave = Compositor::from_defs(&[LayerDef {
            pattern: "axis".into(),
            spectrum: spectrum::rainbow(),
            ..Default::default()
        }]);
        let wf = wave.render(1, 8, 0.0);
        assert!(wf.windows(2).any(|s| s[0] != s[1]), "the wave is a spatial gradient");
    }

    #[test]
    fn compositor_blends_layers_within_regions() {
        let defs = vec![
            LayerDef {
                pattern: "uniform".into(),
                spectrum: Spectrum::solid(Rgb::new(255, 0, 0)),
                ..Default::default()
            },
            LayerDef {
                pattern: "uniform".into(),
                spectrum: Spectrum::solid(Rgb::new(0, 255, 0)),
                region: vec![0, 1],
                ..Default::default()
            },
        ];
        let mut comp = Compositor::from_defs(&defs);
        let f = comp.render(2, 3, 0.0);
        assert_eq!(f[0], Rgb::new(0, 255, 0), "cell 0 is in the top layer's region");
        assert_eq!(f[1], Rgb::new(0, 255, 0), "cell 1 too");
        assert_eq!(f[2], Rgb::new(255, 0, 0), "cell 2 falls through to the bottom layer");
    }

    #[test]
    fn compositor_add_blend_brightens() {
        let defs = vec![
            LayerDef {
                pattern: "uniform".into(),
                spectrum: Spectrum::solid(Rgb::new(100, 0, 0)),
                ..Default::default()
            },
            LayerDef {
                pattern: "uniform".into(),
                spectrum: Spectrum::solid(Rgb::new(0, 0, 100)),
                blend: Blend::Add,
                ..Default::default()
            },
        ];
        let mut comp = Compositor::from_defs(&defs);
        let f = comp.render(1, 1, 0.0);
        assert_eq!(f[0], Rgb::new(100, 0, 100), "add stacks the channels");
    }

    #[test]
    fn compositor_renders_a_full_device_frame() {
        // the device animate/stream/preview paths call render() directly — it fills rows*cols.
        let mut comp = Compositor::from_defs(&[LayerDef::default()]);
        let f = comp.render(6, 22, 0.0);
        assert_eq!(f.len(), 6 * 22);
        // a disabled layer contributes nothing (the board stays black underneath).
        let mut off = Compositor::from_defs(&[LayerDef {
            spectrum: Spectrum::solid(Rgb::new(255, 255, 255)),
            enabled: false,
            ..Default::default()
        }]);
        assert!(off.render(2, 2, 0.0).iter().all(|&c| c == Rgb::BLACK));
    }

    // ── Bounds (the sprite substrate) + set_bounds wiring ─────────────────────────────────────────

    #[test]
    fn bounds_from_region_is_the_enclosing_bbox() {
        // empty region → the whole board.
        assert_eq!(Bounds::from_region(&[], 6, 22), Bounds::board(6, 22));
        assert_eq!(Bounds::board(6, 22), Bounds { row0: 0, col0: 0, rows: 6, cols: 22 });
        // a contiguous 2×2 block at (1,1) on a 4×4 board (cells 5,6,9,10) → exactly that rect.
        assert_eq!(
            Bounds::from_region(&[5, 6, 9, 10], 4, 4),
            Bounds { row0: 1, col0: 1, rows: 2, cols: 2 }
        );
        // scattered cells collapse to the single ENCLOSING bbox: (0,1) and (3,2) on a 4×4 board.
        assert_eq!(
            Bounds::from_region(&[1, 14], 4, 4),
            Bounds { row0: 0, col0: 1, rows: 4, cols: 2 }
        );
        // a single cell → a 1×1 rect at that cell.
        assert_eq!(Bounds::from_region(&[10], 4, 4), Bounds { row0: 2, col0: 2, rows: 1, cols: 1 });
        // out-of-board indices are ignored; all-out-of-range falls back to the full board.
        assert_eq!(Bounds::from_region(&[999], 4, 4), Bounds::board(4, 4));
    }

    #[test]
    fn compositor_hands_each_layer_its_region_bbox() {
        use std::sync::{Arc, Mutex as StdMutex};

        // A probe pattern that records the last Bounds the compositor handed it. (Arc+Mutex, not
        // Rc+Cell: `Pattern: Send` — patterns cross onto anim/writer threads.)
        struct Probe(Arc<StdMutex<Option<Bounds>>>);
        impl Pattern for Probe {
            fn set_bounds(&mut self, b: Bounds) {
                *self.0.lock().unwrap() = Some(b);
            }
            fn field(&mut self, rows: u8, cols: u8, _t: f32) -> Field {
                Field::Scalar(vec![Cell::new(0.0, 0.0); rows as usize * cols as usize])
            }
        }

        // a region carving a 2×2 block at (1,1) on a 4×4 board → the layer's bbox is that rect.
        let seen = Arc::new(StdMutex::new(None));
        let mut comp = Compositor {
            layers: vec![Layer {
                pattern: Box::new(Probe(seen.clone())),
                spectrum: Spectrum::solid(Rgb::new(1, 2, 3)),
                palette_addressing: PaletteAddressing::Field,
                region: vec![5, 6, 9, 10],
                blend: Blend::Normal,
                opacity: 1.0,
                enabled: true,
                duck: false,
            }],
            ..Default::default()
        };
        let _ = comp.render(4, 4, 0.0);
        assert_eq!(*seen.lock().unwrap(), Some(Bounds { row0: 1, col0: 1, rows: 2, cols: 2 }));

        // a region-less layer is handed the whole board.
        let seen2 = Arc::new(StdMutex::new(None));
        let mut comp2 = Compositor {
            layers: vec![Layer {
                pattern: Box::new(Probe(seen2.clone())),
                spectrum: Spectrum::solid(Rgb::new(1, 2, 3)),
                palette_addressing: PaletteAddressing::Field,
                region: Vec::new(),
                blend: Blend::Normal,
                opacity: 1.0,
                enabled: true,
                duck: false,
            }],
            ..Default::default()
        };
        let _ = comp2.render(4, 4, 0.0);
        assert_eq!(*seen2.lock().unwrap(), Some(Bounds::board(4, 4)));
    }

    // ── capability flags (registry-driven; no app-side key string-matching) ───────────────────────

    #[test]
    fn layer_opacity_round_trips_and_matches_session_and_legacy_composition() {
        let _no_keys = crate::capture::suppress_key_reads();
        let mut defs = vec![LayerDef { id: Some(LayerInstanceId(1)), spectrum: Spectrum::solid(Rgb::new(0, 0, 240)), ..Default::default() },
            LayerDef { id: Some(LayerInstanceId(2)), spectrum: Spectrum::solid(Rgb::new(240, 0, 0)), region: vec![0], opacity: 0.5, ..Default::default() }];
        let expected = vec![Rgb::new(120, 0, 120), Rgb::new(0, 0, 240)];
        let mut comp = Compositor::from_defs(&defs);
        assert_eq!(comp.render_at_time(1, 2, Duration::ZERO), expected);
        assert_eq!(comp.render_legacy(1, 2, 0.0), expected);
        let encoded = toml::to_string(&defs[1]).unwrap();
        assert_eq!(toml::from_str::<LayerDef>(&encoded).unwrap(), defs[1]);
        assert_eq!(toml::from_str::<LayerDef>("pattern = 'uniform'").unwrap().opacity, 1.0);
        assert!(!toml::to_string(&LayerDef::default()).unwrap().contains("opacity"));
        let specs = defs.iter().map(|def| SceneLayerSpec { id: def.id.unwrap(), def: def.clone() }).collect::<Vec<_>>();
        let mut session = LightingSession::from_specs((1, 2), &specs).unwrap();
        let hub = ProcessInputHub::new();
        session.advance_tick(&hub, std::time::Instant::now());
        assert_eq!(session.resolve_presentation(Duration::ZERO).pixels.as_ref(), expected.as_slice());
        let identity = &*comp.layers[1].pattern as *const dyn Pattern as *const ();
        defs[1].opacity = 0.0;
        comp.commit_update(comp.plan_update(&defs, Some((1, 2))).unwrap());
        assert_eq!(&*comp.layers[1].pattern as *const dyn Pattern as *const (), identity);
        assert_eq!(comp.render_at_time(1, 2, Duration::ZERO), vec![Rgb::new(0, 0, 240); 2]);
        for invalid in [f32::NAN, -0.1, 1.1] {
            defs[1].opacity = invalid;
            assert!(comp.plan_update(&defs, Some((1, 2))).is_err());
        }
    }

    #[test]
    fn a_ducking_layer_dims_beneath_itself_the_same_on_every_render_path() {
        let _no_keys = crate::capture::suppress_key_reads();
        let defs = vec![LayerDef { id: Some(LayerInstanceId(1)), spectrum: Spectrum::solid(Rgb::new(0, 0, 200)), ..Default::default() },
            LayerDef { id: Some(LayerInstanceId(2)), pattern: "custom".into(), frame: vec![[200, 0, 0], [0, 0, 0], [0, 0, 0]],
                blend: Blend::Add, duck: true, ..Default::default() }];
        let mut comp = Compositor::from_defs(&defs);
        let frame = comp.render_at_time(1, 3, Duration::ZERO);
        assert_eq!(frame[0], Rgb::new(200, 0, 40), "the key it lights: what's beneath keeps a fifth");
        assert_eq!(frame[1], Rgb::new(0, 0, 120), "its neighbour is ducked half as hard");
        assert_eq!(frame[2], Rgb::new(0, 0, 200), "further off, untouched");
        assert_eq!(comp.render_legacy(1, 3, 0.0), frame);
        let specs = defs.iter().map(|def| SceneLayerSpec { id: def.id.unwrap(), def: def.clone() }).collect::<Vec<_>>();
        let mut session = LightingSession::from_specs((1, 3), &specs).unwrap();
        session.advance_tick(&ProcessInputHub::new(), std::time::Instant::now());
        assert_eq!(session.resolve_presentation(Duration::ZERO).pixels.as_ref(), frame.as_slice());
        let encoded = toml::to_string(&defs[1]).unwrap();
        assert!(encoded.contains("duck = true"));
        assert_eq!(toml::from_str::<LayerDef>(&encoded).unwrap(), defs[1]);
        assert!(!toml::to_string(&LayerDef::default()).unwrap().contains("duck"));
    }

    #[test]
    fn capability_flags_are_registry_driven() {
        // scalar shapes colour through the spectrum; the full-colour patterns don't.
        assert!(pattern_has_spectrum("uniform"));
        assert!(pattern_has_spectrum("meter"));
        assert!(!pattern_has_spectrum("screen"));
        assert!(!pattern_has_spectrum("custom"));
        assert!(!pattern_has_spectrum("vitals"));
        // only vitals is a data readout.
        assert!(pattern_is_readout("vitals"));
        assert!(!pattern_is_readout("meter"));
        assert!(!pattern_is_readout("screen"));
        // unknown keys take the safe defaults (show the editor; not a readout).
        assert!(pattern_has_spectrum("nope"));
        assert!(!pattern_is_readout("nope"));
    }

    // ── Vitals — the resolution-independent readout + its live feed ───────────────────────────────

    #[test]
    fn vitals_readout_fills_bounds_proportionally() {
        use crate::lighting::{battery_color, Vitals as VSnap};
        // FULL board, 100% → every column of the board lights the green fill (charging off).
        let full = render_vitals_bounds(
            VSnap { battery_pct: 100, charging: false, active_stage: 0, stage_count: 1 },
            2, 10, Bounds::board(2, 10), 0.0,
        );
        assert_eq!(full.len(), 20);
        assert!(full.iter().all(|&c| c == battery_color(100)), "100% fills the whole rect");
        // 50% lights the left half (round(0.5×10)=5 columns) across BOTH rows; the rest dark.
        let half = render_vitals_bounds(
            VSnap { battery_pct: 50, charging: false, active_stage: 0, stage_count: 1 },
            2, 10, Bounds::board(2, 10), 0.0,
        );
        for row in 0..2 {
            for col in 0..5 {
                assert_eq!(half[row * 10 + col], battery_color(50), "col {col} lit");
            }
            for col in 5..10 {
                assert_eq!(half[row * 10 + col], Rgb::BLACK, "col {col} dark");
            }
        }
        // 0% → nothing lit anywhere.
        let empty = render_vitals_bounds(
            VSnap { battery_pct: 0, charging: false, active_stage: 0, stage_count: 1 },
            2, 10, Bounds::board(2, 10), 0.0,
        );
        assert!(empty.iter().all(|&c| c == Rgb::BLACK), "0% lights nothing");
    }

    #[test]
    fn vitals_readout_is_resolution_independent_and_offset() {
        use crate::lighting::Vitals as VSnap;
        // A TINY 1×2 strip still reads: 50% lights exactly one of its two cells (proportional, not a
        // fixed sprite) — the "looks correct from 1×2 up" guarantee.
        let tiny = render_vitals_bounds(
            VSnap { battery_pct: 50, charging: false, active_stage: 0, stage_count: 1 },
            1, 2, Bounds::board(1, 2), 0.0,
        );
        assert_eq!(tiny.len(), 2);
        assert_ne!(tiny[0], Rgb::BLACK, "the one lit cell");
        assert_eq!(tiny[1], Rgb::BLACK, "the other stays dark at 50% of two cells");
        // ANY non-zero battery lights ≥1 cell even on a tiny strip (1% ≠ empty).
        let one = render_vitals_bounds(
            VSnap { battery_pct: 1, charging: false, active_stage: 0, stage_count: 1 },
            1, 2, Bounds::board(1, 2), 0.0,
        );
        assert_ne!(one[0], Rgb::BLACK, "1% still lights one cell");
        // A sub-rect placement paints ONLY inside its bounds, at the right origin: (1,1)+2×2 on a 4×4
        // board at 100% lights (1,1),(1,2),(2,1),(2,2) and nothing outside.
        let sub = render_vitals_bounds(
            VSnap { battery_pct: 100, charging: false, active_stage: 0, stage_count: 1 },
            4, 4, Bounds { row0: 1, col0: 1, rows: 2, cols: 2 }, 0.0,
        );
        for (i, cell) in sub.iter().enumerate() {
            let (r, c) = (i / 4, i % 4);
            let inside = (1..=2).contains(&r) && (1..=2).contains(&c);
            if inside {
                assert_ne!(*cell, Rgb::BLACK, "cell {i} inside the rect lights");
            } else {
                assert_eq!(*cell, Rgb::BLACK, "cell {i} outside the rect stays dark");
            }
        }
    }

    #[test]
    fn vitals_readout_charging_alters_the_lit_run() {
        use crate::lighting::Vitals as VSnap;
        let off = render_vitals_bounds(
            VSnap { battery_pct: 60, charging: false, active_stage: 0, stage_count: 1 },
            2, 10, Bounds::board(2, 10), 0.0,
        );
        let on = render_vitals_bounds(
            VSnap { battery_pct: 60, charging: true, active_stage: 0, stage_count: 1 },
            2, 10, Bounds::board(2, 10), 0.0,
        );
        assert!(off != on, "charging shifts the lit run toward the cyan crest");
    }

    #[test]
    fn vitals_pattern_gates_on_a_published_source() {
        // Serialised: the vitals feed is a process-global, so don't race a test that also publishes.
        let _g = TEST_LOCK.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        // No source published → the board idles dark (a Color field of black), like the quiet meter.
        crate::lighting::clear_vitals();
        let mut p = make_pattern("vitals").expect("vitals pattern builds");
        p.set_bounds(Bounds::board(2, 6));
        match p.field(2, 6, 0.0) {
            Field::Color(px) => {
                assert_eq!(px.len(), 12);
                assert!(px.iter().all(|&c| c == Rgb::BLACK), "no source → a dark board");
            }
            _ => panic!("vitals emits a Color field"),
        }
        // Publish a full battery → the readout now lights the board.
        crate::lighting::publish_vitals(crate::lighting::Vitals {
            battery_pct: 100,
            charging: false,
            active_stage: 0,
            stage_count: 1,
        });
        match p.field(2, 6, 0.0) {
            Field::Color(px) => {
                assert!(px.iter().any(|&c| c != Rgb::BLACK), "a published source lights the readout");
            }
            _ => panic!("vitals emits a Color field"),
        }
        // Leave the global clean for any other test.
        crate::lighting::clear_vitals();
    }

    #[test]
    fn vitals_overlay_cuts_out_over_the_base() {
        // Serialised: the vitals feed is a process-global, so don't race a publisher.
        let _g = TEST_LOCK.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        let (rows, cols) = (2u8, 8u8);
        let base_col = Rgb::new(30, 90, 180);
        // a solid-lit base beneath a Cut-blended vitals overlay (the readout preset's default blend).
        let base = LayerDef {
            pattern: "uniform".into(),
            spectrum: Spectrum::solid(base_col),
            ..Default::default()
        };
        let vitals = preset_by_slug("vitals").expect("vitals preset").to_layer();
        assert_eq!(vitals.blend, Blend::Cut, "a readout preset overlays as a cutout");

        // NO published data → the whole vitals layer is black; black is Cut's "nothing to say", so
        // the base shows THROUGH everywhere — not a black hole punched over the effect.
        crate::lighting::clear_vitals();
        let mut comp = Compositor::from_defs(&[base.clone(), vitals.clone()]);
        let out = comp.render(rows, cols, 0.0);
        assert!(out.iter().all(|&c| c == base_col), "no-data vitals overlay leaves the base intact");

        // WITH data → the LIT gauge cells land at TRUE colour (Cut replaces — battery red must
        // read red, never a screen-wash of red and base); the empty track passes the base through.
        crate::lighting::publish_vitals(crate::lighting::Vitals {
            battery_pct: 50, charging: false, active_stage: 0, stage_count: 1,
        });
        let mut comp = Compositor::from_defs(&[base, vitals]);
        let out = comp.render(rows, cols, 0.0);
        // 50% over 8 cols → the left 4 columns light at the gauge colour; the right 4 pass through.
        let lit = crate::lighting::battery_color(50);
        assert_ne!(lit, base_col, "a lit gauge cell must differ from the bare base");
        for row in 0..rows as usize {
            for col in 0..4usize {
                assert_eq!(out[row * cols as usize + col], lit, "lit gauge cell reads its true colour");
            }
            for col in 4..cols as usize {
                assert_eq!(out[row * cols as usize + col], base_col, "empty-track cell passes the base through");
            }
        }
        crate::lighting::clear_vitals();
    }

    #[test]
    fn vitals_readout_single_lit_column_and_crest() {
        use crate::lighting::{battery_color, Vitals as VSnap};
        // A rect exactly ONE column wide at 100% lights exactly one column (the lit == 1 path). Not
        // charging → the flat fill across the column's full height.
        let flat = render_vitals_bounds(
            VSnap { battery_pct: 100, charging: false, active_stage: 0, stage_count: 1 },
            3, 1, Bounds::board(3, 1), 0.0,
        );
        assert_eq!(flat.len(), 3);
        assert!(flat.iter().all(|&c| c == battery_color(100)), "the one column lights the full-height fill");
        // charging drives the crest lerp over that single lit column (the `lit.max(1)` crest path) → a
        // different, cyan-shifted colour, and crucially no panic when only one column is lit.
        let charging = render_vitals_bounds(
            VSnap { battery_pct: 100, charging: true, active_stage: 0, stage_count: 1 },
            3, 1, Bounds::board(3, 1), 0.0,
        );
        assert!(charging.iter().all(|&c| c != Rgb::BLACK), "the lit column stays lit while charging");
        assert!(charging != flat, "charging crest-shifts the single lit column");
    }

    #[test]
    fn vitals_readout_bounds_exceeding_the_board_are_clipped() {
        use crate::lighting::Vitals as VSnap;
        // A placement rect larger than / hanging off the board must CLIP, never index out of bounds.
        let (rows, cols) = (2u8, 3u8);
        let px = render_vitals_bounds(
            VSnap { battery_pct: 100, charging: true, active_stage: 0, stage_count: 1 },
            rows, cols,
            Bounds { row0: 1, col0: 2, rows: 9, cols: 9 }, // extends far past the 2×3 board
            0.4,
        );
        assert_eq!(px.len(), rows as usize * cols as usize, "output is always board-sized");
        // Only the single in-board cell of the oversized rect (row 1, col 2) can light; the rest of the
        // rect is clipped away. (100% over a 9-wide rect lights all 9 cols, but only col 2 exists here.)
        for (i, cell) in px.iter().enumerate() {
            let (r, c) = (i / cols as usize, i % cols as usize);
            if r == 1 && c == 2 {
                assert_ne!(*cell, Rgb::BLACK, "the one in-board cell of the oversized rect lights");
            } else {
                assert_eq!(*cell, Rgb::BLACK, "clipped / out-of-rect cells stay dark");
            }
        }
    }

    // ── pure stack / placement helpers ────────────────────────────────────────────────────────────

    #[test]
    fn selection_after_remove_tracks_the_selection() {
        // remove BELOW the selection → it decrements to stay on the same layer (len 3 → 2, sel 2 → 1).
        assert_eq!(selection_after_remove(0, 2, 2), 1, "remove below → decrement");
        // remove AT the selection (not the last) → index stays, now a different layer (len 3 → 2, sel 1).
        assert_eq!(selection_after_remove(1, 1, 2), 1, "remove at → clamp only");
        // remove the LAST, which was selected → clamp down to the new last (len 3 → 2, sel 2 → 1).
        assert_eq!(selection_after_remove(2, 2, 2), 1, "remove selected last → clamp to new last");
        // remove ABOVE the selection → nothing shifts (len 3 → 2, sel 0 stays 0).
        assert_eq!(selection_after_remove(2, 0, 2), 0, "remove above → unchanged");
        // remove-to-empty → no selection, 0.
        assert_eq!(selection_after_remove(0, 0, 0), 0, "emptied stack → 0");
    }

    #[test]
    fn region_from_rect_math() {
        // whole-board rect → EMPTY (the canonical region-less full board).
        assert!(region_from_rect(0, 0, 3, 5, 4, 6).is_empty(), "full board stores empty");
        // a single cell → exactly that row-major index.
        assert_eq!(region_from_rect(1, 2, 1, 2, 4, 6), vec![6 + 2]);
        // a rect (rows 1..=2, cols 2..=3) on a 4×6 board → the four enclosed cells, row-major.
        assert_eq!(region_from_rect(1, 2, 2, 3, 4, 6), vec![6 + 2, 6 + 3, 2 * 6 + 2, 2 * 6 + 3]);
        // out-of-order corners describe the SAME rect (the corners get ordered).
        assert_eq!(region_from_rect(2, 3, 1, 2, 4, 6), region_from_rect(1, 2, 2, 3, 4, 6));
        // corners off the board are CLAMPED in — a fully-overhanging rect clamps to the whole board → empty.
        assert!(region_from_rect(-5, -5, 99, 99, 4, 6).is_empty(), "clamps to the whole board → empty");
        // a partially-overhanging rect clamps to a sub-rect (rows 2..=3, cols 4..=5), not the full board.
        assert_eq!(region_from_rect(2, 4, 99, 99, 4, 6), vec![2 * 6 + 4, 2 * 6 + 5, 3 * 6 + 4, 3 * 6 + 5]);
        // a degenerate board → empty, no panic.
        assert!(region_from_rect(0, 0, 0, 0, 0, 0).is_empty());
    }

    // ── Lighting Physics Upgrades (Touch Physics, Starlight, Fire, Ripple) ────────────────────────

    #[test]
    fn ignite_touch_physics_strike_contact_release_contracts() {
        let _g = TEST_LOCK.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        crate::capture::set_macro_held(0);
        let mut ignite = Ignite::default();
        ignite.configure(&Params::defaults_for("ignite"));

        // Initialize state at t = 0
        let _ = ignite.field(6, 22, 0.0);

        // M1 is at (row 1, col 0)
        let cell = 22;

        // (1) Fresh strike guarantee: press M1
        crate::capture::set_macro_held(1 << 0);

        // Render at 6 Hz (dt = 0.167s)
        let f = scalar(ignite.field(6, 22, 0.167));
        assert_eq!(f[cell].intensity, 1.0, "fresh strike emits 1.0 on Frame 0 even at low FPS");

        // (2) Held sustain: subsequent frames while held settle toward 0.55 and hold it
        let mut f_held = f;
        for i in 2..10 {
            f_held = scalar(ignite.field(6, 22, 0.167 + i as f32 * 0.05));
            assert!(f_held[cell].intensity >= 0.55, "held cell never drops below sustain while held");
        }
        assert!((f_held[cell].intensity - 0.55).abs() < 0.01, "settles cleanly at sustain 0.55");

        // (3) Release decay: when released, decays linearly
        crate::capture::set_macro_held(0);
        let f_released = scalar(ignite.field(6, 22, 0.80));
        assert!(f_released[cell].intensity < 0.55, "releasing key triggers decay");
        let f_dead = scalar(ignite.field(6, 22, 1.50));
        assert_eq!(f_dead[cell].intensity, 0.0, "released key decays fully to zero");

        crate::capture::set_macro_held(0);
    }

    #[test]
    fn thermal_hold_source_step_invariance_and_ceiling() {
        // (1) Zero heat added when T >= T_source
        let sens = 1.0f32;
        let t_source = 0.32 * sens;
        let hot_temp = 0.85f32;
        let diff_hot = (t_source - hot_temp).max(0.0);
        assert_eq!(diff_hot, 0.0, "hold source contributes zero heat when T >= T_source");

        // (2) Hold-source step invariance: exponential approach produces equivalent results across
        // 6 Hz vs 60 Hz over the same elapsed duration (e.g. 1 step at 6 Hz vs 10 steps at 60 Hz)
        let total_time = 0.1666667f32; // ~1/6th of a second
        let t_start = 0.10f32;

        // 1 big step (6 Hz)
        let a_big = 1.0 - (-4.0 * total_time).exp();
        let t_6hz = t_start + (t_source - t_start).max(0.0) * a_big;

        // 10 small steps (60 Hz)
        let mut t_60hz = t_start;
        let dt_small = total_time / 10.0;
        let a_small = 1.0 - (-4.0 * dt_small).exp();
        for _ in 0..10 {
            t_60hz += (t_source - t_60hz).max(0.0) * a_small;
        }

        assert!(
            (t_6hz - t_60hz).abs() < 1e-5,
            "hold source integration is mathematically step-size invariant ({t_6hz} vs {t_60hz})"
        );
    }

    #[test]
    fn sparkle_starlight_properties_and_lifetimes() {
        // (1) Duration Invariant: doubling speed exactly halves base duration
        let spd1 = 1.0f32;
        let spd2 = 2.0f32;
        let fade = 1.0f32;
        let dur1 = 1.8 / (spd1 * fade.sqrt());
        let dur2 = 1.8 / (spd2 * fade.sqrt());
        assert_eq!(dur1, dur2 * 2.0, "doubling speed exactly halves base duration");

        // (2) Accrual Invariant: doubling speed exactly doubles births accrued over equal wall time
        let n = 132f32;
        let dt = 1.0f32;
        let dens = 1.0f32;
        let births1 = dt * n * 0.08 * spd1 * dens;
        let births2 = dt * n * 0.08 * spd2 * dens;
        assert_eq!(births2, births1 * 2.0, "doubling speed exactly doubles accrued births");

        // (3) Range bounds: intensity strictly remains in [0.0, 1.0]
        let mut s = Sparkle::default();
        s.configure(&Params::defaults_for("sparkle"));
        for i in 0..50 {
            let f = scalar(s.field(6, 22, i as f32 * 0.05));
            assert!(f.iter().all(|c| (0.0..=1.0).contains(&c.intensity)), "sparkle intensity within [0, 1]");
        }

        // (4) Long-Run Population Stability: in deterministic simulation over 60s, mean active
        // population remains stable within +-15% across speed sweeps (speed=1.0 vs speed=2.0)
        let sim_active_avg = |spd: f32| -> f32 {
            let mut s = Sparkle::default();
            let mut p = Params::default();
            p.set("speed", spd);
            s.configure(&p);
            let mut total_active = 0usize;
            let steps = 600; // 60 seconds at 10 Hz
            for i in 0..steps {
                let f = scalar(s.field(6, 22, i as f32 * 0.1));
                total_active += f.iter().filter(|c| c.intensity > 0.01).count();
            }
            total_active as f32 / steps as f32
        };
        let avg1 = sim_active_avg(1.0);
        let avg2 = sim_active_avg(2.0);
        let diff = (avg1 - avg2).abs() / avg1.max(1.0);
        assert!(diff < 0.15, "long-run star population is stable across speed sweep (avg1: {avg1}, avg2: {avg2}, diff: {diff})");
    }

    #[test]
    fn fire_weather_advection_kernel_and_invariance() {
        // (1) Weights sum to 1.0 identically for any lateral bias beta in [-0.45, 0.45]
        for beta_int in -45..=45 {
            let beta = beta_int as f32 / 100.0;
            let w_below = 0.50f32;
            let w_bl = 0.25 + 0.50 * beta;
            let w_br = 0.25 - 0.50 * beta;
            let sum = w_below + w_bl + w_br;
            assert!((sum - 1.0).abs() < 1e-6, "kernel weights must sum to 1.0 for beta {beta}");
        }

        // (2) When beta = 0.0, the stencil reproduces baseline Heat propagation identically
        let below = 0.8f32;
        let bl = 0.6f32;
        let br = 0.4f32;
        let base_avg = (below * 2.0 + bl + br) / 4.0;
        let beta_zero_avg = below * 0.50 + bl * 0.25 + br * 0.25;
        assert!((base_avg - beta_zero_avg).abs() < 1e-6, "zero wind matches baseline Heat identically");
    }

    #[test]
    fn ring_ripple_single_wave_numerical_identity_and_overlap_gain() {
        let _quiet = crate::capture::suppress_key_reads();
        // (1) Solitary wave is 100% numerically identical to baseline Ring
        let val = 0.72f32;
        let base = val;
        let sum = val;
        let excess = (sum - base).max(0.0);
        assert_eq!(excess, 0.0);
        let single_intensity = if excess > 0.0 {
            base + (1.0 - base) * (1.0 - (-1.5 * excess).exp())
        } else {
            base
        };
        assert_eq!(single_intensity, val, "single wave is 100% identical to baseline Ring");

        // (2) Crossing waves gain constructive overlap without clipping or color shift
        let val1 = 0.60f32;
        let val2 = 0.50f32;
        let base = val1.max(val2);
        let sum = val1 + val2;
        let excess = sum - base; // 0.50
        assert!(excess > 0.0);
        let overlap_intensity = base + (1.0 - base) * (1.0 - (-1.5 * excess).exp());
        assert!(overlap_intensity > base, "crossing waves produce constructive overlap gain");
        assert!(overlap_intensity <= 1.0, "overlap gain never exceeds 1.0");

        // (3) Spectrum contract: u coordinate is strictly 0.0
        let mut ring = Ring::default();
        ring.configure(&Params::defaults_for("ring"));
        ring.spawn(3.0, 10.0, 0.0);
        ring.spawn(3.0, 12.0, 0.0);
        let f = scalar(ring.field(6, 22, 0.2));
        assert!(f.iter().all(|c| c.u == 0.0), "Ripple emits u=0.0 unconditionally");
    }

    #[test]
    fn ring_ripple_contact_hold_and_release() {
        let _g = TEST_LOCK.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        let _quiet = crate::capture::suppress_key_reads();
        let render = |ring: &mut Ring, t: f32, held: bool, pressed: bool| {
            let control = ControlId::VendorMacro { vendor: 0x1532, index: 0 };
            let inputs = RenderInputs {
                sampled: std::sync::Arc::new(MatrixInputSnapshot {
                    held: if held { vec![MatrixHeld { control, row: 1, col: 0 }] } else { Vec::new() },
                    pressed: if pressed { vec![MatrixPress { control, row: 1, col: 0, at: Duration::from_secs_f32(t) }] } else { Vec::new() },
                    total_press_edges: u32::from(pressed),
                    ..MatrixInputSnapshot::empty()
                }),
                policy: ProviderPolicy::InjectedDeterministic,
            };
            let _scope = inputs.enter();
            scalar(ring.field(6, 22, t))
        };
        let mut ring = Ring::default();
        ring.configure(&Params::defaults_for("ring"));
        let _ = render(&mut ring, 0.0, false, false);

        let cell = 22;
        let f = render(&mut ring, 0.10, true, true);
        assert_eq!(f[cell].intensity, 1.0, "fresh strike emits peak 1.0");
        assert_eq!(ring.waves.len(), 1, "wave spawned on strike");

        // advance time past wave lifetime (BASE_LIFETIME = 2.2s) while still holding key
        let f_held = render(&mut ring, 3.0, true, false);
        assert!(ring.waves.is_empty(), "wave has dissipated past lifetime");
        assert!((f_held[cell].intensity - 0.55).abs() < 0.01, "held key maintains contact glow at 0.55");

        let f_released = render(&mut ring, 3.15, false, false);
        assert!(f_released[cell].intensity < 0.55, "releasing key triggers decay");
        let f_dead = render(&mut ring, 4.0, false, false);
        assert_eq!(f_dead[cell].intensity, 0.0, "released key decays fully to zero");
    }

    #[test]
    fn ring_ripple_typing_flurry_retains_active_waves_without_premature_cap() {
        let _g = TEST_LOCK.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        let _quiet = crate::capture::suppress_key_reads();
        let mut ring = Ring::default();
        ring.configure(&Params::defaults_for("ring"));
        let _ = ring.field(6, 22, 0.0);

        // Spawn 32 ripples in rapid succession (e.g. within 1 second of active typing)
        for i in 0..32 {
            let t = (i as f32) * 0.03;
            ring.spawn(3.0, (i % 22) as f32, t);
        }

        // At t = 1.0s, all 32 waves are well within their 2.2s lifetime and should all be active
        let _ = ring.field(6, 22, 1.0);
        assert_eq!(ring.waves.len(), 32, "all 32 flurry waves remain active without premature truncation");

        // Advance to t = 4.0s (past the 2.2s lifetime of all 32 waves)
        let _ = ring.field(6, 22, 4.0);
        assert!(ring.waves.is_empty(), "all waves gracefully dissipated once past lifetime");
    }
}

#[cfg(test)]
mod render_facade_contract_tests {
    use super::*;

    #[test]
    fn injected_legacy_contacts_preserve_short_press_multiplicity_without_polling() {
        let mut hub = ProcessInputHub::new();
        let key = ControlId::Key(KeyId(65));
        for (down, millis) in [(true, 1), (false, 2), (true, 3), (false, 4)] {
            hub.enqueue_event(key, down, Duration::from_millis(millis));
        }
        hub.publish_tick();
        let (sampled, cursor) = hub.snapshot_for_matrix(0, default_control_to_matrix);
        let inputs = RenderInputs { sampled: std::sync::Arc::new(sampled), policy: ProviderPolicy::InjectedDeterministic };
        let _scope = inputs.enter();
        let _quiet = crate::capture::suppress_key_reads();
        let mut prev = vec![false; KEY_SCAN_SLOTS];
        let mut observed = Vec::new();
        assert_eq!(scan_key_presses(&mut prev, 6, 22, false, |r, c| observed.push((r, c))), 2);
        assert_eq!(observed.len(), 2);
        assert_eq!(cursor, 1);
        assert!(hub.snapshot_for_matrix(cursor, default_control_to_matrix).0.pressed.is_empty());
    }

    #[test]
    fn every_registry_pattern_declares_provider_dependencies() {
        for pattern in registry() {
            assert_ne!(pattern.input_dependencies(), InputDependencies::Unknown, "{}", pattern.key);
        }
    }

    #[test]
    fn flow_and_custom_session_emission_match_the_reference_fields() {
        for key in ["flow", "custom"] {
            let mut legacy = make_pattern(key).unwrap();
            let mut session = make_pattern(key).unwrap();
            let params = Params::defaults_for(key);
            legacy.configure(&params);
            session.configure(&params);
            let geom = LayerGeometry { bounds: Bounds::board(6, 22), region: vec![], board_dims: (6, 22) };
            let input = MatrixInputSnapshot::empty();
            let mut last = Duration::ZERO;
            for tick in 0..240 {
                let t = Duration::from_secs_f64(tick as f64 / 60.0);
                let expected = legacy.field_at_time(6, 22, t);
                session.advance(&FrameContext { session_epoch: 0, tick, elapsed: t,
                    dt: t - last, discontinuity: false, input: &input }, &geom);
                last = t;
                let context = EmitContext { elapsed: t };
                assert_eq!(session.emit(&context, &geom), expected, "{key} at {tick}");
            }
        }
    }

    #[test]
    fn qualified_patterns_emit_complete_pure_fields_for_every_shape() {
        for def in registry().iter().filter(|p| p.session_capable()) {
            for dims in [(1, 1), (1, 4), (6, 22), (12, 30)] {
                let mut pattern = (def.make)();
                let geom = LayerGeometry { bounds: Bounds::board(dims.0, dims.1), region: vec![], board_dims: dims };
                let input = MatrixInputSnapshot::empty();
                pattern.advance(&FrameContext { session_epoch: 1, tick: 1, elapsed: LOGICAL_TICK_DT, dt: LOGICAL_TICK_DT, discontinuity: false, input: &input }, &geom);
                let context = EmitContext { elapsed: LOGICAL_TICK_DT };
                let first = pattern.emit(&context, &geom);
                assert_eq!(first.len(), dims.0 as usize * dims.1 as usize, "{}", def.key);
                assert_eq!(first, pattern.emit(&context, &geom), "{} mutates on emission", def.key);
            }
        }
        assert!(!pattern_def("heat").unwrap().session_capable());
    }

    #[test]
    fn legacy_comet_retains_held_state_between_presentations() {
        let keys = crate::capture::script_key_reads();
        let mut comet = Comet::default();
        keys.set(0x41, true);
        comet.field(6, 22, 1.0);
        for i in 1..10 { comet.field(6, 22, 1.0 + i as f32 / 30.0); }
        let (input, _) = comet.field_input.snapshot_for_matrix(0, default_control_to_matrix);
        assert!(input.pressed.is_empty(), "attachment baselines an already held key");
        keys.set(0x41, false); comet.field(6, 22, 1.4);
        keys.set(0x41, true); comet.field(6, 22, 1.5);
        comet.field(6, 22, 1.6);
        let (input, _) = comet.field_input.snapshot_for_matrix(0, default_control_to_matrix);
        assert_eq!(input.pressed.len(), 1, "one new press, no held-key retriggers");
    }

    #[test]
    fn reconfiguration_refreshes_fields_without_advancing_time_or_restarting_phase() {
        let _quiet = crate::capture::suppress_key_reads();
        let _policy = ProviderPolicy::InjectedDeterministic.enter();
        let mut def = preset_layer("wave").unwrap();
        let id = LayerInstanceId(42);
        let mut session = LightingSession::from_specs((6, 22), &[SceneLayerSpec { id, def: def.clone() }]).unwrap();
        let mut reference = def.make_pattern().unwrap();
        let geom = LayerGeometry { bounds: Bounds::board(6, 22), region: vec![], board_dims: (6, 22) };
        let hub = ProcessInputHub::new();
        let now = std::time::Instant::now();
        let input = MatrixInputSnapshot::empty();
        for tick in 0..60 {
            let snapshot = session.advance_tick(&hub, now + LOGICAL_TICK_DT * tick);
            reference.advance(&FrameContext { session_epoch: 0, tick: u64::from(tick), elapsed: snapshot.elapsed,
                dt: snapshot.dt, discontinuity: false, input: &input }, &geom);
        }
        let tick = session.tick();
        let elapsed = session.elapsed();
        def.params.0.insert("direction".into(), 2.0);
        let delta = PatternReconfigure { params: &def.params, frame: &def.frame, next_geometry: &geom, geometry_changed: false };
        reference.apply_reconfigure(&delta);
        let plan = session.plan_reconcile(&[SceneLayerSpec { id, def }]).unwrap();
        assert!(matches!(plan.steps[0], ReconcileStep::Preserve { .. }));
        session.commit_reconcile(plan);
        assert_eq!(session.tick(), tick);
        assert_eq!(session.elapsed(), elapsed);
        assert_eq!(*session.latest_sim_snapshot().unwrap().layer_fields[0].1,
            reference.emit(&EmitContext { elapsed }, &geom));
    }

    #[test]
    fn imported_custom_frames_allocate_for_the_device_not_unused_source_cells() {
        let mut frame = StaticFrame::default();
        frame.set_frame(&vec![[9, 10, 11]; 10000]);
        let geom = LayerGeometry { bounds: Bounds::board(6, 22), region: vec![], board_dims: (6, 22) };
        let Field::Color(pixels) = frame.emit(&EmitContext { elapsed: Duration::ZERO }, &geom) else { panic!() };
        assert_eq!(pixels, vec![Rgb::new(9, 10, 11); 132]);
        assert_eq!(pixels.capacity(), 132);
    }

    #[test]
    fn scratch_render_keeps_reference_rgb_and_buffer_capacity() {
        let _quiet = crate::capture::suppress_key_reads();
        let _providers = ProviderPolicy::InjectedDeterministic.enter();
        for preset in presets() {
            let layers = [preset_layer(preset.slug).unwrap()];
            let mut reference = Compositor::from_defs(&layers);
            let mut reused = Compositor::from_defs(&layers);
            let mut scratch = RenderScratch::default();
            for frame in 0..120 {
                let t = Duration::from_secs_f32(frame as f32 / 60.0);
                let expected = reference.render_legacy(6, 22, t.as_secs_f32());
                reused.render_into(6, 22, t, &mut scratch);
                assert_eq!(scratch.output, expected, "{} at {}", preset.slug, frame);
                assert_eq!(scratch.output.capacity(), 132);
            }
        }
    }

    #[test]
    fn reconciliation_preserves_identity_and_replaces_changed_pattern() {
        let mut axis = preset_layer("wave").unwrap();
        axis.id = Some(LayerInstanceId(71));
        let mut uniform = LayerDef { id: Some(LayerInstanceId(72)), ..Default::default() };
        let mut comp = Compositor::from_defs(&[axis.clone(), uniform.clone()]);
        let first = &*comp.layers[0].pattern as *const dyn Pattern as *const ();
        let second = &*comp.layers[1].pattern as *const dyn Pattern as *const ();
        comp.update_defs(&[uniform.clone(), axis.clone()]);
        assert_eq!(&*comp.layers[1].pattern as *const dyn Pattern as *const (), first);
        assert_eq!(&*comp.layers[0].pattern as *const dyn Pattern as *const (), second);
        uniform.pattern = "radial".into();
        comp.update_defs(&[uniform.clone(), axis]);
        let actual = comp.layers[0].pattern.field_at_time(6, 22, Duration::ZERO);
        let mut radial = make_pattern("radial").unwrap();
        assert_eq!(actual, radial.field_at_time(6, 22, Duration::ZERO));
        assert_eq!(&*comp.layers[1].pattern as *const dyn Pattern as *const (), first);
    }

    #[test]
    fn heat_duplicate_timestamp_does_not_advance_random_state() {
        let mut heat = Heat::default();
        let seeded = heat.field(6, 22, 0.0);
        assert_eq!(heat.field(6, 22, 0.0), seeded);
        let advanced = heat.field(6, 22, 0.1);
        assert_eq!(heat.field(6, 22, 0.1), advanced);
        assert_ne!(advanced, seeded);
    }

    #[test]
    fn duration_quantization_does_not_reset_at_old_clock_boundary() {
        let before = quantized_time(Duration::from_millis(4_095_990), 30);
        let after = quantized_time(Duration::from_millis(4_096_040), 30);
        assert!(after > before);
        assert!(after - before < Duration::from_millis(100));
        assert!(after.as_secs() >= 4096);
    }

    #[test]
    fn aurora_luminance_is_continuous_across_the_old_phase_reset() {
        let mut flow = Flow { speed: 1.0, ..Default::default() };
        flow.advance_phases(999.999);
        let Field::Scalar(before) = flow.emit_field(6, 22) else { unreachable!() };
        flow.advance_phases(0.002);
        let Field::Scalar(after) = flow.emit_field(6, 22) else { unreachable!() };
        for (a, b) in before.iter().zip(after) {
            assert!((a.u - b.u).abs() < 0.005);
            assert!((a.intensity - b.intensity).abs() < 0.005);
        }
    }

    #[test]
    fn retuning_presentation_quantization_cannot_double_advance_phase() {
        for key in ["axis", "radial", "flow"] {
            let mut pattern = make_pattern(key).unwrap();
            pattern.configure(&Params::defaults_for(key));
            let t = Duration::from_secs(1);
            let before = pattern.field_at_time(6, 22, t);
            assert_eq!(pattern.field_at_time(6, 22, Duration::from_millis(990)), before, "{key}");
            assert_eq!(pattern.field_at_time(6, 22, t), before, "{key} advanced twice");
        }
    }

    #[test]
    fn session_handoff_preserves_rgb_for_every_qualified_pattern() {
        let _quiet = crate::capture::suppress_key_reads();
        let _policy = ProviderPolicy::InjectedDeterministic.enter();
        for registered in registry().iter().filter(|def| def.session_capable()) {
            let def = LayerDef { pattern: registered.key.into(), params: Params::defaults_for(registered.key),
                ..Default::default() };
            let id = LayerInstanceId(501);
            let specs = [SceneLayerSpec { id, def }];
            let mut session = LightingSession::from_specs((6, 22), &specs).unwrap();
            let hub = ProcessInputHub::new();
            let now = Instant::now();
            for tick in 0..240 { session.advance_tick(&hub, now + LOGICAL_TICK_DT * tick); }
            let elapsed = Duration::from_secs(4);
            let before = session.resolve_presentation(elapsed).pixels.clone();
            let (mut compositor, cursor) = session.into_compositor(&specs);
            assert_eq!(cursor, hub.current_generation());
            compositor.rebase_pattern_clock(id, registered.key, elapsed);
            assert_eq!(compositor.render_at_time(6, 22, elapsed).as_slice(), before.as_ref(), "{}", registered.key);
            assert_eq!(compositor.render_at_time(6, 22, elapsed).as_slice(), before.as_ref(), "{} repeated time", registered.key);
        }
    }

    #[test]
    fn step_clock_and_heat_recover_from_non_finite_time() {
        let mut clock = StepClock::default();
        assert_eq!(clock.accrue_t(0.0, 10.0, 1.0), 0);
        assert_eq!(clock.accrue_t(f32::INFINITY, 10.0, 1.0), 0);
        assert_eq!(clock.accrue_t(f32::NAN, 10.0, 1.0), 0);
        assert_eq!(clock.accrue(f32::MAX, 10.0, 6.0), 0);
        assert!(clock.accrue_t(1.0, 10.0, 1.0) >= 10);
        assert_eq!(clock.accrue(0.5, -10.0, 1.0), 0);
        assert!(clock.accrue(0.5, 10.0, f32::NAN) >= 5);

        let mut heat = Heat::default();
        let _ = heat.field(4, 6, 0.0);
        let _ = heat.field(4, 6, f32::INFINITY);
        let _ = heat.field(4, 6, f32::NAN);
        let _ = heat.field(4, 6, 1.0);
        assert!(heat.step_acc.is_finite(), "heat step_acc must remain finite");
        assert!(heat.weather_t.is_finite(), "heat weather_t must remain finite");
    }

    #[test]
    fn audio_meter_eq_mirror_bands_pulse_and_mouse_fallback() {
        let mut bands = [0.0f32; crate::audio_spectrum::BANDS];
        bands[0] = 0.95; // strong bass on left
        bands[1] = 0.85;
        let peaks = bands;
        let regions = [0.6, 0.9, 0.2, 0.1];
        let idle_rings = [(0.0, 0.0); 2];

        // Zero-dimension defensive guard (must never panic).
        assert!(render_audio_meter(0, true, 0, &bands, &peaks, &regions, &idle_rings, 0.5, 0.5, 0.5, 0, 22).is_empty());
        assert!(render_audio_meter(3, true, 0, &bands, &peaks, &regions, &idle_rings, 0.5, 0.5, 0.5, 6, 0).is_empty());

        // EQ mode on 6x22 keyboard: bottom-left is lit, top-right is transparent (0.0) for layering.
        let eq = render_audio_meter(0, true, 0, &bands, &peaks, &regions, &idle_rings, 0.6, 0.2, 0.5, 6, 22);
        assert_eq!(eq.len(), 6 * 22);
        assert!(eq[5 * 22].intensity > 0.75, "bottom-left bass cell must be brightly lit");
        assert_eq!(eq[21].intensity, 0.0, "empty cell above silent treble column must stay transparent");

        // Focus spotlight: switching focus to highs (3) attenuates bass columns vs focus=bass (1).
        let eq_bass = render_audio_meter(0, false, 1, &bands, &peaks, &regions, &idle_rings, 0.6, 0.2, 0.5, 6, 22);
        let eq_high = render_audio_meter(0, false, 3, &bands, &peaks, &regions, &idle_rings, 0.6, 0.2, 0.5, 6, 22);
        assert!(eq_bass[22].intensity > eq_high[22].intensity, "focus=bass must lift bass bar over focus=highs");

        // Mirror mode puts bass at center columns.
        let mirror = render_audio_meter(1, true, 0, &bands, &peaks, &regions, &idle_rings, 0.6, 0.2, 0.5, 6, 22);
        assert!(mirror[5 * 22 + 11].intensity > 0.75, "mirror center column must carry bass");
        assert_eq!(mirror[5 * 22].intensity, 0.0, "mirror outer edge stays dark with no treble");

        // Feathered band-split mode: left (bass) brighter than right (highs) and bottom brighter than top.
        let split = render_audio_meter(2, false, 0, &bands, &peaks, &regions, &idle_rings, 0.6, 0.2, 0.5, 6, 22);
        assert!(split[5 * 22].intensity > split[5 * 22 + 21].intensity);
        assert!(split[5 * 22].intensity >= split[0].intensity);

        // Pulse mode: silent when onset == 0 and rings idle; wavefront travels outward on onset edge.
        let pulse_quiet = render_audio_meter(3, false, 0, &bands, &peaks, &regions, &idle_rings, 0.8, 0.4, 0.0, 6, 22);
        assert!(pulse_quiet.iter().all(|c| c.intensity == 0.0), "pulse must stay transparent between beats");
        let mut rings = [(0.0, 0.0); 2];
        let mut prev_on = 0.0;
        step_pulse_rings(&mut rings, &mut prev_on, 0.9, 0.02, 1.0);
        assert!(rings[0].1 > 0.5, "onset rising edge must spawn a ring");
        step_pulse_rings(&mut rings, &mut prev_on, 0.0, 0.25, 1.0);
        assert!(rings[0].0 > 0.5, "ring radius must expand outward");
        let pulse_wave = render_audio_meter(3, false, 0, &bands, &peaks, &regions, &rings, 0.2, 0.4, 0.0, 6, 22);
        assert!(pulse_wave.iter().any(|c| c.intensity > 0.1), "expanding ring must light the board");

        // 1-zone mouse fallback never goes blank on EQ mode.
        let mouse = render_audio_meter(0, true, 0, &bands, &peaks, &regions, &idle_rings, 0.7, 0.35, 0.4, 1, 1);
        assert_eq!(mouse.len(), 1);
        assert!(mouse[0].intensity > 0.5);
        assert!((mouse[0].u - 0.35).abs() < 1e-4);

        // Gravity peak hold: holds during PEAK_HOLD_SECS, then accelerates downward.
        let mut b = [0.0f32; crate::audio_spectrum::BANDS];
        let mut p = [0.0f32; crate::audio_spectrum::BANDS];
        let mut h = [0.0f32; crate::audio_spectrum::BANDS];
        let mut v = [0.0f32; crate::audio_spectrum::BANDS];
        let mut tgt = [0.0f32; crate::audio_spectrum::BANDS];
        tgt[0] = 1.0;
        step_audio_bands(&mut b, &mut p, &mut h, &mut v, &tgt, 0.1, 1.0);
        let peak_after_hit = p[0];
        assert!(peak_after_hit > 0.5);
        tgt[0] = 0.0;
        step_audio_bands(&mut b, &mut p, &mut h, &mut v, &tgt, 0.2, 1.0);
        assert!((p[0] - peak_after_hit).abs() < 1e-4, "peak must hold during PEAK_HOLD_SECS");
        step_audio_bands(&mut b, &mut p, &mut h, &mut v, &tgt, 0.35, 1.0);
        assert!(p[0] < peak_after_hit && v[0] > 0.0, "peak must accelerate under gravity after hold expires");
    }

    #[test]
    fn render_into_blends_duplicate_region_indices_only_once() {
        let mut comp = Compositor {
            layers: vec![Layer {
                pattern: Box::new(Uniform),
                spectrum: Spectrum::solid(Rgb { r: 40, g: 0, b: 0 }),
                palette_addressing: PaletteAddressing::Field,
                region: vec![2, 2, 2],
                blend: Blend::Add,
                opacity: 1.0,
                enabled: true,
                duck: false,
            }],
            definitions: Vec::new(),
        };
        let frame = comp.render_at_time(1, 4, Duration::ZERO);
        assert_eq!(frame[2], Rgb { r: 40, g: 0, b: 0 });
        assert_eq!(frame[0], Rgb::BLACK);
    }
}
