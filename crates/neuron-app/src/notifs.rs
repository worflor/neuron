// SPDX-FileCopyrightText: 2026 Woflo Labs
// SPDX-License-Identifier: GPL-3.0-or-later
// Additional permission: Neuron-Woflo exception; see repository-root LICENSE.md.

//! The NOTIFICATION ENGINE — the consumer end of [`neuron::confirm`].
//!
//! A dedicated thread drains the confirmation channel and, for each one, does TWO independent things
//! (the two-axis model): it plays an audio cue (if the audio axis is on) and shows a card (if the
//! placement axis isn't "off"). Either, both, or neither — "sound-only" is just audio-on with
//! placement off. Rapid repeats COALESCE the card in place AND walk the tone up the pentatonic, so
//! cycling DPI is one card that updates and a rising run of tones — never a stack of five, never a
//! jackhammer.
//!
//! The card draws in its own value-hierarchy card grammar (`draw_notify_card`) on its own overlay; the sound is the
//! `neuron::tone` synth driven through [`crate::sound`]. Both are gated by the live prefs on every
//! confirmation, so toggles take effect immediately.

use crate::overlay::{DigestView, NotifySlot, WedgeGlyph};
use crate::prefs::{Prefs, StackMode};
use crate::sound::SoundEngine;
use neuron::confirm::{Confirmation, Kind, Shape};
use neuron::tone::{pentatonic_hz, Timbre};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::mpsc::{Receiver, RecvTimeoutError, SyncSender};
use std::sync::OnceLock;
use std::time::{Duration, Instant};

/// THE ONE NOTIFICATION INPUT — everything informational rides this single channel into the engine,
/// so confirmations, macro notifies, AND the beacon's ask ANNOUNCEMENT are all SLOTS in the one
/// stack. Only the interactive answer WHEEL (the radial you flick) stays a separate surface.
///
///   * `Confirm` — a state-change confirmation (or a macro notify, which is just a `Kind::Macro`
///     `Confirmation`). `confirm::set_sink` stays pure: a tiny forwarder thread (see [`run`]'s setup
///     in `main`) maps each `Confirmation` it drains into a `Note::Confirm` here, so the core never
///     learns the engine's enum.
///   * `Ask` — the beacon raises a macro's `neuron.ask(...)` as a PERSISTENT card (no auto-expire);
///     it lives until a matching `ClearAsk` removes it. Identified by `ask:{pid}` so a re-post
///     coalesces and `clear_ask` can find it.
///   * `ClearAsk` — the beacon answered / passed / timed out / retired the ask: drop its card.
#[derive(Clone)]
pub enum Note {
    Confirm(Confirmation),
    Ask {
        pid: u64,
        macro_id: String,
        question: String,
        grammar: String,
    },
    ClearAsk {
        pid: u64,
    },
}

/// The notification engine's own sender, stored so a macro's `neuron.notify()` ([`post_macro`]) and
/// the beacon's ask ([`post_ask`]/[`clear_ask`]) can post onto the SAME surface confirmations use.
/// Set once at startup (in `main`, beside `confirm::set_sink` + the forwarder).
static NOTE_SINK: OnceLock<SyncSender<Note>> = OnceLock::new();

/// Out-of-band pending `ClearAsk` set so a burst saturating `NOTE_SINK` can never drop a clear
/// and permanently strand a persistent ask card on screen.
fn pending_clear_asks() -> &'static std::sync::Mutex<std::collections::HashSet<u64>> {
    static SET: OnceLock<std::sync::Mutex<std::collections::HashSet<u64>>> = OnceLock::new();
    SET.get_or_init(|| std::sync::Mutex::new(std::collections::HashSet::new()))
}

/// Maximum buffered notifications waiting for the engine thread.
pub const NOTE_QUEUE_CAP: usize = 256;
/// Maximum retained non-ask card slots so bursts stay O(1) per ingest.
const MAX_SLOTS: usize = 32;
const MAX_MACRO_NOTIF_TEXT_BYTES: usize = 512;

fn truncate_str(s: &str, max_bytes: usize) -> String {
    if s.len() <= max_bytes {
        return s.to_string();
    }
    let mut end = max_bytes.saturating_sub(3).min(s.len());
    while end > 0 && !s.is_char_boundary(end) {
        end -= 1;
    }
    format!("{}...", &s[..end])
}

/// Hand the engine's `Note` sender to the macro-notify + ask paths. Called once at startup.
pub fn set_note_sink(tx: SyncSender<Note>) {
    let _ = NOTE_SINK.set(tx);
}

/// Post the beacon's ask ANNOUNCEMENT as a PERSISTENT card in the one notification stack — the same
/// pipeline as confirmations + macro notifies (everything informational is one system; only the
/// answer wheel stays separate). The card never auto-expires; it lives until [`clear_ask`] with the
/// same `pid` removes it, and a re-post coalesces in place (ident `ask:{pid}`). The beacon calls this
/// once when an ask is presented; the WHEEL (the thing you flick) is still drawn on the beacon's own
/// overlay — only the waiting ANNOUNCEMENT moved here.
pub fn post_ask(pid: u64, macro_id: &str, question: &str, grammar: &str) {
    pending_clear_asks()
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .remove(&pid);
    let Some(tx) = NOTE_SINK.get() else {
        return;
    };
    let _ = tx.try_send(Note::Ask {
        pid,
        macro_id: truncate_str(macro_id, 128),
        question: truncate_str(question, MAX_MACRO_NOTIF_TEXT_BYTES),
        grammar: truncate_str(grammar, 128),
    });
}

/// Remove the persistent ask card for `pid` from the stack — the beacon calls this on EVERY exit
/// (answered / passed / timeout / retire / stop / superseded), so an ask card never strands.
pub fn clear_ask(pid: u64) {
    pending_clear_asks()
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .insert(pid);
    if let Some(tx) = NOTE_SINK.get() {
        let _ = tx.try_send(Note::ClearAsk { pid });
    }
}

/// A monotonic sequence so each macro notify gets a UNIQUE ident — see [`post_macro`].
static MACRO_SEQ: AtomicU64 = AtomicU64::new(0);

/// Show a macro's `neuron.notify()` line as a card on the notification surface — the same crafted
/// over-game card confirmations use, not only the in-app status line. Built HERE (the app layer), NOT
/// via a `confirm::` constructor, so the core's "a notice needs a real change — no post-arbitrary-text"
/// model stays pure: the macro layer (the user's own code) is the one legitimate free-text source.
///
/// Each call gets a UNIQUE ident (`macro:{id}:{seq}`), so an LLM macro that emits several distinct
/// `neuron.notify()` lines becomes several SEPARATE stacked cards — none collapsed into one (the user
/// must never miss a line). The macro API itself is unchanged: no new argument, no new host protocol —
/// the uniqueness is invented entirely on this side. It rides the same engine, so the live `Kind::Macro`
/// notif toggle gates it exactly like every other card.
pub fn post_macro(id: &str, text: &str) {
    let Some(tx) = NOTE_SINK.get() else {
        return;
    };
    let title = if id.is_empty() || id == "?" {
        "Macro".to_string()
    } else {
        truncate_str(id, 128)
    };
    let seq = MACRO_SEQ.fetch_add(1, Ordering::Relaxed);
    let _ = tx.try_send(Note::Confirm(Confirmation {
        kind: Kind::Macro,
        shape: Shape::Discrete {
            label: truncate_str(text, MAX_MACRO_NOTIF_TEXT_BYTES),
        },
        title,
        ident: format!("macro:{}:{seq}", truncate_str(id, 128)),
        prev: None,
        target: None,
        dpi_stages: Vec::new(),
    }));
}

// ── THE STACK ENGINE — timings + animation params (all hand-rolled, ticked off a ~60fps loop) ──
// SNAPPY is the bar: fast, decisive, smoothly interpolated. Entry slides+fades in (~170ms ease-out);
// exit fades + collapses the gap (~150ms); a coalesce BUMP pulses the card (~120ms); the column
// REFLOW eases each card to its target slot (~150ms crisp spring, overshoot-free). The HOLD is
// where snappy stops being a virtue: a confirmation is read out of the corner of an eye mid-game,
// and at the old 1200ms a glance that started when the card landed missed it (measured live —
// a 900ms-late screenshot caught nothing, twice). Motion stays fast; the dwell breathes.

/// How long a card holds at full strength before it begins leaving (reset by a coalesce).
const HOLD: Duration = Duration::from_millis(2500);
/// Entry animation length (slide-in + fade-up).
const ENTER_MS: f32 = 170.0;
/// Exit animation length (fade + height-collapse so the column closes the gap).
const LEAVE_MS: f32 = 150.0;
/// Coalesce-bump length (the scale pulse + value flash on the card that updated).
const BUMP_MS: f32 = 120.0;
/// What fraction of [`LEAVE_MS`] the FADE gets. The collapse still runs the full window (it owns
/// closing the column gap); the card is visually gone by ~60% of it, so nobody watches the squash.
const LEAVE_FADE_FRAC: f32 = 0.6;
/// Reflow spring constant — fraction of the remaining gap closed per 60Hz tick (≈150ms settle).
/// Crisp, not bouncy: a simple exponential approach, no overshoot. Applied with a dt-normalized
/// exponent so a slower tick still settles in the same wall time.
const REFLOW_K: f32 = 0.32;
/// The engine's tick period while any note is alive (≈60fps).
const TICK: Duration = Duration::from_millis(16);
/// Stack mode keeps at most this many LIVE cards; the rest become the "+N more" tail.
const STACK_CAP: usize = 4;

/// The musical key: A4 + 3 semitones = C — a calm mid root for the pentatonic cues.
const ROOT: i32 = 3;
/// Cues within this window of the previous one form one rising phrase (the burst continuity); a
/// longer gap resets to each event's own leitmotif anchor.
const CUE_WINDOW: Duration = Duration::from_millis(1600);

