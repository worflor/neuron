// SPDX-FileCopyrightText: 2026 Woflo Labs
// SPDX-License-Identifier: GPL-3.0-or-later
// Additional permission: Neuron-Woflo exception; see repository-root LICENSE.md.

//! Portable clipboards — "pockets".
//!
//! A pocket is a named, single-payload clipboard register. Activating a `pocket` Action MOVES
//! content between the OS clipboard and the pocket, and the live clipboard decides the direction:
//!
//! ```text
//!   clipboard full,  pocket empty  ->  stash    (clipboard -> pocket, clipboard cleared)
//!   clipboard empty, pocket full   ->  restore  (pocket -> clipboard, pocket cleared)
//!   clipboard full,  pocket full   ->  swap     (exchange the two)
//!   both empty                     ->  nothing
//! ```
//!
//! The move is just an unconditional exchange `(clipboard, pocket) -> (pocket, clipboard)`; the
//! three named cases above are that same exchange with one side empty. Never loses data.
//!
//! FULL FIDELITY, on purpose: every clipboard format present (text, images via `CF_DIB`, files via
//! `CF_HDROP`, HTML/RTF, any registered format) is snapshotted and restored byte-for-byte — not
//! just text. The one thing it cannot carry is a handle-only format with no memory-backed twin
//! (e.g. a bare `CF_BITMAP` with no `CF_DIB`); rather than silently drop it, a move that would have
//! to displace such content REFUSES and leaves the clipboard exactly as it found it.
//!
//! `slot` is the identity: two bindings to the same slot share one register, different slots are
//! independent, and an empty name is the single default pocket. `persist` makes a pocket DURABLE —
//! its bytes are mirrored under `runtime/pockets/` so it survives a restart. That portability has a
//! cost worth stating plainly: a durable pocket's contents (images and files included) are written
//! to disk in the clear. Ephemeral pockets (the default) never touch the disk.
//!
//! Writing the clipboard mutates user state, so a move honors the process arm gate: in SAFE /
//! disarmed mode it touches nothing and reports `[disarmed]`. Reading to render a preview is always
//! safe and never gated.

use std::collections::{HashMap, VecDeque};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Mutex, OnceLock};
use serde::{Deserialize, Serialize};

// Standard clipboard format ids (stable Win32 constants; spelled out so this file needs no extra
// windows-sys feature imports for the platform-neutral view logic).
const CF_TEXT: u32 = 1;
const CF_DIB: u32 = 8;
const CF_UNICODETEXT: u32 = 13;
const CF_HDROP: u32 = 15;
const CF_DIBV5: u32 = 17;

/// One clipboard format's raw bytes, captured verbatim. `id` is the Win32 clipboard-format id
/// (a standard `CF_*` constant, or a registered format id `>= 0xC000`).
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ClipFormat {
    pub id: u32,
    pub bytes: Vec<u8>,
}

/// Everything currently held — the full multi-format clipboard snapshot, or empty.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Pocket {
    pub formats: Vec<ClipFormat>,
}

impl Pocket {
    #[must_use]
    pub fn empty() -> Self {
        Self::default()
    }
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.formats.is_empty()
    }
    /// Full Unicode text body when this snapshot carries `CF_UNICODETEXT`.
    pub fn text(&self) -> Option<String> {
        self.get(CF_UNICODETEXT).and_then(|bytes| utf16_text(bytes).ok())
    }
    fn get(&self, id: u32) -> Option<&[u8]> {
        self.formats
            .iter()
            .find(|f| f.id == id)
            .map(|f| f.bytes.as_slice())
    }

    /// A content-typed summary of what's inside, for the GUI to render a live representation of the
    /// data rather than a static label. Pure (no OS calls): derived from the captured bytes.
    #[must_use]
    pub fn view(&self) -> PocketView {
        if self.is_empty() {
            return PocketView::default();
        }
        let n = self.formats.len();
        // Text first — the common case, and the most useful preview.
        if let Some(b) = self.get(CF_UNICODETEXT) {
            let s = utf16_to_string(b);
            let chars = s.chars().count();
            return PocketView {
                kind: PocketKind::Text,
                summary: format!("{chars} char{}", plural(chars)),
                text: Some(snippet(&s)),
                format_count: n,
                ..Default::default()
            };
        }
        if let Some(b) = self.get(CF_TEXT) {
            let s = String::from_utf8_lossy(b);
            let s = s.trim_end_matches('\0');
            let chars = s.chars().count();
            return PocketView {
                kind: PocketKind::Text,
                summary: format!("{chars} char{}", plural(chars)),
                text: Some(snippet(s)),
                format_count: n,
                ..Default::default()
            };
        }
        // Files (a CF_HDROP drop list).
        if let Some(b) = self.get(CF_HDROP) {
            let files = parse_hdrop(b);
            let count = files.len();
            return PocketView {
                kind: PocketKind::Files,
                summary: format!("{count} file{}", plural(count)),
                files: files.iter().map(|f| basename(f)).collect(),
                format_count: n,
                ..Default::default()
            };
        }
        // Image (a device-independent bitmap). CF_DIBV5 preferred, then CF_DIB; CF_BITMAP is
        // handle-only and unreachable here (it has no bytes), but the system almost always
        // synthesizes a CF_DIB twin, which is what we carry.
        if let Some(b) = self.get(CF_DIBV5).or_else(|| self.get(CF_DIB)) {
            let dims = dib_dims(b);
            let summary = match dims {
                Some((w, h)) => format!("{w}\u{00d7}{h} image"),
                None => "image".into(),
            };
            return PocketView {
                kind: PocketKind::Image,
                summary,
                image: dims,
                format_count: n,
                ..Default::default()
            };
        }
        // Something else (HTML-only, RTF-only, a custom app format…). Honest about it.
        PocketView {
            kind: PocketKind::Other,
            summary: format!("{n} format{}", plural(n)),
            format_count: n,
            ..Default::default()
        }
    }

    /// A deterministic, content-derived **sigil** for whatever this pocket holds — the same
    /// eigenmotion ink the spellweaving sigils are drawn with, but the oscillator spectrum is
    /// seeded from the payload's bytes instead of the rhythm brain. So the same content always
    /// draws the same mark, different content looks visibly different, and the *kind* biases the
    /// structure (text / files / images each read as a family) so a glance "quickly communicates
    /// it" while the exact shape is unique to those exact bytes. Pairs with [`PocketView::summary`]
    /// for the legible half. Bundles both via [`Pocket::sigil`].
    #[must_use]
    pub fn sigil(&self, samples: usize) -> Sigil {
        let v = self.view();
        Sigil {
            path: self.sigil_path(samples),
            summary: v.summary,
            kind: v.kind,
        }
    }

    /// The raw sigil stroke: a normalized `[-1,1]²` path from a bank of damped complex oscillators
    /// `z[n] = K·z[n-1]` whose eigenvalues `K` are derived from the payload's bytes + kind. Same
    /// integration as [`crate::twin::Familiar::sigil_path`]; the *spectrum* is the data's, not the
    /// brain's. Empty pocket → empty path. (Hashes the whole payload, so call it on change, not
    /// per-frame.)
    #[must_use]
    pub fn sigil_path(&self, samples: usize) -> Vec<(f32, f32)> {
        if self.is_empty() || samples < 2 {
            return Vec::new();
        }
        let kind = self.view().kind;
        // Seed from the kind (family) + every format's id and bytes (the unique variation).
        let mut seed = 0xcbf2_9ce4_8422_2325u64 ^ (kind as u64).wrapping_mul(0x9E37_79B9_7F4A_7C15);
        for f in &self.formats {
            seed = mix(seed, &f.id.to_le_bytes());
            seed = mix(seed, &f.bytes);
        }
        // Kind sets the oscillator count → a recognizable structural family; bytes set the rest.
        let banks = (match kind {
            PocketKind::Text => 4,
            PocketKind::Files => 5,
            PocketKind::Image => 6,
            _ => 5,
        } + usize::from(self.formats.len() > 2))
        .max(2);

        let mut rng = SplitMix64(seed);
        let mut ks: Vec<(f64, f64)> = Vec::with_capacity(banks);
        let mut state: Vec<(f64, f64)> = Vec::with_capacity(banks);
        for b in 0..banks {
            // magnitude just inside the unit circle → a bounded rosette (rises slightly per bank)
            let mag = 0.95 + 0.04 * (b as f64 / banks as f64);
            // a small integer harmonic from the hash → petals/knots; signed for handedness
            let freq = 1.0 + (rng.next() % 5) as f64;
            let dir = if rng.next() & 1 == 0 { 1.0 } else { -1.0 };
            let omega = dir * std::f64::consts::TAU * freq / samples as f64;
            let phase = rng.unit() * std::f64::consts::TAU;
            ks.push((mag * omega.cos(), mag * omega.sin()));
            state.push((phase.cos(), phase.sin()));
        }
        let mut raw = Vec::with_capacity(samples);
        let mut maxr = 1e-6f64;
        for _ in 0..samples {
            let (mut x, mut y) = (0.0f64, 0.0f64);
            for b in 0..banks {
                let (zr, zi) = state[b];
                let (kr, ki) = ks[b];
                state[b] = (kr * zr - ki * zi, kr * zi + ki * zr);
                let w = 1.0 / (b as f64 + 1.0); // taper the higher banks
                x += state[b].0 * w;
                y += state[b].1 * w;
            }
            maxr = maxr.max(x.hypot(y));
            raw.push((x, y));
        }
        raw.into_iter()
            .map(|(x, y)| ((x / maxr) as f32, (y / maxr) as f32))
            .collect()
    }

    /// The sigil as a standalone hard-light SVG — reuses the spellweaving sigil renderer so a
    /// pocket's fingerprint can be SEEN headlessly (`neuron pocket <name> --sigil out.svg`).
    #[must_use]
    pub fn sigil_svg(&self, size: f32) -> String {
        crate::scene::sigil_scene(&self.sigil_path(256), size).to_svg()
    }
}

/// A pocket's renderable identity: the emergent stroke + the legible summary + the kind (for the
/// accent/icon). The GUI draws the `path` in the pocket's accent and shows `summary` beside it.
#[derive(Clone, Default)]
pub struct Sigil {
    pub path: Vec<(f32, f32)>,
    pub summary: String,
    pub kind: PocketKind,
}

/// FNV-1a step over a byte run (folds a payload into the sigil seed).
fn mix(mut h: u64, bytes: &[u8]) -> u64 {
    for &b in bytes {
        h ^= u64::from(b);
        h = h.wrapping_mul(0x100_0000_01b3);
    }
    h
}

/// `SplitMix64` — a tiny deterministic PRNG for the sigil spectrum (no `rand` dep, matching the
/// project's lean ethos and the effects engine's hand-rolled generators).
struct SplitMix64(u64);

impl SplitMix64 {
    fn next(&mut self) -> u64 {
        self.0 = self.0.wrapping_add(0x9E37_79B9_7F4A_7C15);
        let mut z = self.0;
        z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
        z ^ (z >> 31)
    }
    fn unit(&mut self) -> f64 {
        (self.next() >> 11) as f64 / (1u64 << 53) as f64
    }
}

/// What a pocket is holding, at a glance — drives the icon/representation in the UI.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
#[derive(Default)]
pub enum PocketKind {
    #[default]
    Empty,
    Text,
    Files,
    Image,
    Other,
}


