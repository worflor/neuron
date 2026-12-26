// SPDX-FileCopyrightText: 2026 Woflo Labs
// SPDX-License-Identifier: GPL-3.0-or-later
// Additional permission: Neuron-Woflo exception; see repository-root LICENSE.md.

//! A learned [`Engine`]: a small attention network that reads a palette and answers four
//! questions about it. What colour could a stop nobody has coloured yet take (`masked`)? What could
//! the stop being worked on be instead (`refine`)? How should the other stops answer an edit
//! (`follow`)? Which stops look out of place (`repair`)? Every answer is weighed against leaving
//! the palette alone, and the bundle's margins decide what is worth offering.
//!
//! This is a port of Luma's core v4.1 to v4.6 (layout 5, the revision 3 runtime) from its bridge
//! specification, for stops on a line. The network is data. Neuron ships Luma-T, Luma's core v4.6
//! with calibrated spreads and taste head v7 ([`Learned::builtin`]); a `.lumacore` bundle in the models folder replaces
//! it ([`Learned::open`]), for trying another checkpoint. Each stop becomes one token (its
//! colour, position, flags, the colour its neighbours imply and what it was before the edit) and
//! each pair of stops a few numbers about how far apart they sit, which bias attention. A request
//! may carry an intent (a wanted change in OKLab, placed on the free stops) and a style vector
//! made from other palettes by the same person. The answer for a stop is a mixture of Gaussians in
//! OKLab whose last component sits on the stop's current colour, so "keep" is always one answer.
//!
//! Everything is `f64` and follows the reference step for step: the thresholds sit below `f32`
//! resolution, and a colour on the gamut edge must land on the same side in both.

use std::collections::HashMap;
use std::path::Path;
use std::sync::{PoisonError, RwLock};

use sha2::{Digest, Sha256};

use super::{Engine, Offer, Scene, Scope};
use crate::lighting::Rgb;

mod taste;
pub use taste::{Person, Taste};
mod asked;
pub use asked::Asked;

/// The bundle [`Learned::load`] looks for in its folder.
pub const BUNDLE: &str = "colour-model.lumacore";
/// The most of a picking journal read for a person's taste: its newest part, so a journal kept for
/// months still loads in a moment and the taste follows what the person picks now.
const JOURNAL_TAIL: u64 = 8 << 20;
/// Luma-T as Neuron ships it: the core bundle and the taste head bound to it.
const BUILTIN: (&[u8], &[u8]) = (include_bytes!("../../data/luma-t/colour-model.lumacore"), include_bytes!("../../data/luma-t/colour-taste.lumataste"));

/// How far the model is from knowing the person picking: slates taken or dismissed in their
/// journal, how many it needs, and whether their taste is in use.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Learning {
    pub decided: usize,
    pub needed: usize,
    pub known: bool,
}
const MAGIC: &[u8; 8] = b"LUMACORE";
const FORMAT: &str = "luma.core-bridge.v1";
/// Token values before the intent and the style vector, the intent's own, and a pair's.
const SPACE: usize = 87;
const INTENT: usize = 5;
const PAIR: usize = 14;
const SCALE: [f64; 3] = [2.0, 4.0, 4.0];
const SHIFT: [f64; 3] = [0.5, 0.0, 0.0];
const GREY: Lab = [0.5, 0.0, 0.0];
/// Scale of an OKLab change as a model input.
const MOVE: f64 = 20.0;
const RANGES: [f64; 5] = [0.1, 0.2, 0.4, 0.8, 1.6];
/// The most palettes, and colours of each, a style vector reads.
const SUPPORT: usize = 8;
const SUPPORT_COLOURS: usize = 12;
/// Modes read from a stop's mixture before scoring, whatever the caller asks to see.
const MODES: usize = 5;
/// How far, in OKLab, a suggestion may sit from the colour it would replace. The policy margins
/// were fitted on requests with this budget.
const BUDGET: f64 = 0.18;
/// The narrowest spread, in OKLab, a terrain is given.
const GRAIN: f64 = 0.03;
/// The largest per-stop OKLab distance under which two palettes look the same, and under which
/// two options are one.
const VISIBLE: f64 = 0.01;
const DISTINCT: f64 = 0.02;
/// The strengths a companion edit is also offered at.
const STRENGTHS: [f64; 2] = [0.5, 0.25];
/// The longest change the model was trained to take as an intent.
const NUDGE: f64 = 0.10;

type Lab = [f64; 3];
type Srgb = [f64; 3];

/// `y = W x + b`, `W` row-major. For a normalisation, the per-channel gain and offset.
struct Linear {
    weight: Vec<f64>,
    bias: Vec<f64>,
    /// `W` packed for [`Linear::apply_all`]: for each run of [`PANEL`] outputs (the last one
    /// padded with zero weights), every input's weights for them side by side, input by input.
    /// Empty for a normalisation.
    panels: Vec<f64>,
    inputs: usize,
}

/// Outputs a packed panel holds: one register tile's width.
const PANEL: usize = 8;

impl Linear {
    /// A dense layer from a row-major `[out, in]` weight and its bias.
    fn dense(weight: Vec<f64>, bias: Vec<f64>) -> Linear {
        let out = bias.len();
        let inputs = weight.len().checked_div(out).unwrap_or(0);
        // the parser takes every array at its exact shape, so a weight is a whole number of rows
        debug_assert_eq!(weight.len(), out * inputs, "a dense layer's weight is out rows of its inputs");
        let mut panels = vec![0.0; out.div_ceil(PANEL) * PANEL * inputs];
        if inputs > 0 {
            for (r, row) in weight.chunks_exact(inputs).enumerate() {
                let (panel, lane) = (r / PANEL, r % PANEL);
                for (i, w) in row.iter().enumerate() {
                    panels[(panel * inputs + i) * PANEL + lane] = *w;
                }
            }
        }
        // Dense layers keep only the panel-packed layout (dropping the duplicate row-major
        // `weight` Vec saves ~4.6 MB of resident RAM on the colour model while keeping
        // bit-identical in-order f64 dot products in `apply` and `apply_all`).
        Linear { weight: Vec::new(), bias, panels, inputs }
    }

    /// A normalisation's per-channel gain and offset.
    fn gain(weight: Vec<f64>, bias: Vec<f64>) -> Linear {
        Linear { weight, bias, panels: Vec::new(), inputs: 0 }
    }

    fn apply(&self, x: &[f64]) -> Vec<f64> {
        let out = self.bias.len();
        // Dense layers drop `weight` after panel packing and only support matching `self.inputs`;
        // the `self.weight` path below serves normalisation layers (`inputs == 0`).
        debug_assert!(self.inputs == 0 || x.len() == self.inputs, "dense layer input width mismatch");
        if self.inputs == 0 || x.len() != self.inputs {
            if self.inputs != 0 {
                return vec![0.0; out];
            }
            if x.is_empty() {
                return Vec::new();
            }
            return self.bias.iter().zip(self.weight.chunks_exact(x.len())).map(|(b, row)| b + dot(row, x)).collect();
        }
        let mut y = vec![0.0; out];
        for (panel_idx, panel) in self.panels.chunks_exact(self.inputs * PANEL).enumerate() {
            let base = panel_idx * PANEL;
            let count = PANEL.min(out - base);
            let mut acc = [0.0f64; PANEL];
            for (&xi, w) in x.iter().zip(panel.chunks_exact(PANEL)) {
                for (v, &wk) in acc.iter_mut().zip(w) {
                    *v += wk * xi;
                }
            }
            for ((dst, &b), &a) in y[base..base + count]
                .iter_mut()
                .zip(&self.bias[base..base + count])
                .zip(&acc)
            {
                *dst = b + a;
            }
        }
        y
    }

    /// [`Linear::apply`] to every row of a flat contiguous `[rows * inputs]` matrix `xs`, writing
    /// `[rows * out]` into `ys` with fused bias addition and zero per-row heap allocations.
    fn apply_all_flat(&self, xs: &[f64], rows: usize, ys: &mut Vec<f64>) {
        let out = self.bias.len();
        let Some(total) = rows.checked_mul(out) else {
            ys.clear();
            return;
        };
        ys.resize(total, 0.0);
        if rows == 0 || out == 0 {
            return;
        }
        let expected_xs = rows.checked_mul(self.inputs);
        debug_assert!(self.inputs == 0 || expected_xs == Some(xs.len()), "flat rows of another width");
        if self.inputs == 0 || expected_xs != Some(xs.len()) {
            let in_w = xs.len() / rows;
            if in_w == 0 || out.checked_mul(in_w).is_none_or(|n| self.weight.len() < n) {
                ys.fill(0.0);
                return;
            }
            for r in 0..rows {
                let row = self.apply(&xs[r * in_w..(r + 1) * in_w]);
                if row.len() == out {
                    ys[r * out..(r + 1) * out].copy_from_slice(&row);
                }
            }
            return;
        }
        product_flat(&self.panels, &self.bias, self.inputs, out, xs, ys, rows);
    }
}

/// `ys[t * out .. (t + 1) * out] = W · xs[t * inputs .. (t + 1) * inputs] + bias` for every row `t`,
/// from `W` packed as [`Linear::panels`] on flat contiguous buffers.
fn product_flat(
    panels: &[f64],
    bias: &[f64],
    inputs: usize,
    out: usize,
    xs: &[f64],
    ys: &mut [f64],
    rows: usize,
) {
    #[cfg(target_arch = "x86_64")]
    if std::is_x86_feature_detected!("avx2") {
        // SAFETY: the processor reports AVX2, the only feature `product_flat_avx2` is compiled for.
        unsafe { product_flat_avx2(panels, bias, inputs, out, xs, ys, rows) };
        return;
    }
    product_flat_portable(panels, bias, inputs, out, xs, ys, rows);
}

/// The portable flat product: a panel at a time, each row's eight outputs summed over the inputs
/// in order from zero with fused bias add at store time.
fn product_flat_portable(
    panels: &[f64],
    bias: &[f64],
    inputs: usize,
    out: usize,
    xs: &[f64],
    ys: &mut [f64],
    rows: usize,
) {
    if inputs == 0 || out == 0 || rows == 0 {
        return;
    }
    for (p, panel) in panels.chunks_exact(inputs * PANEL).enumerate() {
        let (at, width) = (p * PANEL, PANEL.min(out - p * PANEL));
        for t in 0..rows {
            let x = &xs[t * inputs..(t + 1) * inputs];
            let y = &mut ys[t * out + at..t * out + at + width];
            let mut acc = [0.0f64; PANEL];
            for (a, w) in x.iter().zip(panel.chunks_exact(PANEL)) {
                for (v, w) in acc.iter_mut().zip(w) {
                    *v += a * w;
                }
            }
            for ((dst, &a), &b) in y.iter_mut().zip(&acc).zip(&bias[at..at + width]) {
                *dst = a + b;
            }
        }
    }
}

/// The flat product with AVX2: four contiguous rows by a panel's eight outputs in eight registers
/// while the input passes, then one row at a time for the rows left. A multiply then an add per
/// term (never fused), with fused bias add at store time so every output rounds identically to
/// [`product_flat_portable`].
#[cfg(target_arch = "x86_64")]
#[target_feature(enable = "avx2")]
unsafe fn product_flat_avx2(
    panels: &[f64],
    bias: &[f64],
    inputs: usize,
    out: usize,
    xs: &[f64],
    ys: &mut [f64],
    rows: usize,
) {
    use std::arch::x86_64::{__m256d, _mm256_add_pd, _mm256_loadu_pd, _mm256_mul_pd, _mm256_set1_pd, _mm256_setzero_pd, _mm256_storeu_pd};
    if inputs == 0 || out == 0 || rows == 0 {
        return;
    }
    let expected_panels = out
        .div_ceil(PANEL)
        .checked_mul(PANEL)
        .and_then(|v| v.checked_mul(inputs));
    let expected_xs = rows.checked_mul(inputs);
    let expected_ys = rows.checked_mul(out);
    if expected_panels != Some(panels.len())
        || bias.len() != out
        || expected_xs != Some(xs.len())
        || expected_ys != Some(ys.len())
    {
        product_flat_portable(panels, bias, inputs, out, xs, ys, rows);
        return;
    }
    let keep = |y_row: &mut [f64], at: usize, lo: __m256d, hi: __m256d| {
        let mut lanes = [0.0f64; PANEL];
        // SAFETY: `lanes` holds eight values, the two stores four each.
        unsafe {
            _mm256_storeu_pd(lanes.as_mut_ptr(), lo);
            _mm256_storeu_pd(lanes.as_mut_ptr().add(4), hi);
        }
        let width = PANEL.min(out - at);
        for ((dst, &a), &b) in y_row[at..at + width]
            .iter_mut()
            .zip(&lanes)
            .zip(&bias[at..at + width])
        {
            *dst = a + b;
        }
    };
    let x_base = xs.as_ptr();
    for p in 0..out.div_ceil(PANEL) {
        // SAFETY: panel `p` starts `p * inputs * PANEL` into `panels`, whose length was checked.
        let panel = unsafe { panels.as_ptr().add(p * inputs * PANEL) };
        let at = p * PANEL;
        let mut t = 0;
        while t + 4 <= rows {
            // SAFETY: `(t + 3) * inputs + inputs <= rows * inputs == xs.len()`.
            let x = unsafe {
                [
                    x_base.add(t * inputs),
                    x_base.add((t + 1) * inputs),
                    x_base.add((t + 2) * inputs),
                    x_base.add((t + 3) * inputs),
                ]
            };
            let mut acc = [_mm256_setzero_pd(); 8];
            for i in 0..inputs {
                // SAFETY: `i < inputs`: the loads lie in the panel (`inputs * PANEL` long) and each
                // `x[r].add(i)` lies inside `xs`.
                let (lo, hi, a) = unsafe {
                    let w = panel.add(i * PANEL);
                    (_mm256_loadu_pd(w), _mm256_loadu_pd(w.add(4)), [*x[0].add(i), *x[1].add(i), *x[2].add(i), *x[3].add(i)])
                };
                for r in 0..4 {
                    let a = _mm256_set1_pd(a[r]);
                    acc[2 * r] = _mm256_add_pd(acc[2 * r], _mm256_mul_pd(a, lo));
                    acc[2 * r + 1] = _mm256_add_pd(acc[2 * r + 1], _mm256_mul_pd(a, hi));
                }
            }
            for r in 0..4 {
                keep(&mut ys[(t + r) * out..(t + r + 1) * out], at, acc[2 * r], acc[2 * r + 1]);
            }
            t += 4;
        }
        for t in t..rows {
            // SAFETY: `t < rows`, so `t * inputs + inputs <= xs.len()`.
            let x = unsafe { x_base.add(t * inputs) };
            let (mut lo_acc, mut hi_acc) = (_mm256_setzero_pd(), _mm256_setzero_pd());
            for i in 0..inputs {
                // SAFETY: as above.
                let (lo, hi, a) = unsafe {
                    let w = panel.add(i * PANEL);
                    (_mm256_loadu_pd(w), _mm256_loadu_pd(w.add(4)), _mm256_set1_pd(*x.add(i)))
                };
                lo_acc = _mm256_add_pd(lo_acc, _mm256_mul_pd(a, lo));
                hi_acc = _mm256_add_pd(hi_acc, _mm256_mul_pd(a, hi));
            }
            keep(&mut ys[t * out..(t + 1) * out], at, lo_acc, hi_acc);
        }
    }
}