/// A card's life stage in the stack. `Enter` and `Leave` run an animation; `Hold` is the at-rest
/// dwell that ends at the slot's `deadline` (reset on every coalesce).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Phase {
    Enter,
    Hold,
    Leave,
}

/// One live notification the engine is holding. Identity-coalesced by `ident`: a confirmation kind
/// ("dpi"/"profile"/…) coalesces in place (update + reset deadline + bump); a macro notify never
/// coalesces (its ident is unique per call), so an LLM's distinct lines all survive as separate
/// cards. Carries the card CONTENT plus the per-slot animation the engine eases each tick.
struct Slot {
    ident: String,
    kind: Kind,
    glyph: WedgeGlyph,
    // the card content (the value-hierarchy parts the overlay rasterizes).
    title: String,
    value: String,
    prev: String,
    dir: i8,
    fill: f32,
    prev_fill: f32,
    panel: bool,
    /// THE ASK card: a beacon's `neuron.ask(...)` announcement. PERSISTENT — it has no `deadline`
    /// countdown (never auto-leaves), lives until a `ClearAsk{pid}` pushes it to Leave, and the
    /// overlay draws it in the ask layout (the `?`/Ask glyph + the prominent question + the grammar
    /// row) instead of the value-hierarchy. Every other slot is `false`.
    is_ask: bool,
    /// bumped whenever the content above changes, so the overlay re-rasterizes only on a real change.
    rev: u64,
    phase: Phase,
    phase_since: Instant,
    /// when this slot leaves Hold for Leave (reset on each coalesce). IGNORED for an ask slot — an
    /// ask is persistent and only leaves on an explicit `ClearAsk`.
    deadline: Instant,
    /// the eased CURRENT column offset from the corner edge (animates toward `target_y`).
    cur_y: f32,
    /// a fresh-spawn flag so the first tick seeds `cur_y` from the entry slide rather than 0.
    seeded: bool,
    /// the coalesce bump's start (a brief scale pulse + value flash); far past = no bump.
    bump_since: Instant,
}

/// Drain confirmations forever, holding an identity-coalesced STACK of live notes and presenting them
/// in the user's chosen mode (Stack column / Latest swap / Digest summary). Returns only when the
/// channel's sender is dropped (app shutdown). The engine owns ALL timing: it ticks a ~60fps loop
/// while any note is alive, advancing phases + easing each slot's animation, and pushes the whole
/// slot list to the overlay each tick (which renders it). The AUDIO cue fires per note exactly as
/// before (a coalesce still plays its tone).
const OVERLAY_IDLE_DROP: Duration = Duration::from_secs(12);

/// How long [`run`] may stay blocked before dropping an idle [`SpellOverlay`], if any.
fn overlay_idle_wait(has_overlay: bool, empty_since: Option<Instant>, now: Instant) -> Option<Duration> {
    if !has_overlay {
        return None;
    }
    let Some(since) = empty_since else {
        return Some(OVERLAY_IDLE_DROP);
    };
    Some(OVERLAY_IDLE_DROP.saturating_sub(now.saturating_duration_since(since)))
}

pub fn run(rx: Receiver<Note>) {
    // The card overlay is created lazily and dropped after OVERLAY_IDLE_DROP idle; the audio
    // engine opens its output stream once up front (silent until struck).
    let mut overlay: Option<crate::overlay::SpellOverlay> = None;
    let mut empty_since: Option<Instant> = None;
    let mut sound = SoundEngine::new(crate::prefs::notif_volume());
    let mut music = Music::new();
    let mut slots: Vec<Slot> = Vec::new();
    let mut pushed_empty = false; // whether we've already told the overlay the stack went empty
    let mut last_tick: Option<Instant> = None; // the reflow spring's dt anchor (reset while idle)

    loop {
        // No live cards → wait at most until the idle overlay should be dropped, then block on
        // `rx.recv()` with zero wakeups.
        let recv = if slots.is_empty() {
            match overlay_idle_wait(overlay.is_some(), empty_since, Instant::now()) {
                Some(d) if d.is_zero() => {
                    overlay = None;
                    empty_since = None;
                    rx.recv().map_err(|_| RecvTimeoutError::Disconnected)
                }
                Some(rem) => rx.recv_timeout(rem),
                None => rx.recv().map_err(|_| RecvTimeoutError::Disconnected),
            }
        } else {
            rx.recv_timeout(TICK)
        };
        match recv {
            Ok(n) => handle_note(&mut slots, &mut sound, &mut music, n),
            Err(RecvTimeoutError::Timeout) => {} // just tick or drop idle overlay
            Err(RecvTimeoutError::Disconnected) => return,
        }
        // drain any other notes already queued (a burst) before we tick/animate, so a flood
        // coalesces/pushes in one pass rather than one card per tick.
        while let Ok(n) = rx.try_recv() {
            handle_note(&mut slots, &mut sound, &mut music, n);
        }
        let clears: Vec<u64> = {
            let mut set = pending_clear_asks()
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            if set.is_empty() {
                Vec::new()
            } else {
                set.drain().collect()
            }
        };
        for pid in clears {
            handle_note(&mut slots, &mut sound, &mut music, Note::ClearAsk { pid });
        }

        // advance phases + animation, then present.
        let p = Prefs::load_cached();
        let mode = p.notif_stack_mode();
        tick_phases(&mut slots, mode);
        if slots.is_empty() {
            if !pushed_empty {
                if let Some(ov) = overlay.as_ref() {
                    ov.end(); // the stack emptied — fade the overlay out.
                    empty_since = Some(Instant::now());
                }
                pushed_empty = true;
            }
            if overlay_idle_wait(overlay.is_some(), empty_since, Instant::now())
                .is_some_and(|d| d.is_zero())
            {
                overlay = None;
                empty_since = None;
            }
            last_tick = None; // start the spring fresh on the next card (no catapult from idle)
            continue;
        }
        pushed_empty = false;
        empty_since = None;
        // THE REAL ANCHOR — pass the user's ACTUAL (nx, ny) fractions to the overlay (NOT a snapped
        // corner). The overlay centres the column block on `nx` (clamped on-screen) and grows it from
        // `ny` (top half → down, bottom half → up), so a centre placement renders centred and a corner
        // placement hugs that corner. An ask-only stack still needs a place even when placement is
        // "off" for confirmations (the ask is never gated), so default to top-centre then.
        let (nx, ny) = p.notif_place_xy().unwrap_or((0.5, 0.0));
        let ov = overlay.get_or_insert_with(crate::overlay::SpellOverlay::spawn);
        // real elapsed dt (bounded) — the reflow spring is dt-normalized, so a stalled/drained
        // capture thread can't lag the column motion behind real wall time.
        let now = Instant::now();
        let dt = last_tick
            .map_or(1.0 / 60.0, |t| now.duration_since(t).as_secs_f32().clamp(0.0, 0.25));
        last_tick = Some(now);
        reflow(&mut slots, mode, dt); // ease the column toward its targets, then snapshot to the overlay
        let (slot_views, digest, tail) = present(&slots, mode);
        ov.stack(slot_views, mode_code(mode), (nx, ny), digest, tail);
    }
}

pub(crate) fn dispatch_dpi_flash(
    pid: u16,
    unit: &str,
    dpi: u16,
    stages: &[u16],
    on_static_done: Option<Box<dyn FnOnce(bool, neuron::lighting::Rgb, u32) + Send>>,
) -> Option<(neuron::lighting::Rgb, u32, crate::runtime::DpiFlashOutcome)> {
    if neuron::writes::writes_paused() {
        return None;
    }
    let base_rgb = crate::prefs::dpi_flash_rgb(
        &crate::prefs::dpi_flash_mode(),
        &crate::prefs::dpi_flash_color(),
        dpi,
        stages,
    );
    let rgb = crate::prefs::scale_dpi_flash_rgb(
        base_rgb,
        crate::prefs::dpi_flash_brightness(),
        crate::prefs::dpi_flash_saturation(),
    );
    let ms = crate::prefs::dpi_flash_ms();
    let dur = Duration::from_millis(u64::from(ms));
    let all = crate::prefs::dpi_flash_scope() == "all";
    let host_handled = crate::host::flash_dpi_cue(pid, unit, (rgb.r, rgb.g, rgb.b), dur, all);
    let local_cb: Option<Box<dyn FnOnce(bool) + Send>> = if host_handled {
        None
    } else {
        on_static_done.map(|cb| -> Box<dyn FnOnce(bool) + Send> {
            Box::new(move |painted| cb(painted, rgb, ms))
        })
    };
    let local_outcome = if all || (!host_handled && !crate::host::owns_surface(pid, unit)) {
        crate::runtime::flash_dpi_cue_local_with_callback(pid, unit, rgb, dur, all, local_cb)
    } else {
        crate::runtime::DpiFlashOutcome::NoSurface
    };
    let outcome = if host_handled || local_outcome == crate::runtime::DpiFlashOutcome::AppliedNow {
        crate::runtime::DpiFlashOutcome::AppliedNow
    } else if local_outcome == crate::runtime::DpiFlashOutcome::QueuedAsync {
        crate::runtime::DpiFlashOutcome::QueuedAsync
    } else {
        return None;
    };
    Some((rgb, ms, outcome))
}

fn dpi_flash_request(c: &Confirmation) -> Option<(u16, String, u16, Vec<u16>)> {
    let dpi = match c.shape {
        Shape::Ranged { value, .. } => value.round().clamp(100.0, 30_000.0) as u16,
        Shape::Discrete { .. } => return None,
    };
    let (pid, unit) = c.target.clone()?;
    let stages = if c.dpi_stages.is_empty() {
        neuron::feel_intent::get_unit(pid, &unit)
            .map(|i| i.stages)
            .unwrap_or_default()
    } else {
        c.dpi_stages.clone()
    };
    Some((pid, unit, dpi, stages))
}