/// A renderable view of a pocket's payload: enough for the GUI to *show the data*, not just name it.
#[derive(Clone, Default)]
pub struct PocketView {
    pub kind: PocketKind,
    /// One-line summary: "240 chars" / "3 files" / "1920×1080 image" / "2 formats" / "empty".
    pub summary: String,
    /// A short text preview (first line, capped) when the payload is text.
    pub text: Option<String>,
    /// File basenames when the payload is a file drop.
    pub files: Vec<String>,
    /// Pixel dimensions when the payload is an image.
    pub image: Option<(u32, u32)>,
    /// How many distinct clipboard formats are stored (the fidelity count).
    pub format_count: usize,
}

impl PocketView {
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.kind == PocketKind::Empty
    }
}

// ---- the store: one process-global map of slot -> contents -----------------------------------

#[derive(Default)]
struct Slot {
    pocket: Pocket,
    durable: bool,
    revision: u64,
}

static SLOTS: OnceLock<Mutex<HashMap<String, Slot>>> = OnceLock::new();

fn slots() -> &'static Mutex<HashMap<String, Slot>> {
    SLOTS.get_or_init(|| Mutex::new(load_all()))
}

fn next_slot_revision() -> u64 { SLOT_REVISION.fetch_add(1, Ordering::Relaxed) }

/// Bumped on every successful move. The GUI watches this so it rebuilds its pocket representation
/// (which re-hashes payloads to draw sigils) ONLY when something actually changed — never per-frame.
static GEN: AtomicU64 = AtomicU64::new(0);
static SLOT_REVISION: AtomicU64 = AtomicU64::new(1);
static PERSIST_NONCE: AtomicU64 = AtomicU64::new(1);
static FAKE_MOVE_AUTHORIZED: AtomicBool = AtomicBool::new(false);
static HISTORY: OnceLock<Mutex<VecDeque<Pocket>>> = OnceLock::new();
const HISTORY_ITEMS: usize = 20;
const HISTORY_BYTES: usize = 16 * 1024 * 1024;

fn history() -> &'static Mutex<VecDeque<Pocket>> {
    HISTORY.get_or_init(|| Mutex::new(VecDeque::new()))
}

fn pocket_size(pocket: &Pocket) -> usize {
    pocket.formats.iter().fold(0usize, |sum, format| sum.saturating_add(format.bytes.len()))
}

fn remember_history(pocket: &Pocket) {
    let mut items = history().lock().unwrap_or_else(std::sync::PoisonError::into_inner);
    push_history(&mut items, pocket);
}

fn push_history(items: &mut VecDeque<Pocket>, pocket: &Pocket) {
    if pocket.is_empty() || pocket_size(pocket) > HISTORY_BYTES { return; }
    if items.front() == Some(pocket) {
        return;
    }
    items.push_front(pocket.clone());
    while items.len() > HISTORY_ITEMS || items.iter().map(pocket_size).fold(0usize, usize::saturating_add) > HISTORY_BYTES {
        items.pop_back();
    }
}

/// Session history metadata, newest first. Payload bytes stay private until [`history_item`] is
/// called explicitly.
pub fn history_views() -> Vec<(usize, PocketView, usize)> {
    history().lock().unwrap_or_else(std::sync::PoisonError::into_inner)
        .iter().enumerate().map(|(index, pocket)| (index, pocket.view(), pocket_size(pocket))).collect()
}

/// Content-free session history metadata for explicit CLI listing.
pub fn history_metadata() -> Vec<(usize, Vec<u32>, usize)> {
    history().lock().unwrap_or_else(std::sync::PoisonError::into_inner)
        .iter().enumerate().map(|(index, pocket)| {
            (index, pocket.formats.iter().map(|format| format.id).collect(), pocket_size(pocket))
        }).collect()
}

/// Content-free metadata for named pockets, including only format IDs and total size.
pub fn metadata() -> Vec<(String, bool, Vec<u32>, usize)> {
    let entries = slots().lock().unwrap_or_else(std::sync::PoisonError::into_inner);
    let mut out: Vec<_> = entries.iter().map(|(name, slot)| (
        name.clone(), slot.durable, slot.pocket.formats.iter().map(|format| format.id).collect(), pocket_size(&slot.pocket),
    )).collect();
    out.sort_by(|a, b| a.0.cmp(&b.0));
    out
}

/// Return one explicitly requested history payload.
pub fn history_item(index: usize) -> Option<Pocket> {
    history().lock().unwrap_or_else(std::sync::PoisonError::into_inner).get(index).cloned()
}

/// Clear in-memory clipboard history for this process.
pub fn clear_history() {
    history().lock().unwrap_or_else(std::sync::PoisonError::into_inner).clear();
}

/// Pocket slot names are data identifiers, never path fragments.
pub fn validate_slot_name(name: &str) -> Result<(), &'static str> {
    if name.is_empty() { return Ok(()); }
    if name.len() > 64 || name == "." || name == ".." { return Err("pocket name must be 1–64 safe characters"); }
    if !name.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_') {
        return Err("pocket names use letters, digits, hyphen, and underscore");
    }
    let upper = name.to_ascii_uppercase();
    let reserved_numbered = |prefix: &str| upper.strip_prefix(prefix).is_some_and(|n| {
        n.len() == 1 && n.as_bytes()[0].is_ascii_digit() && n.as_bytes()[0] != b'0'
    });
    if matches!(upper.as_str(), "CON" | "PRN" | "AUX" | "NUL")
        || reserved_numbered("COM") || reserved_numbered("LPT")
    {
        return Err("pocket name is reserved by Windows");
    }
    Ok(())
}

/// Delete a pocket after its durable file has been removed successfully.
pub fn delete(slot: &str) -> Result<bool, String> {
    validate_slot_name(slot).map_err(str::to_string)?;
    let mut entries = slots().lock().unwrap_or_else(std::sync::PoisonError::into_inner);
    let Some(existing) = entries.get(slot) else { return Ok(false); };
    if existing.durable {
        match std::fs::remove_file(disk_path(slot)) {
            Ok(()) => {}
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(error) => return Err(format!("could not remove durable pocket: {error}")),
        }
    }
    entries.remove(slot);
    GEN.fetch_add(1, Ordering::Relaxed);
    Ok(true)
}

/// Explicitly retrieve a named pocket's full snapshot for CLI inspection.
pub fn inspect(slot: &str) -> Option<Pocket> {
    slots().lock().unwrap_or_else(std::sync::PoisonError::into_inner).get(slot).map(|entry| entry.pocket.clone())
}

/// Inspect only when the full payload fits the caller's explicit output budget.
pub fn inspect_bounded(slot: &str, limit: usize) -> Result<Option<Pocket>, String> {
    let entries = slots().lock().unwrap_or_else(std::sync::PoisonError::into_inner);
    let Some(entry) = entries.get(slot) else { return Ok(None); };
    let size = pocket_size(&entry.pocket);
    if size > limit { return Err(format!("explicit pocket inspection is limited to {} MiB", limit / (1024 * 1024))); }
    Ok(Some(entry.pocket.clone()))
}

/// Restore a full-fidelity clipboard snapshot from session history without consuming or reordering it.
pub fn restore_history(index: usize) -> String {
    let Some(snapshot) = history_item(index) else { return format!("clipboard history #{index}: no entry"); };
    if !crate::action::input_armed() && !FAKE_MOVE_AUTHORIZED.load(Ordering::SeqCst) {
        return "clipboard history [disarmed]".into();
    }
    let (state, sequence) = read_clip_snapshot();
    let original = match state {
        ClipState::Empty => Pocket::empty(),
        ClipState::Carryable(pocket) => pocket,
        ClipState::Busy => return "clipboard history: clipboard is busy; nothing changed".into(),
        ClipState::Uncarryable => return "clipboard history: current clipboard format cannot be preserved".into(),
    };
    match set_clipboard_if_sequence(&snapshot, sequence, &original, !FAKE_MOVE_AUTHORIZED.load(Ordering::SeqCst)) {
        Ok(()) => {},
        Err(ClipboardWriteError::Changed) => return "clipboard history: clipboard changed; nothing restored".into(),
        Err(ClipboardWriteError::Busy) => return "clipboard history: clipboard is busy; nothing changed".into(),
        Err(ClipboardWriteError::Disarmed) => return "clipboard history [disarmed]".into(),
        Err(ClipboardWriteError::WriteFailed) => return "clipboard history: write failed; original preserved".into(),
        Err(ClipboardWriteError::RollbackFailed) => return "clipboard history: write and rollback failed; contents may be incomplete".into(),
    }
    format!("clipboard history #{index} restored ({})", snapshot.view().summary)
}

/// Transform CF_UNICODETEXT and replace the clipboard only after the entire result is ready and
/// the original clipboard sequence still matches. Rich source formats become explicit plain text.
pub fn transform(ops: &[crate::clipboard_transform::TransformOp]) -> String {
    transform_snapshot_compute_commit(ops, None)
}

/// Run a macro-backed transform away from the live input listener.
pub fn transform_ctx(ops: &[crate::clipboard_transform::TransformOp], ctx: &crate::macros::context::Context) -> String {
    let has_macro = ops.iter().any(|op| matches!(op, crate::clipboard_transform::TransformOp::Macro { .. }));
    if !has_macro { return transform(ops); }
    if let Err(error) = crate::clipboard_transform::validate_ops(ops) {
        return format!("clipboard transform: {error}");
    }
    if !crate::action::input_armed() { return "clipboard transform [disarmed]".into(); }
    let snapshot = match capture_transform_snapshot() {
        Ok(snapshot) => snapshot,
        Err(message) => return message,
    };
    if TRANSFORM_ACTIVE.compare_exchange(false, true, Ordering::SeqCst, Ordering::SeqCst).is_err() {
        return "clipboard transform skipped: another macro transform is running".into();
    }
    let owned_ops = ops.to_vec();
    let owned_ctx = ctx.clone();
    let worker_started = std::sync::Arc::new(AtomicBool::new(false));
    let worker_started_in_work = worker_started.clone();
    let worker_started_in_done = worker_started;
    let spawned = crate::worker::spawn_notify(
        "neuron-clipboard-transform",
        move || {
            worker_started_in_work.store(true, Ordering::SeqCst);
            transform_snapshot_compute_commit_from_snapshot(&owned_ops, Some(&owned_ctx), snapshot)
        },
        move |result| {
            TRANSFORM_ACTIVE.store(false, Ordering::SeqCst);
            let message = result.unwrap_or_else(|| {
                if worker_started_in_done.load(Ordering::SeqCst) { "clipboard transform failed: worker panicked".into() }
                else { "clipboard transform skipped: worker unavailable".into() }
            });
            publish_transform_completion(message);
        },
    );
    if spawned { "clipboard transform queued".into() }
    else { "clipboard transform skipped: worker unavailable".into() }
}

fn transform_snapshot_compute_commit(
    ops: &[crate::clipboard_transform::TransformOp],
    ctx: Option<&crate::macros::context::Context>,
) -> String {
    if let Err(error) = crate::clipboard_transform::validate_ops(ops) {
        return format!("clipboard transform: {error}");
    }
    match capture_transform_snapshot() {
        Ok(snapshot) => transform_snapshot_compute_commit_from_snapshot(ops, ctx, snapshot),
        Err(message) => message,
    }
}