struct Block {
    norm1: Linear,
    qkv: Linear,
    proj: Linear,
    norm2: Linear,
    wide: Linear,
    narrow: Linear,
}

/// One stop's answer: mixture logits, and each component's mean and spread in OKLab. The last
/// component is "no change": the stop's colour, or what its neighbours imply when it has none.
struct Mixture {
    logits: Vec<f64>,
    means: Vec<Lab>,
    sigmas: Vec<Lab>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Task {
    Masked,
    Refine,
    Follow,
    Repair,
}

#[derive(Clone, Copy)]
struct Margins {
    /// An option must beat keeping by more than this to be listed at all.
    spoil: f64,
    /// The best option must beat keeping by more than this for the answer to be "change".
    keep: f64,
    /// Repair only: a stop may change when the model's belief that it should stay is under this.
    stop: f64,
    /// The least an option must change some stop by (OKLab) to be worth showing.
    visible: f64,
}

/// A request: a palette in display sRGB (`0..1`), in position order.
struct Ask<'a> {
    task: Task,
    rgb: &'a [Srgb],
    /// The palette before the last edit; `None` when there was none.
    before: Option<&'a [Srgb]>,
    /// Stop positions on `-1..=1`.
    positions: &'a [f64],
    pins: &'a [bool],
    /// The stops the request may change, pins aside.
    scope: &'a [bool],
    active: Option<usize>,
    /// Stops whose colour their owner has settled on.
    recent: &'a [usize],
    /// The edit budget; `None` for no limit.
    radius: Option<f64>,
    count: usize,
    /// A wanted change in OKLab, aimed at the free stops.
    intent: Option<Lab>,
    /// From [`Learned::style_vector`].
    style: &'a [f64],
}

/// A palette the request could become, and how the network rates it against the palette as it
/// stands (log-density difference in nats; positive prefers the candidate).
struct Candidate {
    rgb: Vec<Srgb>,
    #[cfg_attr(not(test), expect(dead_code, reason = "options arrive best first; the number is for the reference check"))]
    score: f64,
}

struct Answer {
    /// False when the request leaves nothing to suggest for (no free stop, a palette of one).
    offerable: bool,
    /// True when nothing clears the margin over leaving the palette alone. Options may still be
    /// listed: they are what the model would show if asked anyway.
    keep: bool,
    options: Vec<Candidate>,
    /// Per free stop of the candidate pass: the mixture mass on "no change".
    keep_probability: Vec<f64>,
}

/// One pass over the palette.
#[derive(Clone)]
struct Inputs {
    lab: Vec<Lab>,
    pinned: Vec<bool>,
    free: Vec<bool>,
    /// Whether the stop shows a colour.
    shown: Vec<bool>,
    /// Whether `previous` is known for the stop.
    known: Vec<bool>,
    active: Option<usize>,
    previous: Vec<Lab>,
    recent: Vec<bool>,
}

struct Condition<'a> {
    intent: Option<Lab>,
    style: &'a [f64],
}

/// Which stops are each other's neighbours on the line, with their distances and offsets.
struct Near {
    near: Vec<Vec<bool>>,
    distance: Vec<Vec<f64>>,
    delta: Vec<Vec<f64>>,
}

/// The last `most` bytes of a text file, from the first whole line in them; bytes that are not
/// UTF-8 become replacement characters, so one damaged record costs only its own line.
fn read_tail(path: &Path, most: u64) -> std::io::Result<String> {
    use std::io::{Read, Seek, SeekFrom};
    let mut file = std::fs::File::open(path)?;
    let size = file.metadata()?.len();
    let start = size.saturating_sub(most);
    file.seek(SeekFrom::Start(start))?;
    let mut bytes = Vec::new();
    file.take(most).read_to_end(&mut bytes)?;
    if start > 0 {
        let first = bytes.iter().position(|b| *b == b'\n').map_or(bytes.len(), |at| at + 1);
        bytes.drain(..first);
    }
    Ok(String::from_utf8_lossy(&bytes).into_owned())
}

/// `job(0)` to `job(count - 1)` in order, spread over the machine's cores less two, so a model
/// answer never takes every core from the lighting and the window.
fn side_by_side<T: Send>(count: usize, job: impl Fn(usize) -> T + Sync) -> Vec<T> {
    let workers = std::thread::available_parallelism().map_or(1, |n| n.get().saturating_sub(2)).clamp(1, count.max(1));
    if workers == 1 {
        return (0..count).map(job).collect();
    }
    let mut parts: Vec<Vec<(usize, T)>> = std::thread::scope(|scope| {
        let job = &job;
        let handles: Vec<_> = (0..workers).map(|w| scope.spawn(move || (w..count).step_by(workers).map(|i| (i, job(i))).collect::<Vec<_>>())).collect();
        handles.into_iter().map(|h| h.join().unwrap_or_else(|panic| std::panic::resume_unwind(panic))).collect()
    });
    let mut out: Vec<Option<T>> = (0..count).map(|_| None).collect();
    for (i, value) in parts.iter_mut().flat_map(std::mem::take) {
        out[i] = Some(value);
    }
    out.into_iter().map(|value| value.expect("every job ran")).collect()
}

/// A loaded colour model.
pub struct Learned {
    name: String,
    /// The sha256 of the weights the bundle was exported from: what a taste head is bound to.
    weights_sha256: String,
    /// The taste head that chooses among the core's readings, when one sits beside the bundle.
    taste: Option<Taste>,
    /// The taste of the person picking, from their journal, once it holds enough decided slates,
    /// and how many it holds. Shared: the picker learns while the model answers.
    person: RwLock<(Option<Person>, usize)>,
    /// What [`Learned::load`] found beside the core and could not use.
    notes: Vec<String>,
    heads: usize,
    components: usize,
    /// Width of the style vector without its presence flag.
    style: usize,
    features: usize,
    /// Trailing heads of each block that take no geometry bias.
    open_heads: usize,
    cone: f64,
    sigma: [f64; 2],
    /// Spread calibration, `(stops, factor)` by stop count: every mixture spread of a palette with
    /// that many stops is multiplied by the factor, interpolated between counts and held beyond
    /// them. Empty for a bundle without one. Scores and densities read it; keep evidence does not.
    spread: Vec<(f64, f64)>,
    merge: f64,
    /// Nats by which a move must outweigh "leave it" on a stop that shows a colour.
    favour: f64,
    duplicate: f64,
    masked: Option<Margins>,
    refine: Option<Margins>,
    follow: Option<Margins>,
    repair: Option<Margins>,
    intent: Option<Margins>,
    embed: [Linear; 2],
    bias: [Linear; 2],
    blocks: Vec<Block>,
    norm: Linear,
    head: [Linear; 2],
    style_token: [Linear; 2],
    style_query: Linear,
    style_palette: Linear,
    style_pick: Linear,
    style_out: Linear,
}