fn trigger_dpi_flash(c: &Confirmation) {
    if !crate::prefs::dpi_flash_enabled() {
        return;
    }
    let Some((pid, unit, dpi, stages)) = dpi_flash_request(c) else {
        return;
    };
    let _ = dispatch_dpi_flash(pid, &unit, dpi, &stages, None);
}

/// Apply one [`Note`] to the live set: gate + audio + ingest a confirmation, post/coalesce a
/// persistent ask card, or push an ask to Leave on a clear. (The audio cue fires per confirmation
/// exactly as before; asks are silent here — the beacon owns the ask's own feedback.)
fn handle_note(slots: &mut Vec<Slot>, sound: &mut Option<SoundEngine>, music: &mut Music, n: Note) {
    match n {
        Note::Confirm(c) => {
            if c.kind == Kind::Dpi {
                trigger_dpi_flash(&c);
            }
            if let Some(act) = decide(&c) {
                if act.audio {
                    music.play(&c, sound, act.vol, act.tid);
                }
                if let Some(card) = act.card {
                    ingest(slots, card);
                }
            }
        }
        Note::Ask {
            pid,
            macro_id,
            question,
            grammar,
        } => ingest_ask(slots, pid, &macro_id, &question, &grammar),
        Note::ClearAsk { pid } => clear_ask_slot(slots, pid),
    }
}

/// Coalesce or push a new card into the live set. Identity by `ident`: a HIT updates the card data in
/// place (bump `rev` when content actually changed), resets the deadline, and marks a coalesce bump;
/// a MISS pushes a fresh `Enter` slot. (Confirmations coalesce by their kind ident; macro notifies
/// have unique idents so they never coalesce — each is its own card.)
fn ingest(slots: &mut Vec<Slot>, card: CardData) {
    let now = Instant::now();
    if let Some(s) = slots.iter_mut().find(|s| s.ident == card.ident) {
        // COALESCE — update content; bump the rev only if something visible changed.
        let changed = s.title != card.title
            || s.value != card.value
            || s.prev != card.prev
            || s.dir != card.dir
            || (s.fill - card.fill).abs() > 1e-4
            || (s.prev_fill - card.prev_fill).abs() > 1e-4
            || s.glyph != card.glyph;
        if changed {
            s.rev = s.rev.wrapping_add(1);
        }
        s.title = card.title;
        s.value = card.value;
        s.prev = card.prev;
        s.dir = card.dir;
        s.fill = card.fill;
        s.prev_fill = card.prev_fill;
        s.glyph = card.glyph;
        s.kind = card.kind;
        s.panel = card.panel;
        s.deadline = now + HOLD;
        s.bump_since = now; // a fresh changed-pulse
        if s.phase == Phase::Leave {
            // it was leaving but got refreshed — bring it back to Hold.
            s.phase = Phase::Hold;
            s.phase_since = now;
        }
        return;
    }
    // MISS — a new card, entering. Insert at the FRONT (newest nearest the corner).
    let non_ask = slots.iter().filter(|s| !s.is_ask).count();
    if non_ask >= MAX_SLOTS {
        if let Some(oldest) = slots.iter().rposition(|s| !s.is_ask) {
            slots.remove(oldest);
        }
    }
    slots.insert(
        0,
        Slot {
            ident: card.ident,
            kind: card.kind,
            glyph: card.glyph,
            title: card.title,
            value: card.value,
            prev: card.prev,
            dir: card.dir,
            fill: card.fill,
            prev_fill: card.prev_fill,
            panel: card.panel,
            is_ask: false,
            rev: 0,
            phase: Phase::Enter,
            phase_since: now,
            deadline: now + HOLD,
            cur_y: 0.0,
            seeded: false,
            bump_since: neuron::timing::ago(Duration::from_secs(10)),
        },
    );
}

/// Post (or coalesce) the beacon's PERSISTENT ask card. Identity `ask:{pid}`: a re-post of the same
/// pid updates the question/grammar in place; otherwise a fresh ask slot enters at the FRONT. The
/// ask never gets a live `deadline` — it stays until [`clear_ask_slot`] removes it. The grammar line
/// rides `prev` (the overlay's ask layout draws it as the grammar row); the question is the `value`.
/// Always shows: the ask is never gated by the confirmation prefs (a macro may converse even with
/// cards "off"), and it stands regardless of placement (placement only chooses WHERE).
fn ingest_ask(slots: &mut Vec<Slot>, pid: u64, _macro_id: &str, question: &str, grammar: &str) {
    let now = Instant::now();
    let ident = format!("ask:{pid}");
    if let Some(s) = slots.iter_mut().find(|s| s.ident == ident) {
        // COALESCE — refresh the prompt text; bump only on a real change.
        let changed = s.value != question || s.prev != grammar;
        if changed {
            s.rev = s.rev.wrapping_add(1);
            s.bump_since = now;
        }
        s.value = question.to_string();
        s.prev = grammar.to_string();
        if s.phase == Phase::Leave {
            // it was leaving (a stale ClearAsk) but got re-posted — bring it back.
            s.phase = Phase::Hold;
            s.phase_since = now;
        }
        return;
    }
    slots.insert(
        0,
        Slot {
            ident,
            kind: Kind::Macro, // the ask is a macro-origin note (drives its leitmotif/grouping)
            glyph: WedgeGlyph::Ask,
            title: "Macro asks".to_string(),
            value: question.to_string(),
            prev: grammar.to_string(),
            dir: 0,
            fill: -1.0,
            prev_fill: -1.0,
            panel: Prefs::load_cached().notif_panel,
            is_ask: true,
            rev: 0,
            phase: Phase::Enter,
            phase_since: now,
            // far-future: an ask is PERSISTENT — `tick_phases` never expires it (it ignores the
            // deadline for ask slots), but a sane value keeps the field honest.
            deadline: now + Duration::from_hours(24),
            cur_y: 0.0,
            seeded: false,
            bump_since: neuron::timing::ago(Duration::from_secs(10)),
        },
    );
}

/// Push the persistent ask card for `pid` to Leave so it fades + the column closes its gap. Called on
/// EVERY beacon exit (answered / passed / timeout / retire / stop / superseded) — idempotent: a clear
/// for a pid with no card (already gone) is a silent no-op.
fn clear_ask_slot(slots: &mut [Slot], pid: u64) {
    let ident = format!("ask:{pid}");
    if let Some(s) = slots.iter_mut().find(|s| s.ident == ident && s.phase != Phase::Leave) {
        s.phase = Phase::Leave;
        s.phase_since = Instant::now();
    }
}

/// Advance every slot's phase off the clock + drop fully-left slots. Enter→Hold after the entry
/// anim; Hold→Leave at the deadline; a finished Leave is removed. In LATEST mode a new card SWAPS the
/// old: every non-newest live card is pushed to Leave at once, so only the newest stays (the others
/// crossfade out) — that's what makes Latest a swap, not a column. Pure timing — the per-frame eased
/// values (alpha/scale/y) are computed in [`present`].
fn tick_phases(slots: &mut Vec<Slot>, mode: StackMode) {
    let now = Instant::now();
    // LATEST: keep only the newest live card; demote the rest to Leave (the crossfade-out half of a
    // swap). `slots[0]` is the newest (we insert at the front).
    if mode == StackMode::Latest {
        let mut seen_live = false;
        for s in slots.iter_mut() {
            // the PERSISTENT ask is never swapped away by an incoming confirmation — it's awaiting
            // an answer, so it stands in Latest mode too (only its OWN ClearAsk retires it).
            if s.phase == Phase::Leave || s.is_ask {
                continue;
            }
            if !seen_live {
                seen_live = true; // the newest survives
            } else if s.phase != Phase::Leave {
                s.phase = Phase::Leave;
                s.phase_since = now;
            }
        }
    }
    for s in slots.iter_mut() {
        match s.phase {
            Phase::Enter => {
                if now.duration_since(s.phase_since).as_millis() as f32 >= ENTER_MS {
                    s.phase = Phase::Hold;
                    s.phase_since = now;
                }
            }
            // an ask is PERSISTENT — it dwells in Hold forever (no deadline countdown); only an
            // explicit ClearAsk moves it to Leave. Every other slot leaves at its deadline.
            Phase::Hold => {
                if !s.is_ask && now >= s.deadline {
                    s.phase = Phase::Leave;
                    s.phase_since = now;
                }
            }
            Phase::Leave => {}
        }
    }
    // drop cards whose Leave anim has finished.
    slots.retain(|s| {
        !(s.phase == Phase::Leave
            && now.duration_since(s.phase_since).as_millis() as f32 >= LEAVE_MS)
    });
}

/// Cubic ease-out (decisive landing, no overshoot).
fn ease_out(t: f32) -> f32 {
    let t = t.clamp(0.0, 1.0);
    1.0 - (1.0 - t).powi(3)
}