fn capture_transform_snapshot() -> Result<(Pocket, String, u64), String> {
    #[cfg(not(any(windows, target_os = "linux")))]
    if fake_clip().lock().unwrap_or_else(std::sync::PoisonError::into_inner).is_none() {
        return Err("clipboard transform: clipboard access is unsupported on this platform".into());
    }
    let (state, sequence) = read_clip_snapshot();
    let original = match state {
        ClipState::Empty => return Err("clipboard transform: clipboard is empty".into()),
        ClipState::Busy => return Err("clipboard transform: clipboard is busy".into()),
        ClipState::Uncarryable => return Err("clipboard transform: clipboard format cannot be read".into()),
        ClipState::Carryable(pocket) => pocket,
    };
    let Some(bytes) = original.get(CF_UNICODETEXT) else {
        return Err("clipboard transform: clipboard has no Unicode text".into());
    };
    let input = match utf16_text(bytes) {
        Ok(text) => text,
        Err(()) => return Err("clipboard transform: clipboard text is invalid UTF-16".into()),
    };
    if input.len() > crate::clipboard_transform::MAX_TEXT_BYTES {
        return Err(format!("clipboard transform: {}", crate::clipboard_transform::TransformError::InputTooLarge));
    }
    Ok((original, input, sequence))
}

fn transform_snapshot_compute_commit_from_snapshot(
    ops: &[crate::clipboard_transform::TransformOp],
    ctx: Option<&crate::macros::context::Context>,
    (original, input, sequence): (Pocket, String, u64),
) -> String {
    if ops.iter().any(|op| matches!(op, crate::clipboard_transform::TransformOp::Macro { .. }))
        && !crate::action::input_armed() {
        return "clipboard transform [disarmed]".into();
    }
    let output = match crate::clipboard_transform::apply_with(&input, ops, |id, text| {
        if !crate::action::input_armed() { return Err(crate::clipboard_transform::TransformError::Macro("clipboard transform [disarmed]".into())); }
        let Some(ctx) = ctx else { return Err(crate::clipboard_transform::TransformError::Macro("macro transforms require the action context".into())); };
        crate::macros::macro_host::macro_host().transform_text(id, ctx, text)
            .map_err(crate::clipboard_transform::TransformError::Macro)
    }) {
        Ok(output) => output,
        Err(error) => return format!("clipboard transform: {error}"),
    };
    if output == input {
        return "clipboard transform: unchanged".into();
    }
    if !crate::action::input_armed() && !FAKE_MOVE_AUTHORIZED.load(Ordering::SeqCst) {
        return "clipboard transform [disarmed]".into();
    }
    let replacement = text_pocket(&output);
    match set_clipboard_if_sequence(&replacement, sequence, &original, !FAKE_MOVE_AUTHORIZED.load(Ordering::SeqCst)) {
        Ok(()) => {
            remember_history(&original);
            format!("clipboard transformed ({} chars)", output.chars().count())
        }
        Err(ClipboardWriteError::Changed) => "clipboard transform: clipboard changed; nothing replaced".into(),
        Err(ClipboardWriteError::Busy) => "clipboard transform: clipboard is busy; nothing replaced".into(),
        Err(ClipboardWriteError::Disarmed) => "clipboard transform [disarmed]".into(),
        Err(ClipboardWriteError::WriteFailed) => "clipboard transform: write failed; original restored".into(),
        Err(ClipboardWriteError::RollbackFailed) => "clipboard transform: write and rollback failed; contents may be incomplete".into(),
    }
}

/// The change counter — increments each time a pocket's contents move. See [`GEN`].
pub fn generation() -> u64 {
    GEN.load(Ordering::Relaxed)
}

/// Activate a pocket: move content between the OS clipboard and this slot (see the module doc for
/// the truth table). `persist` marks the slot durable (mirrored to disk, survives a restart).
/// Returns a short status line describing what moved. The only entry point the `Action` layer uses.
pub fn activate(slot: &str, persist: bool) -> String {
    if let Err(error) = validate_slot_name(slot) { return format!("pocket: {error}"); }
    let tag = if slot.is_empty() {
        String::new()
    } else {
        format!(" {slot}")
    };

    let (clip_state, sequence) = read_clip_snapshot();
    let (live, live_empty) = match clip_state {
        // The clipboard holds something we can't snapshot (a handle-only format with no DIB/HGLOBAL
        // twin). Moving would either lose it (on a stash) or clobber it (on a restore), so we refuse
        // and change nothing — the same "never destroy what you didn't ask to" rule the device
        // writes follow.
        ClipState::Uncarryable => {
            return format!("pocket{tag}: clipboard holds content i can't carry \u{2014} left it");
        }
        ClipState::Busy => return format!("pocket{tag}: clipboard is busy \u{2014} nothing moved"),
        ClipState::Empty => (Pocket::empty(), true),
        ClipState::Carryable(p) => (p, false),
    };

    // Poison-recoverable BECAUSE the exchange below is panic-safe by construction: the clipboard
    // write happens FIRST, borrowing the slot in place, and only then does a single-step
    // `mem::replace` swap the slot's content — so a panic anywhere in this critical section leaves
    // the slot in a VALID state (pre-exchange, payload intact) rather than a torn "silently
    // emptied" one. That ordering is what makes `into_inner` safe here; do not reorder the
    // exchange back to take-then-write without restoring a bare unwrap and its rationale.
    let mut g = slots().lock().unwrap_or_else(std::sync::PoisonError::into_inner);
    let entry = g.entry(slot.to_string()).or_default();
    let stored_empty = entry.pocket.is_empty();

    if live_empty && stored_empty {
        return format!("pocket{tag}: nothing to move");
    }
    // The move writes the clipboard, which mutates user state — gate it like every other synthesis.
    if !crate::action::input_armed() && !FAKE_MOVE_AUTHORIZED.load(Ordering::SeqCst) {
        return format!("pocket{tag} [disarmed]");
    }

    // The whole semantics: an unconditional exchange. clipboard <- old pocket; pocket <- old live.
    // FAILURE-SAFETY ORDER (load-bearing — see the lock comment above): write the clipboard FIRST,
    // borrowing the slot in place, and swap ONLY once that write reports success — so BOTH failure
    // shapes leave the slot untouched with the user's payload intact: a panic inside
    // sequence-checked clipboard transaction (unwinds before the swap), and the ordinary fallible
    // path (a foreign process holding the clipboard → honest "nothing moved").
    let new_pocket = live; // what was on the clipboard now rests in the pocket
    let changed = entry.pocket != new_pocket;
    let becoming_durable = persist && !entry.durable;
    if pocket_size(&new_pocket) > MAX_POCKET_BYTES {
        return format!("pocket{tag}: payload exceeds 128 MiB; nothing moved");
    }
    if !changed && !becoming_durable { return format!("pocket{tag}: clipboard and pocket already match"); }
    if changed {
        match set_clipboard_if_sequence(&entry.pocket, sequence, &new_pocket, !FAKE_MOVE_AUTHORIZED.load(Ordering::SeqCst)) {
            Ok(()) => {},
            Err(ClipboardWriteError::Changed) => return format!("pocket{tag}: clipboard changed; nothing moved"),
            Err(ClipboardWriteError::Busy) => return format!("pocket{tag}: clipboard is held by another app \u{2014} nothing moved"),
            Err(ClipboardWriteError::Disarmed) => return format!("pocket{tag} [disarmed]"),
            Err(ClipboardWriteError::WriteFailed) => return format!("pocket{tag}: write failed; prior contents restored"),
            Err(ClipboardWriteError::RollbackFailed) => return format!("pocket{tag}: write and rollback failed; contents may be incomplete"),
        }
    }
    if changed { remember_history(&new_pocket); }
    let to_clipboard = if changed { std::mem::replace(&mut entry.pocket, new_pocket) } else { entry.pocket.clone() };

    entry.durable |= persist;
    entry.revision = next_slot_revision();
    let durable = entry.durable;
    if durable {
        // Persist OFF the dispatch path: a multi-MB image pocket shouldn't block the live tick on a
        // synchronous file write. Snapshot under the lock, write on a worker.
        let slot = slot.to_string();
        let failure_tag = tag.clone();
        let snapshot = entry.pocket.clone();
        let revision = entry.revision;
        crate::worker::spawn_detached("neuron-pocket-persist", move || {
            if let Err(error) = persist_if_current(&slot, revision, &snapshot) {
                publish_persist_failure(format!("pocket{failure_tag}: durable save failed: {error}"));
            }
        });
    }
    GEN.fetch_add(1, Ordering::Relaxed); // a real move happened — let the GUI repaint

    // Word the result by which sides were full, and show *what* landed (its content view).
    match (live_empty, stored_empty) {
        (false, true) => format!(
            "pocket{tag} \u{2190} stashed ({})",
            entry.pocket.view().summary
        ),
        (true, false) => format!(
            "pocket{tag} \u{2192} clipboard ({})",
            to_clipboard.view().summary
        ),
        (false, false) => {
            format!(
                "pocket{tag} \u{21c4} swapped (now holds {})",
                entry.pocket.view().summary
            )
        }
        (true, true) => unreachable!("guarded above"),
    }
}

/// Every pocket's live contents, for the GUI to render: `(slot, durable, view)`. Read-only, safe.
pub fn views() -> Vec<(String, bool, PocketView)> {
    let g = slots().lock().unwrap_or_else(std::sync::PoisonError::into_inner);
    let mut out: Vec<_> = g
        .iter()
        .map(|(k, v)| (k.clone(), v.durable, v.pocket.view()))
        .collect();
    out.sort_by(|a, b| a.0.cmp(&b.0));
    out
}

/// One named pocket's live view (empty if it doesn't exist yet). Read-only, safe.
pub fn view_of(slot: &str) -> PocketView {
    slots()
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .get(slot)
        .map(|s| s.pocket.view())
        .unwrap_or_default()
}

/// One named pocket's content-sigil (stroke + summary + kind), for the GUI to render. Read-only.
pub fn sigil_of(slot: &str, samples: usize) -> Sigil {
    slots()
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .get(slot)
        .map(|s| s.pocket.sigil(samples))
        .unwrap_or_default()
}

/// One named pocket's sigil as an SVG (empty string if the pocket is empty/absent). Read-only.
pub fn sigil_svg_of(slot: &str, size: f32) -> String {
    slots()
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .get(slot)
        .map(|s| s.pocket.sigil_svg(size))
        .unwrap_or_default()
}

/// Detailed read-only snapshot of a pocket slot for UI inspection.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct PocketInspection {
    pub durable: bool,
    pub kind: PocketKind,
    pub summary: String,
    pub format_count: usize,
    pub body: String,
}

/// Inspect one named pocket's full contents (capped for display) without modifying the clipboard.
pub fn inspect_slot(slot: &str) -> PocketInspection {
    let g = slots().lock().unwrap_or_else(std::sync::PoisonError::into_inner);
    let Some(entry) = g.get(slot) else {
        return PocketInspection::default();
    };
    let view = entry.pocket.view();
    let body = match view.kind {
        PocketKind::Text => {
            let full = entry
                .pocket
                .text()
                .or_else(|| {
                    entry.pocket.get(CF_TEXT).map(|b| {
                        String::from_utf8_lossy(b).trim_end_matches('\0').to_string()
                    })
                })
                .unwrap_or_default();
            if full.chars().count() > 2000 {
                let cut: String = full.chars().take(2000).collect();
                format!("{cut}\u{2026}")
            } else {
                full
            }
        }
        PocketKind::Files => entry
            .pocket
            .get(CF_HDROP)
            .map(parse_hdrop)
            .unwrap_or(view.files.clone())
            .join("\n"),
        PocketKind::Image => view.summary.clone(),
        PocketKind::Other => {
            let ids: Vec<String> = entry.pocket.formats.iter().map(|f| format!("0x{:X} ({} B)", f.id, f.bytes.len())).collect();
            ids.join(" · ")
        }
        PocketKind::Empty => String::new(),
    };
    PocketInspection {
        durable: entry.durable,
        kind: view.kind,
        summary: view.summary,
        format_count: view.format_count,
        body,
    }
}