impl Learned {
    /// Read the bundle in `folder`. `Ok(None)` when there is none; an error when one is there and
    /// cannot be used.
    ///
    /// A taste head beside it ([`taste::BUNDLE`]) is attached when it was trained with these core
    /// weights. A head that cannot be used (damaged, or left over from another core) leaves the
    /// core working on its own slate, and says so in [`Learned::notes`]. With a head, the newest
    /// part of the person's picking journal beside it ([`taste::JOURNAL`]) is read for their own
    /// taste; the taste is read once, when the model loads.
    pub fn load(folder: &Path) -> Result<Option<Learned>, String> {
        let mut model = match std::fs::read(folder.join(BUNDLE)) {
            Ok(bytes) => Learned::parse(&bytes)?,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
            Err(e) => return Err(format!("{BUNDLE}: {e}")),
        };
        match std::fs::read(folder.join(taste::BUNDLE)) {
            Ok(bytes) => {
                if let Err(e) = Taste::parse(&bytes).and_then(|head| model.attach(head)) {
                    model.notes.push(format!("{} not used: {e}", taste::BUNDLE));
                }
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(e) => model.notes.push(format!("{} not used: {e}", taste::BUNDLE)),
        }
        if let Err(e) = model.relearn(folder) {
            model.notes.push(e);
        }
        Ok(Some(model))
    }

    /// The colour model Neuron ships: Luma-T, Luma's core v4.6 with taste head v7 (Luma's flagship
    /// bundle), from `data/luma-t`.
    #[must_use]
    pub fn builtin() -> Learned {
        let mut model = Learned::parse(BUILTIN.0).expect("the built-in colour model reads");
        model.attach(Taste::parse(BUILTIN.1).expect("the built-in taste head reads")).expect("the built-in head is bound to the built-in core");
        model
    }

    /// The model for a models `folder`: a bundle there when one is ([`Learned::load`]), else the
    /// built-in one ([`Learned::builtin`]), with the person's journal in `folder` read either way.
    /// What was there and could not be used is in [`Learned::notes`]; this never fails.
    #[must_use]
    pub fn open(folder: &Path) -> Learned {
        match Learned::load(folder) {
            Ok(Some(model)) => model,
            found => {
                let mut model = Learned::builtin();
                if let Err(e) = found {
                    model.notes.push(format!("{e}; using the built-in model"));
                }
                if let Err(e) = model.relearn(folder) {
                    model.notes.push(e);
                }
                model
            }
        }
    }

    /// Read the person's taste again from the newest part of the journal in `folder`
    /// ([`taste::JOURNAL`]). Without a taste head there is no person. A journal not there yet is
    /// a person not known yet; one that cannot be read leaves the taste as it was.
    pub fn relearn(&self, folder: &Path) -> Result<(), String> {
        let Some(head) = self.taste.as_ref() else { return Ok(()) };
        let journal = match read_tail(&folder.join(taste::JOURNAL), JOURNAL_TAIL) {
            Ok(journal) => journal,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => String::new(),
            Err(e) => return Err(format!("{} not read: {e}", taste::JOURNAL)),
        };
        *self.person.write().unwrap_or_else(PoisonError::into_inner) = head.read(&journal);
        Ok(())
    }

    /// How far the model is from knowing the person picking; `None` when it cannot learn one
    /// (no taste head, or a head without the rules for it).
    #[must_use]
    pub fn learning(&self) -> Option<Learning> {
        let needed = self.taste.as_ref()?.needs()?;
        let (person, decided) = &*self.person.read().unwrap_or_else(PoisonError::into_inner);
        Some(Learning { decided: *decided, needed, known: person.is_some() })
    }

    /// Stop reading the person's taste until [`Learned::relearn`] is asked again.
    pub fn forget(&self) {
        *self.person.write().unwrap_or_else(PoisonError::into_inner) = (None, 0);
    }

    fn known_person(&self) -> Option<Person> {
        self.person.read().unwrap_or_else(PoisonError::into_inner).0.clone()
    }

    #[cfg(test)]
    fn set_person(&self, person: Option<Person>) {
        self.person.write().unwrap_or_else(PoisonError::into_inner).0 = person;
    }

    /// Whether this model's answer is the whole answer. A taste head decides between offering and
    /// keeping, and its "keep" is a judgement: another engine filling the silence would undo it.
    #[must_use]
    pub fn answers_alone(&self) -> bool {
        self.taste.is_some()
    }

    /// What loading found beside the core and could not use, in words for a log.
    #[must_use]
    pub fn notes(&self) -> &[String] {
        &self.notes
    }

    /// Let `head` choose this model's offers. Refused when it was trained with other core weights,
    /// or when this bundle does not say which weights it holds.
    pub fn attach(&mut self, head: Taste) -> Result<(), String> {
        if self.weights_sha256.is_empty() || head.core() != self.weights_sha256 {
            return Err(format!("{} was trained with another colour model", head.name()));
        }
        self.taste = Some(head);
        Ok(())
    }

    /// The taste head choosing the offers, if any.
    #[must_use]
    pub fn taste(&self) -> Option<&Taste> {
        self.taste.as_ref()
    }

    /// Whether the offers read a person's own taste.
    #[must_use]
    pub fn knows_the_person(&self) -> bool {
        self.person.read().unwrap_or_else(PoisonError::into_inner).0.is_some()
    }

    /// The answer to a request: the taste head's when there is one, else the core's own slate.
    fn choose(&self, ask: &Ask) -> Answer {
        match &self.taste {
            Some(head) => self.tasted(head, ask, taste::Kind::of(ask.task)),
            None => self.answer(ask),
        }
    }

    /// Build a model from a `.lumacore` bundle: magic, container version and header length
    /// (little-endian `u32`s), a JSON header, zero padding to a multiple of 64, then the arrays as
    /// little-endian `f32`. Refuses an unknown container, format, layout or runtime revision, a
    /// payload whose length or hash the header does not name, and arrays of the wrong shape.
    pub fn parse(bundle: &[u8]) -> Result<Learned, String> {
        let word = |at: usize| bundle.get(at..at + 4).map(|b| u32::from_le_bytes([b[0], b[1], b[2], b[3]]) as usize);
        if bundle.get(..8) != Some(MAGIC.as_slice()) || word(8) != Some(1) {
            return Err("not a colour model bundle this build reads".into());
        }
        let header = word(12).and_then(|len| bundle.get(16..16usize.checked_add(len)?)).ok_or("bundle header is cut short")?;
        let payload = bundle.get((16 + header.len()).div_ceil(64) * 64..).ok_or("bundle payload is missing")?;
        let doc: serde_json::Value = serde_json::from_slice(header).map_err(|e| format!("bundle header: {e}"))?;
        if doc["format"] != FORMAT {
            return Err(format!("not a {FORMAT} bundle"));
        }
        let digest: String = Sha256::digest(payload).iter().map(|b| format!("{b:02x}")).collect();
        if doc["payload_bytes"].as_u64() != Some(payload.len() as u64) || doc["payload_sha256"] != digest.as_str() {
            return Err("bundle payload does not match its header".into());
        }
        let config = &doc["config"];
        // Numbers are finite, and a rule that is present but not a number is refused, not defaulted.
        let number = |v: &serde_json::Value, what: &str| v.as_f64().filter(|v| v.is_finite()).ok_or_else(|| format!("bundle config: {what}"));
        let at_least = |v: f64, floor: f64, what: &str| if v >= floor { Ok(v) } else { Err(format!("bundle config: {what}")) };
        let size = |what: &str| config[what].as_u64().map(|v| v as usize).filter(|v| (1..=4096).contains(v)).ok_or_else(|| format!("bundle config: {what}"));
        let (width, heads, blocks, components, style) = (size("width")?, size("heads")?, size("blocks")?, size("components")?, size("style")?);
        let policy = &config["policy"];
        let stated = |v: &serde_json::Value, word: &str| v.is_null() || v == word;
        if config["layout"] != 5 || config["revision"] != 3 || config["order"] != "weight" || width % heads != 0
            || !stated(&policy["measure"], "density") || !stated(&policy["joint"], "pseudo")
        {
            return Err("unsupported colour model layout, revision or policy".into());
        }
        // Every array lies inside the payload, apart from every other, and is as long as its shape.
        let mut arrays: HashMap<&str, (Vec<usize>, usize, usize)> = HashMap::new();
        let mut spans = Vec::new();
        for a in doc["arrays"].as_array().ok_or("bundle header: arrays")? {
            let shape: Option<Vec<usize>> = a["shape"].as_array().and_then(|s| s.iter().map(|v| v.as_u64().and_then(|v| usize::try_from(v).ok())).collect());
            let (Some(name), Some(shape), Some(offset), "<f4") = (a["name"].as_str(), shape, a["offset"].as_u64(), a["dtype"].as_str().unwrap_or("")) else {
                return Err("bundle header: array entry".into());
            };
            let offset = usize::try_from(offset).map_err(|_| "bundle header: array entry")?;
            let end = shape.iter().try_fold(4usize, |total, side| total.checked_mul(*side)).and_then(|bytes| offset.checked_add(bytes));
            let end = end.filter(|end| *end <= payload.len()).ok_or_else(|| format!("bundle array {name} lies outside the payload"))?;
            spans.push((offset, end));
            if arrays.insert(name, (shape, offset, end)).is_some() {
                return Err(format!("bundle lists array {name} twice"));
            }
        }
        spans.sort_unstable();
        if spans.windows(2).any(|w| w[1].0 < w[0].1) {
            return Err("bundle arrays overlap".into());
        }
        let take = |name: &str, shape: &[usize]| -> Result<Vec<f64>, String> {
            let (found, offset, end) = arrays.get(name).ok_or_else(|| format!("bundle has no array {name}"))?;
            if found != shape {
                return Err(format!("bundle array {name} has the wrong shape"));
            }
            let values: Vec<f64> = payload[*offset..*end].chunks_exact(4).map(|b| f64::from(f32::from_le_bytes([b[0], b[1], b[2], b[3]]))).collect();
            if values.iter().any(|v| !v.is_finite()) {
                return Err(format!("bundle array {name} holds a value that is not a number"));
            }
            Ok(values)
        };
        // `out` of `None` takes the row count the bundle states; the next layer's input checks it.
        let linear = |name: &str, out: Option<usize>, inp: usize| -> Result<Linear, String> {
            let stated = arrays.get(format!("{name}.weight").as_str()).and_then(|(shape, ..)| shape.first().copied());
            let out = out.or(stated).filter(|rows| (1..=4096).contains(rows)).ok_or_else(|| format!("bundle has no array {name}.weight"))?;
            Ok(Linear::dense(take(&format!("{name}.weight"), &[out, inp])?, take(&format!("{name}.bias"), &[out])?))
        };
        let scale = |name: &str| -> Result<Linear, String> {
            Ok(Linear::gain(take(&format!("{name}.weight"), &[width])?, take(&format!("{name}.bias"), &[width])?))
        };
        let margins = |task: &str| -> Result<Option<Margins>, String> {
            let entry = &policy[task];
            if entry.is_null() {
                return Ok(None);
            }
            let stop = if entry["stop"].is_null() { 1.0 } else { number(&entry["stop"], "policy margin")? };
            let visible = if entry["visible"].is_null() { VISIBLE } else { number(&entry["visible"], "policy margin")? };
            Ok(Some(Margins { spoil: number(&entry["spoil"], "policy margin")?, keep: number(&entry["keep"], "policy margin")?, stop, visible }))
        };
        let optional = |v: &serde_json::Value, what: &str, otherwise: f64| if v.is_null() { Ok(otherwise) } else { number(v, what) };
        let features = SPACE + INTENT + style + 1;
        let merge = at_least(number(&config["merge"], "merge")?, 0.0, "merge")?;
        // the spread of a colour is drawn between these two, on a log scale: both above zero
        let sigma = [number(&config["sigma"][0], "sigma")?, number(&config["sigma"][1], "sigma")?];
        if sigma.iter().any(|s| *s <= 0.0) {
            return Err("bundle config: sigma".into());
        }
        let spread = match &config["spread"] {
            serde_json::Value::Null => Vec::new(),
            serde_json::Value::Object(table) => {
                let mut pairs = table.iter().map(|(stops, factor)| {
                    let stops = stops.parse::<u32>().ok().filter(|n| *n > 0).ok_or("bundle config: spread")?;
                    Ok((f64::from(stops), at_least(number(factor, "spread")?, f64::MIN_POSITIVE, "spread")?))
                }).collect::<Result<Vec<_>, String>>()?;
                pairs.sort_by(|a, b| a.0.total_cmp(&b.0));
                pairs
            }
            _ => return Err("bundle config: spread".into()),
        };
        let bias = linear("bias.0", None, PAIR)?;
        let lanes = bias.bias.len();
        let token = linear("style.token.0", None, 4)?;
        let lane = token.bias.len();
        let palette = linear("style.palette", None, 2 * lane)?;
        let pooled = palette.bias.len();
        Ok(Learned {
            name: doc["name"].as_str().unwrap_or("colour model").to_string(),
            weights_sha256: doc["source"]["weights_sha256"].as_str().unwrap_or("").to_ascii_lowercase(),
            taste: None,
            person: RwLock::new((None, 0)),
            notes: Vec::new(),
            heads,
            components,
            style,
            features,
            open_heads: config["open_heads"].as_u64().unwrap_or(0).min(heads as u64) as usize,
            cone: at_least(optional(&config["cone"], "cone", 0.5)?, 0.0, "cone")?,
            sigma,
            spread,
            merge,
            favour: optional(&config["favour"], "favour", 0.0)?,
            duplicate: at_least(optional(&policy["duplicate"], "policy.duplicate", merge)?, 0.0, "policy.duplicate")?,
            masked: margins("masked")?,
            refine: margins("refine")?,
            follow: margins("follow")?,
            repair: margins("repair")?,
            intent: margins("intent")?,
            embed: [linear("embed.0", Some(width), features)?, linear("embed.2", Some(width), width)?],
            bias: [bias, linear("bias.2", Some(blocks * heads), lanes)?],
            blocks: (0..blocks).map(|i| {
                let p = format!("blocks.{i}");
                Ok(Block {
                    norm1: scale(&format!("{p}.norm1"))?,
                    qkv: linear(&format!("{p}.qkv"), Some(3 * width), width)?,
                    proj: linear(&format!("{p}.proj"), Some(width), width)?,
                    norm2: scale(&format!("{p}.norm2"))?,
                    wide: linear(&format!("{p}.wide"), Some(2 * width), width)?,
                    narrow: linear(&format!("{p}.narrow"), Some(width), 2 * width)?,
                })
            }).collect::<Result<_, String>>()?,
            norm: scale("norm")?,
            head: [linear("head.0", Some(width), width)?, linear("head.2", Some(7 * components + 4), width)?],
            style_token: [token, linear("style.token.2", Some(lane), lane)?],
            style_query: linear("style.query", Some(1), lane)?,
            style_pick: linear("style.pick", Some(1), pooled)?,
            style_out: linear("style.out", Some(style), 2 * pooled)?,
            style_palette: palette,
        })
    }

    /// The name its bundle gives it.
    #[must_use]
    pub fn name(&self) -> &str {
        &self.name
    }

    /// What a set of palettes by one person says about their taste, as the model reads it: the
    /// style values and a presence flag, all zero for an empty set. The order of palettes and of
    /// colours does not matter; palettes and colours past the limits are not read.
    fn style_vector(&self, support: &[Vec<Lab>]) -> Vec<f64> {
        let mut out = vec![0.0; self.style + 1];
        let palettes: Vec<&[Lab]> = support.iter().map(|p| &p[..p.len().min(SUPPORT_COLOURS)]).filter(|p| !p.is_empty()).take(SUPPORT).collect();
        if palettes.is_empty() {
            return out;
        }
        // a set of rows as their attention-weighted sum followed by their mean
        let pooled = |rows: &[Vec<f64>], query: &Linear| -> Vec<f64> {
            let share = softmax(&rows.iter().map(|row| query.apply(row)[0]).collect::<Vec<f64>>());
            let width = rows[0].len();
            let mut both = vec![0.0; 2 * width];
            for (row, s) in rows.iter().zip(&share) {
                for d in 0..width {
                    both[d] += s * row[d];
                    both[width + d] += row[d] / rows.len() as f64;
                }
            }
            both
        };
        let each: Vec<Vec<f64>> = palettes.iter().map(|palette| {
            let hidden: Vec<Vec<f64>> = palette.iter().map(|lab| {
                let token = [(lab[0] - SHIFT[0]) * SCALE[0], (lab[1] - SHIFT[1]) * SCALE[1], (lab[2] - SHIFT[2]) * SCALE[2], 4.0 * lab[1].hypot(lab[2])];
                self.style_token[1].apply(&gelu(self.style_token[0].apply(&token)))
            }).collect();
            gelu(self.style_palette.apply(&pooled(&hidden, &self.style_query)))
        }).collect();
        for (o, z) in out.iter_mut().zip(self.style_out.apply(&pooled(&each, &self.style_pick))) {
            *o = z.tanh();
        }
        out[self.style] = 1.0;
        out
    }

    /// One token per stop, and the pairwise geometry attention is biased by.
    fn tokens(&self, inp: &Inputs, positions: &[f64], condition: &Condition) -> (Vec<Vec<f64>>, Vec<Vec<[f64; PAIR]>>) {
        let n = inp.lab.len();
        let seen = neighbours(positions, &inp.shown, self.cone);
        let everyone = neighbours(positions, &vec![true; n], self.cone);
        let (between, found) = interpolate(&inp.lab, &seen);
        let flag = |on: bool| f64::from(u8::from(on));
        let nearest: Vec<f64> = (0..n).map(|i| if n > 1 { (0..n).filter(|j| *j != i).map(|j| seen.distance[i][j]).fold(f64::INFINITY, f64::min) } else { 0.0 }).collect();
        let pi = std::f64::consts::PI;
        let tokens = (0..n).map(|i| {
            let mut t = vec![0.0; self.features];
            let lab = inp.lab[i];
            // a stop sits on a line: its second and third coordinates are zero
            let coords = [positions[i], 0.0, 0.0];
            let relative = inp.active.map_or([0.0; 3], |a| [positions[i] - positions[a], 0.0, 0.0]);
            for c in 0..3 {
                if inp.shown[i] {
                    t[c] = (lab[c] - SHIFT[c]) * SCALE[c];
                }
                t[3 + c] = coords[c];
                if found[i] {
                    t[10 + c] = (between[i][c] - SHIFT[c]) * SCALE[c];
                }
                if inp.shown[i] && found[i] {
                    t[14 + c] = (lab[c] - between[i][c]) * SCALE[c];
                }
                if inp.known[i] {
                    t[17 + c] = (inp.previous[i][c] - SHIFT[c]) * SCALE[c];
                }
                if inp.known[i] && inp.shown[i] {
                    t[22 + c] = (lab[c] - inp.previous[i][c]) * SCALE[c];
                }
                t[25 + c] = relative[c];
                for (w, wave) in [1.0, 2.0, 4.0, 8.0].into_iter().enumerate() {
                    t[39 + 4 * c + w] = (coords[c] * (pi * wave)).sin();
                    t[51 + 4 * c + w] = (coords[c] * (pi * wave)).cos();
                }
                if inp.active.is_some() {
                    for (w, wave) in [0.5, 1.0, 2.0, 4.0].into_iter().enumerate() {
                        t[63 + 4 * c + w] = (relative[c] * (pi * wave)).sin();
                        t[75 + 4 * c + w] = (relative[c] * (pi * wave)).cos();
                    }
                }
            }
            (t[6], t[7], t[8], t[9]) = (flag(inp.pinned[i]), flag(inp.free[i]), flag(inp.shown[i]), flag(inp.active == Some(i)));
            (t[13], t[20], t[21]) = (flag(found[i]), flag(inp.known[i]), flag(inp.recent[i]));
            t[28] = relative[0].abs();
            // surface 0 of five: a gradient. Its stops have no size and no weight (34 to 37).
            t[29] = 1.0;
            t[38] = nearest[i];
            if let (Some(intent), true) = (condition.intent, inp.free[i]) {
                let push = intent.map(|v| v * MOVE);
                t[SPACE] = 1.0;
                t[SPACE + 1..SPACE + 4].copy_from_slice(&push);
                t[SPACE + 4] = (push[0] * push[0] + push[1] * push[1] + push[2] * push[2]).sqrt();
            }
            t[SPACE + INTENT..].copy_from_slice(condition.style);
            t
        }).collect();
        let pair = (0..n).map(|i| (0..n).map(|j| {
            let d = seen.distance[i][j];
            let mut p = [0.0; PAIR];
            (p[0], p[1]) = (d, d * d);
            for (r, range) in RANGES.into_iter().enumerate() {
                p[2 + r] = (-(d / range) * (d / range)).exp();
            }
            p[7] = seen.delta[i][j];
            p[10] = (d.max(1e-6) / nearest[i].max(1e-6)).log2().clamp(-1.0, 5.0) / 4.0;
            (p[11], p[12], p[13]) = (flag(everyone.near[i][j]), flag(seen.near[i][j]), flag(i == j));
            p
        }).collect()).collect();
        (tokens, pair)
    }

    /// What the pair geometry adds to attention, packed flat as `[n * n * (blocks * heads)]`: a
    /// function of where the stops sit and which show a colour, never of the colours.
    fn pair_bias(&self, pair: &[Vec<[f64; PAIR]>]) -> Vec<f64> {
        let rows: usize = pair.iter().map(Vec::len).sum();
        let mut flat_pairs = Vec::with_capacity(rows * PAIR);
        for row in pair {
            for p in row {
                flat_pairs.extend_from_slice(p);
            }
        }
        let mut mid = Vec::new();
        self.bias[0].apply_all_flat(&flat_pairs, rows, &mut mid);
        gelu_in_place(&mut mid);
        let mut out = Vec::new();
        self.bias[1].apply_all_flat(&mid, rows, &mut out);
        out
    }

    /// The network: tokens and pair geometry in, one mixture per stop out.
    fn forward(&self, tokens: &[Vec<f64>], pair: &[Vec<[f64; PAIR]>]) -> Vec<Mixture> {
        self.forward_with(tokens, &self.pair_bias(pair))
    }

    /// [`Learned::forward`] with the pair geometry's attention bias already made
    /// ([`Learned::pair_bias`]), using flat contiguous scratch buffers across all blocks.
    fn forward_with(&self, tokens: &[Vec<f64>], bias: &[f64]) -> Vec<Mixture> {
        let k = self.components;
        let n = tokens.len();
        let width = self.embed[1].bias.len();
        let out_w = self.head[1].bias.len();
        if n == 0 || width == 0 || out_w == 0 || self.heads == 0 {
            return Vec::new();
        }
        let tok_w = tokens[0].len();
        if !tokens.iter().all(|t| t.len() == tok_w) {
            return Vec::new();
        }
        let mut tok_flat = Vec::with_capacity(n * tok_w);
        for t in tokens {
            tok_flat.extend_from_slice(t);
        }

        // Reusable flat activation scratch buffers — zero jagged `Vec<Vec<f64>>` allocations.
        let mut scratch_a = Vec::new();
        let mut x = Vec::new();
        self.embed[0].apply_all_flat(&tok_flat, n, &mut scratch_a);
        gelu_in_place(&mut scratch_a);
        self.embed[1].apply_all_flat(&scratch_a, n, &mut x);

        let part = width / self.heads;
        let root = (part as f64).sqrt();
        let bias_stride = self.bias[1].bias.len();
        let need_bias_heads = self.blocks.len().checked_mul(self.heads);
        let need_bias_len = n
            .checked_mul(n)
            .and_then(|nn| nn.checked_mul(bias_stride));
        let has_bias = need_bias_heads.is_some_and(|need| bias_stride >= need)
            && need_bias_len.is_some_and(|need| bias.len() >= need);
        let biased_heads = if has_bias {
            self.heads.saturating_sub(self.open_heads)
        } else {
            0
        };
        let qkv_w = 3 * width;

        let mut norm_buf = vec![0.0; n * width];
        let mut qkv = Vec::with_capacity(n * qkv_w);
        let mut mixed = vec![0.0; n * width];
        let mut delta = Vec::with_capacity(n * width);
        let mut wide = Vec::new();
        let mut weight = vec![0.0; n];

        for (b, block) in self.blocks.iter().enumerate() {
            norm_flat(&x, n, width, &block.norm1, &mut norm_buf);
            // queries, keys and values, each a third of the row; a head owns `part` of each third
            block.qkv.apply_all_flat(&norm_buf, n, &mut qkv);
            mixed.fill(0.0);

            for i in 0..n {
                let qkv_i = &qkv[i * qkv_w..(i + 1) * qkv_w];
                let mixed_i = &mut mixed[i * width..(i + 1) * width];
                // Split biased vs open heads to keep the branch out of the inner `j` loop.
                for head in 0..biased_heads {
                    let (q, kk, v) = (head * part, width + head * part, 2 * width + head * part);
                    let query = &qkv_i[q..q + part];
                    let bias_row_base = i * n * bias_stride + b * self.heads + head;
                    for (j, (other, w)) in qkv.chunks_exact(qkv_w).zip(&mut weight).enumerate() {
                        *w = dot(query, &other[kk..kk + part]) / root
                            + bias[bias_row_base + j * bias_stride];
                    }
                    let top = weight.iter().copied().fold(f64::NEG_INFINITY, f64::max);
                    for w in &mut weight {
                        *w = (*w - top).exp();
                    }
                    let total: f64 = weight.iter().sum();
                    if total > 0.0 && total.is_finite() {
                        let out = &mut mixed_i[head * part..(head + 1) * part];
                        for (other, &w) in qkv.chunks_exact(qkv_w).zip(&weight) {
                            let w = w / total;
                            for (m, &vv) in out.iter_mut().zip(&other[v..v + part]) {
                                *m += w * vv;
                            }
                        }
                    }
                }
                for head in biased_heads..self.heads {
                    let (q, kk, v) = (head * part, width + head * part, 2 * width + head * part);
                    let query = &qkv_i[q..q + part];
                    for (other, w) in qkv.chunks_exact(qkv_w).zip(&mut weight) {
                        *w = dot(query, &other[kk..kk + part]) / root;
                    }
                    let top = weight.iter().copied().fold(f64::NEG_INFINITY, f64::max);
                    for w in &mut weight {
                        *w = (*w - top).exp();
                    }
                    let total: f64 = weight.iter().sum();
                    if total > 0.0 && total.is_finite() {
                        let out = &mut mixed_i[head * part..(head + 1) * part];
                        for (other, &w) in qkv.chunks_exact(qkv_w).zip(&weight) {
                            let w = w / total;
                            for (m, &vv) in out.iter_mut().zip(&other[v..v + part]) {
                                *m += w * vv;
                            }
                        }
                    }
                }
            }

            block.proj.apply_all_flat(&mixed, n, &mut delta);
            add(&mut x, &delta);

            norm_flat(&x, n, width, &block.norm2, &mut norm_buf);
            block.wide.apply_all_flat(&norm_buf, n, &mut wide);
            gelu_in_place(&mut wide);
            block.narrow.apply_all_flat(&wide, n, &mut delta);
            add(&mut x, &delta);
        }

        let (low, high) = (self.sigma[0].ln(), self.sigma[1].ln());
        let widen = self.spread_factor(n);
        norm_flat(&x, n, width, &self.norm, &mut norm_buf);
        self.head[0].apply_all_flat(&norm_buf, n, &mut scratch_a);
        gelu_in_place(&mut scratch_a);
        let mut outs = Vec::new();
        self.head[1].apply_all_flat(&scratch_a, n, &mut outs);

        outs.chunks_exact(out_w).zip(tokens).map(|(out, token)| {
            // a stop without a colour starts from what its neighbours imply
            let from = if token[8] > 0.0 { 0 } else { 10 };
            let base: Lab = std::array::from_fn(|d| token[from + d] / SCALE[d] + SHIFT[d]);
            Mixture {
                logits: out[..=k].to_vec(),
                means: (0..=k).map(|c| if c < k { std::array::from_fn(|d| base[d] + out[k + 1 + 3 * c + d] / SCALE[d]) } else { base }).collect(),
                sigmas: (0..=k).map(|c| std::array::from_fn(|d| (low + (high - low) / (1.0 + (-out[4 * k + 1 + 3 * c + d]).exp())).exp() * widen)).collect(),
            }
        }).collect()
    }

    /// The spread calibration's factor for a palette of `stops`: `numpy.interp` over the table.
    fn spread_factor(&self, stops: usize) -> f64 {
        let n = stops as f64;
        match (self.spread.first(), self.spread.last()) {
            (None, _) | (_, None) => 1.0,
            (Some(first), _) if n <= first.0 => first.1,
            (_, Some(last)) if n >= last.0 => last.1,
            // the segment whose left end is at or below `n`, in numpy's own arithmetic
            _ => self.spread.windows(2).find(|w| w[0].0 <= n && n < w[1].0).map_or(1.0, |w| {
                (w[1].1 - w[0].1) / (w[1].0 - w[0].0) * (n - w[0].0) + w[0].1
            }),
        }
    }

    fn run(&self, inp: &Inputs, positions: &[f64], condition: &Condition) -> Vec<Mixture> {
        let (tokens, pair) = self.tokens(inp, positions, condition);
        self.forward(&tokens, &pair)
    }

    /// The mixture's components as distinct colours, heaviest first, each with its weight:
    /// components closer than the merge distance to a group's representative join it, and a group
    /// the "no change" component joins is represented by it. `favour` lifts that group in the
    /// order without changing its weight.
    fn modes(&self, mix: &Mixture, favour: f64) -> Vec<(usize, f64)> {
        let weight = softmax(&mix.logits);
        let mut order: Vec<usize> = (0..weight.len()).collect();
        order.sort_by(|&a, &b| weight[b].total_cmp(&weight[a]));
        let mut kept: Vec<(usize, f64)> = Vec::new();
        for i in order {
            match kept.iter_mut().find(|row| distance(mix.means[row.0], mix.means[i]) < self.merge) {
                Some(row) => {
                    row.1 += weight[i];
                    if i == self.components {
                        row.0 = i;
                    }
                }
                None => kept.push((i, weight[i])),
            }
        }
        let rank = |row: &(usize, f64)| if row.0 == self.components && favour != 0.0 { row.1 * favour.exp() } else { row.1 };
        kept.sort_by(|a, b| rank(b).total_cmp(&rank(a)));
        kept
    }

    /// How much of a stop's answer is "no change": the last component and every one that sits on it.
    fn keep_probability(&self, mix: &Mixture) -> f64 {
        let anchor = mix.means[self.components];
        softmax(&mix.logits).iter().zip(&mix.means).filter(|(_, mean)| distance(**mean, anchor) < self.merge).map(|(w, _)| w).sum()
    }

    /// For each palette in `candidates`, the summed log-density of its free stops' colours. With
    /// several free stops, each is rated with the other free stops already at the candidate's colours.
    fn score(&self, inp: &Inputs, positions: &[f64], condition: &Condition, candidates: &[Vec<Lab>]) -> Vec<f64> {
        let stops: Vec<usize> = (0..inp.free.len()).filter(|k| inp.free[*k]).collect();
        if let [only] = stops[..] {
            let mix = self.run(inp, positions, condition);
            return candidates.iter().map(|c| log_density(&mix[only], c[only])).collect();
        }
        self.rated(inp, positions, condition, candidates, &stops, log_density)
            .into_iter().map(|row| row.into_iter().sum()).collect()
    }

    /// `rate` of each candidate's colour at each of `stops`, in a pass with the other `stops` at the
    /// candidate's colours: one pass per candidate and stop, run side by side.
    fn rated<T: Send>(&self, inp: &Inputs, positions: &[f64], condition: &Condition, candidates: &[Vec<Lab>], stops: &[usize],
                      rate: impl Fn(&Mixture, Lab) -> T + Sync) -> Vec<Vec<T>> {
        // Every pass that rates stop `s` shows the same stops, so its pair geometry, and the
        // attention bias made from it, is the same for every candidate: made once per stop.
        let shown = |s: usize| {
            let mut scene = inp.clone();
            for k in stops.iter().copied().filter(|k| *k != s) {
                scene.shown[k] = true;
            }
            scene
        };
        let biases = side_by_side(stops.len(), |at| self.pair_bias(&self.tokens(&shown(stops[at]), positions, condition).1));
        let mut flat = side_by_side(candidates.len() * stops.len(), |job| {
            let (candidate, at) = (&candidates[job / stops.len()], job % stops.len());
            let s = stops[at];
            let mut scene = shown(s);
            for k in stops.iter().copied().filter(|k| *k != s) {
                scene.lab[k] = candidate[k];
            }
            rate(&self.forward_with(&self.tokens(&scene, positions, condition).0, &biases[at])[s], candidate[s])
        }).into_iter();
        candidates.iter().map(|_| flat.by_ref().take(stops.len()).collect()).collect()
    }

    /// Candidates for the request, scored against the palette as it stands.
    fn answer(&self, ask: &Ask) -> Answer {
        let n = ask.rgb.len();
        let mut out = Answer { offerable: false, keep: true, options: Vec::new(), keep_probability: Vec::new() };
        let free: Vec<bool> = (0..n).map(|i| ask.scope[i] && !ask.pins[i]).collect();
        let one = matches!(ask.task, Task::Masked | Task::Refine);
        let able = match ask.task {
            Task::Masked | Task::Refine => n >= 2 && ask.active.is_some_and(|a| free[a]),
            Task::Follow => ask.active.is_some(),
            Task::Repair => n >= 2,
        };
        if !able {
            return out;
        }
        let inputs = inputs(ask, &free, one);
        let stops: Vec<usize> = (0..n).filter(|k| inputs.free[*k]).collect();
        if stops.is_empty() {
            return out;
        }
        out.offerable = true;
        let condition = Condition { intent: ask.intent, style: ask.style };
        let mix = self.run(&inputs, ask.positions, &condition);
        out.keep_probability = stops.iter().map(|&k| self.keep_probability(&mix[k])).collect();
        let margins = match ask.task {
            Task::Masked => self.masked,
            Task::Refine => ask.intent.and(self.intent).or(self.refine),
            Task::Follow => self.follow,
            Task::Repair => self.repair,
        };
        let Some(margins) = margins else { return out };
        let anchor = self.components;
        let current = &inputs.lab;
        let asked = ask.intent.is_some();
        let far = |a: &[Lab], b: &[Lab]| a.iter().zip(b).map(|(x, y)| distance(*x, *y)).fold(0.0, f64::max);
        // every stop outside `changing` comes back exactly as it was sent
        let settle = |mut rgb: Vec<Srgb>, changing: &dyn Fn(usize) -> bool| {
            for j in (0..n).filter(|j| !changing(*j)) {
                rgb[j] = ask.rgb[j];
            }
            rgb
        };
        let mut candidates: Vec<Vec<Srgb>> = Vec::new();
        match ask.task {
            Task::Masked | Task::Refine => {
                let active = stops[0];
                let refine = ask.task == Task::Refine;
                for (component, _) in self.modes(&mix[active], if refine && !asked { self.favour } else { 0.0 }).into_iter().take(MODES) {
                    let centre = mix[active].means[component];
                    let mut sample = current.clone();
                    // "leave it" is the stop's colour itself, not its round trip through the display
                    sample[active] = if refine && component == anchor { centre } else { oklab(display(centre)) };
                    let rgb = legal(ask, &free, &sample, (!refine).then_some(active));
                    candidates.push(settle(rgb, &|j| j == active));
                }
            }
            Task::Follow => {
                // Each stop's own leading mode, each stop's leading move, and that move at half and
                // quarter strength. The edit was the owner's, so "leave it" gets no head start.
                let (mut mixed, mut carry) = (current.clone(), current.clone());
                for &stop in &stops {
                    let ranked = self.modes(&mix[stop], 0.0);
                    if let Some((component, _)) = ranked.iter().find(|row| row.0 != anchor) {
                        carry[stop] = oklab(display(mix[stop].means[*component]));
                        if ranked[0].0 != anchor {
                            mixed[stop] = carry[stop];
                        }
                    }
                }
                let graded = |strength: f64| -> Vec<Lab> {
                    (0..n).map(|k| {
                        if distance(carry[k], current[k]) > 0.0 { oklab(display(std::array::from_fn(|c| current[k][c] + strength * (carry[k][c] - current[k][c])))) } else { current[k] }
                    }).collect()
                };
                let mut chosen: Vec<Vec<Lab>> = Vec::new();
                for reading in [mixed, carry.clone(), graded(STRENGTHS[0]), graded(STRENGTHS[1])] {
                    if far(&reading, current) >= VISIBLE && chosen.iter().all(|other| far(&reading, other) >= DISTINCT) {
                        chosen.push(reading);
                    }
                }
                for reading in chosen {
                    candidates.push(settle(legal(ask, &free, &reading, None), &|j| free[j] && Some(j) != ask.active));
                }
            }
            Task::Repair => {
                // A stop may change only when the model is unsure it should stay. Of those stops,
                // "top" moves the ones whose leading mode is a move and "wide" moves every one; the
                // third reading is top at half strength.
                let (mut top, mut wide) = (current.clone(), current.clone());
                for (&stop, keep) in stops.iter().zip(&out.keep_probability) {
                    let stay = inputs.shown[stop];
                    if stay && *keep >= margins.stop {
                        continue;
                    }
                    let ranked = self.modes(&mix[stop], if stay && !asked { self.favour } else { 0.0 });
                    if let Some(first) = ranked.iter().map(|row| row.0).find(|c| !(stay && *c == anchor)) {
                        wide[stop] = oklab(display(mix[stop].means[first]));
                        if ranked[0].0 == first {
                            top[stop] = wide[stop];
                        }
                    }
                }
                let half: Vec<Lab> = (0..n).map(|k| std::array::from_fn(|c| current[k][c] + 0.5 * (top[k][c] - current[k][c]))).collect();
                for reading in [top, half, wide] {
                    candidates.push(settle(legal(ask, &free, &reading, None), &|j| inputs.free[j]));
                }
            }
        }
        if candidates.is_empty() {
            return out;
        }
        let in_lab = |rgb: &[Srgb]| -> Vec<Lab> { rgb.iter().map(|c| oklab(*c)).collect() };
        let palettes: Vec<Vec<Lab>> = std::iter::once(ask.rgb).chain(candidates.iter().map(Vec::as_slice)).map(in_lab).collect();
        let mut scores: Vec<f64> = if ask.task == Task::Repair {
            // A repair is rated by the model's doubt about the stops it changes: the mean, over
            // those stops, of the log-odds that the stop should not stay as it is.
            let odds: Vec<f64> = out.keep_probability.iter().map(|keep| {
                let keep = keep.clamp(1e-6, 1.0 - 1e-6);
                ((1.0 - keep) / keep).ln()
            }).collect();
            palettes.iter().map(|palette| {
                let changed: Vec<f64> = stops.iter().zip(&odds).filter(|(k, _)| (0..3).any(|c| (palette[**k][c] - current[**k][c]).abs() > 1e-12)).map(|(_, odds)| *odds).collect();
                if changed.is_empty() { 0.0 } else { changed.iter().sum::<f64>() / changed.len() as f64 }
            }).collect()
        } else {
            self.score(&inputs, ask.positions, &condition, &palettes)
        };
        if ask.task == Task::Follow {
            scores.iter_mut().for_each(|s| *s /= stops.len() as f64);
        }
        let duplicate = match ask.radius {
            Some(radius) if radius > 0.0 && radius < 2.0 => self.duplicate.min(0.5 * radius),
            _ => self.duplicate,
        };
        // an option has to look different from the palette as it stands and from every better option
        let (near, twin) = (margins.visible.max(duplicate), DISTINCT.max(duplicate));
        let mut order: Vec<usize> = (1..palettes.len()).collect();
        order.sort_by(|&a, &b| scores[b].total_cmp(&scores[a]));
        let mut chosen: Vec<usize> = Vec::new();
        for i in order {
            let repeats = far(&palettes[i], &palettes[0]) < near || chosen.iter().any(|&j| far(&palettes[i], &palettes[j]) < twin);
            if scores[i] - scores[0] > margins.spoil && !repeats {
                chosen.push(i);
            }
        }
        out.keep = chosen.first().is_none_or(|&best| scores[best] - scores[0] <= margins.keep);
        chosen.truncate(ask.count);
        let mut candidates: Vec<Option<Vec<Srgb>>> = candidates.into_iter().map(Some).collect();
        out.options = chosen.into_iter().filter_map(|i| Some(Candidate { rgb: candidates[i - 1].take()?, score: scores[i] - scores[0] })).collect();
        out
    }
}

/// The flags of the pass a request's candidates come from. `single` frees only the active stop,
/// which is how a one-stop request is asked whatever its scope. A repair has no active stop, and
/// a stop its owner just set is held: context for the others, never a target.
fn inputs(ask: &Ask, free: &[bool], single: bool) -> Inputs {
    let n = ask.rgb.len();
    let mut free = free.to_vec();
    let mut pinned = ask.pins.to_vec();
    let mut recent: Vec<bool> = (0..n).map(|i| ask.recent.contains(&i)).collect();
    let mut shown = vec![true; n];
    let repair = ask.task == Task::Repair;
    let active = ask.active.filter(|_| !repair);
    if let Some(k) = active {
        match ask.task {
            // the stop just committed is the context the others answer
            Task::Follow => (free[k], pinned[k], recent[k]) = (false, true, true),
            Task::Masked => shown[k] = false,
            Task::Refine | Task::Repair => {}
        }
        if single {
            for j in 0..n {
                (free[j], pinned[j], recent[j]) = (free[j] && j == k, pinned[j] && j != k, recent[j] && j == k);
            }
        }
    }
    for k in 0..n {
        if repair && recent[k] {
            (free[k], pinned[k]) = (false, true);
        }
        pinned[k] = pinned[k] && !free[k];
    }
    let lab: Vec<Lab> = ask.rgb.iter().map(|c| oklab(*c)).collect();
    Inputs {
        previous: ask.before.map_or_else(|| lab.clone(), |before| before.iter().map(|c| oklab(*c)).collect()),
        lab,
        pinned,
        free,
        known: shown.clone(),
        shown,
        active,
        recent,
    }
}

/// Visible stop `j` is a neighbour of `i` unless a nearer visible stop lies the same way.
fn neighbours(positions: &[f64], visible: &[bool], cone: f64) -> Near {
    let n = positions.len();
    let delta: Vec<Vec<f64>> = (0..n).map(|i| (0..n).map(|j| positions[j] - positions[i]).collect()).collect();
    let distance: Vec<Vec<f64>> = delta.iter().map(|row| row.iter().map(|d| d.abs()).collect()).collect();
    let unit = |i: usize, j: usize| delta[i][j] / distance[i][j].max(1e-12);
    let near = (0..n).map(|i| (0..n).map(|j| {
        visible[j] && j != i && !(0..n).any(|k| visible[k] && k != i && distance[i][k] < distance[i][j] && unit(i, j) * unit(i, k) > cone)
    }).collect()).collect();
    Near { near, distance, delta }
}

/// For each stop, the inverse-distance mean of its neighbours' colours and whether it has any;
/// mid grey without one.
fn interpolate(lab: &[Lab], found: &Near) -> (Vec<Lab>, Vec<bool>) {
    let n = lab.len();
    let mut between = vec![GREY; n];
    let mut has = vec![false; n];
    for i in 0..n {
        let (mut total, mut sum) = (0.0, [0.0; 3]);
        for j in (0..n).filter(|j| found.near[i][*j]) {
            let pull = 1.0 / found.distance[i][j].max(1e-9);
            total += pull;
            for c in 0..3 {
                sum[c] += pull * lab[j][c];
            }
            has[i] = true;
        }
        if has[i] {
            between[i] = sum.map(|v| v / total.max(1e-300));
        }
    }
    (between, has)
}

/// `sample` (OKLab) as display colours: stops that are not free stay as they are, and free ones
/// are pulled to within `radius` of where they are now. If any stop cannot be brought inside the
/// budget the whole palette comes back unchanged.
fn project(current: &[Srgb], free: &[bool], radius: Option<f64>, sample: &[Lab]) -> Vec<Srgb> {
    let targets: Vec<Srgb> = (0..current.len()).map(|k| if free[k] { display(sample[k]) } else { current[k] }).collect();
    let Some(radius) = radius.filter(|r| *r < 2.0) else { return targets };
    if radius == 0.0 {
        return current.to_vec();
    }
    let bound = radius * (radius / (radius + 2e-7));
    let mut rgb = current.to_vec();
    for k in (0..current.len()).filter(|k| free[*k]) {
        let base = oklab(current[k]);
        let target = oklab(targets[k]);
        let shrink = (bound / (distance(target, base) + 1e-30)).min(1.0);
        let (to, from) = (display(std::array::from_fn(|d| base[d] + (target[d] - base[d]) * shrink)), display(base));
        rgb[k] = std::array::from_fn(|d| (current[k][d] + to[d] - from[d]).clamp(0.0, 1.0));
        for _ in 0..16 {
            let far = distance(oklab(rgb[k]), base);
            if far <= radius + 1e-10 {
                break;
            }
            let ratio = (bound / (far + 1e-30)).min(1.0);
            rgb[k] = std::array::from_fn(|d| current[k][d] + ratio * (rgb[k][d] - current[k][d]));
        }
        if distance(oklab(rgb[k]), base) > radius + 1e-9 {
            return current.to_vec();
        }
    }
    rgb
}

/// [`project`] for a request. A stop with no colour of its own (`masked`) has its budget measured
/// from what its neighbours imply; when one stop voids the palette, each stop meant to move is
/// clipped on its own along the line to its target; a stop that was not asked to move comes back
/// exactly.
fn legal(ask: &Ask, free: &[bool], sample: &[Lab], masked: Option<usize>) -> Vec<Srgb> {
    let n = ask.rgb.len();
    let mut origin = ask.rgb.to_vec();
    if let Some(active) = masked.filter(|a| free[*a]) {
        let lab: Vec<Lab> = ask.rgb.iter().map(|c| oklab(*c)).collect();
        let others: Vec<bool> = (0..n).map(|i| i != active).collect();
        let (between, found) = interpolate(&lab, &neighbours(ask.positions, &others, 0.5));
        if found[active] {
            origin[active] = display(between[active]);
        }
    }
    let mut rgb = project(&origin, free, ask.radius, sample);
    if let Some(radius) = ask.radius.filter(|r| *r > 0.0 && *r < 2.0) {
        let targets: Vec<Srgb> = sample.iter().map(|c| display(*c)).collect();
        let wanted: Vec<bool> = (0..n).map(|i| free[i] && (0..3).any(|c| (targets[i][c] - origin[i][c]).abs() > 1e-6)).collect();
        if wanted.contains(&true) && rgb == origin {
            for i in (0..n).filter(|i| wanted[*i]) {
                let base = oklab(origin[i]);
                let at = |part: f64| -> Srgb { std::array::from_fn(|c| origin[i][c] + part * (targets[i][c] - origin[i][c])) };
                let (mut low, mut high) = (0.0f64, 1.0f64);
                for _ in 0..30 {
                    let mid = (low + high) / 2.0;
                    if distance(oklab(at(mid)), base) <= radius { low = mid } else { high = mid }
                }
                rgb[i] = at(low);
            }
        }
    }
    for i in 0..n {
        if distance(sample[i], oklab(ask.rgb[i])) < 1e-9 {
            rgb[i] = ask.rgb[i];
        }
    }
    rgb
}

/// A scene in the model's terms.
struct Frame {
    rgb: Vec<Srgb>,
    /// The palette before the edit in progress, when the selected stop is the one it recoloured.
    was: Option<Vec<Srgb>>,
    positions: Vec<f64>,
    style: Vec<f64>,
    pins: Vec<bool>,
    /// The pins of a one-stop request: the palette's ends too, unless one is the stop asked about,
    /// as in the requests the margins were fitted on.
    ends: Vec<bool>,
    here: Vec<bool>,
    everywhere: Vec<bool>,
    active: usize,
}

impl Frame {
    fn ask(&self) -> Ask<'_> {
        Ask { task: Task::Refine, rgb: &self.rgb, before: None, positions: &self.positions, pins: &self.pins, scope: &self.everywhere, active: Some(self.active), recent: &[], radius: Some(BUDGET), count: 1, intent: None, style: &self.style }
    }