/// REFLOW — set each slot's eased column offset `cur_y` toward its target slot (a crisp exponential
/// spring, ≈150ms settle, no overshoot), so when a card enters/leaves its neighbours GLIDE into the
/// new gap instead of jumping. Mode-aware: Latest/Digest stack everything at y=0 (one spot); Stack
/// lays a column. A fresh slot is SEEDED at its target (+ an entry slide handled by the overlay's
/// alpha) so it doesn't sweep up from y=0 on its first frame. `dt` is the real elapsed seconds since
/// the last tick (the spring is dt-normalized to 60Hz). Must run before [`present`].
fn reflow(slots: &mut [Slot], mode: StackMode, dt: f32) {
    let now = Instant::now();
    // compute targets (independent of cur_y), then ease each toward its target.
    let mut targets: Vec<f32> = Vec::with_capacity(slots.len());
    // an ASK in flight forces a COLUMN layout in every mode (the persistent prompt must read clearly
    // — a Latest swap or a Digest collapse would hide the question the user has to answer). With no
    // ask present, Latest/Digest keep their exact prior single-spot layout (zero regression).
    let column = mode == StackMode::Stack || slots.iter().any(|s| s.is_ask);
    if column {
        let mut y = 0.0f32;
        let mut shown_live = 0usize;
        for s in slots.iter() {
            let leaving = s.phase == Phase::Leave;
            let capped = !leaving && shown_live >= STACK_CAP;
            if !leaving && !capped {
                shown_live += 1;
            }
            targets.push(y);
            if !capped {
                let collapse = if leaving {
                    ease_out(now.duration_since(s.phase_since).as_millis() as f32 / LEAVE_MS)
                } else {
                    0.0
                };
                y += card_height(s) * (1.0 - collapse) + STACK_CARD_GAP_PX;
            }
        }
    } else {
        targets.resize(slots.len(), 0.0);
    }
    for (s, &t) in slots.iter_mut().zip(targets.iter()) {
        if s.seeded {
            let k = 1.0 - (1.0 - REFLOW_K).powf(60.0 * dt); // dt-normalized crisp exponential approach
            s.cur_y += (t - s.cur_y) * k;
        } else {
            // SEED a fresh card a touch PAST its slot — further from the corner — so the spring
            // pulls it back toward the edge: a crisp slide-in riding the fade-up.
            //
            // The offset is AWAY from the corner deliberately. Seeding it toward the corner (the
            // original `t - ENTRY_SLIDE_PX`) put the first frames of a top-anchored card ABOVE the
            // buffer's top edge, so the card appeared with its rounded corners sheared flat against
            // the screen edge and then slid down into shape — visible in the very first frames the
            // proof harness recorded. `cur_y` is distance FROM the corner, so `+` is always further
            // into the screen and can never clip, at any of the nine placements.
            s.cur_y = t + ENTRY_SLIDE_PX;
            s.seeded = true;
        }
    }
}

/// How far (px) a freshly-spawned card slides in from (toward the corner) as it springs to its slot.
const ENTRY_SLIDE_PX: f32 = 22.0;

/// Build the overlay payload from the live slots for the chosen presentation mode. Eases each slot's
/// animation (entry slide+fade, exit fade+collapse, coalesce bump) into a `NotifySlot` at the
/// already-reflowed `cur_y`. Call [`reflow`] FIRST. Returns `(slots, digest, tail)`:
///   * Stack: up to `STACK_CAP` cards in a reflowing column, the rest reported as `tail`.
///   * Latest: the newest live card + any still-leaving card (so a swap crossfades over one spot).
///   * Digest: a summary `DigestView` (count + distinct glyph row + latest line) when >1 is live,
///     else the lone card as a plain slot.
fn present(slots: &[Slot], mode: StackMode) -> (Vec<NotifySlot>, DigestView, u32) {
    let now = Instant::now();

    // helper: the coalesce bump (scale pulse + value flash) for a slot.
    let bump_of = |s: &Slot| -> (f32, f32) {
        // a quick 1.0→1.06→1.0 pulse + a value flash that fades over BUMP_MS.
        let age = now.duration_since(s.bump_since).as_millis() as f32;
        if age >= BUMP_MS {
            (1.0, 0.0)
        } else {
            let t = age / BUMP_MS;
            let pulse = (t * std::f32::consts::PI).sin(); // 0→1→0
            (1.0 + 0.06 * pulse, (1.0 - t) * pulse.max(0.0))
        }
    };
    let alpha_of = |s: &Slot| -> f32 {
        match s.phase {
            Phase::Enter => {
                let t = now.duration_since(s.phase_since).as_millis() as f32 / ENTER_MS;
                ease_out(t)
            }
            Phase::Hold => 1.0,
            Phase::Leave => {
                let t = now.duration_since(s.phase_since).as_millis() as f32 / LEAVE_MS;
                // The card fades on a SHORTER clock than it collapses (see `LEAVE_FADE_FRAC`), so
                // the height-collapse — whose job is closing the column gap, not being watched —
                // happens on an already-invisible card. Previously fade and collapse ran the same
                // curve, so at mid-exit the card was still ~25% visible while 75% squashed: the
                // content visibly compressed inside a shrinking box, which is what made the exit
                // read as parts moving separately rather than one card leaving.
                // clamped here rather than relying on a downstream clamp: this is the value the
                // engine PUBLISHES, and an alpha that reads negative past the fade window would be
                // a lie in every consumer that isn't the renderer (tests, telemetry, a future sink).
                (1.0 - ease_out(t / LEAVE_FADE_FRAC)).max(0.0)
            }
        }
    };
    let collapse_of = |s: &Slot| -> f32 {
        if s.phase == Phase::Leave {
            let t = now.duration_since(s.phase_since).as_millis() as f32 / LEAVE_MS;
            ease_out(t)
        } else {
            0.0
        }
    };

    // a column closure: the Stack-mode layout (used directly for Stack, AND for Latest/Digest while
    // a persistent ask is in flight — the prompt must read as a clear card, never swapped/collapsed).
    let column = |slots: &[Slot]| -> (Vec<NotifySlot>, DigestView, u32) {
        let mut out = Vec::new();
        let mut shown_live = 0usize;
        let mut overflow = 0u32;
        for s in slots {
            let leaving = s.phase == Phase::Leave;
            if !leaving {
                if shown_live >= STACK_CAP {
                    overflow += 1;
                    continue; // beyond the cap → counted into the tail, not drawn
                }
                shown_live += 1;
            }
            out.push(view(s, alpha_of(s), bump_of(s), collapse_of(s)));
        }
        (out, DigestView::none(), overflow)
    };

    // an ask in flight overrides Latest/Digest with the column (see `reflow`'s matching rule).
    if mode != StackMode::Stack && slots.iter().any(|s| s.is_ask) {
        return column(slots);
    }

    match mode {
        StackMode::Latest => {
            // ONE card: the newest live (non-leaving) card, PLUS any still-leaving card so the swap
            // crossfades (incoming fades in over the same slot the outgoing fades out of).
            let mut out = Vec::new();
            // the incoming (front-most non-leaving) card sits at y=0 and fades in.
            if let Some(s) = slots.iter().find(|s| s.phase != Phase::Leave) {
                out.push(view(s, alpha_of(s), bump_of(s), collapse_of(s)));
            }
            // the outgoing (a leaving card) crossfades out over the same spot.
            for s in slots.iter().filter(|s| s.phase == Phase::Leave) {
                out.push(view(s, alpha_of(s), bump_of(s), collapse_of(s)));
            }
            (out, DigestView::none(), 0)
        }
        StackMode::Digest => {
            let live: Vec<&Slot> = slots.iter().filter(|s| s.phase != Phase::Leave).collect();
            if live.len() <= 1 {
                // a single live note (plus any still-leaving) → a plain single card.
                let mut out = Vec::new();
                for s in slots {
                    out.push(view(s, alpha_of(s), bump_of(s), collapse_of(s)));
                }
                (out, DigestView::none(), 0)
            } else {
                // a SUMMARY: count + the distinct source glyphs (deduped by kind, first-seen order)
                // + the latest note's line. The newest is `live[0]` (we insert at the front).
                let mut glyphs: Vec<WedgeGlyph> = Vec::new();
                let mut seen: Vec<Kind> = Vec::new();
                for s in &live {
                    if !seen.contains(&s.kind) {
                        seen.push(s.kind);
                        glyphs.push(s.glyph);
                    }
                }
                let latest = live[0];
                // the summary's own reveal eases over ENTER_MS from the newest card's spawn.
                let reveal = ease_out(
                    now.duration_since(latest.phase_since).as_millis() as f32 / ENTER_MS,
                );
                let digest = DigestView {
                    count: live.len() as u32,
                    glyphs,
                    title: latest.title.clone(),
                    value: latest.value.clone(),
                    alpha: 1.0,
                    reveal: reveal.max(0.4),
                };
                (Vec::new(), digest, 0)
            }
        }
        StackMode::Stack => {
            // a reflowing COLUMN: newest nearest the corner (front of the vec). Visible up to
            // STACK_CAP live cards; the rest become the +N tail. A leaving card still occupies its
            // (collapsing) slot so neighbours glide into the gap (its `cur_y` was eased by reflow).
            column(slots)
        }
    }
}

/// Vertical gap (px) between stacked cards.
pub const STACK_CARD_GAP_PX: f32 = 8.0;

// ── ONE LAYOUT SPEC — the single source of truth for card geometry ───────────────────────────────
// The box height and EVERY row's y come from the SAME ordered list of rows here, so the box is the
// SUM of its rows (it can never under-fit) and the renderer positions each row at the exact y this
// produces. No `STACK_BASE_H`, no per-element magic offsets that can drift from the height formula —
// that drift was the bug (the box allotted 58px but the title+value+track+prev stack drew ~60px, so
// the trailing line spilled under the border). Row HEIGHTS are the font line-boxes (fixed sizes →
// constant), so this is exact without needing the rasters, which lets the engine size the column
// without touching GDI. The renderer calls the SAME function for its draw y's.
const PAD_TOP: f32 = 5.0;
const PAD_BOT: f32 = 5.0;
const TITLE_H: f32 = 14.0; // 13px noun row
const GAP_TITLE_BODY: f32 = 1.0;
const BODY_H: f32 = 17.0; // 15px value/body line (also the per-extra-line growth)
const GAP_BODY_TRACK: f32 = 5.0;
const TRACK_H: f32 = 3.0; // the ranged track rail
const GAP_TO_PREV: f32 = 4.0;
const PREV_H: f32 = 11.0; // 11px "was X" trailing line
const ASK_Q_H: f32 = 18.0; // 16px question row
const GAP_Q_GRAMMAR: f32 = 3.0;
const ASK_GRAMMAR_H: f32 = 15.0; // 13px grammar row