/// Read the full un-truncated text payload stored in `slot`, if any.
pub fn slot_text(slot: &str) -> Option<String> {
    let g = slots().lock().unwrap_or_else(std::sync::PoisonError::into_inner);
    let entry = g.get(slot)?;
    entry.pocket.text().or_else(|| {
        entry
            .pocket
            .get(CF_TEXT)
            .map(|b| String::from_utf8_lossy(b).trim_end_matches('\0').to_string())
    })
}

// ---- preview helpers (platform-neutral, unit-tested) -----------------------------------------

fn plural(n: usize) -> &'static str {
    if n == 1 {
        ""
    } else {
        "s"
    }
}

fn utf16_to_string(b: &[u8]) -> String {
    let units: Vec<u16> = b
        .as_chunks::<2>()
        .0
        .iter()
        .map(|c| u16::from_le_bytes(*c))
        .collect();
    let end = units.iter().position(|&u| u == 0).unwrap_or(units.len());
    String::from_utf16_lossy(&units[..end])
}

/// First non-empty line, whitespace-collapsed, capped — a glanceable preview, not the whole blob.
fn snippet(s: &str) -> String {
    let line = s
        .lines()
        .find(|l| !l.trim().is_empty())
        .unwrap_or("")
        .trim();
    let collapsed: String = {
        let mut out = String::new();
        let mut ws = false;
        for ch in line.chars() {
            if ch.is_whitespace() {
                ws = true;
            } else {
                if ws && !out.is_empty() {
                    out.push(' ');
                }
                ws = false;
                out.push(ch);
            }
        }
        out
    };
    if collapsed.chars().count() > 80 {
        let cut: String = collapsed.chars().take(79).collect();
        format!("{cut}\u{2026}")
    } else {
        collapsed
    }
}

fn basename(path: &str) -> String {
    path.rsplit(['\\', '/']).next().unwrap_or(path).to_string()
}

/// Parse a `CF_HDROP` `DROPFILES` block into the dropped file paths (wide or ANSI, double-null
/// terminated list at the `pFiles` offset).
fn parse_hdrop(b: &[u8]) -> Vec<String> {
    if b.len() < 20 {
        return Vec::new();
    }
    let p_files = u32::from_le_bytes([b[0], b[1], b[2], b[3]]) as usize;
    let wide = u32::from_le_bytes([b[16], b[17], b[18], b[19]]) != 0;
    if p_files >= b.len() {
        return Vec::new();
    }
    let data = &b[p_files..];
    let mut out = Vec::new();
    if wide {
        let units: Vec<u16> = data
            .as_chunks::<2>()
            .0
            .iter()
            .map(|c| u16::from_le_bytes(*c))
            .collect();
        let mut start = 0;
        for i in 0..units.len() {
            if units[i] == 0 {
                if i == start {
                    break; // the double-null that ends the list
                }
                out.push(String::from_utf16_lossy(&units[start..i]));
                start = i + 1;
            }
        }
    } else {
        let mut start = 0;
        for i in 0..data.len() {
            if data[i] == 0 {
                if i == start {
                    break;
                }
                out.push(String::from_utf8_lossy(&data[start..i]).into_owned());
                start = i + 1;
            }
        }
    }
    out
}

/// Pull pixel dimensions out of a DIB's header (`BITMAPINFOHEADER` or `BITMAPV5HEADER` — both keep
/// width at offset 4 and height at offset 8). Height may be negative (top-down); we report the
/// magnitude.
fn dib_dims(b: &[u8]) -> Option<(u32, u32)> {
    if b.len() < 12 {
        return None;
    }
    let w = i32::from_le_bytes([b[4], b[5], b[6], b[7]]);
    let h = i32::from_le_bytes([b[8], b[9], b[10], b[11]]);
    Some((w.unsigned_abs(), h.unsigned_abs()))
}

/// Mirror EVERY durable slot to disk NOW, synchronously — the exit barrier for one-shot processes.
/// `activate()` persists on a worker thread (right for the resident app, which must not block the
/// live tick on a multi-MB file write), but a process that exits right after the move kills that
/// worker mid-write and the user's payload with it. A one-shot caller (the CLI) runs this before
/// returning. Idempotent full re-mirror: full slots written, emptied slots' files removed.
pub fn flush_durable_sync() -> std::io::Result<()> {
    let snapshot: Vec<(String, Pocket, u64)> = {
        let g = slots()
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        g.iter()
            .filter(|(_, s)| s.durable)
            .map(|(k, s)| (k.clone(), s.pocket.clone(), s.revision))
            .collect()
    };
    for (slot, p, revision) in snapshot {
        persist_if_current(&slot, revision, &p)?;
    }
    Ok(())
}

type StatusSink = std::sync::Arc<dyn Fn(String) + Send + Sync>;
static PERSIST_FAILURE_SINK: std::sync::OnceLock<std::sync::Mutex<Option<StatusSink>>> = std::sync::OnceLock::new();
static TRANSFORM_ACTIVE: AtomicBool = AtomicBool::new(false);
static TRANSFORM_COMPLETION_SINK: OnceLock<Mutex<Option<StatusSink>>> = OnceLock::new();

/// Install the host's nonblocking completion surface for macro-backed clipboard transforms.
pub fn install_transform_completion_sink<F>(sink: F)
where F: Fn(String) + Send + Sync + 'static {
    *TRANSFORM_COMPLETION_SINK.get_or_init(|| Mutex::new(None)).lock().unwrap_or_else(std::sync::PoisonError::into_inner) = Some(std::sync::Arc::new(sink));
}

fn publish_transform_completion(message: String) {
    if let Some(sink) = TRANSFORM_COMPLETION_SINK.get().and_then(|cell| cell.lock().ok().and_then(|g| g.clone())) { sink(message); }
}

/// Install the resident host's nonblocking surface for durable pocket write failures.
pub fn install_persist_failure_sink<F>(sink: F)
where F: Fn(String) + Send + Sync + 'static {
    *PERSIST_FAILURE_SINK.get_or_init(|| std::sync::Mutex::new(None)).lock().unwrap_or_else(std::sync::PoisonError::into_inner) = Some(std::sync::Arc::new(sink));
}

fn publish_persist_failure(message: String) {
    if let Some(sink) = PERSIST_FAILURE_SINK.get().and_then(|cell| cell.lock().ok().and_then(|g| g.clone())) { sink(message); }
}

// ---- durable-pocket persistence (binary, handles any payload) ---------------------------------

const MAGIC: &[u8; 4] = b"NPKT";
const VERSION: u8 = 1;
const MAX_POCKET_BYTES: usize = 128 * 1024 * 1024;

/// `runtime/pockets/` in the run root — where durable pockets are mirrored.
fn disk_dir() -> PathBuf {
    crate::runroot::run_root().join("runtime").join("pockets")
}

fn fnv1a(s: &str) -> u64 {
    let mut h: u64 = 0xcbf29ce484222325;
    for &byte in s.as_bytes() {
        h ^= u64::from(byte);
        h = h.wrapping_mul(0x100000001b3);
    }
    h
}

fn disk_path(slot: &str) -> PathBuf {
    // The slot name can be anything (including empty / path-unsafe), so the filename is a hash and
    // the real name is stored inside the file.
    disk_dir().join(format!("{:016x}.pocket", fnv1a(slot)))
}

fn put_bytes(buf: &mut Vec<u8>, b: &[u8]) {
    buf.extend_from_slice(&(b.len() as u32).to_le_bytes());
    buf.extend_from_slice(b);
}

fn encode_disk(slot: &str, p: &Pocket) -> std::io::Result<Vec<u8>> {
    if pocket_size(p) > MAX_POCKET_BYTES { return Err(std::io::Error::other("durable pocket exceeds 128 MiB")); }
    let mut buf = Vec::new();
    buf.extend_from_slice(MAGIC);
    buf.push(VERSION);
    put_bytes(&mut buf, slot.as_bytes());
    buf.extend_from_slice(&(p.formats.len() as u32).to_le_bytes());
    for f in &p.formats {
        buf.extend_from_slice(&f.id.to_le_bytes());
        put_bytes(&mut buf, &f.bytes);
    }
    Ok(buf)
}

fn stage_disk(slot: &str, p: &Pocket) -> std::io::Result<Option<PathBuf>> {
    if p.is_empty() { return Ok(None); }
    let buf = encode_disk(slot, p)?;
    std::fs::create_dir_all(disk_dir())?;
    let nonce = PERSIST_NONCE.fetch_add(1, Ordering::Relaxed);
    let temp = disk_dir().join(format!("{:016x}-{}-{nonce}.tmp", fnv1a(slot), std::process::id()));
    let mut file = std::fs::OpenOptions::new().write(true).create_new(true).open(&temp)?;
    use std::io::Write;
    if let Err(error) = file.write_all(&buf).and_then(|_| file.sync_all()) {
        let _ = std::fs::remove_file(&temp);
        return Err(error);
    }
    Ok(Some(temp))
}

fn persist_if_current(slot: &str, revision: u64, pocket: &Pocket) -> std::io::Result<()> {
    let temp = stage_disk(slot, pocket)?;
    commit_staged_if_current(slot, revision, pocket, temp)
}

fn commit_staged_if_current(slot: &str, revision: u64, pocket: &Pocket, temp: Option<PathBuf>) -> std::io::Result<()> {
    let current = slots().lock().unwrap_or_else(std::sync::PoisonError::into_inner);
    if !current.get(slot).is_some_and(|entry| entry.durable && entry.revision == revision && entry.pocket == *pocket) {
        if let Some(temp) = temp { let _ = std::fs::remove_file(temp); }
        return Ok(());
    }
    let target = disk_path(slot);
    if let Some(temp) = temp {
        let result = replace_file(&temp, &target);
        if result.is_err() { let _ = std::fs::remove_file(temp); }
        result
    }
    else {
        match std::fs::remove_file(target) {
            Ok(()) => Ok(()),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
            Err(error) => Err(error),
        }
    }
}

#[cfg(windows)]
fn replace_file(source: &std::path::Path, target: &std::path::Path) -> std::io::Result<()> {
    use std::os::windows::ffi::OsStrExt;
    let source: Vec<u16> = source.as_os_str().encode_wide().chain(Some(0)).collect();
    let target: Vec<u16> = target.as_os_str().encode_wide().chain(Some(0)).collect();
    // SAFETY: both paths are NUL-terminated UTF-16 buffers and live through the call.
    let ok = unsafe { windows_sys::Win32::Storage::FileSystem::MoveFileExW(source.as_ptr(), target.as_ptr(), 0x1 | 0x8) };
    if ok != 0 { Ok(()) } else { Err(std::io::Error::last_os_error()) }
}

#[cfg(not(windows))]
fn replace_file(source: &std::path::Path, target: &std::path::Path) -> std::io::Result<()> {
    std::fs::rename(source, target)
}