    /// The request about the selected stop alone: a colour for a stop that has none, or another
    /// colour for one that does.
    fn stop(&self, open: bool) -> Ask<'_> {
        let task = if open { Task::Masked } else { Task::Refine };
        Ask { task, before: self.was.as_deref().filter(|_| !open), pins: &self.ends, scope: &self.here, ..self.ask() }
    }
}

/// Where the model would put a colour at the selected stop's place if the stop had none: its
/// answer as a density over OKLab. It reads the rest of the palette and not the stop's own colour,
/// so it holds still while that colour is dragged. Drawn behind a picker it is the ground a
/// suggestion stands on.
pub struct Terrain {
    /// Weight, mean and spread of each part.
    parts: Vec<(f64, Lab, Lab)>,
}

impl Terrain {
    /// The density at its highest part's centre, in the units of [`Terrain::density`]: what a
    /// colour's density is to be compared with. Zero for an empty terrain.
    #[must_use]
    pub fn peak(&self) -> f32 {
        self.parts.iter().map(|part| self.density(part.1.map(|v| v as f32))).fold(0.0, f32::max)
    }

    /// The density at an OKLab colour, up to a constant factor.
    #[must_use]
    pub fn density(&self, lab: [f32; 3]) -> f32 {
        self.parts.iter().map(|(weight, mean, sigma)| {
            let z: f64 = (0..3).map(|d| ((f64::from(lab[d]) - mean[d]) / sigma[d]).powi(2)).sum();
            weight * (-0.5 * z).exp() / (sigma[0] * sigma[1] * sigma[2])
        }).sum::<f64>() as f32
    }
}