// ── the ICON CHIP — the square badge in the left column. Its geometry lives HERE, with the row spec,
// so the box is SIZED to fit it and the chip is POSITIONED relative to the headline — never a fixed
// badge dropped into a box that knows nothing about it (the old bug: a 38px chip in a 42px box → 2px
// of clearance). Because these feed the SAME layout pass as the text rows, changing a font size or
// adding a row makes the chip's clearance and alignment follow automatically; there is no second,
// hand-tuned copy of these numbers to drift out of sync. ──
pub const CHIP_HALF: f32 = 19.0; // chip half-size → a 38px rounded-square badge
pub const CHIP_GLYPH_R: f32 = 13.0; // the glyph's scale inside the chip
const CHIP_MARGIN: f32 = 9.0; // the MINIMUM clearance kept between the chip and the card's top/bottom
const CONTENT_INSET: f32 = 11.0; // left inset to the icon column (clears the accent tab + a breath)
const ICON_TEXT_GAP: f32 = 17.0; // gap from the chip's right edge to the text column
/// The chip CENTRE's x, as an offset from the card's left inner edge (constant — same for every card).
pub const CHIP_DX: f32 = CONTENT_INSET + CHIP_HALF;
/// The text column's LEFT x, as an offset from the card's left inner edge.
pub const TEXT_DX: f32 = CONTENT_INSET + 2.0 * CHIP_HALF + ICON_TEXT_GAP;

/// What a card contains — drives the layout. `lines` = body rows (confirmation: wrapped value;
/// ask: grammar rows).
#[derive(Clone, Copy, Debug)]
pub struct CardShape {
    pub is_ask: bool,
    pub lines: usize,
    pub has_track: bool,
    pub has_prev: bool,
}

/// The resolved geometry — the box `height`, the icon chip's centre, and each row's y-centre, all
/// measured DOWN FROM THE CARD'S TOP INNER EDGE (`cy - height/2`). The renderer draws the chip at
/// `top + chip_cy` and title at `top + title_cy`, etc. — it owns NO geometry of its own, so it can
/// never disagree with the box this sizes. Unused rows for a shape are harmless (their `has_*`/`lines`
/// gate the draw).
#[derive(Clone, Copy, Default)]
pub struct CardLayout {
    pub height: f32,
    pub chip_cy: f32, // the icon chip's CENTRE y — anchored to the headline cluster, box-fitted
    pub title_cy: f32,
    pub body0_cy: f32, // first body line (confirmation) OR the question (ask)
    pub body_step: f32,
    pub track_cy: f32,
    pub prev_cy: f32,
    pub grammar0_cy: f32, // ask: first grammar row
}

/// THE one place card geometry is computed — a running cursor down the rows, so `height` is exactly
/// the content extent and every row y is consistent with it. Called by both the engine (for column
/// reflow) and the renderer (for the draw positions).
pub fn card_layout(shape: CardShape) -> CardLayout {
    let mut l = CardLayout {
        body_step: if shape.is_ask { ASK_GRAMMAR_H } else { BODY_H },
        ..Default::default()
    };
    // ── 1. lay the TEXT column out from a provisional top (PAD_TOP below y=0), and remember the
    // HEADLINE CLUSTER extent — the title+value (confirmation) or the question (ask). The chip anchors
    // to THAT cluster, so whatever secondary rows (track / prev / grammar) hang below never drag the
    // icon off the headline it belongs to. ──
    let mut y = PAD_TOP;
    let cluster_top = y;
    let cluster_bot;
    if shape.is_ask {
        l.body0_cy = y + ASK_Q_H / 2.0; // the question — the cluster
        y += ASK_Q_H;
        cluster_bot = y;
        y += GAP_Q_GRAMMAR;
        l.grammar0_cy = y + ASK_GRAMMAR_H / 2.0;
        y += ASK_GRAMMAR_H * shape.lines.max(1) as f32;
    } else {
        l.title_cy = y + TITLE_H / 2.0;
        y += TITLE_H + GAP_TITLE_BODY;
        l.body0_cy = y + BODY_H / 2.0;
        y += BODY_H * shape.lines.max(1) as f32;
        cluster_bot = y; // title + value lines = the cluster
        if shape.has_track {
            y += GAP_BODY_TRACK;
            l.track_cy = y + TRACK_H / 2.0;
            y += TRACK_H;
        }
        if shape.has_prev {
            y += GAP_TO_PREV;
            l.prev_cy = y + PREV_H / 2.0;
            y += PREV_H;
        }
    }
    let text_bot = y + PAD_BOT; // the text column's full extent (its top is 0)

    // ── 2. anchor the chip to the cluster's centre, then size the box as the UNION of the text column
    // and the chip+margin. Whichever is taller sets each edge: a SHORT card can never squish the chip
    // (the chip floor wins → a guaranteed CHIP_MARGIN of air); a TALL card keeps that same margin (the
    // text wins, the chip rides the headline). This single rule replaces every per-variant tuning. ──
    let chip_cy = f32::midpoint(cluster_top, cluster_bot);
    let top = 0.0_f32.min(chip_cy - CHIP_HALF - CHIP_MARGIN);
    let bot = text_bot.max(chip_cy + CHIP_HALF + CHIP_MARGIN);

    // ── 3. normalise so the box's top inner edge is 0 — shift every row + the chip down by -top. ──
    let shift = -top;
    l.height = bot - top;
    l.chip_cy = chip_cy + shift;
    l.title_cy += shift;
    l.body0_cy += shift;
    l.track_cy += shift;
    l.prev_cy += shift;
    l.grammar0_cy += shift;
    l
}

/// A slot's card shape, from its content. Confirmation: title (always) + value wrapped to ≤3 lines +
/// a track (ranged) + a prev ("was X"). Ask: a fixed question + ≤2 grammar rows.
fn card_shape(s: &Slot) -> CardShape {
    if s.is_ask {
        return CardShape {
            is_ask: true,
            lines: wrap_count(&s.prev, 30, 3).max(1),
            has_track: false,
            has_prev: false,
        };
    }
    CardShape {
        is_ask: false,
        lines: wrap_count(&s.value, 28, 3).max(1),
        has_track: s.fill >= 0.0,
        has_prev: !s.prev.is_empty(),
    }
}

/// A slot's full card height (the engine's column-reflow target) — straight from the one layout spec.
fn card_height(s: &Slot) -> f32 {
    card_layout(card_shape(s)).height
}

/// How many wrapped rows `s` occupies (≤`lines`), honouring EXPLICIT '\n' breaks — the engine's mirror
/// of the renderer's `wrap_lines`, so the measured column height matches the drawn rows.
fn wrap_count(s: &str, cols: usize, lines: usize) -> usize {
    let lines = lines.max(1);
    let mut rows = 0usize;
    for seg in s.split('\n') {
        if rows >= lines {
            break;
        }
        rows += wrap_one_count(seg, cols, lines - rows);
    }
    rows.max(1).min(lines)
}

/// Row count for ONE line (no '\n').
fn wrap_one_count(s: &str, cols: usize, lines: usize) -> usize {
    let cols = cols.max(1);
    if s.trim().is_empty() {
        return 1;
    }
    let mut rows = 1usize;
    let mut col = 0usize;
    for word in s.split_whitespace() {
        let wlen = word.chars().count();
        if col == 0 {
            col = wlen.min(cols);
            // a giant word spills onto extra rows
            if wlen > cols {
                rows += (wlen - 1) / cols;
                col = wlen % cols;
            }
        } else if col + 1 + wlen <= cols {
            col += 1 + wlen;
        } else {
            rows += 1;
            col = wlen.min(cols);
            if wlen > cols {
                rows += (wlen - 1) / cols;
                col = wlen % cols;
            }
        }
        if rows >= lines {
            return lines;
        }
    }
    rows.min(lines)
}

/// One slot → a `NotifySlot` for the overlay, with the eased animation baked in. The column offset
/// is the slot's already-reflowed `cur_y` (eased toward its target by [`reflow`], run just before).
fn view(s: &Slot, alpha: f32, bump: (f32, f32), collapse: f32) -> NotifySlot {
    NotifySlot {
        ident: s.ident.clone(),
        rev: s.rev,
        title: s.title.clone(),
        value: s.value.clone(),
        prev: s.prev.clone(),
        glyph: s.glyph,
        dir: s.dir,
        fill: s.fill,
        prev_fill: s.prev_fill,
        panel: s.panel,
        is_ask: s.is_ask,
        y: s.cur_y,
        alpha,
        scale: bump.0,
        collapse,
        bump: bump.1,
    }
}

/// The presentation mode as the overlay's `u8` code (0 stack / 1 latest / 2 digest).
fn mode_code(m: StackMode) -> u8 {
    match m {
        StackMode::Stack => 0,
        StackMode::Latest => 1,
        StackMode::Digest => 2,
    }
}

/// What a confirmation should do, after the live config: play audio? show a card? + the audio params.
struct Act {
    audio: bool,
    card: Option<CardData>,
    vol: f32,
    tid: u8,
}

/// The card CONTENT a confirmation produces, before it joins the stack (placement + animation are the
/// engine's job). One per confirmation/coalesce.
struct CardData {
    ident: String,
    kind: Kind,
    glyph: WedgeGlyph,
    title: String,
    value: String,
    prev: String,
    dir: i8,
    fill: f32,
    prev_fill: f32,
    panel: bool,
}