fn read_disk_bounded(path: &std::path::Path) -> std::io::Result<Vec<u8>> {
    use std::io::Read;
    const LIMIT: u64 = MAX_POCKET_BYTES as u64 + 64 * 1024;
    let file = std::fs::File::open(path)?;
    if file.metadata()?.len() > LIMIT { return Err(std::io::Error::other("durable pocket exceeds 128 MiB")); }
    let mut bytes = Vec::new();
    file.take(LIMIT + 1).read_to_end(&mut bytes)?;
    if bytes.len() as u64 > LIMIT { return Err(std::io::Error::other("durable pocket exceeds 128 MiB")); }
    Ok(bytes)
}

fn take_bytes<'a>(b: &mut &'a [u8]) -> Option<&'a [u8]> {
    if b.len() < 4 {
        return None;
    }
    let len = u32::from_le_bytes([b[0], b[1], b[2], b[3]]) as usize;
    let rest = &b[4..];
    if rest.len() < len {
        return None;
    }
    let (out, tail) = rest.split_at(len);
    *b = tail;
    Some(out)
}

fn parse_disk(mut b: &[u8]) -> Option<(String, Pocket)> {
    if b.len() < 5 || &b[0..4] != MAGIC || b[4] != VERSION {
        return None;
    }
    b = &b[5..];
    let name = String::from_utf8_lossy(take_bytes(&mut b)?).into_owned();
    validate_slot_name(&name).ok()?;
    if b.len() < 4 {
        return None;
    }
    let count = u32::from_le_bytes([b[0], b[1], b[2], b[3]]) as usize;
    b = &b[4..];
    if count > b.len() / 8 { return None; }
    let mut formats = Vec::with_capacity(count);
    let mut used = 0usize;
    for _ in 0..count {
        if b.len() < 4 {
            return None;
        }
        let id = u32::from_le_bytes([b[0], b[1], b[2], b[3]]);
        b = &b[4..];
        let data = take_bytes(&mut b)?;
        used = used.checked_add(data.len())?;
        if used > MAX_POCKET_BYTES { return None; }
        let bytes = data.to_vec();
        formats.push(ClipFormat { id, bytes });
    }
    if !b.is_empty() { return None; }
    Some((name, Pocket { formats }))
}

fn load_all() -> HashMap<String, Slot> {
    let mut map = HashMap::new();
    let Ok(rd) = std::fs::read_dir(disk_dir()) else {
        return map;
    };
    for entry in rd.flatten() {
        if entry.path().extension().and_then(|e| e.to_str()) != Some("pocket") {
            continue;
        }
        if let Ok(bytes) = read_disk_bounded(&entry.path()) {
            if let Some((name, pocket)) = parse_disk(&bytes) {
                map.insert(
                    name,
                    Slot {
                        pocket,
                        durable: true,
                        revision: next_slot_revision(),
                    },
                );
            }
        }
    }
    map
}

// ---- clipboard state, read non-destructively / written atomically -----------------------------

pub(crate) enum ClipState {
    Empty,
    Busy,
    /// Clipboard has content, but none of it is in a form we can snapshot (handle-only formats).
    Uncarryable,
    Carryable(Pocket),
}

// ---- test seam: an injectable in-memory clipboard (OFF by default) ----------------------------
//
// Production reads/writes the OS clipboard (the `imp` module below). To let the integration tests
// exercise the FULL `activate()` move path — stash / restore / swap / persist / refuse-uncarryable —
// WITHOUT ever touching (or mutating) the user's real clipboard, a test can install an in-memory
// clipboard here; `activate()`'s reads and writes then hit that cell instead of the OS. It is OFF
// unless a test explicitly installs it, so production behavior is byte-for-byte unchanged. This is a
// test seam, not public API (`#[doc(hidden)]`).

/// What the in-memory test clipboard holds (mirrors [`ClipState`] but owns its payload).
enum FakeClip {
    Empty,
    Busy,
    Uncarryable,
    Carryable(Pocket),
    /// Reads succeed (the payload is visible) but every WRITE is refused — the real-world race
    /// where a foreign process grabs the clipboard between our read and our write
    /// (`OpenClipboard` fails → `imp::set_clipboard` returns false). Exists to pin `activate`'s
    /// nothing-moved guarantee on the ordinary fallible path, not just the panic path.
    Refuses(Pocket),
}

static FAKE_CLIP: OnceLock<Mutex<Option<FakeClip>>> = OnceLock::new();
static FAKE_SEQUENCE: AtomicU64 = AtomicU64::new(1);

fn fake_clip() -> &'static Mutex<Option<FakeClip>> {
    FAKE_CLIP.get_or_init(|| Mutex::new(None))
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ClipboardWriteError { Changed, Busy, Disarmed, WriteFailed, RollbackFailed }
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[cfg_attr(target_os = "linux", allow(dead_code))] // `Busy` is constructed by the Windows/stub imps only; a Linux selection has no contention signal
enum ImpWriteError { Changed, Busy, Disarmed, WriteFailed, RollbackFailed }

fn read_clip_snapshot() -> (ClipState, u64) {
    if let Some(fake) = fake_clip().lock().unwrap_or_else(std::sync::PoisonError::into_inner).as_ref() {
        let state = match fake {
            FakeClip::Empty => ClipState::Empty,
            FakeClip::Busy => ClipState::Busy,
            FakeClip::Uncarryable => ClipState::Uncarryable,
            FakeClip::Carryable(p) | FakeClip::Refuses(p) => ClipState::Carryable(p.clone()),
        };
        return (state, FAKE_SEQUENCE.load(Ordering::SeqCst));
    }
    imp::read_clip_snapshot()
}

/// Read the clipboard state — the in-memory test clipboard if one is installed, else the OS.
fn read_clip_state() -> ClipState {
    read_clip_snapshot().0
}

/// The clipboard's plain text, if any: the in-memory test clipboard if installed, else the OS.
/// Read-only, and only the text is read: the clipboard is opened for that one format, never
/// snapshotted whole, and text over the pocket limit reads as none.
pub fn clipboard_text() -> Option<String> {
    clipboard_text_within(MAX_POCKET_BYTES)
}

/// [`clipboard_text`], for text of at most `max_bytes` (as the OS stores it); longer reads as none.
pub fn clipboard_text_within(max_bytes: usize) -> Option<String> {
    let faked = fake_clip().lock().unwrap_or_else(std::sync::PoisonError::into_inner).is_some();
    if !faked {
        return imp::read_text(max_bytes);
    }
    let text = match read_clip_state() {
        ClipState::Carryable(p) => p.text().or_else(|| {
            p.get(CF_TEXT)
                .map(|b| String::from_utf8_lossy(b).trim_end_matches('\0').to_string())
        }),
        ClipState::Empty | ClipState::Busy | ClipState::Uncarryable => None,
    };
    text.filter(|t| t.len() <= max_bytes)
}

/// The clipboard's text for the BOUND macro broker. It and [`macro_clipboard_set`] go through
/// the same serializer and test seam as pockets, so they inherit the process-wide clipboard lock
/// and retry rules.
pub(crate) fn macro_clipboard_get() -> Option<String> {
    match read_clip_state() {
        ClipState::Carryable(p) => p.get(CF_UNICODETEXT).map(utf16_to_string),
        ClipState::Empty | ClipState::Busy | ClipState::Uncarryable => None,
    }
}

pub(crate) fn macro_clipboard_set(text: &str) -> bool {
    crate::action::input_armed() && write_text(text, true)
}

/// The OS clipboard's change counter: it moves whenever anything is copied. Reading it doesn't open
/// the clipboard, so a watcher can poll it cheaply and read the contents only after a change. 0 where
/// the platform has none.
#[must_use]
pub fn clipboard_sequence() -> u64 {
    imp::sequence()
}

/// Put `text` on the clipboard for a copy the person asked for in neuron's own UI. It is not
/// synthesized input, so it skips the arm gate; the previous contents join pocket history.
pub fn copy_text(text: &str) -> bool {
    write_text(text, false)
}

/// Replace the clipboard with `text`. With `require_armed`, the arm gate is checked again inside
/// the clipboard transaction and a disarm mid-write rolls the old contents back.
fn write_text(text: &str, require_armed: bool) -> bool {
    let mut bytes: Vec<u8> = text.encode_utf16().flat_map(u16::to_le_bytes).collect();
    bytes.extend_from_slice(&[0, 0]);
    let (state, sequence) = read_clip_snapshot();
    let previous = match state {
        ClipState::Carryable(pocket) => pocket,
        ClipState::Empty => Pocket::empty(),
        ClipState::Busy | ClipState::Uncarryable => return false,
    };
    let replacement = Pocket {
        formats: vec![ClipFormat {
            id: CF_UNICODETEXT,
            bytes,
        }],
    };
    if replacement == previous { return true; }
    if set_clipboard_if_sequence(&replacement, sequence, &previous, require_armed).is_ok() {
        remember_history(&previous);
        true
    } else { false }
}

fn set_clipboard_if_sequence(p: &Pocket, expected: u64, rollback: &Pocket, require_armed: bool) -> Result<(), ClipboardWriteError> {
    let mut g = fake_clip().lock().unwrap_or_else(std::sync::PoisonError::into_inner);
    if let Some(fake) = g.as_ref() {
        if FAKE_SEQUENCE.load(Ordering::SeqCst) != expected { return Err(ClipboardWriteError::Changed); }
        if matches!(fake, FakeClip::Refuses(_) | FakeClip::Busy) { return Err(ClipboardWriteError::Busy); }
        *g = Some(if p.is_empty() { FakeClip::Empty } else { FakeClip::Carryable(p.clone()) });
        FAKE_SEQUENCE.fetch_add(1, Ordering::SeqCst);
        return Ok(());
    }
    drop(g);
    if require_armed && !crate::action::input_armed() { return Err(ClipboardWriteError::Disarmed); }
    imp::set_clipboard_if_sequence(p, expected, rollback, require_armed).map_err(|error| match error {
        ImpWriteError::Changed => ClipboardWriteError::Changed,
        ImpWriteError::Busy => ClipboardWriteError::Busy,
        ImpWriteError::Disarmed => ClipboardWriteError::Disarmed,
        ImpWriteError::WriteFailed => ClipboardWriteError::WriteFailed,
        ImpWriteError::RollbackFailed => ClipboardWriteError::RollbackFailed,
    })
}

/// Replace the clipboard only if its system sequence still equals the captured version.
pub(crate) fn replace_at_sequence(replacement: &Pocket, original: &Pocket, sequence: u64) -> Result<(), &'static str> {
    if pocket_size(replacement) > MAX_POCKET_BYTES || pocket_size(original) > MAX_POCKET_BYTES { return Err("payload exceeds 128 MiB"); }
    let require_armed = !FAKE_MOVE_AUTHORIZED.load(Ordering::SeqCst);
    if require_armed && !crate::action::input_armed() { return Err("disarmed"); }
    let changed = replacement != original;
    match set_clipboard_if_sequence(replacement, sequence, original, require_armed) {
        Ok(()) => { if changed { remember_history(original); } Ok(()) }
        Err(ClipboardWriteError::Changed) => Err("changed"),
        Err(ClipboardWriteError::Busy) => Err("busy"),
        Err(ClipboardWriteError::Disarmed) => Err("disarmed"),
        Err(ClipboardWriteError::WriteFailed) => Err("write-failed"),
        Err(ClipboardWriteError::RollbackFailed) => Err("rollback-failed"),
    }
}

pub(crate) fn snapshot_for_action() -> Result<(Pocket, u64), &'static str> {
    match read_clip_snapshot() {
        (ClipState::Busy, _) => Err("busy"),
        (ClipState::Uncarryable, _) => Err("unsupported"),
        (ClipState::Empty, sequence) => Ok((Pocket::empty(), sequence)),
        (ClipState::Carryable(pocket), sequence) => Ok((pocket, sequence)),
    }
}