/// Stop positions as the model reads them, on its -1..1 scale: strictly rising, so stops dragged
/// onto one spot still get suggestions. `None` when a position is not a number or out of order.
pub(crate) fn positions(stops: &[crate::spectrum::Stop]) -> Option<Vec<f64>> {
    let mut out: Vec<f64> = Vec::with_capacity(stops.len());
    for stop in stops {
        let at = 2.0 * f64::from(stop.at) - 1.0;
        let at = match out.last() {
            _ if !at.is_finite() => return None,
            Some(&prev) if at < prev => return None,
            Some(&prev) if at - prev < SAME_SPOT => prev + SAME_SPOT,
            _ => at,
        };
        out.push(at);
    }
    Some(out)
}

/// How far apart [`positions`] holds two stops that share a spot.
const SAME_SPOT: f64 = 2e-4;

impl Learned {
    fn frame(&self, scene: &Scene) -> Option<Frame> {
        let n = scene.stops.len();
        let active = scene.selected;
        let positions = positions(&scene.stops)?;
        if n < 2 || active >= n {
            return None;
        }
        let unit = |c: Rgb| [f64::from(c.r) / 255.0, f64::from(c.g) / 255.0, f64::from(c.b) / 255.0];
        let support: Vec<Vec<Lab>> = scene.library.iter().map(|palette| palette.iter().map(|c| oklab(unit(*c))).collect()).collect();
        let pins: Vec<bool> = (0..n).map(|i| scene.pinned(i)).collect();
        let edited = scene.before.as_ref().filter(|before| scene.selected_is_edited() && before.iter().zip(&scene.stops).all(|(was, now)| was.at == now.at));
        Some(Frame {
            rgb: scene.stops.iter().map(|s| unit(s.col)).collect(),
            was: edited.map(|before| before.iter().map(|s| unit(s.col)).collect()),
            positions,
            style: self.style_vector(&support),
            ends: (0..n).map(|i| i != active && (pins[i] || i == 0 || i == n - 1)).collect(),
            pins,
            here: (0..n).map(|i| i == active).collect(),
            everywhere: vec![true; n],
            active,
        })
    }

    /// The model's view of where a colour at the selected stop's place belongs. `None` when it has
    /// no say: a held stop, a palette of one.
    #[must_use]
    pub fn terrain(&self, scene: &Scene) -> Option<Terrain> {
        let frame = self.frame(scene).filter(|frame| !frame.pins[frame.active])?;
        let ask = frame.stop(true);
        let inputs = inputs(&ask, &frame.here, true);
        let mix = self.run(&inputs, ask.positions, &Condition { intent: None, style: ask.style }).swap_remove(frame.active);
        // A part narrower than a picker can show is widened to that: drawn at its true spread it
        // is a spike no pointer finds, and it would dwarf the ground around it.
        let parts = softmax(&mix.logits).into_iter().zip(mix.means.iter().zip(&mix.sigmas)).map(|(weight, (mean, sigma))| (weight, *mean, sigma.map(|s| s.max(GRAIN)))).collect();
        Some(Terrain { parts })
    }