/// Apply the live prefs to a confirmation. `None` = master off or this kind muted (do nothing).
fn decide(c: &Confirmation) -> Option<Act> {
    let p = Prefs::load_cached();
    if !p.notif_enabled || !p.notif_kind_on(c.kind) {
        return None;
    }
    let card = p.notif_place_xy().map(|_| {
        let (title, value, prev, dir) = format_card(c);
        let (fill, prev_fill) = range_fill(c);
        CardData {
            ident: c.ident.clone(),
            kind: c.kind,
            glyph: kind_glyph(c.kind),
            title,
            value,
            prev,
            dir,
            fill,
            prev_fill,
            panel: p.notif_panel,
        }
    });
    Some(Act {
        audio: p.notif_audio,
        card,
        vol: p.notif_volume,
        tid: Timbre::id_of(&p.notif_sound),
    })
}

/// The running musical state — turns a stream of confirmations into a never-clashing, emergent line.
struct Music {
    deg: i32,
    at: Instant,
}

impl Music {
    fn new() -> Music {
        Music {
            deg: 0,
            at: neuron::timing::ago(Duration::from_mins(1)),
        }
    }

    /// Strike the cue for `c` through `sound`, advancing the melodic state. `tid` is the user's chosen
    /// voice — but a battery ALARM (see [`battery_alarm`]) forces the GLASS timbre regardless, so the
    /// "something's wrong" gesture is sonically distinct even when the routine voice is the soft pulse.
    fn play(&mut self, c: &Confirmation, sound: &mut Option<SoundEngine>, vol: f32, tid: u8) {
        let Some(eng) = sound.as_mut() else { return };
        eng.set_volume(vol);
        let now = Instant::now();
        let (notes, voice) = self.cue(c, now);
        let tid = voice.unwrap_or(tid);
        for (deg, vel, delay) in notes {
            eng.strike(pentatonic_hz(deg, ROOT), vel, tid, delay);
        }
    }

    /// Build the note gesture, plus an OPTIONAL forced timbre id (`Some` overrides the user's voice —
    /// only the battery alarm uses it). The START degree rises within a burst (continuity) or resets
    /// to the event's leitmotif anchor; the SHAPE picks the gesture — ranged values rise/fall by
    /// direction, a profile switch arpeggiates, a layer "locks" with a two-note leap. Every NORMAL
    /// degree is pentatonic, so nothing the routine path can produce ever clashes.
    ///
    /// EXCEPTION — the battery ALARM. A `Kind::Battery` confirmation whose title reads low/critical
    /// (derived HERE from the engine's already-emitted text, NOT from any new field in the pure
    /// `confirm` core) bypasses the pretty pentatonic line for a deliberately-less-consonant urgency
    /// figure on the GLASS timbre. It does NOT advance the melodic state — an alarm is its own gesture,
    /// never a note in the emergent burst-melody.
    fn cue(&mut self, c: &Confirmation, now: Instant) -> (Vec<(i32, f32, u16)>, Option<u8>) {
        if c.kind == Kind::Battery && battery_alarm(&c.title) {
            return (alarm_gesture(&c.title), Some(Timbre::id_of("glass")));
        }
        let recent = now.duration_since(self.at) < CUE_WINDOW;
        let base = if recent {
            let d = self.deg + 1;
            if d > 8 { 0 } else { d } // rise a while, then fall home so a long burst stays in range
        } else {
            kind_anchor(c.kind)
        };
        let notes = match &c.shape {
            Shape::Ranged { value, .. } => match direction(c.prev.as_deref(), *value) {
                Dir::Up => vec![(base, 0.78, 0), (base + 1, 0.85, 95)],
                Dir::Down => vec![(base + 1, 0.85, 0), (base, 0.78, 95)],
                Dir::Flat => vec![(base, 0.85, 0)],
            },
            Shape::Discrete { .. } => match c.kind {
                Kind::Profile => vec![(base, 0.76, 0), (base + 1, 0.82, 90), (base + 2, 0.86, 180)],
                Kind::Layer => vec![(base, 0.85, 0), (base + 2, 0.8, 80)],
                _ => vec![(base, 0.85, 0)],
            },
        };
        self.deg = notes.last().map_or(base, |n| n.0);
        self.at = now;
        (notes, None)
    }
}

/// Is this battery confirmation an ALARM (low / critical)? Derived from the title text the engine
/// already emits ("Battery low", "Battery critical") — the severity lives HERE in the app, never in
/// the pure `confirm` core (which only knows a battery changed, not how to dramatize it).
fn battery_alarm(title: &str) -> bool {
    let t = title.to_ascii_lowercase();
    t.contains("low") || t.contains("critical")
}

/// The battery ALARM tone gesture — "something's wrong" with eyes closed. A FALLING low-HIGH-low
/// figure that breaks the consonant pentatonic line: it leans on the leitmotif's neighbour degrees so
/// the interval grates a touch against the routine cues, lands with a harder velocity floor than any
/// pleasant cue, and — for CRITICAL — adds a third, lower, even-harder repeat so it reads as more
/// urgent than merely-low. Paired with the forced GLASS timbre (a brighter, more cutting voice than
/// the house pulse) it is unmistakably an alarm, not a routine layer/DPI toggle. NOT pentatonic-safe
/// by design (urgency over prettiness), and never advances the burst melody.
fn alarm_gesture(title: &str) -> Vec<(i32, f32, u16)> {
    // anchor a sixth below the routine battery degree (`kind_anchor` = 4) so the alarm sits in a
    // distinctly LOW, ominous register that no routine cue visits. The +1 reach is a non-pentatonic
    // semitone-ish lean (the GLASS √2 ratio adds its own inharmonic bite on top).
    const LOW: i32 = -2;
    let critical = title.to_ascii_lowercase().contains("critical");
    if critical {
        // low → high → LOWER, harder and three-beat: the most insistent figure.
        vec![(LOW, 0.92, 0), (LOW + 4, 0.97, 110), (LOW - 1, 1.0, 230)]
    } else {
        // low → high → low: a clear falling alarm, harder than any consonant cue.
        vec![(LOW, 0.88, 0), (LOW + 4, 0.95, 120), (LOW, 0.9, 250)]
    }
}

enum Dir {
    Up,
    Down,
    Flat,
}

/// Direction of a ranged change from its `prev` string to the new `value` (drives the rise/fall cue).
fn direction(prev: Option<&str>, value: f64) -> Dir {
    match prev.and_then(|p| p.parse::<f64>().ok()) {
        Some(p) if value > p => Dir::Up,
        Some(p) if value < p => Dir::Down,
        _ => Dir::Flat,
    }
}

/// Each event kind's home pentatonic degree — a recognizable pitch identity (leitmotif).
fn kind_anchor(k: Kind) -> i32 {
    match k {
        Kind::Profile => 0,
        Kind::Brightness | Kind::Scroll | Kind::Update => 1,
        // sniper shares DPI's pitch home — same aim family, and the card title tells them apart
        Kind::Dpi | Kind::Sniper | Kind::Macro => 2,
        Kind::Polling => 3,
        Kind::Layer | Kind::Battery => 4,
        // a side-plate swap sits a step ABOVE the routine cluster (and well clear of the battery
        // alarm's deliberately-low register) so a hardware-piece change reads as its own bright event.
        Kind::SidePlate => 5,
        // a game alert means "come back", so it takes the top of the register
        Kind::Game => 6,
    }
}

/// Turn a confirmation into the card's STRUCTURED parts for the value-hierarchy layout:
/// `(title, value, prev, dir)`. `title` is the noun (small, dim, top); `value` is the headline
/// (large, bright); `prev` is the old reading already prefixed for its grammar ("was 800" for a
/// ranged change, "\u{2190} chill" for a discrete one), or "" when there's no prior; `dir` is the
/// ranged change's direction for the \u{2191}/\u{2193} cue (-1 down / 0 none / +1 up). The card
/// owns the typography (sizes, hue, the arrow) — this just supplies the words.
fn format_card(c: &Confirmation) -> (String, String, String, i8) {
    match &c.shape {
        Shape::Ranged { value, unit, .. } => {
            let now = format_num(*value, unit);
            let dir = match direction(c.prev.as_deref(), *value) {
                Dir::Up => 1,
                Dir::Down => -1,
                Dir::Flat => 0,
            };
            let prev = match &c.prev {
                Some(p) if !p.is_empty() => format!("was {p}"),
                _ => String::new(),
            };
            (c.title.clone(), now, prev, dir)
        }
        Shape::Discrete { label } => {
            let prev = match &c.prev {
                Some(p) if !p.is_empty() => format!("\u{2190} {p}"),
                _ => String::new(),
            };
            (c.title.clone(), label.clone(), prev, 0)
        }
    }
}

/// The card's TRACK position: where the new value (and the old, when known) sits on its 0..1 range —
/// the data the signature track-bar visualizes. A ranged change returns `(fill, prev_fill)` clamped
/// to 0..1, with `prev_fill = -1` when there's no prior reading to mark. A discrete change has no
/// track, so both are `-1` (the card draws no bar). This is the geometric twin of `format_card`:
/// that gives the words, this gives the position along the rail.
fn range_fill(c: &Confirmation) -> (f32, f32) {
    match &c.shape {
        Shape::Ranged {
            value, min, max, ..
        } => {
            let span = (max - min).abs().max(f64::EPSILON);
            let fill = (((value - min) / span) as f32).clamp(0.0, 1.0);
            let prev_fill = c
                .prev
                .as_deref()
                .and_then(|p| p.parse::<f64>().ok())
                .map_or(-1.0, |p| (((p - min) / span) as f32).clamp(0.0, 1.0));
            (fill, prev_fill)
        }
        Shape::Discrete { .. } => (-1.0, -1.0),
    }
}