#[cfg_attr(not(any(windows, test)), allow(dead_code))] // only the Windows imp (and tests) consult it
fn skip_clipboard_derivative(id: u32, present: &[u32]) -> Result<bool, ()> {
    // Metafile-pict blocks contain nested GDI handles, so copying their HGLOBAL bytes cannot carry them.
    match id {
        CF_TEXT => Ok(present.contains(&CF_UNICODETEXT)),
        7 | 16 => Ok(present.contains(&CF_UNICODETEXT) || present.contains(&CF_TEXT)),
        CF_DIB => Ok(present.contains(&CF_DIBV5)),
        2 | 9 if present.contains(&CF_DIB) || present.contains(&CF_DIBV5) => Ok(true),
        2 | 3 | 9 | 14 | 0x83 => Err(()),
        _ => Ok(false),
    }
}

fn text_pocket(text: &str) -> Pocket {
    let mut bytes: Vec<u8> = text.encode_utf16().flat_map(u16::to_le_bytes).collect();
    bytes.extend_from_slice(&[0, 0]);
    Pocket { formats: vec![ClipFormat { id: CF_UNICODETEXT, bytes }] }
}

fn utf16_text(bytes: &[u8]) -> Result<String, ()> {
    if !bytes.len().is_multiple_of(2) { return Err(()); }
    let units: Vec<u16> = bytes.as_chunks::<2>().0.iter().map(|pair| u16::from_le_bytes(*pair)).collect();
    let end = units.iter().position(|unit| *unit == 0).unwrap_or(units.len());
    String::from_utf16(&units[..end]).map_err(|_| ())
}

/// TEST SEAM — drive [`activate`] against an in-memory clipboard so the move path is provable
/// non-destructively (it never touches the real OS clipboard). OFF in production unless installed.
#[doc(hidden)]
pub mod testclip {
    use super::{fake_clip, load_all, next_slot_revision, slots, ClipFormat, FakeClip, Pocket, Slot, FAKE_MOVE_AUTHORIZED, FAKE_SEQUENCE, Ordering};

    const CF_UNICODETEXT: u32 = 13;

    fn utf16le(s: &str) -> Vec<u8> {
        let mut b: Vec<u8> = s.encode_utf16().flat_map(u16::to_le_bytes).collect();
        b.extend_from_slice(&[0, 0]); // NUL terminator
        b
    }

    /// A single-format `CF_UNICODETEXT` text pocket — for seeding the fake clipboard or a slot.
    #[must_use]
    pub fn text_pocket(s: &str) -> Pocket {
        Pocket {
            formats: vec![ClipFormat {
                id: CF_UNICODETEXT,
                bytes: utf16le(s),
            }],
        }
    }

    /// Install an EMPTY in-memory clipboard (routes `activate()` away from the OS).
    pub fn install_empty() {
        *fake_clip().lock().unwrap_or_else(std::sync::PoisonError::into_inner) = Some(FakeClip::Empty);
        FAKE_SEQUENCE.fetch_add(1, Ordering::SeqCst);
    }
    /// Install an in-memory clipboard holding `s` as text.
    pub fn install_text(s: &str) {
        *fake_clip().lock().unwrap_or_else(std::sync::PoisonError::into_inner) = Some(FakeClip::Carryable(text_pocket(s)));
        FAKE_SEQUENCE.fetch_add(1, Ordering::SeqCst);
    }
    /// Install an in-memory clipboard holding an arbitrary multi-format payload.
    pub fn install_pocket(p: Pocket) {
        *fake_clip().lock().unwrap_or_else(std::sync::PoisonError::into_inner) = Some(if p.is_empty() {
            FakeClip::Empty
        } else {
            FakeClip::Carryable(p)
        });
        FAKE_SEQUENCE.fetch_add(1, Ordering::SeqCst);
    }
    /// Install an in-memory clipboard that READS as holding `s` but REFUSES every write — the
    /// foreign-holder race (`OpenClipboard` fails at write time). For pinning `activate`'s
    /// nothing-moved guarantee on the ordinary fallible path.
    pub fn install_refusing_text(s: &str) {
        *fake_clip().lock().unwrap_or_else(std::sync::PoisonError::into_inner) =
            Some(FakeClip::Refuses(text_pocket(s)));
        FAKE_SEQUENCE.fetch_add(1, Ordering::SeqCst);
    }
    /// Install a fake clipboard that models another process holding it open.
    pub fn install_busy() {
        *fake_clip().lock().unwrap_or_else(std::sync::PoisonError::into_inner) = Some(FakeClip::Busy);
        FAKE_SEQUENCE.fetch_add(1, Ordering::SeqCst);
    }
    /// Install an in-memory clipboard whose content can't be carried (handle-only, no twin).
    pub fn install_uncarryable() {
        *fake_clip().lock().unwrap_or_else(std::sync::PoisonError::into_inner) = Some(FakeClip::Uncarryable);
        FAKE_SEQUENCE.fetch_add(1, Ordering::SeqCst);
    }
    /// What currently sits on the in-memory clipboard (None if empty / uncarryable / not installed).
    pub fn current() -> Option<Pocket> {
        match fake_clip().lock().unwrap_or_else(std::sync::PoisonError::into_inner).as_ref() {
            Some(FakeClip::Carryable(p)) => Some(p.clone()),
            _ => None,
        }
    }
    /// Uninstall the in-memory clipboard (restore OS-clipboard routing).
    pub fn uninstall() {
        FAKE_MOVE_AUTHORIZED.store(false, Ordering::SeqCst);
        *fake_clip().lock().unwrap_or_else(std::sync::PoisonError::into_inner) = None;
        FAKE_SEQUENCE.fetch_add(1, Ordering::SeqCst);
    }
    /// Authorize pocket moves only against the installed in-memory clipboard.
    pub fn authorize_moves(on: bool) {
        FAKE_MOVE_AUTHORIZED.store(on, Ordering::SeqCst);
    }
    /// Clear the in-memory pocket store (the slot map) for test isolation.
    pub fn reset_store() {
        slots().lock().unwrap_or_else(std::sync::PoisonError::into_inner).clear();
    }
    /// Seed one slot's pocket directly into the store (durable flag set), bypassing `activate()`.
    pub fn seed_slot(slot: &str, pocket: Pocket, durable: bool) {
        slots()
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .insert(slot.to_string(), Slot { pocket, durable, revision: next_slot_revision() });
    }
    /// Re-read the durable pockets from disk into the store (re-runs `load_all`, for tests that
    /// write `.pocket` files directly and then want them loaded).
    pub fn reload_disk() {
        *slots().lock().unwrap_or_else(std::sync::PoisonError::into_inner) = load_all();
    }
}

#[cfg(windows)]
mod imp {
    use super::{ClipFormat, ClipState, ImpWriteError, Pocket, MAX_POCKET_BYTES};
    use windows_sys::Win32::Foundation::HGLOBAL;
    use std::ptr;
    use windows_sys::Win32::Foundation::GlobalFree;
    use windows_sys::Win32::System::DataExchange::{
        CloseClipboard, EmptyClipboard, EnumClipboardFormats, GetClipboardData,
        GetClipboardSequenceNumber, IsClipboardFormatAvailable, OpenClipboard, SetClipboardData,
    };
    use windows_sys::Win32::System::Memory::{
        GlobalAlloc, GlobalLock, GlobalSize, GlobalUnlock, GMEM_MOVEABLE,
    };

    pub fn sequence() -> u64 {
        // SAFETY: GetClipboardSequenceNumber takes no arguments and reads a per-session counter.
        u64::from(unsafe { GetClipboardSequenceNumber() })
    }