    /// The free stops a repair would change first: the model is unsure they should stay, and
    /// would move them even with "leave it" favoured. Each comes with the colour it would rather
    /// see there.
    fn doubts(&self, ask: &Ask) -> Vec<(usize, Srgb)> {
        let n = ask.rgb.len();
        let free: Vec<bool> = (0..n).map(|i| ask.scope[i] && !ask.pins[i]).collect();
        let Some(margins) = self.repair.filter(|_| n >= 2) else { return Vec::new() };
        let inputs = inputs(ask, &free, false);
        if !inputs.free.contains(&true) {
            return Vec::new();
        }
        let mix = self.run(&inputs, ask.positions, &Condition { intent: None, style: ask.style });
        let mut sample = inputs.lab.clone();
        let mut moved = Vec::new();
        for stop in (0..n).filter(|stop| inputs.free[*stop]) {
            let leading = self.modes(&mix[stop], self.favour)[0].0;
            if leading != self.components && self.keep_probability(&mix[stop]) < margins.stop {
                sample[stop] = oklab(display(mix[stop].means[leading]));
                moved.push(stop);
            }
        }
        let rgb = legal(ask, &free, &sample, None);
        moved.into_iter().filter(|&stop| distance(oklab(rgb[stop]), inputs.lab[stop]) >= self.duplicate).map(|stop| (stop, rgb[stop])).collect()
    }
}

impl Engine for Learned {
    /// What the model has to say about `scene`:
    ///
    /// - A stop nobody has coloured yet (`scene.open`): colours it could take.
    /// - The stop the edit in progress has recoloured: colours it could be instead. A short move is
    ///   put to the model as a request made from the colour the stop had (roughly this way, about
    ///   this far), which it answers readily; a long one as the colour now tried, which it argues
    ///   with only when sure. The colour is never called settled: told that, the model never argues.
    /// - How the other stops could answer that edit, and a tidy of the stops beside it.
    /// - Its doubts, edit or no edit: each stop it would move even with "leave it" favoured, as an
    ///   offer that changes that stop alone ([`Scope::Aside`] unless the stop is the selected one).
    ///   The stop being edited is held and never doubted.
    ///
    /// Other palettes in `scene.library` set the style.
    fn offers(&self, scene: &Scene) -> Vec<Offer> {
        let Some(frame) = self.frame(scene) else { return Vec::new() };
        let (active, ask) = (frame.active, frame.ask());
        let byte = |v: f64| (v * 255.0).round().clamp(0.0, 255.0) as u8;
        let colour = |c: &Srgb| Rgb::new(byte(c[0]), byte(c[1]), byte(c[2]));
        let mut out = Vec::new();
        let mut offer = |answer: Answer, id: &'static str, title: &'static str, scope: Scope| {
            for option in answer.options.iter().filter(|_| !answer.keep) {
                let stops = scene.stops.iter().zip(&option.rgb).zip(&frame.rgb).map(|((stop, new), old)| {
                    let mut stop = *stop;
                    if scope == Scope::Stop || new != old {
                        stop.col = colour(new);
                    }
                    stop
                }).collect();
                out.push(Offer { id, title, scope, stops, interp: scene.interp, reach: false });
            }
        };
        if scene.open {
            if !frame.pins[active] {
                offer(self.choose(&Ask { count: 3, ..frame.stop(true) }), "fits", "a colour for this stop", Scope::Stop);
            }
            return out;
        }
        let held: Vec<bool> = (0..frame.rgb.len()).map(|i| frame.pins[i] || (i == active && frame.was.is_some())).collect();
        if let Some(was) = &frame.was {
            if !frame.pins[active] {
                let (from, to) = (oklab(was[active]), oklab(frame.rgb[active]));
                let answer = if distance(from, to) <= NUDGE {
                    let mut origin = frame.rgb.clone();
                    origin[active] = was[active];
                    let wanted: Lab = std::array::from_fn(|d| to[d] - from[d]);
                    self.choose(&Ask { rgb: &origin, before: None, count: 2, intent: Some(wanted), ..frame.stop(false) })
                } else {
                    self.choose(&Ask { count: 2, ..frame.stop(false) })
                };
                offer(answer, "fits", "fits this palette", Scope::Stop);
            }
            offer(self.choose(&Ask { task: Task::Follow, before: Some(was), ..ask }), "follow", "carry the change through", Scope::Palette);
            offer(self.choose(&Ask { task: Task::Repair, before: Some(was), pins: &held, active: None, recent: &[active], ..ask }), "tidy", "tidy the rest", Scope::Palette);
        }
        let recent: &[usize] = if frame.was.is_some() { &[active] } else { &[] };
        for (stop, better) in self.doubts(&Ask { task: Task::Repair, before: frame.was.as_deref(), pins: &held, active: None, recent, ..ask }) {
            let mut stops = scene.stops.clone();
            stops[stop].col = colour(&better);
            let scope = if stop == active { Scope::Stop } else { Scope::Aside };
            out.push(Offer { id: "doubt", title: "would sit better here", scope, stops, interp: scene.interp, reach: false });
        }
        out
    }
}

/// Eight running sums, so the products vectorise; the order differs from one sum by rounding at
/// the last bit, which is far inside the reference vectors' tolerance.
fn dot(a: &[f64], b: &[f64]) -> f64 {
    let n = a.len().min(b.len());
    let (a, b) = (&a[..n], &b[..n]);
    let mut acc = [0.0f64; 8];
    for (x, y) in a.chunks_exact(8).zip(b.chunks_exact(8)) {
        for k in 0..8 {
            acc[k] += x[k] * y[k];
        }
    }
    let tail: f64 = a.chunks_exact(8).remainder().iter().zip(b.chunks_exact(8).remainder()).map(|(x, y)| x * y).sum();
    ((acc[0] + acc[4]) + (acc[1] + acc[5])) + ((acc[2] + acc[6]) + (acc[3] + acc[7])) + tail
}

fn add(into: &mut [f64], from: &[f64]) {
    for (a, b) in into.iter_mut().zip(from) {
        *a += b;
    }
}

/// The tanh approximation, which is the one the model was trained with (in-place on flat slices).
fn gelu_in_place(x: &mut [f64]) {
    let k = (2.0 / std::f64::consts::PI).sqrt();
    for v in x {
        *v = 0.5 * *v * (1.0 + tanh(k * (*v + 0.044715 * v.powi(3))));
    }
}

/// The tanh approximation, which is the one the model was trained with.
fn gelu(mut x: Vec<f64>) -> Vec<f64> {
    gelu_in_place(&mut x);
    x
}

/// `tanh` as `expm1(2z) / (expm1(2z) + 2)`: within an ulp of the library's, and faster, which
/// matters at the twenty thousand a pass makes. Past |z| = 20 tanh is ±1 to the last bit.
fn tanh(z: f64) -> f64 {
    if z.abs() > 20.0 {
        return z.signum();
    }
    let e = (2.0 * z).exp_m1();
    e / (e + 2.0)
}

/// Layer normalisation: population variance, epsilon inside the root.
fn norm(x: &[f64], scale: &Linear) -> Vec<f64> {
    let mean = x.iter().sum::<f64>() / x.len() as f64;
    let spread = (x.iter().map(|v| (v - mean).powi(2)).sum::<f64>() / x.len() as f64 + 1e-5).sqrt();
    x.iter().zip(scale.weight.iter().zip(&scale.bias)).map(|(v, (w, b))| (v - mean) / spread * w + b).collect()
}

/// Layer normalisation into a flat `[rows * width]` scratch buffer (zero per-row allocations).
fn norm_flat(xs: &[f64], rows: usize, width: usize, scale: &Linear, out: &mut Vec<f64>) {
    let Some(total) = rows.checked_mul(width) else {
        out.clear();
        return;
    };
    if total == 0 || xs.len() < total || scale.weight.len() < width || scale.bias.len() < width {
        out.clear();
        return;
    }
    out.resize(total, 0.0);
    for r in 0..rows {
        let x = &xs[r * width..(r + 1) * width];
        let y = &mut out[r * width..(r + 1) * width];
        let mean = x.iter().sum::<f64>() / width as f64;
        let spread = (x.iter().map(|v| (v - mean).powi(2)).sum::<f64>() / width as f64 + 1e-5).sqrt();
        for ((dst, &v), (&w, &b)) in y.iter_mut().zip(x).zip(scale.weight.iter().zip(&scale.bias)) {
            *dst = (v - mean) / spread * w + b;
        }
    }
}

fn softmax(logits: &[f64]) -> Vec<f64> {
    let top = logits.iter().copied().fold(f64::NEG_INFINITY, f64::max);
    let weight: Vec<f64> = logits.iter().map(|l| (l - top).exp()).collect();
    let total: f64 = weight.iter().sum();
    weight.into_iter().map(|w| w / total).collect()
}

fn distance(a: Lab, b: Lab) -> f64 {
    (0..3).map(|d| (a[d] - b[d]).powi(2)).sum::<f64>().sqrt()
}

fn oklab(rgb: [f64; 3]) -> Lab {
    let [r, g, b] = rgb.map(|v| if v <= 0.04045 { v / 12.92 } else { ((v + 0.055) / 1.055).powf(2.4) });
    let l = (0.4122214708 * r + 0.5363325363 * g + 0.0514459929 * b).cbrt();
    let m = (0.2119034982 * r + 0.6806995451 * g + 0.1073969566 * b).cbrt();
    let s = (0.0883024619 * r + 0.2817188376 * g + 0.6299787005 * b).cbrt();
    [
        0.2104542553 * l + 0.793617785 * m - 0.0040720468 * s,
        1.9779984951 * l - 2.428592205 * m + 0.4505937099 * s,
        0.0259040371 * l + 0.7827717662 * m - 0.808675766 * s,
    ]
}

/// OKLab to linear sRGB, unclamped.
fn linear_rgb(lab: Lab) -> [f64; 3] {
    let l = (lab[0] + 0.3963377774 * lab[1] + 0.2158037573 * lab[2]).powi(3);
    let m = (lab[0] - 0.1055613458 * lab[1] - 0.0638541728 * lab[2]).powi(3);
    let s = (lab[0] - 0.0894841775 * lab[1] - 1.291485548 * lab[2]).powi(3);
    [
        4.0767416621 * l - 3.3077115913 * m + 0.2309699292 * s,
        -1.2684380046 * l + 2.6097574011 * m - 0.3413193965 * s,
        -0.0041960863 * l - 0.7034186147 * m + 1.707614701 * s,
    ]
}

/// The nearest displayable sRGB colour: chroma is reduced until it fits, lightness and hue kept.
/// The search is the reference's twelve three-way rounds, so both land on the same colour.
fn display(lab: Lab) -> [f64; 3] {
    let lab = [lab[0].clamp(0.0, 1.0), lab[1], lab[2]];
    let fits = |rgb: [f64; 3]| rgb.iter().all(|v| (0.0..=1.0).contains(v));
    let at = |cut: f64| linear_rgb([lab[0], lab[1] * cut, lab[2] * cut]);
    let mut rgb = linear_rgb(lab);
    if !fits(rgb) {
        let (mut low, mut high) = (0.0f64, 1.0f64);
        for _ in 0..12 {
            let mid = (low + high) / 2.0;
            let (inner, outer) = ((low + mid) / 2.0, (mid + high) / 2.0);
            if fits(at(mid)) {
                if fits(at(outer)) { low = outer } else { (low, high) = (mid, outer) }
            } else if fits(at(inner)) {
                (low, high) = (inner, mid);
            } else {
                high = inner;
            }
        }
        rgb = at(low);
    }
    rgb.map(|v| {
        let v = v.clamp(0.0, 1.0);
        (if v <= 0.0031308 { 12.92 * v } else { 1.055 * v.powf(1.0 / 2.4) - 0.055 }).clamp(0.0, 1.0)
    })
}