/// Each kind's procedural GLYPH — the pre-attentive identity that replaces the generic pip, so a
/// card reads as "DPI" or "brightness" before a word is parsed. This is the card's ENTIRE type
/// identity: colour is the live material accent (the user's theme), never a hardcoded per-kind hue.
/// The app owns this mapping; core stays free of the overlay's icon set.
fn kind_glyph(k: Kind) -> crate::overlay::WedgeGlyph {
    use crate::overlay::WedgeGlyph as G;
    match k {
        // the same reticle family as DPI on purpose — it IS a precision-aim event; the card's
        // "Sniper on/off" title carries the distinction, the glyph carries the domain.
        Kind::Dpi | Kind::Sniper => G::Target,
        Kind::Scroll => G::Scroll,
        Kind::Polling => G::Pulse,
        Kind::Brightness => G::Sun,
        Kind::Profile => G::ProfileDot,
        Kind::Layer => G::WindowStack,
        Kind::Macro => G::Terminal,
        Kind::Battery => G::Battery,
        Kind::SidePlate => G::SidePlate,
        Kind::Game => G::Screen,
        Kind::Update => G::Network,
    }
}

/// Format a ranged value with only its symbol unit — the title already carries the noun (so a DPI
/// card reads "1600", not "1600 DPI").
fn format_num(v: f64, unit: &str) -> String {
    let n = v.round() as i64;
    match unit {
        "%" => format!("{n}%"),
        "Hz" => format!("{n} Hz"),
        _ => format!("{n}"),
    }
}

/// Fire ONE test notification, drawn at random from the pool of kinds the user has actually opted
/// into — derived from [`Kind::ALL`] filtered by their gates, never a hardcoded subset. Goes through
/// the exact same emission path a real change uses (so it genuinely exercises audio + card).
pub fn fire_test() -> String {
    let p = Prefs::load_cached();
    if !p.notif_enabled {
        return "notifications are off — enable them first".into();
    }
    if p.notif_place_xy().is_none() && !p.notif_audio {
        return "placement and audio are both off — turn one on to test".into();
    }
    let allowed: Vec<Kind> = Kind::ALL
        .into_iter()
        .filter(|k| p.notif_kind_on(*k))
        .collect();
    if allowed.is_empty() {
        return "every event is muted — enable one to test".into();
    }
    let pick = allowed[pseudo_rand() % allowed.len()];
    emit_sample(pick);
    format!("test notification fired — {}", pick.slug())
}

/// Emit a representative confirmation for `kind` via the real typed constructors.
fn emit_sample(kind: Kind) {
    use neuron::confirm;
    // A reserved pseudo-pid for the self-test, chosen OUTSIDE both the real-Razer-PID space (all low —
    // e.g. 0x0226) AND the audio-endpoint fallback pid 0 (glue's `…unwrap_or(0)`), so its per-device
    // de-dup baseline collides with nothing and a test fire can never suppress a genuine settings card.
    const TEST_PID: u16 = 0xFFFF;
    match kind {
        Kind::Dpi => confirm::dpi(TEST_PID, 1600, Some(800)),
        Kind::Sniper => confirm::sniper(TEST_PID, 400, Some(1600), true),
        Kind::Scroll => confirm::scroll(TEST_PID, 3, 5, Some(2)),
        Kind::Polling => confirm::polling(1000, Some(500)),
        Kind::Brightness => confirm::brightness(70, Some(40)),
        Kind::Profile => confirm::profile("gaming", Some("chill")),
        Kind::Layer => confirm::layer("sniper", true),
        Kind::Macro => confirm::macro_fired("test macro"),
        Kind::Battery => confirm::battery(20, "Battery low", Some(45)),
        Kind::SidePlate => confirm::side_plate("12-button"),
        Kind::Game => confirm::game_scene("Overwatch", "left menu"),
        Kind::Update => confirm::update_available("0.1.8"),
    }
}

/// A throwaway index source for the test's random pick — no `rand` dependency, just the clock's
/// sub-second jitter. Good enough to vary which sample fires.
fn pseudo_rand() -> usize {
    use std::time::{SystemTime, UNIX_EPOCH};
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.subsec_nanos() as usize)
}

// ─────────────────────────────── THE NOTIFICATION PROOF HARNESS ───────────────────────────────

/// `neuron-app --notif-proof` — record the notification surface as it ACTUALLY renders.
///
/// Why this exists: a card's entry is ~170ms and its exit ~150ms. That is 10 frames each — far too
/// fast to judge by taking screenshots, and the surface is a click-through layered window, so the
/// ordinary window-capture harness cannot even see it (`WindowFromPoint` skips `WS_EX_TRANSPARENT`
/// and reports the window behind). Judging the animation by eye therefore meant guessing, which is
/// how three separate fade desyncs survived in the renderer for as long as they did.
///
/// What makes it a real harness rather than a mock: it drives the SHIPPING engine loop ([`run`]) with
/// real [`Note`]s, and the frames are dumped by a tap sitting between the compositor and `present` —
/// the exact pixels Windows receives. Nothing about the look is re-implemented here, so the proof
/// cannot drift from the product.
///
/// Frames land in `<run-root>/_notif_proof/`, numbered in render order.
pub fn write_proof_frames() {
    use neuron::confirm::{Confirmation, Kind, Shape};

    let root = neuron::runroot::run_root();
    let dir = root.join("_notif_proof");
    let _ = std::fs::remove_dir_all(&dir); // a fresh run, not a pile of stale frames
    // The column is anchored at STACK_AX (~162) from the buffer's left edge and grows down from
    // y=6, so this crop holds a full stack of cards with a margin of transparency around them.
    // `NEURON_PROOF_CROP=x,y,w,h` narrows it — a tight crop on one card is how you judge the
    // small type and the chip's hairline, which are invisible at column scale.
    let crop = std::env::var("NEURON_PROOF_CROP")
        .ok()
        .and_then(|s| {
            let v: Vec<i32> = s.split(',').filter_map(|p| p.trim().parse().ok()).collect();
            (v.len() == 4).then(|| (v[0], v[1], v[2], v[3]))
        })
        .unwrap_or((0, 0, 380, 620));
    // `NEURON_PROOF_SCALE=4` magnifies the dump — 11px type at 1:1 is smaller than its own defect.
    let scale = std::env::var("NEURON_PROOF_SCALE")
        .ok()
        .and_then(|s| s.parse::<u32>().ok())
        .unwrap_or(1);
    crate::overlay::proof_arm(&dir.to_string_lossy(), crop, scale);

    let (tx, rx) = std::sync::mpsc::channel();
    // `spawn_named` rather than the detached primitives: this harness JOINS the engine at the end to
    // know every frame has been rendered, and the three `spawn_*` helpers return only `bool`. A
    // refusal here is fatal on purpose — a proof run that silently rendered nothing would be worse
    // than one that stops.
    let engine = match crate::worker::spawn_named("neuron-notif-proof", move || run(rx)) {
        Ok(engine) => engine,
        Err(err) => {
            crate::overlay::proof_disarm();
            eprintln!("[notif-proof] engine thread failed to start: {err}");
            return;
        }
    };

    // A deterministic script through the REAL constructors — one card of each shape the surface
    // has to lay out, then a coalesce onto a live card (the bump), then the stack drains. Timed so
    // each stage is separated by more than the entry animation, so the frames are readable.
    let card = |kind: Kind, shape: Shape, title: &str, ident: &str, prev: Option<&str>| {
        Note::Confirm(Confirmation {
            kind,
            shape,
            title: title.into(),
            ident: ident.into(),
            prev: prev.map(str::to_string),
            target: None,
            dpi_stages: Vec::new(),
        })
    };
    let ranged = |v: f32, unit: &'static str| Shape::Ranged {
        value: f64::from(v),
        min: 100.0,
        max: 30_000.0,
        unit,
    };

    let script: &[(u64, Note)] = &[
        // t=0: a single card enters alone — the cleanest read of the ENTER animation.
        (0, card(Kind::Dpi, ranged(1600.0, "DPI"), "DPI", "proof:dpi", Some("800"))),
        // +700ms: a second card joins — the column reflow (the first card slides to make room).
        (
            700,
            card(
                Kind::Polling,
                ranged(1000.0, "Hz"),
                "Polling",
                "proof:poll",
                Some("500"),
            ),
        ),
        // +500ms: a discrete card (no track) — a different layout through the same chrome.
        (
            500,
            Note::Confirm(Confirmation {
                kind: Kind::Profile,
                shape: Shape::Discrete { label: "fps".into() },
                title: "Profile".into(),
                ident: "proof:profile".into(),
                prev: Some("desk".into()),
                target: None,
                dpi_stages: Vec::new(),
            }),
        ),
        // +500ms: RE-post the first ident — a coalesce, which plays the bump on the live card.
        (
            500,
            card(Kind::Dpi, ranged(3200.0, "DPI"), "DPI", "proof:dpi", Some("1600")),
        ),
    ];

    for (delay_ms, note) in script {
        std::thread::sleep(std::time::Duration::from_millis(*delay_ms));
        let _ = tx.send(note.clone());
    }
    // Hold past the last card's dwell so the LEAVE animation and the column's close-up are recorded
    // too — the exit is half the thing being judged.
    std::thread::sleep(std::time::Duration::from_secs(6));

    crate::overlay::proof_disarm();
    let n = crate::overlay::proof_frames();
    drop(tx); // closing the channel ends `run`, which ends the engine thread
    let _ = engine.join();
    eprintln!("[notif-proof] {n} frames -> {}", dir.display());
}

#[cfg(test)]
mod tests {
    use super::*;
    use neuron::confirm::{Confirmation, Kind, Shape};