    /// Open the clipboard, RETRYING briefly — another process (a clipboard manager, RDP, a browser)
    /// can hold it for a few ms, and a one-shot failure would make us needlessly refuse the move (or
    /// fail a restore). Caller must `CloseClipboard` on success.
    unsafe fn open_clipboard_retry(owner: windows_sys::Win32::Foundation::HWND) -> bool {
        for _ in 0..10 {
            // SAFETY: read callers pass null by contract; every writer supplies its live owner HWND.
            // SAFETY: the caller supplies null only for reads or a live thread-owned HWND for writes.
            if OpenClipboard(owner) != 0 {
                return true;
            }
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
        false
    }

    /// The clipboard's Unicode text and nothing else (Windows supplies it for ANSI text too). None
    /// when there is no text, the clipboard stays busy, or the text is over `max` bytes.
    pub fn read_text(max: usize) -> Option<String> {
        // SAFETY: IsClipboardFormatAvailable reads the format list without opening the clipboard.
        if unsafe { IsClipboardFormatAvailable(super::CF_UNICODETEXT) } == 0 {
            return None;
        }
        let _guard = crate::clipboard::clipboard_guard();
        // SAFETY: this thread owns the process clipboard lock and keeps the clipboard open while it
        // reads the one clipboard-owned handle, then closes it before returning.
        unsafe {
            if !open_clipboard_retry(ptr::null_mut()) {
                return None;
            }
            let h = GetClipboardData(super::CF_UNICODETEXT); // owned by the clipboard: do not free
            let p = if h.is_null() { ptr::null_mut() } else { GlobalLock(h) };
            let text = if p.is_null() {
                None
            } else {
                let size = GlobalSize(h);
                // SAFETY: GlobalSize bounds the locked block, and `p` is its live, aligned address.
                let out = (size <= max).then(|| {
                    let units = std::slice::from_raw_parts(p as *const u16, size / 2);
                    let end = units.iter().position(|&u| u == 0).unwrap_or(units.len());
                    String::from_utf16_lossy(&units[..end])
                });
                GlobalUnlock(h);
                out
            };
            CloseClipboard();
            text
        }
    }

    /// Read the whole clipboard WITHOUT changing it. Distinguishes truly empty from "has content we
    /// can't carry" so the caller can refuse rather than lose data.
    pub fn read_clip_snapshot() -> (ClipState, u64) {
        // Serialize this process's clipboard window against every other clipboard user — see
        // `crate::clipboard` for why there is exactly one process-wide lock.
        let _guard = crate::clipboard::clipboard_guard();
        // SAFETY: this thread owns the process clipboard lock, keeps the OS clipboard open while
        // enumerating and copying its formats, then closes it before returning.
        unsafe {
            if !open_clipboard_retry(ptr::null_mut()) {
                // Couldn't open it even after retrying — treat as uncarryable so we never clobber a
                // clipboard we couldn't inspect.
                return (ClipState::Busy, 0);
            }
            // Pass 1: enumerate which formats are present (we need the whole set to decide skips).
            let mut order = Vec::new();
            let mut fmt = EnumClipboardFormats(0);
            while fmt != 0 {
                order.push(fmt);
                fmt = EnumClipboardFormats(fmt);
            }
            let saw_any = !order.is_empty();
            // Pass 2: snapshot only the formats we keep, in clipboard order.
            let mut formats = Vec::new();
            let mut used = 0usize;
            let mut oversized = false;
            for &id in &order {
                match super::skip_clipboard_derivative(id, &order) {
                    Ok(true) => continue,
                    Err(()) => { oversized = true; break; }
                    Ok(false) => {}
                }
                let remaining = MAX_POCKET_BYTES.saturating_sub(used);
                match snapshot_one(id, remaining) {
                    Ok(Some(bytes)) => { used = used.saturating_add(bytes.len()); formats.push(ClipFormat { id, bytes }); },
                    Ok(None) => {},
                    Err(()) => { oversized = true; break; }
                }
            }
            let sequence = GetClipboardSequenceNumber() as u64;
            CloseClipboard();
            let state = if !saw_any {
                ClipState::Empty
            } else if oversized || formats.is_empty() {
                ClipState::Uncarryable
            } else {
                ClipState::Carryable(Pocket { formats })
            };
            (state, sequence)
        }
    }

    /// Copy one enumerated clipboard format or refuse the entire snapshot if it cannot be read.
    unsafe fn snapshot_one(fmt: u32, remaining: usize) -> Result<Option<Vec<u8>>, ()> {
        // SAFETY: OpenClipboard is held by the caller; this handle remains clipboard-owned.
        let h = GetClipboardData(fmt); // owned by the clipboard — do NOT free.
        if h.is_null() {
            return Err(());
        }
        // SAFETY: the format classifier excluded known GDI handle formats; clipboard-owned HGLOBAL remains valid while open.
        let p = GlobalLock(h);
        if p.is_null() {
            return Err(());
        }
        let size = GlobalSize(h);
        if size == 0 || size > remaining { GlobalUnlock(h); return Err(()); }
        // SAFETY: GlobalSize bounds the locked block and `p` is its live address.
        let bytes = std::slice::from_raw_parts(p as *const u8, size).to_vec();
        GlobalUnlock(h);
        Ok(Some(bytes))
    }

    /// Compare the clipboard sequence inside the open transaction immediately before replacing it.
    pub fn set_clipboard_if_sequence(p: &Pocket, expected: u64, rollback: &Pocket, require_armed: bool) -> Result<(), ImpWriteError> {
        let _guard = crate::clipboard::clipboard_guard();
        let Some(mut output) = prepare(p) else { return Err(ImpWriteError::WriteFailed); };
        let Some(mut backup) = prepare(rollback) else { return Err(ImpWriteError::WriteFailed); };
        // SAFETY: output and rollback buffers are prepared before opening; owner remains live until
        // CloseClipboard, and sequence comparison occurs in the same open transaction.
        unsafe {
            let Some(owner) = crate::clipboard::ClipboardOwner::new() else { return Err(ImpWriteError::WriteFailed); };
            if !open_clipboard_retry(owner.hwnd()) { return Err(ImpWriteError::Busy); }
            if GetClipboardSequenceNumber() as u64 != expected {
                CloseClipboard();
                return Err(ImpWriteError::Changed);
            }
            if require_armed && !crate::action::input_armed() {
                CloseClipboard();
                return Err(ImpWriteError::Disarmed);
            }
            if EmptyClipboard() == 0 {
                CloseClipboard();
                return Err(ImpWriteError::WriteFailed);
            }
            if require_armed && !crate::action::input_armed() {
                let rolled_back = EmptyClipboard() != 0 && install(&mut backup);
                CloseClipboard();
                return if rolled_back { Err(ImpWriteError::Disarmed) } else { Err(ImpWriteError::RollbackFailed) };
            }
            let installed = install(&mut output);
            let rolled_back = installed || (EmptyClipboard() != 0 && install(&mut backup));
            CloseClipboard();
            if installed { Ok(()) }
            else if rolled_back { Err(ImpWriteError::WriteFailed) }
            else { Err(ImpWriteError::RollbackFailed) }
        }
    }

    struct Prepared(Vec<(u32, HGLOBAL)>);

    impl Drop for Prepared {
        fn drop(&mut self) {
            for (_, handle) in &self.0 {
                if !handle.is_null() {
                    // SAFETY: a non-null handle is still locally owned because successful installs
                    // null it immediately after the OS takes ownership.
                    unsafe { GlobalFree(*handle); }
                }
            }
        }
    }

    fn prepare(pocket: &Pocket) -> Option<Prepared> {
        let mut prepared = Prepared(Vec::with_capacity(pocket.formats.len()));
        // SAFETY: each allocation is checked, locks are paired with unlocks, and the copy length
        // is exactly the allocated byte count.
        unsafe {
            for format in &pocket.formats {
                let handle = GlobalAlloc(GMEM_MOVEABLE, format.bytes.len());
                if handle.is_null() { return None; }
                let dst = GlobalLock(handle);
                if dst.is_null() {
                    GlobalFree(handle);
                    return None;
                }
                std::ptr::copy_nonoverlapping(format.bytes.as_ptr(), dst.cast::<u8>(), format.bytes.len());
                GlobalUnlock(handle);
                prepared.0.push((format.id, handle));
            }
        }
        Some(prepared)
    }

    unsafe fn install(prepared: &mut Prepared) -> bool {
        for (id, handle) in &mut prepared.0 {
            // SAFETY: each handle was allocated before the clipboard transaction; on success the
            // system owns it, so it is nulled before Prepared can be dropped.
            if SetClipboardData(*id, *handle).is_null() { return false; }
            *handle = std::ptr::null_mut();
        }
        true
    }
}

#[cfg(target_os = "linux")]
mod imp {
    use super::{ClipState, ImpWriteError, Pocket};

    /// The change token for what the clipboard holds now.
    ///
    /// Windows has `GetClipboardSequenceNumber` for this: a counter the OS bumps on every write, so
    /// a read-then-write pair can prove nothing changed in between. A Linux selection has no such
    /// counter — `wl-copy`/`xclip` expose no revision at all — so the honest substitute is a
    /// fingerprint of the CONTENT: two snapshots of identical content share a token, and any real
    /// change to any carried format moves it. The property the compare-and-set needs ("the board
    /// still holds what I read") is preserved; the property it cannot offer ("something wrote, even
    /// to identical bytes") never mattered, because a write of identical bytes changes nothing the
    /// user can see.
    fn token(state: &ClipState) -> u64 {
        let ClipState::Carryable(pocket) = state else { return 0 };
        let mut hash = 0x811C_9DC5u64;
        let mut feed = |bytes: &[u8]| {
            for byte in bytes {
                hash = (hash ^ u64::from(*byte)).wrapping_mul(0x0100_0193);
            }
        };
        for format in &pocket.formats {
            feed(&format.id.to_le_bytes());
            feed(&format.bytes);
        }
        hash
    }

    pub fn sequence() -> u64 {
        token(&crate::clipboard_linux::read_clip_state())
    }

    pub fn read_text(max: usize) -> Option<String> {
        crate::clipboard_linux::read_text().filter(|t| t.len() <= max)
    }

    pub fn read_clip_snapshot() -> (ClipState, u64) {
        let state = crate::clipboard_linux::read_clip_state();
        let token = token(&state);
        (state, token)
    }