/// Natural-log density of an OKLab colour under a mixture.
fn log_density(mix: &Mixture, colour: Lab) -> f64 {
    let top = mix.logits.iter().copied().fold(f64::NEG_INFINITY, f64::max);
    let total = mix.logits.iter().map(|l| (l - top).exp()).sum::<f64>().ln();
    let parts: Vec<f64> = (0..mix.logits.len()).map(|c| {
        let mut part = mix.logits[c] - top - total - 1.5 * std::f64::consts::TAU.ln();
        for ((value, mean), sigma) in colour.iter().zip(&mix.means[c]).zip(&mix.sigmas[c]) {
            let z = (value - mean) / sigma;
            part -= 0.5 * z * z;
        }
        part - (mix.sigmas[c][0].ln() + mix.sigmas[c][1].ln() + mix.sigmas[c][2].ln())
    }).collect();
    let peak = parts.iter().copied().fold(f64::NEG_INFINITY, f64::max);
    peak + parts.iter().map(|p| (p - peak).exp()).sum::<f64>().ln()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::spectrum::{Interp, Stop};

    const SMALL: &[u8] = include_bytes!("../../data/colour-model.golden.lumacore");
    const SMALL_CASES: &str = include_str!("../../data/colour-model.golden.jsonl");
    const SMALL_TASTE: &[u8] = include_bytes!("../../data/colour-taste.golden.lumataste");
    const SMALL_TASTE_CASES: &str = include_str!("../../data/colour-taste.golden.jsonl");
    const SMALL_JOURNAL: &str = include_str!("../../data/colour-taste.golden-journal.json");

    /// Run every gradient request in `cases` through `model` and compare with the recorded
    /// answers. Returns, per task, (requests, answers that change something, options).
    fn check(model: &Learned, cases: &str) -> HashMap<String, [usize; 3]> {
        let mut seen: HashMap<String, [usize; 3]> = HashMap::new();
        let triple = |v: &serde_json::Value| -> [f64; 3] { std::array::from_fn(|d| v[d].as_f64().unwrap()) };
        let triples = |v: &serde_json::Value| -> Vec<[f64; 3]> { v.as_array().unwrap().iter().map(triple).collect() };
        let numbers = |v: &serde_json::Value| -> Vec<f64> { v.as_array().unwrap().iter().map(|v| v.as_f64().unwrap()).collect() };
        let flags = |v: &serde_json::Value| -> Vec<bool> { v.as_array().unwrap().iter().map(|v| v.as_bool().unwrap()).collect() };
        for line in cases.lines() {
            let case: serde_json::Value = serde_json::from_str(line).unwrap();
            let input = &case["input"];
            // stops on a line that all count: the only requests Neuron makes
            if input["geometry"]["kind"] != "ordered_gradient" || !input["weights"].is_null() {
                continue;
            }
            let id = case["id"].as_str().unwrap();
            let task = match input["task"].as_str().unwrap() {
                "masked" => Task::Masked,
                "refine" => Task::Refine,
                "follow" => Task::Follow,
                _ => Task::Repair,
            };
            let rgb = triples(&input["rgb"]);
            let before = (!input["before_rgb"].is_null()).then(|| triples(&input["before_rgb"]));
            let support: Vec<Vec<Lab>> = input["support_lab"].as_array().map(|set| set.iter().map(triples).collect()).unwrap_or_default();
            let style = model.style_vector(&support);
            // Luma's own vectors keep the style with the other checkpoints; the small set beside the input
            let recorded = if case["checkpoint"].is_null() { &case["style"] } else { &case["checkpoint"]["style"] };
            if let Some(recorded) = recorded.as_array() {
                assert!(recorded.iter().zip(&style).all(|(want, got)| (want.as_f64().unwrap() - got).abs() < 1e-9), "{id}: style");
            }
            let recent: Vec<usize> = input["recent"].as_array().unwrap().iter().map(|v| v.as_u64().unwrap() as usize).collect();
            let answer = model.answer(&Ask {
                task,
                rgb: &rgb,
                before: before.as_deref(),
                positions: &numbers(&input["positions"]),
                pins: &flags(&input["pins"]),
                scope: &flags(&input["scope"]),
                active: input["active"].as_u64().map(|v| v as usize),
                recent: &recent,
                radius: input["radius"].as_f64(),
                count: input["count"].as_u64().unwrap_or(3) as usize,
                intent: (!input["intent"].is_null()).then(|| triple(&input["intent"])),
                style: &style,
            });
            let output = &case["output"];
            let expected = output["options"].as_array().unwrap();
            assert_eq!(answer.offerable, output["offerable"].as_bool().unwrap(), "{id}: offerable");
            assert_eq!(answer.keep, output["keep"].as_bool().unwrap(), "{id}: keep");
            assert_eq!(answer.options.len(), expected.len(), "{id}: option count");
            for (got, want) in answer.options.iter().zip(expected) {
                assert!((got.score - want["score"].as_f64().unwrap()).abs() < 1e-7, "{id}: score {} vs {}", got.score, want["score"]);
                let palette = triples(&want["rgb"]);
                assert!(got.rgb.iter().zip(&palette).all(|(a, b)| (0..3).all(|d| (a[d] - b[d]).abs() < 1e-9)), "{id}: {:?} vs {palette:?}", got.rgb);
            }
            if let Some(recorded) = output["keep_probability"].as_array() {
                assert_eq!(recorded.len(), answer.keep_probability.len(), "{id}: free stops");
                assert!(recorded.iter().zip(&answer.keep_probability).all(|(want, got)| (want.as_f64().unwrap() - got).abs() < 1e-9), "{id}: keep probability");
            }
            let tally = seen.entry(input["task"].as_str().unwrap().to_string()).or_default();
            tally[0] += 1;
            tally[1] += usize::from(!answer.keep);
            tally[2] += answer.options.len();
        }
        seen
    }

    #[test]
    fn matches_the_reference_implementation() {
        let model = Learned::parse(SMALL).expect("the small bundle loads");
        let seen = check(&model, SMALL_CASES);
        for task in ["masked", "refine", "follow", "repair"] {
            let [requests, changes, options] = seen[task];
            assert!(requests >= 40 && changes >= 5 && changes < requests && options >= 10, "{task} covers both answers: {requests} requests, {changes} changes, {options} options");
        }
    }

    /// The same check for a trained bundle against the vectors Luma publishes with it. Point
    /// `NEURON_LUMA_BRIDGE` at the folder holding `<core>.lumacore` and `golden-<version>.jsonl`
    /// (`NEURON_LUMA_CORE` names the core, `core-v4.6-cal` by default).
    #[test]
    #[ignore = "needs a Luma bridge folder in NEURON_LUMA_BRIDGE"]
    fn matches_luma_vectors() {
        let folder = std::path::PathBuf::from(std::env::var_os("NEURON_LUMA_BRIDGE").expect("NEURON_LUMA_BRIDGE"));
        let core = std::env::var("NEURON_LUMA_CORE").unwrap_or_else(|_| "core-v4.6-cal".into());
        let model = Learned::parse(&std::fs::read(folder.join(format!("{core}.lumacore"))).unwrap()).unwrap();
        let started = std::time::Instant::now();
        let seen = check(&model, &std::fs::read_to_string(folder.join(format!("golden-{}.jsonl", core.trim_start_matches("core-")))).unwrap());
        println!("{}: {seen:?} in {:?}", model.name(), started.elapsed());
        assert!(seen.values().map(|tally| tally[0]).sum::<usize>() >= 30);
    }

    /// The taste head port against the small head's vectors: readings, both token groups, scores, a
    /// person's term and the decision, and a person fitted from a journal.
    #[test]
    fn the_taste_head_matches_the_reference_implementation() {
        let mut model = Learned::parse(SMALL).unwrap();
        model.attach(Taste::parse(SMALL_TASTE).unwrap()).unwrap();
        let taste = model.taste.take().unwrap();
        let (requests, offers) = taste::check::vectors(&mut model, &taste, SMALL_TASTE_CASES);
        assert!(requests >= 100 && offers >= 30 && offers < requests, "{requests} requests, {offers} offers");
        let journal: serde_json::Value = serde_json::from_str(SMALL_JOURNAL).unwrap();
        let lines: Vec<&str> = journal["journal"].as_array().unwrap().iter().map(|l| l.as_str().unwrap()).collect();
        let got = *taste.person(&lines.join("\n")).expect("the journal decides enough slates").weights();
        let want: Vec<f64> = journal["weights"].as_array().unwrap().iter().map(|v| v.as_f64().unwrap()).collect();
        assert!(got.iter().zip(&want).all(|(a, b)| (a - b).abs() < 1e-9), "{got:?} vs {want:?}");
        assert!(taste.person(&lines[..4].join("\n")).is_none(), "a person is not read from too few decided slates");
        // Records the format could not have written change nothing (as in Luma's reader).
        let junk = [
            "{not json", "[1, 2]",
            r#"{"event":"drag","active":99,"rgb":[0.1,0.1,0.1]}"#, r#"{"event":"drag","active":1,"rgb":[2.0,0,0]}"#,
            r#"{"event":"undo","palette":"x"}"#, r#"{"event":"undo","palette":[]}"#,
            r#"{"event":"suggestion_shown","slate":[[[0.1,0.1]]]}"#, r#"{"event":"suggestion_accepted","choice":0}"#,
            r#"{"event":"suggestion_shown","slate":[]}"#, r#"{"event":"suggestion_accepted","choice":5}"#,
            r#"{"event":"suggestion_shown","slate":[]}"#, r#"{"event":"suggestion_dismissed"}"#,
        ];
        let damaged: Vec<&str> = lines[..1].iter().copied().chain(junk).chain(lines[1..].iter().copied()).collect();
        let again = *taste.person(&damaged.join("\n")).expect("the damaged journal still decides enough slates").weights();
        assert!(again.iter().zip(&got).all(|(a, b)| (a - b).abs() < 1e-12), "{again:?} vs {got:?}");
    }

    /// A bundle whose arrays overlap, or whose weights are not all numbers, is refused even when its
    /// hash is right, and a head that cannot be used leaves the core working on its own slate.
    #[test]
    fn a_head_with_bad_numbers_is_refused_and_the_core_works_without_it() {
        let rehash = |mut bundle: Vec<u8>, change: &dyn Fn(&mut [u8], &mut String)| -> Vec<u8> {
            let len = u32::from_le_bytes(bundle[12..16].try_into().unwrap()) as usize;
            let start = (16 + len).div_ceil(64) * 64;
            let mut header = String::from_utf8(bundle[16..16 + len].to_vec()).unwrap();
            let old: String = Sha256::digest(&bundle[start..]).iter().map(|b| format!("{b:02x}")).collect();
            change(&mut bundle[start..], &mut header);
            let new: String = Sha256::digest(&bundle[start..]).iter().map(|b| format!("{b:02x}")).collect();
            let header = header.replace(&old, &new);
            assert_eq!(header.len(), len);
            bundle[16..16 + len].copy_from_slice(header.as_bytes());
            bundle
        };
        let nan = rehash(SMALL_TASTE.to_vec(), &|payload, _| payload[..4].copy_from_slice(&f32::NAN.to_le_bytes()));
        assert!(Taste::parse(&nan).err().is_some_and(|e| e.contains("not a number")), "a weight that is not a number");
        let overlap = rehash(SMALL_TASTE.to_vec(), &|_, header| *header = header.replacen("\"offset\":0,", "\"offset\":4,", 1));
        assert!(Taste::parse(&overlap).is_err(), "arrays that overlap");

        let folder = std::env::temp_dir().join(format!("neuron-taste-load-{}", std::process::id()));
        std::fs::create_dir_all(&folder).unwrap();
        std::fs::write(folder.join(BUNDLE), SMALL).unwrap();
        std::fs::write(folder.join(taste::BUNDLE), &nan).unwrap();
        let model = Learned::load(&folder).unwrap().expect("the core loads");
        assert!(model.taste().is_none() && !model.knows_the_person());
        assert!(model.notes().iter().any(|n| n.contains(taste::BUNDLE)), "{:?}", model.notes());
        std::fs::write(folder.join(taste::BUNDLE), SMALL_TASTE).unwrap();
        let journal: serde_json::Value = serde_json::from_str(SMALL_JOURNAL).unwrap();
        let lines: Vec<&str> = journal["journal"].as_array().unwrap().iter().map(|l| l.as_str().unwrap()).collect();
        // a journal larger than what is read: the newest part, from its first whole line, decides
        let mut text = "x".repeat(JOURNAL_TAIL as usize);
        text.push('\n');
        text.push_str(&lines.join("\n"));
        std::fs::write(folder.join(taste::JOURNAL), text).unwrap();
        let model = Learned::load(&folder).unwrap().expect("the core loads");
        let _ = std::fs::remove_dir_all(&folder);
        assert!(model.taste().is_some() && model.knows_the_person() && model.notes().is_empty(), "{:?}", model.notes());
    }

    #[test]
    fn a_taste_head_for_another_model_or_damaged_is_refused() {
        assert!(Taste::parse(SMALL_TASTE).is_ok());
        let mut damaged = SMALL_TASTE.to_vec();
        *damaged.last_mut().unwrap() ^= 1;
        assert!(Taste::parse(&damaged).is_err(), "a changed weight");
        assert!(Taste::parse(&SMALL_TASTE[..SMALL_TASTE.len() - 4]).is_err(), "a cut payload");
        assert!(Taste::parse(SMALL).is_err(), "a core bundle is not a head");
        let mut model = Learned::parse(SMALL).unwrap();
        model.weights_sha256 = "another model".into();
        assert!(model.attach(Taste::parse(SMALL_TASTE).unwrap()).is_err(), "a head trained with other core weights");
    }

    /// The taste head against the vectors Luma publishes with it: every reading, both token groups,
    /// the scores, a person's term and the decision. `NEURON_LUMA_BRIDGE` holds the core and the head
    /// (`NEURON_LUMA_TASTE` names the head, `taste-head-v7` by default, and `NEURON_LUMA_CORE` its core,
    /// `core-v4.6-cal`) with their vectors.
    #[test]
    #[ignore = "needs a Luma bridge folder in NEURON_LUMA_BRIDGE"]
    fn matches_luma_taste_vectors() {
        let folder = std::path::PathBuf::from(std::env::var_os("NEURON_LUMA_BRIDGE").expect("NEURON_LUMA_BRIDGE"));
        let head = std::env::var("NEURON_LUMA_TASTE").unwrap_or_else(|_| "taste-head-v7".into());
        let core = std::env::var("NEURON_LUMA_CORE").unwrap_or_else(|_| "core-v4.6-cal".into());
        let mut model = Learned::parse(&std::fs::read(folder.join(format!("{core}.lumacore"))).unwrap()).unwrap();
        model.attach(Taste::parse(&std::fs::read(folder.join(format!("{head}.lumataste"))).unwrap()).unwrap()).unwrap();
        let taste = model.taste.take().unwrap();
        let started = std::time::Instant::now();
        let (requests, offers) = taste::check::vectors(&mut model, &taste, &std::fs::read_to_string(folder.join(format!("golden-{head}.jsonl"))).unwrap());
        println!("{head}: {requests} requests, {offers} offers, in {:?}", started.elapsed());
        assert!(requests >= 30 && offers >= 10);
        let journal: serde_json::Value = serde_json::from_str(&std::fs::read_to_string(folder.join(format!("golden-{head}-journal.json"))).unwrap()).unwrap();
        let lines: Vec<&str> = journal["journal"].as_array().unwrap().iter().map(|l| l.as_str().unwrap()).collect();
        let person = taste.person(&lines.join("\n")).expect("the journal decides enough slates");
        let want: Vec<f64> = journal["weights"].as_array().unwrap().iter().map(|v| v.as_f64().unwrap()).collect();
        let got = person.weights();
        assert!(got.iter().zip(&want).all(|(a, b)| (a - b).abs() < 1e-9), "a person's weights from their journal: {got:?} vs {want:?}");
    }

    /// `bundle` with its header JSON changed by `change` and laid out again; the payload and its
    /// hash stay as they were.
    fn with_header(bundle: &[u8], change: &dyn Fn(&mut serde_json::Value)) -> Vec<u8> {
        let len = u32::from_le_bytes(bundle[12..16].try_into().unwrap()) as usize;
        let payload = &bundle[(16 + len).div_ceil(64) * 64..];
        let mut doc: serde_json::Value = serde_json::from_slice(&bundle[16..16 + len]).unwrap();
        change(&mut doc);
        let header = serde_json::to_vec(&doc).unwrap();
        let mut out = bundle[..12].to_vec();
        out.extend_from_slice(&(header.len() as u32).to_le_bytes());
        out.extend_from_slice(&header);
        out.resize(out.len().div_ceil(64) * 64, 0);
        out.extend_from_slice(payload);
        out
    }

    /// A spread table widens every spread of a palette by its stop count's factor, interpolated
    /// between counts and held beyond them, and leaves means and weights alone; a table that is
    /// not counts and positive numbers is refused.
    #[test]
    fn a_spread_table_widens_spreads_by_stop_count() {
        let plain = Learned::parse(SMALL).unwrap();
        let style = plain.style_vector(&[]);
        let table = serde_json::json!({"3": 2.0, "5": 1.0, "9": 1.5});
        let wide = Learned::parse(&with_header(SMALL, &|doc| doc["config"]["spread"] = table.clone())).unwrap();
        for (stops, factor) in [(2, 2.0), (3, 2.0), (4, 1.5), (5, 1.0), (7, 1.25), (9, 1.5), (12, 1.5)] {
            let rgb: Vec<[f64; 3]> = (0..stops).map(|i| [0.1 + 0.08 * i as f64, 0.5, 0.9 - 0.07 * i as f64]).collect();
            let positions: Vec<f64> = (0..stops).map(|i| 2.0 * i as f64 / (stops - 1) as f64 - 1.0).collect();
            let (pins, scope) = (vec![false; stops], vec![true; stops]);
            let ask = Ask {
                task: Task::Refine, rgb: &rgb, before: None, positions: &positions, pins: &pins, scope: &scope,
                active: Some(1), recent: &[], radius: None, count: 3, intent: None, style: &style,
            };
            let inp = inputs(&ask, &scope, false);
            let condition = Condition { intent: None, style: &style };
            for (a, b) in plain.run(&inp, &positions, &condition).iter().zip(wide.run(&inp, &positions, &condition)) {
                assert_eq!(a.logits, b.logits);
                assert_eq!(a.means, b.means);
                for (x, y) in a.sigmas.iter().flatten().zip(b.sigmas.iter().flatten()) {
                    assert!((y / x - factor).abs() < 1e-12, "{stops} stops: {y} / {x} is not {factor}");
                }
            }
        }
        for bad in [serde_json::json!({"3": 0.0}), serde_json::json!({"three": 2.0}), serde_json::json!({"0": 2.0}),
                    serde_json::json!({"3": "2"}), serde_json::json!([2.0])] {
            assert!(Learned::parse(&with_header(SMALL, &|doc| doc["config"]["spread"] = bad.clone())).is_err(), "{bad}");
        }
    }

    #[test]
    fn a_bundle_that_does_not_describe_its_payload_is_refused() {
        assert!(Learned::parse(SMALL).is_ok());
        let mut damaged = SMALL.to_vec();
        *damaged.last_mut().unwrap() ^= 1;
        assert!(Learned::parse(&damaged).is_err(), "a changed weight");
        assert!(Learned::parse(&SMALL[..SMALL.len() - 4]).is_err(), "a cut payload");
        assert!(Learned::parse(&SMALL[..40]).is_err(), "a cut header");
        let mut other = SMALL.to_vec();
        other[0] = b'X';
        assert!(Learned::parse(&other).is_err(), "another container");
        other = SMALL.to_vec();
        other[8] = 2;
        assert!(Learned::parse(&other).is_err(), "a later container version");
        assert!(Learned::parse(b"").is_err());
        assert!(Learned::load(Path::new("no-such-folder")).unwrap().is_none(), "no model is not an error");
    }

    fn scene(colours: &[(u8, u8, u8)]) -> Scene {
        let last = (colours.len() - 1).max(1) as f32;
        let stops = colours.iter().enumerate().map(|(i, c)| Stop::new(Rgb::new(c.0, c.1, c.2), i as f32 / last)).collect();
        Scene { stops, interp: Interp::Oklab, before: None, selected: 1, pins: Vec::new(), open: false, library: Vec::new() }
    }

    /// A core bundle whose numbers are bad is refused even when its hash is right, as a taste
    /// head is: the picker would otherwise go quiet with nothing saying why.
    #[test]
    fn a_core_with_bad_numbers_is_refused() {
        let rehash = |change: &dyn Fn(&mut [u8], &mut String)| -> Vec<u8> {
            let mut bundle = SMALL.to_vec();
            let len = u32::from_le_bytes(bundle[12..16].try_into().unwrap()) as usize;
            let start = (16 + len).div_ceil(64) * 64;
            let mut header = String::from_utf8(bundle[16..16 + len].to_vec()).unwrap();
            let old: String = Sha256::digest(&bundle[start..]).iter().map(|b| format!("{b:02x}")).collect();
            change(&mut bundle[start..], &mut header);
            let new: String = Sha256::digest(&bundle[start..]).iter().map(|b| format!("{b:02x}")).collect();
            let header = header.replace(&old, &new);
            assert_eq!(header.len(), len);
            bundle[16..16 + len].copy_from_slice(header.as_bytes());
            bundle
        };
        assert!(Learned::parse(&rehash(&|_, _| {})).is_ok(), "rehashing alone changes nothing");
        for (what, bad) in [
            ("a weight that is not a number", rehash(&|payload, _| payload[..4].copy_from_slice(&f32::NAN.to_le_bytes()))),
            ("an infinite weight", rehash(&|payload, _| payload[4..8].copy_from_slice(&f32::INFINITY.to_le_bytes()))),
            ("arrays that overlap", rehash(&|_, header| *header = header.replacen("\"offset\":0,", "\"offset\":4,", 1))),
            ("a spread of zero", rehash(&|_, header| *header = header.replacen("\"sigma\":[0.008,", "\"sigma\":[0.000,", 1))),
            ("a shape entry that is not a size", rehash(&|_, header| *header = header.replacen("\"shape\":[16]", "\"shape\":[-1]", 1))),
        ] {
            assert!(Learned::parse(&bad).is_err(), "{what}");
        }
    }

    /// Stops dragged onto one spot are read a hair apart and still get colours; a position that
    /// is not a number gets none.
    #[test]
    fn stops_on_one_spot_are_read_apart_and_a_position_that_is_not_a_number_is_not() {
        let model = Learned::parse(SMALL).unwrap();
        let stop = |c: (u8, u8, u8), at: f32| Stop::new(Rgb::new(c.0, c.1, c.2), at);
        let mut stops = vec![stop((12, 45, 34), 0.0), stop((200, 40, 190), 0.5), stop((67, 190, 116), 0.5), stop((206, 229, 128), 1.0)];
        let read = positions(&stops).unwrap();
        assert!(read.windows(2).all(|pair| pair[1] > pair[0]), "{read:?}");
        assert!(!model.fill(&stops, 2, &[]).is_empty(), "two stops on one spot");
        stops[1].at = f32::NAN;
        assert!(positions(&stops).is_none() && model.fill(&stops, 2, &[]).is_empty());
        stops[1].at = 0.9;
        assert!(positions(&stops).is_none(), "out of order");
    }

    #[test]
    fn the_engine_speaks_only_about_an_edit_or_a_new_stop() {
        let model = Learned::parse(SMALL).unwrap();
        let mut s = scene(&[(12, 45, 34), (200, 40, 190), (67, 190, 116), (206, 229, 128)]);
        assert!(model.offers(&s).iter().all(|offer| offer.id == "doubt"), "a resting palette draws doubts at most");
        s.before = Some(s.stops.clone());
        assert!(model.offers(&s).iter().all(|offer| offer.id == "doubt"), "an edit that has not touched the selected stop");
        s.stops.truncate(1);
        s.before.as_mut().unwrap().truncate(1);
        s.selected = 0;
        s.open = true;
        assert!(model.offers(&s).is_empty(), "a palette of one");
    }

    #[test]
    fn the_builtin_model_is_luma_t_with_its_taste_head() {
        let model = Learned::builtin();
        assert_eq!(model.name(), "core-v4.6-cal");
        assert_eq!(model.taste().map(Taste::name), Some("taste-head-v7"));
        assert!(model.answers_alone(), "its taste head's keep is the answer");
        assert_eq!(model.learning(), Some(Learning { decided: 0, needed: 3, known: false }));
        assert!(!Learned::parse(SMALL).unwrap().answers_alone(), "a core alone leaves room for the rules");
    }

    /// A models folder: its bundle when one is there, else Luma-T, and the person's taste read
    /// again from the journal as it grows.
    #[test]
    fn a_models_folder_picks_the_model_and_its_journal_teaches_it() {
        let folder = std::env::temp_dir().join(format!("neuron-colour-open-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&folder);
        std::fs::create_dir_all(&folder).unwrap();
        let model = Learned::open(&folder);
        assert!(model.name() == "core-v4.6-cal" && model.notes().is_empty(), "{:?}", model.notes());
        let journal: serde_json::Value = serde_json::from_str(SMALL_JOURNAL).unwrap();
        let lines: Vec<&str> = journal["journal"].as_array().unwrap().iter().map(|l| l.as_str().unwrap()).collect();
        std::fs::write(folder.join(taste::JOURNAL), lines[..4].join("\n")).unwrap();
        model.relearn(&folder).unwrap();
        let early = model.learning().unwrap();
        assert!(!early.known && early.decided < early.needed, "{early:?}");
        std::fs::write(folder.join(taste::JOURNAL), lines.join("\n")).unwrap();
        model.relearn(&folder).unwrap();
        assert!(model.knows_the_person() && model.learning().unwrap().decided >= 3);
        model.forget();
        assert!(!model.knows_the_person() && model.learning().unwrap().decided == 0);
        // a bundle in the folder is used instead, with no head unless one sits beside it
        std::fs::write(folder.join(BUNDLE), SMALL).unwrap();
        let mine = Learned::open(&folder);
        assert!(mine.name() != "core-v4.6-cal" && mine.taste().is_none() && mine.notes().is_empty());
        // one that cannot be read is passed over, and says so
        std::fs::write(folder.join(BUNDLE), &SMALL[..100]).unwrap();
        let fallback = Learned::open(&folder);
        let _ = std::fs::remove_dir_all(&folder);
        assert_eq!(fallback.name(), "core-v4.6-cal");
        assert!(fallback.knows_the_person(), "the journal still teaches the built-in model");
        assert!(fallback.notes().iter().any(|n| n.contains("built-in")), "{:?}", fallback.notes());
    }

    /// How long Luma-T takes over a whole answer to an edit (fits, follow, tidy, doubts) and a new
    /// stop, by palette size. Release builds only; the picker asks off the UI thread.
    #[test]
    #[ignore = "a timing, for release builds"]
    fn luma_t_answers_an_edit_in_a_moment() {
        let model = Learned::builtin();
        for n in [4usize, 6, 9, 12] {
            let base: Vec<(u8, u8, u8)> = (0..n).map(|i| {
                let t = i as f32 / (n - 1) as f32;
                ((20.0 + 200.0 * t) as u8, (40.0 + 150.0 * t) as u8, (120.0 - 80.0 * t) as u8)
            }).collect();
            let mut s = scene(&base);
            s.before = Some(s.stops.clone());
            s.selected = n / 2;
            s.stops[n / 2].col = Rgb::new(200, 60, 160);
            // the best of several, so a busy machine measures the model rather than itself
            let best = |s: &Scene| (0..7).map(|_| {
                let started = std::time::Instant::now();
                let offers = model.offers(s);
                (started.elapsed(), offers.len())
            }).min().unwrap();
            let (edit, offers) = best(&s);
            s.open = true;
            let (open, _) = best(&s);
            println!("{n} stops: an edit {edit:?} ({offers} offers), a new stop {open:?}");
            assert!(edit < std::time::Duration::from_millis(600), "{n} stops took {edit:?}");
        }
    }

    /// Every offer the engine makes over a spread of edits keeps to what its kind may touch.
    #[test]
    fn each_kind_of_offer_changes_only_what_it_may() {
        let mut tasted = Learned::parse(SMALL).unwrap();
        tasted.attach(Taste::parse(SMALL_TASTE).unwrap()).unwrap();
        for model in [Learned::parse(SMALL).unwrap(), tasted] {
            offers_keep_to_their_scope(&model);
        }
    }

    fn offers_keep_to_their_scope(model: &Learned) {
        let base = [(12, 45, 34), (60, 120, 80), (67, 190, 116), (150, 210, 120), (206, 229, 128)];
        let mut kinds: HashMap<&str, usize> = HashMap::new();
        for (edited, colour) in [(1, (200, 40, 190)), (2, (70, 180, 120)), (3, (20, 20, 160)), (0, (240, 240, 240)), (2, (255, 0, 0)), (4, (90, 60, 30))] {
            for pin in [None, Some(2usize)] {
                let mut s = scene(&base);
                s.before = Some(s.stops.clone());
                s.selected = edited;
                s.stops[edited].col = Rgb::new(colour.0, colour.1, colour.2);
                s.pins = (0..5).map(|i| Some(i) == pin).collect();
                s.library = vec![vec![Rgb::new(250, 120, 20), Rgb::new(20, 60, 200)]];
                for offer in model.offers(&s) {
                    *kinds.entry(offer.id).or_default() += 1;
                    assert_eq!(offer.stops.len(), 5);
                    let changed: Vec<usize> = (0..5).filter(|&i| offer.stops[i].col != s.stops[i].col).collect();
                    assert!(changed.iter().all(|i| Some(*i) != pin), "{}: a pinned stop moved", offer.id);
                    match offer.scope {
                        Scope::Stop => assert!(changed.iter().all(|i| *i == edited), "{}: {changed:?}", offer.id),
                        Scope::Palette => assert!(!changed.contains(&edited), "{}: the edited stop moved", offer.id),
                        Scope::Aside => assert!(changed.len() == 1 && changed[0] != edited, "{}: {changed:?}", offer.id),
                    }
                }
                let terrain = model.terrain(&s);
                assert_eq!(terrain.is_some(), pin != Some(edited), "a terrain for a free stop, none for a held one");
                if let Some(terrain) = terrain {
                    let here = oklab([f64::from(s.stops[edited].col.r) / 255.0, f64::from(s.stops[edited].col.g) / 255.0, f64::from(s.stops[edited].col.b) / 255.0]).map(|v| v as f32);
                    assert!(terrain.density(here).is_finite() && terrain.density(here) >= 0.0);
                    assert!(terrain.peak() > 0.0 && terrain.peak().is_finite());
                    s.stops[edited].col = Rgb::new(1, 2, 3);
                    let moved = model.terrain(&s).unwrap();
                    assert_eq!(moved.density(here), terrain.density(here), "the stop's own colour does not shape its terrain");
                    s.stops[edited].col = Rgb::new(colour.0, colour.1, colour.2);
                }
                // a resting palette: only doubts, one stop each, never a held one
                s.before = None;
                for offer in model.offers(&s) {
                    *kinds.entry(offer.id).or_default() += 1;
                    let changed: Vec<usize> = (0..5).filter(|&i| offer.stops[i].col != s.stops[i].col).collect();
                    assert!(offer.id == "doubt" && changed.len() == 1 && Some(changed[0]) != pin, "{}: {changed:?}", offer.id);
                    assert_eq!(offer.scope == Scope::Stop, changed[0] == edited);
                }
                s.open = true;
                for offer in model.offers(&s) {
                    *kinds.entry("new").or_default() += 1;
                    assert!(offer.scope == Scope::Stop && (0..5).all(|i| i == edited || offer.stops[i] == s.stops[i]), "only the new stop changes");
                }
            }
        }
        let seen = |kind: &str| kinds.get(kind).copied().unwrap_or(0);
        assert!(seen("fits") > 0 && seen("new") > 0 && seen("follow") + seen("tidy") > 0, "the spread reaches every scope: {kinds:?}");

    }

    #[test]
    fn a_suggestion_stays_inside_the_edit_budget() {
        let current = [[0.2, 0.5, 0.3], [0.9, 0.9, 0.2]];
        let free = [true, false];
        for target in [[1.0, 0.0, 0.0], [0.0, 0.0, 1.0], [1.0, 1.0, 1.0], [0.21, 0.5, 0.3]] {
            let got = project(&current, &free, Some(BUDGET), &[oklab(target), oklab([0.0, 0.0, 0.0])]);
            assert!(distance(oklab(got[0]), oklab(current[0])) <= BUDGET + 1e-9, "{target:?} -> {got:?}");
            assert!(got[0].iter().all(|v| (0.0..=1.0).contains(v)));
            assert_eq!(got[1], current[1], "a stop that is not free stays");
        }
        let near = project(&current, &free, Some(BUDGET), &[oklab([0.21, 0.5, 0.3]), oklab(current[1])]);
        assert!((0..3).all(|d| (near[0][d] - [0.21, 0.5, 0.3][d]).abs() < 1e-6), "a near colour is not moved: {near:?}");
        assert_eq!(project(&current, &free, Some(0.0), &[oklab([1.0, 0.0, 0.0]), oklab(current[1])]), current.to_vec());
    }
}