    fn battery_confirm(title: &str, pct: f64) -> Confirmation {
        Confirmation {
            kind: Kind::Battery,
            shape: Shape::Ranged {
                value: pct,
                min: 0.0,
                max: 100.0,
                unit: "%",
            },
            title: title.into(),
            ident: "battery".into(),
            prev: Some("80".into()),
            target: None,
            dpi_stages: Vec::new(),
        }
    }

    /// Every card shape the engine can render — confirmations (±track, ±prev, 1..=3 value lines) and
    /// asks (1..=3 grammar rows). The layout's whole promise is that it stays consistent across ALL of
    /// these with no per-variant tuning, so the audit drives the audit: assert the invariants on every
    /// one. (Heights aside, this is the contract that kept the chip from ever squishing again.)
    fn all_shapes() -> Vec<CardShape> {
        let mut v = Vec::new();
        for lines in 1..=3usize {
            for has_track in [false, true] {
                for has_prev in [false, true] {
                    v.push(CardShape { is_ask: false, lines, has_track, has_prev });
                }
            }
            v.push(CardShape { is_ask: true, lines, has_track: false, has_prev: false });
        }
        v
    }

    #[test]
    fn card_layout_never_squishes_the_chip() {
        // the squish bug was a fixed 38px chip in a box sized from text alone (down to 42px → 2px of
        // clearance). The self-sizing box must now keep AT LEAST the design margin on BOTH edges of the
        // chip, for every shape — that's the floor that can never be crossed again.
        let eps = 0.01_f32;
        for s in all_shapes() {
            let l = card_layout(s);
            let top_clear = l.chip_cy - CHIP_HALF;
            let bot_clear = l.height - (l.chip_cy + CHIP_HALF);
            assert!(top_clear >= CHIP_MARGIN - eps, "{s:?}: chip top clearance {top_clear:.1} < {CHIP_MARGIN}");
            assert!(bot_clear >= CHIP_MARGIN - eps, "{s:?}: chip bottom clearance {bot_clear:.1} < {CHIP_MARGIN}");
        }
    }

    #[test]
    fn chip_stays_anchored_to_the_headline() {
        // the icon must badge the HEADLINE (title+value, or the question) the SAME way on every shape,
        // so a track bar or a second grammar row can never drag it off — the drift the audit found.
        let eps = 0.01_f32;
        for s in all_shapes() {
            let l = card_layout(s);
            let headline_cy = if s.is_ask {
                l.body0_cy // the question
            } else {
                let title_top = l.title_cy - TITLE_H / 2.0;
                let value_bot = l.body0_cy - BODY_H / 2.0 + BODY_H * s.lines.max(1) as f32;
                f32::midpoint(title_top, value_bot)
            };
            assert!(
                (l.chip_cy - headline_cy).abs() < eps,
                "{s:?}: chip at {:.1} drifted off headline centre {:.1}",
                l.chip_cy,
                headline_cy
            );
        }
    }

    #[test]
    fn box_contains_every_row_with_its_bottom_pad() {
        // the banner's promise: the box is the SUM of its content, so the last row never spills the
        // border. Assert at least PAD_BOT below the lowest drawn row, for every shape.
        let eps = 0.01_f32;
        for s in all_shapes() {
            let l = card_layout(s);
            let last_bot = if s.is_ask {
                l.grammar0_cy - ASK_GRAMMAR_H / 2.0 + ASK_GRAMMAR_H * s.lines.max(1) as f32
            } else if s.has_prev {
                l.prev_cy + PREV_H / 2.0
            } else if s.has_track {
                l.track_cy + TRACK_H / 2.0
            } else {
                l.body0_cy - BODY_H / 2.0 + BODY_H * s.lines.max(1) as f32
            };
            assert!(
                l.height - last_bot >= PAD_BOT - eps,
                "{s:?}: only {:.1}px below the last row (< PAD_BOT {PAD_BOT})",
                l.height - last_bot
            );
        }
    }

    // The severity is derived from the title text the engine already emits — NOT from any new field in
    // the pure confirm core. These are the exact titles confirm::battery is called with.
    #[test]
    fn battery_alarm_detects_low_and_critical_only() {
        assert!(battery_alarm("Battery low"));
        assert!(battery_alarm("Battery critical"));
        assert!(battery_alarm("LOW")); // case-insensitive
        // routine power events are NOT alarms — they keep the pleasant pentatonic cue
        assert!(!battery_alarm("Charging"));
        assert!(!battery_alarm("On battery"));
        assert!(!battery_alarm("Fully charged"));
    }

    // A dying battery must NOT sound like a routine layer toggle. The alarm cue is a DISTINCT,
    // urgent, deliberately-less-pretty gesture: forced GLASS timbre, a low anchor no routine cue
    // visits, a higher velocity floor, and (for low/critical) a multi-note falling figure.
    #[test]
    fn battery_alarm_cue_is_distinct_and_urgent() {
        let mut m = Music::new();
        let now = Instant::now();

        // routine battery (e.g. "Charging") uses the normal voice + the consonant kind anchor.
        let (routine, routine_voice) = m.cue(&battery_confirm("Charging", 90.0), now);
        assert!(routine_voice.is_none(), "a routine battery cue keeps the user's voice");

        // a LOW battery: forced GLASS, a falling multi-note gesture, harder than any routine cue.
        let mut m2 = Music::new();
        let (low, low_voice) = m2.cue(&battery_confirm("Battery low", 18.0), now);
        assert_eq!(low_voice, Some(Timbre::id_of("glass")), "alarm forces the GLASS timbre");
        assert!(low.len() >= 2, "the alarm is a multi-note figure, not a single ping");

        // urgency-by-velocity: the alarm's QUIETEST note is louder than the routine cue's LOUDEST.
        let alarm_floor = low.iter().map(|n| n.1).fold(f32::INFINITY, f32::min);
        let routine_ceil = routine.iter().map(|n| n.1).fold(0.0f32, f32::max);
        assert!(
            alarm_floor > routine_ceil,
            "alarm velocity floor {alarm_floor} must exceed routine ceiling {routine_ceil}"
        );

        // distinct REGISTER: the alarm lives below the routine battery leitmotif (kind_anchor=4),
        // so it never collides in pitch identity with a pleasant cue.
        let alarm_top = low.iter().map(|n| n.0).max().unwrap();
        assert!(
            alarm_top < kind_anchor(Kind::Battery),
            "the whole alarm sits below the routine battery anchor"
        );

        // an alarm is its own gesture — it must NOT advance the emergent burst melody. A fresh Music
        // starts at deg 0 with `at` far in the past; the alarm path returns before touching either.
        assert_eq!(m2.deg, 0, "the alarm left the melodic degree untouched");
        assert!(m2.at < now, "the alarm did not stamp the cue clock (no burst continuity)");
    }

    // CRITICAL is even more insistent than merely-low: more notes and a higher velocity floor.
    #[test]
    fn battery_critical_outweighs_low() {
        let mut m = Music::new();
        let (low, _) = m.cue(&battery_confirm("Battery low", 12.0), Instant::now());
        let mut m2 = Music::new();
        let (crit, _) = m2.cue(&battery_confirm("Battery critical", 4.0), Instant::now());
        let low_floor = low.iter().map(|n| n.1).fold(f32::INFINITY, f32::min);
        let crit_floor = crit.iter().map(|n| n.1).fold(f32::INFINITY, f32::min);
        assert!(crit_floor >= low_floor, "critical is at least as hard as low");
        assert!(crit.len() >= low.len(), "critical is at least as insistent as low");
    }

    #[test]
    fn idle_overlay_drops_only_after_idle_duration() {
        let now = Instant::now();
        assert_eq!(overlay_idle_wait(false, None, now), None);
        assert_eq!(
            overlay_idle_wait(false, Some(now), now + OVERLAY_IDLE_DROP),
            None
        );
        assert_eq!(overlay_idle_wait(true, None, now), Some(OVERLAY_IDLE_DROP));
        assert_eq!(
            overlay_idle_wait(true, Some(now), now + Duration::from_secs(5)),
            Some(OVERLAY_IDLE_DROP.saturating_sub(Duration::from_secs(5)))
        );
        assert_eq!(
            overlay_idle_wait(true, Some(now), now + OVERLAY_IDLE_DROP),
            Some(Duration::ZERO)
        );
    }

    #[test]
    fn dpi_flash_request_reads_target_and_stages_from_confirmation() {
        let with_target = Confirmation {
            kind: Kind::Dpi,
            shape: Shape::Ranged {
                value: 1600.0,
                min: 100.0,
                max: 30_000.0,
                unit: "DPI",
            },
            title: "DPI".into(),
            ident: "dpi".into(),
            prev: Some("800".into()),
            target: Some((0x00B9, "unit-a".into())),
            dpi_stages: vec![400, 800, 1600],
        };
        assert_eq!(
            dpi_flash_request(&with_target),
            Some((0x00B9, "unit-a".into(), 1600, vec![400, 800, 1600]))
        );

        let untargeted = Confirmation {
            target: None,
            dpi_stages: Vec::new(),
            ..with_target
        };
        assert_eq!(dpi_flash_request(&untargeted), None);
    }

    #[test]
    fn clear_ask_records_pending_clear_and_post_ask_resets_it() {
        let pid = 0x00DE_ADBE_EF42_u64;
        clear_ask(pid);
        assert!(
            pending_clear_asks()
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .contains(&pid),
            "clear_ask must record out-of-band pending clear so full NOTE_SINK never drops it"
        );
        post_ask(pid, "test_macro", "continue?", "yes/no");
        assert!(
            !pending_clear_asks()
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .contains(&pid),
            "post_ask for the same pid must clear stale pending clear"
        );
    }

}