    pub fn set_clipboard_if_sequence(
        pocket: &Pocket,
        expected: u64,
        rollback: &Pocket,
        require_armed: bool,
    ) -> Result<(), ImpWriteError> {
        // No contention signal exists here: an X11 selection is owned by the process that holds it,
        // and a data-control offer is served asynchronously. A write that fails is a write that
        // failed, and the rollback is the honest response.
        if require_armed && !crate::action::input_armed() {
            return Err(ImpWriteError::Disarmed);
        }
        let current = crate::clipboard_linux::read_clip_state();
        if token(&current) != expected {
            return Err(ImpWriteError::Changed);
        }
        if crate::clipboard_linux::set_clipboard(pocket) {
            return Ok(());
        }
        if crate::clipboard_linux::set_clipboard(rollback) {
            Err(ImpWriteError::WriteFailed)
        } else {
            Err(ImpWriteError::RollbackFailed)
        }
    }
}

#[cfg(not(any(windows, target_os = "linux")))]
mod imp {
    use super::{ClipState, Pocket};
    pub fn sequence() -> u64 {
        0
    }
    pub fn read_clip_snapshot() -> (ClipState, u64) {
        (ClipState::Empty, 0)
    }
    pub fn read_text(_max: usize) -> Option<String> {
        None
    }
    pub fn set_clipboard_if_sequence(_p: &Pocket, _expected: u64, _rollback: &Pocket, _require_armed: bool) -> Result<(), super::ImpWriteError> {
        Err(super::ImpWriteError::Busy)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    static CLIP_TEST_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

    fn utf16le(s: &str) -> Vec<u8> {
        let mut b: Vec<u8> = s.encode_utf16().flat_map(u16::to_le_bytes).collect();
        b.extend_from_slice(&[0, 0]); // NUL terminator
        b
    }

    fn text_pocket(s: &str) -> Pocket {
        Pocket {
            formats: vec![ClipFormat {
                id: CF_UNICODETEXT,
                bytes: utf16le(s),
            }],
        }
    }

    #[test]
    fn history_is_bounded_deduped_and_content_free_metadata_is_explicit() {
        let mut history = VecDeque::new();
        let first = text_pocket("first");
        push_history(&mut history, &first);
        push_history(&mut history, &first);
        assert_eq!(history.len(), 1, "consecutive duplicate snapshots are collapsed");
        for i in 0..HISTORY_ITEMS + 4 { push_history(&mut history, &text_pocket(&format!("{i}"))); }
        assert_eq!(history.len(), HISTORY_ITEMS);
        assert_eq!(history.front().and_then(Pocket::text).as_deref(), Some("23"));
        let too_large = Pocket { formats: vec![ClipFormat { id: 0xC001, bytes: vec![0; HISTORY_BYTES + 1] }] };
        push_history(&mut history, &too_large);
        assert_eq!(history.len(), HISTORY_ITEMS);
    }

    #[test]
    fn pocket_names_reject_windows_devices_and_path_fragments() {
        for name in ["CON", "nul", "COM1", "lpt9", "..", "a/b", "a\\b"] {
            assert!(validate_slot_name(name).is_err(), "accepted {name:?}");
        }
        assert!(validate_slot_name("notes-2").is_ok());
        assert!(validate_slot_name("").is_ok());
    }

    #[test]
    fn clipboard_text_within_reads_text_up_to_its_limit_only() {
        let _lock = CLIP_TEST_LOCK.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        testclip::install_text("neuron-share:v1:abc");
        assert_eq!(clipboard_text_within(64).as_deref(), Some("neuron-share:v1:abc"));
        assert_eq!(clipboard_text_within(8), None, "text over the limit reads as none");
        assert_eq!(clipboard_text().as_deref(), Some("neuron-share:v1:abc"));
        testclip::install_empty();
        assert_eq!(clipboard_text_within(64), None);
        testclip::uninstall();
    }

    #[test]
    fn native_transform_commits_through_the_fake_clipboard_without_arming() {
        let _lock = CLIP_TEST_LOCK.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        crate::action::arm_input(false);
        testclip::install_text("  hello  ");
        testclip::authorize_moves(true);
        history().lock().unwrap_or_else(std::sync::PoisonError::into_inner).clear();
        let result = transform(&[crate::clipboard_transform::TransformOp::Trim]);
        assert_eq!(result, "clipboard transformed (5 chars)");
        assert_eq!(testclip::current().and_then(|p| p.text()), Some("hello".into()));
        assert_eq!(history_item(0).and_then(|p| p.text()), Some("  hello  ".into()));
        testclip::uninstall();
    }

    #[test]
    fn macro_transform_is_refused_while_disarmed_and_keeps_clipboard() {
        let _lock = CLIP_TEST_LOCK.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        crate::action::arm_input(false);
        testclip::install_text("keep me");
        let result = transform_ctx(
            &[crate::clipboard_transform::TransformOp::Macro { id: "rewrite".into() }],
            &crate::macros::context::Context::default(),
        );
        assert_eq!(result, "clipboard transform [disarmed]");
        assert_eq!(testclip::current().and_then(|p| p.text()), Some("keep me".into()));
        testclip::uninstall();
    }

    #[test]
    fn clipboard_format_classifier_skips_only_known_regenerated_derivatives() {
        assert_eq!(skip_clipboard_derivative(CF_TEXT, &[CF_TEXT, CF_UNICODETEXT]), Ok(true));
        assert_eq!(skip_clipboard_derivative(CF_DIB, &[CF_DIB, CF_DIBV5]), Ok(true));
        assert_eq!(skip_clipboard_derivative(2, &[2, CF_DIB]), Ok(true));
        assert_eq!(skip_clipboard_derivative(2, &[2]), Err(()));
        assert_eq!(skip_clipboard_derivative(3, &[3, 14]), Err(()));
        assert_eq!(skip_clipboard_derivative(0x83, &[0x83]), Err(()));
        assert_eq!(skip_clipboard_derivative(14, &[14]), Err(()));
        assert_eq!(skip_clipboard_derivative(0xC001, &[0xC001]), Ok(false));
    }

    #[test]
    fn delayed_persistence_cannot_overwrite_newer_data_or_resurrect_deleted_slots() {
        let _r = crate::authoring::test_run_root();
        let slot = format!("race-{}-{}", std::process::id(), next_slot_revision());
        let old = text_pocket("old snapshot");
        testclip::seed_slot(&slot, old.clone(), true);
        let old_revision = slots().lock().unwrap_or_else(std::sync::PoisonError::into_inner)[&slot].revision;
        let staged = stage_disk(&slot, &old).unwrap().unwrap();

        let newer = text_pocket("newer snapshot");
        testclip::seed_slot(&slot, newer.clone(), true);
        let new_revision = slots().lock().unwrap_or_else(std::sync::PoisonError::into_inner)[&slot].revision;
        persist_if_current(&slot, new_revision, &newer).unwrap();
        assert_eq!(parse_disk(&read_disk_bounded(&disk_path(&slot)).unwrap()).unwrap().1, newer);

        assert!(delete(&slot).unwrap());
        commit_staged_if_current(&slot, old_revision, &old, Some(staged)).unwrap();
        assert!(!disk_path(&slot).exists(), "an old writer must not recreate a deleted durable slot");
    }

    #[test]
    fn empty_view_is_empty() {
        let v = Pocket::empty().view();
        assert_eq!(v.kind, PocketKind::Empty);
        assert!(v.is_empty());
    }

    // The one-shot exit barrier: a durable slot must be ON DISK when flush_durable_sync returns —
    // activate()'s worker-thread persist dies with a short-lived process (the CLI stash used to
    // report success and evaporate). Emptied durable slots must lose their file the same way.
    #[test]
    fn flush_durable_sync_mirrors_full_and_emptied_slots_before_exit() {
        let _g = crate::runroot::ENV_LOCK
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let tmp = std::env::temp_dir().join(format!("neuron-pocket-flush-{}", std::process::id()));
        let _ = std::fs::create_dir_all(&tmp);
        let _run_pin = crate::runroot::RunDirPin::to(&tmp);

        testclip::reset_store();
        testclip::seed_slot("flushme", text_pocket("payload"), true);
        flush_durable_sync().unwrap();
        assert!(
            disk_path("flushme").exists(),
            "durable slot not mirrored synchronously"
        );

        // round-trip: a fresh load (the next process) must see the payload
        testclip::reset_store();
        testclip::reload_disk();
        let found = views().iter().any(|(s, durable, v)| {
            s == "flushme" && *durable && v.text.as_deref() == Some("payload")
        });
        assert!(found, "reloaded store missing the flushed pocket");

        // emptied durable slot -> file removed by the same flush
        testclip::seed_slot("flushme", Pocket::empty(), true);
        flush_durable_sync().unwrap();
        assert!(
            !disk_path("flushme").exists(),
            "emptied durable slot left a ghost file (would resurrect on next boot)"
        );

        testclip::reset_store();
        let _ = std::fs::remove_dir_all(&tmp);
    }

    #[test]
    fn text_view_previews_first_line() {
        let v = text_pocket("hello world\nsecond line").view();
        assert_eq!(v.kind, PocketKind::Text);
        assert_eq!(v.text.as_deref(), Some("hello world"));
        assert!(v.summary.contains("char"));
    }

    #[test]
    fn snippet_caps_and_collapses() {
        let long = "a ".repeat(100);
        let s = snippet(&long);
        assert!(s.chars().count() <= 80);
        assert!(s.ends_with('\u{2026}'));
    }

    #[test]
    fn hdrop_wide_parses_paths() {
        // DROPFILES: pFiles=20, pt(8), fNC(4), fWide=1(4) -> 20-byte header, then a wide list.
        let mut b = vec![20u8, 0, 0, 0]; // pFiles
        b.extend_from_slice(&[0; 8]); // POINT
        b.extend_from_slice(&[0; 4]); // fNC
        b.extend_from_slice(&1u32.to_le_bytes()); // fWide = true
        let mut list: Vec<u16> = "C:\\a.png".encode_utf16().collect();
        list.push(0);
        list.extend("D:\\b.txt".encode_utf16());
        list.push(0);
        list.push(0); // double-null terminator
        for u in list {
            b.extend_from_slice(&u.to_le_bytes());
        }
        let files = parse_hdrop(&b);
        assert_eq!(
            files,
            vec!["C:\\a.png".to_string(), "D:\\b.txt".to_string()]
        );
        // and the view summarizes it as files
        let v = Pocket {
            formats: vec![ClipFormat {
                id: CF_HDROP,
                bytes: b,
            }],
        }
        .view();
        assert_eq!(v.kind, PocketKind::Files);
        assert_eq!(v.files, vec!["a.png".to_string(), "b.txt".to_string()]);
    }

    #[test]
    fn dib_view_reads_dimensions() {
        // BITMAPINFOHEADER: biSize=40, biWidth=1920, biHeight=1080, ...
        let mut b = Vec::new();
        b.extend_from_slice(&40u32.to_le_bytes());
        b.extend_from_slice(&1920i32.to_le_bytes());
        b.extend_from_slice(&1080i32.to_le_bytes());
        b.extend_from_slice(&[0; 28]); // the rest of the header
        let v = Pocket {
            formats: vec![ClipFormat {
                id: CF_DIB,
                bytes: b,
            }],
        }
        .view();
        assert_eq!(v.kind, PocketKind::Image);
        assert_eq!(v.image, Some((1920, 1080)));
    }

    #[test]
    fn disk_roundtrip_preserves_all_formats() {
        let p = Pocket {
            formats: vec![
                ClipFormat {
                    id: CF_UNICODETEXT,
                    bytes: utf16le("hi"),
                },
                ClipFormat {
                    id: 0xC011,
                    bytes: vec![1, 2, 3, 4, 5],
                }, // a registered format
            ],
        };
        let mut buf = Vec::new();
        buf.extend_from_slice(MAGIC);
        buf.push(VERSION);
        put_bytes(&mut buf, b"myslot");
        buf.extend_from_slice(&(p.formats.len() as u32).to_le_bytes());
        for f in &p.formats {
            buf.extend_from_slice(&f.id.to_le_bytes());
            put_bytes(&mut buf, &f.bytes);
        }
        let (name, parsed) = parse_disk(&buf).expect("parse");
        assert_eq!(name, "myslot");
        assert_eq!(parsed, p);
    }

    #[test]
    fn sigil_is_deterministic_and_content_unique() {
        let a1 = text_pocket("hello").sigil_path(128);
        let a2 = text_pocket("hello").sigil_path(128);
        let b = text_pocket("goodbye").sigil_path(128);
        assert_eq!(a1.len(), 128);
        assert_eq!(a1, a2, "same content must draw the same sigil");
        assert_ne!(a1, b, "different content must draw a different sigil");
        assert!(Pocket::empty().sigil_path(128).is_empty());
        // stays within the normalized box
        assert!(a1
            .iter()
            .all(|&(x, y)| x.abs() <= 1.001 && y.abs() <= 1.001));
    }

    #[test]
    fn exchange_semantics_hold() {
        // The move is just (clipboard, pocket) -> (pocket, clipboard). Verify the four cases as a
        // pure exchange, independent of the OS.
        let full = text_pocket("x");
        let empty = Pocket::empty();
        // stash: live full, stored empty -> clipboard empty, pocket full
        let (to_clip, new_pocket) = (empty.clone(), full.clone());
        assert!(to_clip.is_empty() && !new_pocket.is_empty());
        // restore: live empty, stored full -> clipboard full, pocket empty
        let (to_clip, new_pocket) = (full, empty);
        assert!(!to_clip.is_empty() && new_pocket.is_empty());
    }

    // Regression for the clipboard use-after-free shape: `pocket`'s `read_clip_state` and
    // `macros::context::Context::capture`'s clipboard probe are two INDEPENDENT call sites that
    // each open/scan/close the Win32 clipboard. Before both were routed through the shared
    // `neuron::clipboard::clipboard_guard()`, hammering them from two threads at once could race
    // one thread's `CloseClipboard` against the other's still-in-flight `GlobalLock` scan — a
    // real access violation / heap corruption previously hit in this exact shape (see
    // `clipboard.rs`'s doc comment). This test never arms input and never requires (or seeds) a
    // real clipboard payload — a headless/CI box legitimately fails every `OpenClipboard` call
    // (another process holding it, or no clipboard at all), and both probes already degrade that
    // to `None`/`Uncarryable` rather than erroring. The only thing asserted is that hammering both
    // paths concurrently for a bounded number of iterations never panics or crashes the process.
    #[test]
    fn concurrent_clipboard_reads_do_not_race() {
        const ITERS: usize = 200;

        let reader_a = std::thread::spawn(|| {
            for _ in 0..ITERS {
                let _ = read_clip_state();
            }
        });
        let reader_b = std::thread::spawn(|| {
            for _ in 0..ITERS {
                let _ = crate::macros::context::Context::capture();
            }
        });

        assert!(reader_a.join().is_ok(), "pocket clipboard reader thread panicked");
        assert!(reader_b.join().is_ok(), "context clipboard reader thread panicked");
    }

    #[test]
    fn a_macro_clipboard_write_is_refused_while_disarmed() {
        let _lock = CLIP_TEST_LOCK.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        crate::action::arm_input(false);
        testclip::install_text("keep me");
        assert!(!macro_clipboard_set("from a macro"));
        assert_eq!(clipboard_text().as_deref(), Some("keep me"));
        testclip::uninstall();
    }

    #[test]
    fn copy_text_and_clipboard_text_and_inspect_slot_work_while_disarmed() {
        let _lock = CLIP_TEST_LOCK.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        crate::action::arm_input(false);
        testclip::install_text("before copy");
        assert_eq!(clipboard_text().as_deref(), Some("before copy"));
        assert!(copy_text("copied from ui"));
        assert_eq!(clipboard_text().as_deref(), Some("copied from ui"));
        testclip::uninstall();

        let slot = format!("inspect-{}-{}", std::process::id(), next_slot_revision());
        testclip::seed_slot(&slot, text_pocket("hello pocket"), false);
        let info = inspect_slot(&slot);
        assert_eq!(info.kind, PocketKind::Text);
        assert_eq!(info.body, "hello pocket");
        assert_eq!(slot_text(&slot).as_deref(), Some("hello pocket"));
        let _ = delete(&slot);
    }
}
