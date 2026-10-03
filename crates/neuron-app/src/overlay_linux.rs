// SPDX-FileCopyrightText: 2026 Woflo Labs
// SPDX-License-Identifier: GPL-3.0-or-later
// Additional permission: Neuron-Woflo exception; see repository-root LICENSE.md.

//! The GTK/Cairo overlay host for Linux, and the renderer behind it.
//!
//! # What this file is for
//!
//! Neuron draws its overlay pixels twice: `overlay.rs` rasterizes a 1600×1600 software buffer with
//! a hand-written SDF rasterizer for Windows, and this file draws the same surfaces through Cairo
//! on GTK. The two are not expected to be pixel-identical — Windows' renderer carries the material
//! pipeline (glowing ink, prism dispersion, facets) that Cairo has no equivalent of — but the
//! *design* has to be the same object: same card geometry from the one shared spec
//! (`notifs::card_layout`), same type scale, same accent chrome, same wedge marks. A notification
//! that reads as a different kind of object on Linux than on Windows is a bug, not a platform quirk.
//!
//! So this file MIRRORS: the column geometry and gap constants, the card frame (dark rounded rect,
//! accent hairline, the signature left tab), the icon chip, the track bar with its old-value tick,
//! the digest card's count + distinct-glyph row + latest line, the `+N more` tail pill, and the
//! wedge glyph marks the notification engine can attach. When the Windows renderer changes one of
//! these, change it here in the same commit.
//!
//! What is deliberately NOT mirrored: the ink glow. Cards are chrome; only the weave surfaces are
//! ink. Glow on an opaque card over a game reads as blur, not light.
//!
//! # The host
//!
//! Rendering happens on the GUI thread (a `slint::Timer` drains GTK's event queue), while the live
//! dispatcher and the notification engine only send commands through a channel. GDK marks the
//! surface input-transparent, so nothing the overlay draws can eat a click.
//!
//! Two window shapes, because the two surfaces want different ones: the weave surfaces (radial,
//! dial, ask wheel) are a fixed square centred on the pointer or an anchor; the notification column
//! is a narrow full-height strip positioned so its column lands on the user's placement point.

use super::{DigestView, GlyphHint, NotifySlot, WeaveMode, WedgeGlyph};
use gtk::prelude::*;
use std::cell::RefCell;
use std::collections::{HashMap, VecDeque};
use std::rc::Rc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Mutex, OnceLock};

// ── the mirrored geometry (see overlay.rs) ───────────────────────────────────────────────────────
const STACK_HALF: f64 = 158.0; // each card's half-width (a roomy, stable column)
const STACK_CARD_GAP: f64 = 8.0; // vertical gap between stacked cards
const STACK_PAD: f64 = 18.0; // the column's inset from the window edge
const STACK_TAIL_H: f64 = 26.0; // the "+N more" pill's height
const CARD_RADIUS: f64 = 12.0; // the card's corner round
const NOTIFY_TAB: f64 = 4.0; // the signature accent tab on the left edge
const NOTIFY_ARROW: f64 = 15.0; // width reserved beside a ranged value for the ↑/↓ cue
const DIGEST_H: f64 = 84.0;
const DIGEST_CHIP: f64 = 11.0;
const DIGEST_STEP: f64 = 26.0;

/// The column window: one card column plus its pad on each side.
const COLUMN_W: i32 = (2.0 * (STACK_HALF + STACK_PAD)) as i32;
/// The column's centre x inside that window.
const COLUMN_CX: f64 = STACK_HALF + STACK_PAD;

// ── the type scale (px, identical to overlay.rs) ────────────────────────────────────────────────
const TITLE_PX: f64 = 13.0;
const BODY_PX: f64 = 15.0;
const PREV_PX: f64 = 11.0;
const ASK_Q_PX: f64 = 16.0;
const ASK_GRAMMAR_PX: f64 = 13.0;
const DIGEST_COUNT_PX: f64 = 30.0;
/// Card text is MONOSPACE on Windows (Consolas) — the instrument look, and every value column lines
/// up. The generic family resolves through fontconfig to the desktop's mono face.
const FONT: &str = "monospace";

/// The live material accent, standing in for the Windows material pipeline. One colour for all card
/// chrome, matching that renderer's discipline: the accent tints border, tab, chips and glyphs, and
/// the card fill stays a near-black tinted by it.
const ACCENT: (f64, f64, f64) = (0.24, 0.95, 0.74);

/// The weave surface's fixed square (radial, dial, ask wheel, control centre).
const WEAVE: i32 = 900;
const WEAVE_CENTER: f64 = WEAVE as f64 / 2.0;

enum Cmd {
    Begin(WeaveMode),
    Push(Vec<(f32, f32)>),
    Hint(Option<GlyphHint>),
    Recognized(bool),
    Stack(Vec<NotifySlot>, u8, (f32, f32), DigestView, u32),
    End,
    Quit,
}

static NEXT_ID: AtomicU64 = AtomicU64::new(1);
static QUEUE: OnceLock<Mutex<VecDeque<(u64, Cmd)>>> = OnceLock::new();

fn send(id: u64, cmd: Cmd) {
    QUEUE
        .get_or_init(|| Mutex::new(VecDeque::new()))
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .push_back((id, cmd));
    let _ = slint::invoke_from_event_loop(pump);
}

pub struct SpellOverlay {
    id: u64,
}

impl SpellOverlay {
    pub fn spawn() -> Self {
        Self {
            id: NEXT_ID.fetch_add(1, Ordering::Relaxed),
        }
    }
    pub fn begin(&self, mode: WeaveMode) {
        send(self.id, Cmd::Begin(mode));
    }
    pub fn push(&self, points: Vec<(f32, f32)>) {
        send(self.id, Cmd::Push(points));
    }
    pub fn hint(&self, hint: Option<GlyphHint>) {
        send(self.id, Cmd::Hint(hint));
    }
    pub fn recognized(&self, hit: bool) {
        send(self.id, Cmd::Recognized(hit));
    }
    pub fn stack(
        &self,
        slots: Vec<NotifySlot>,
        mode: u8,
        place: (f32, f32),
        digest: DigestView,
        tail: u32,
    ) {
        send(self.id, Cmd::Stack(slots, mode, place, digest, tail));
    }
    pub fn end(&self) {
        send(self.id, Cmd::End);
    }
}

impl Drop for SpellOverlay {
    fn drop(&mut self) {
        send(self.id, Cmd::Quit);
    }
}

#[derive(Default)]
struct Frame {
    mode: Option<WeaveMode>,
    points: Vec<(f32, f32)>,
    hint: Option<GlyphHint>,
    recognized: Option<bool>,
    // the notification column
    slots: Vec<NotifySlot>,
    digest: Option<DigestView>,
    notification_mode: u8,
    tail: u32,
    top_corner: bool,
    /// the animation frame, for the same breath curve the Windows renderer ticks.
    frame: u32,
}

struct Surface {
    window: gtk::Window,
    area: gtk::DrawingArea,
    frame: Rc<RefCell<Frame>>,
    /// which shape this window is: a centred square for the weave surfaces, a full-height column for
    /// the notification stack. Chosen by the first command and kept for the window's life.
    column: bool,
}

impl Surface {
    fn new(column: bool, monitor_h: i32) -> Option<Self> {
        if !gtk::is_initialized() && gtk::init().is_err() {
            return None;
        }
        let window = gtk::Window::new(gtk::WindowType::Popup);
        window.set_decorated(false);
        window.set_resizable(false);
        window.set_app_paintable(true);
        window.set_keep_above(true);
        window.set_accept_focus(false);
        window.set_focus_on_map(false);
        window.set_skip_taskbar_hint(true);
        window.set_skip_pager_hint(true);
        window.set_type_hint(gtk::gdk::WindowTypeHint::Notification);
        let (w, h) = if column {
            (COLUMN_W, monitor_h)
        } else {
            (WEAVE, WEAVE)
        };
        window.set_default_size(w, h);
        if let Some(screen) = gtk::prelude::GtkWindowExt::screen(&window) {
            if let Some(visual) = screen.rgba_visual() {
                window.set_visual(Some(&visual));
            }
        }
        window.connect_realize(|window| {
            if let Some(surface) = window.window() {
                surface.set_pass_through(true);
            }
        });
        let area = gtk::DrawingArea::new();
        area.set_size_request(w, h);
        window.add(&area);
        let frame = Rc::new(RefCell::new(Frame::default()));
        let draw_frame = frame.clone();
        area.connect_draw(move |_, ctx| {
            let mut frame = draw_frame.borrow_mut();
            frame.frame = frame.frame.wrapping_add(1);
            draw(ctx, &frame, h as f64);
            drop(frame);
            gtk::glib::Propagation::Proceed
        });
        Some(Self {
            window,
            area,
            frame,
            column,
        })
    }

    /// Centre the weave square on the pointer, or on the monitor's middle when this session will not
    /// say where the pointer is.
    ///
    /// The question goes to [`neuron::desktop_act::cursor`] — the same seam the hover picks and the
    /// tether use — rather than to GDK, because GDK's answer off an event is `(0, 0)` with a valid
    /// screen on Wayland (measured on GNOME 50 / GTK 4), which is a plausible lie: the square landed
    /// in the display's top-left corner on every Wayland session. The seam knows which desktops can
    /// answer at all, and refuses honestly on the ones that cannot.
    fn center_on_pointer(&self) {
        let Some(display) = gtk::gdk::Display::default() else {
            return;
        };
        let Some(monitor) = display.primary_monitor().or_else(|| display.monitor(0)) else {
            return;
        };
        let bounds = monitor.geometry();
        let middle = (
            bounds.x() + bounds.width() / 2,
            bounds.y() + bounds.height() / 2,
        );
        let at = neuron::desktop_act::cursor().unwrap_or(middle);
        self.window.move_(at.0 - WEAVE / 2, at.1 - WEAVE / 2);
    }

    /// Put the card column on `place` (fractions of the monitor): the column block is centred on x,
    /// clamped on-screen, and the cards grow DOWN from the top half or UP from the bottom half — the
    /// same corner rule the Windows renderer uses, so a corner placement hugs that corner and a
    /// centre placement sits centred.
    fn place_column(&self, place: (f32, f32)) {
        let Some(display) = gtk::gdk::Display::default() else {
            return;
        };
        let Some(monitor) = display.primary_monitor().or_else(|| display.monitor(0)) else {
            return;
        };
        let bounds = monitor.geometry();
        let anchor_x = bounds.x() + (place.0.clamp(0.0, 1.0) * bounds.width() as f32) as i32;
        let x = (anchor_x - COLUMN_CX as i32)
            .clamp(bounds.x(), bounds.x() + bounds.width() - COLUMN_W)
            .max(bounds.x() - (COLUMN_W - COLUMN_CX as i32));
        self.window.move_(x, bounds.y());
        self.frame.borrow_mut().top_corner = place.1 < 0.5;
    }

    fn apply(&self, cmd: Cmd) {
        // Placement work (`center_on_pointer` / `place_column`) runs OUTSIDE the frame borrow: it
        // reaches into GDK and reads back the placement, and a RefCell must not be live across it.
        let mut place = None;
        let mut recenter = false;
        {
            let mut frame = self.frame.borrow_mut();
            match cmd {
                Cmd::Begin(mode) => {
                    recenter = true;
                    frame.mode = Some(mode);
                    frame.points.clear();
                    frame.recognized = None;
                    frame.slots.clear();
                    frame.digest = None;
                }
                Cmd::Push(points) => frame.points = points,
                Cmd::Hint(hint) => frame.hint = hint,
                Cmd::Recognized(hit) => frame.recognized = Some(hit),
                Cmd::Stack(slots, mode, at, digest, tail) => {
                    frame.mode = Some(WeaveMode::NotifyStack);
                    frame.slots = slots;
                    frame.notification_mode = mode;
                    frame.digest = Some(digest);
                    frame.tail = tail;
                    place = Some(at);
                }
                Cmd::End | Cmd::Quit => self.window.hide(),
            }
        }
        if let Some(at) = place {
            self.place_column(at);
        } else if recenter {
            self.center_on_pointer();
        }
        self.area.queue_draw();
    }
}

thread_local! {
    static SURFACES: RefCell<HashMap<u64, Surface>> = RefCell::new(HashMap::new());
    static GTK_TICK: RefCell<Option<slint::Timer>> = const { RefCell::new(None) };
}

fn ensure_gtk_tick() {
    GTK_TICK.with(|slot| {
        if slot.borrow().is_some() {
            return;
        }
        let timer = slint::Timer::default();
        timer.start(
            slint::TimerMode::Repeated,
            std::time::Duration::from_millis(16),
            || {
                while gtk::events_pending() {
                    gtk::main_iteration_do(false);
                }
            },
        );
        *slot.borrow_mut() = Some(timer);
    });
}

fn pump() {
    let commands: Vec<(u64, Cmd)> = QUEUE
        .get_or_init(|| Mutex::new(VecDeque::new()))
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .drain(..)
        .collect();
    SURFACES.with(|all| {
        let mut all = all.borrow_mut();
        for (id, cmd) in commands {
            if matches!(cmd, Cmd::Quit) {
                if let Some(surface) = all.remove(&id) {
                    surface.window.hide();
                }
                continue;
            }
            // a stack command needs a column window; every other command a square one. The shape is
            // fixed at creation, and a surface only ever sees one kind of surface (the notification
            // engine and the weave each spawn their own).
            let want_column = matches!(cmd, Cmd::Stack(..));
            let fits = all
                .get(&id)
                .is_some_and(|surface| surface.column == want_column);
            if !fits {
                if let Some(surface) = all.remove(&id) {
                    surface.window.hide();
                }
            }
            if all.contains_key(&id) {
                if let Some(surface) = all.get(&id) {
                    surface.apply(cmd);
                }
            } else {
                let monitor_h = gtk::gdk::Display::default()
                    .and_then(|display| display.primary_monitor().or_else(|| display.monitor(0)))
                    .map_or(WEAVE, |monitor| monitor.geometry().height());
                if let Some(surface) = Surface::new(want_column, monitor_h) {
                    ensure_gtk_tick();
                    surface.apply(cmd);
                    all.insert(id, surface);
                }
            }
        }
    });
}

// ── drawing primitives ─────────────────────────────────────────────────────────────────────────

/// A rounded-rectangle path, centred on (cx, cy). Cairo has no rounded-rect primitive, and this is
/// the shape every card, chip and pill in the design language is built from.
fn round_rect(ctx: &gtk::cairo::Context, cx: f64, cy: f64, hw: f64, hh: f64, r: f64) {
    let r = r.min(hw).min(hh).max(0.0);
    let (l, t) = (cx - hw, cy - hh);
    ctx.new_path();
    ctx.move_to(l + r, t);
    ctx.line_to(l + 2.0 * hw - r, t);
    ctx.arc(l + 2.0 * hw - r, t + r, r, -std::f64::consts::FRAC_PI_2, 0.0);
    ctx.line_to(l + 2.0 * hw, cy + hh - r);
    ctx.arc(l + 2.0 * hw - r, cy + hh - r, r, 0.0, std::f64::consts::FRAC_PI_2);
    ctx.line_to(l + r, cy + hh);
    ctx.arc(l + r, cy + hh - r, r, std::f64::consts::FRAC_PI_2, std::f64::consts::PI);
    ctx.line_to(l, t + r);
    ctx.arc(l + r, t + r, r, std::f64::consts::PI, 3.0 * std::f64::consts::FRAC_PI_2);
    ctx.close_path();
}

/// THE CARD FRAME — the notification card's crafted chrome, mirrored from `overlay.rs::card_frame`:
/// a crisp dark rounded rect, a quiet accent hairline hugging the inner edge, and the signature
/// ACCENT TAB (a short rounded bar down the left edge) that makes the card read as a deliberate
/// instrument rather than a floating lozenge. `panel` fills a hair darker and squarer, like the
/// grounded variant there; `breath` lifts the tab on the same curve. The whole frame fades with
/// `alpha`, so a card enters and leaves as one object.
fn card_frame(
    ctx: &gtk::cairo::Context,
    cx: f64,
    cy: f64,
    hw: f64,
    hh: f64,
    accent: (f64, f64, f64),
    breath: f64,
    panel: bool,
    alpha: f64,
) {
    let alpha = alpha.clamp(0.0, 1.0);
    let radius = if panel { 10.0 } else { CARD_RADIUS };
    let fill_k = (if panel { 0.88 } else { 0.62 }) * alpha;
    let edge_k = (if panel { 0.50 } else { 0.42 }) * alpha;
    ctx.set_source_rgba(0.012, 0.055 + 0.05 * accent.1, 0.062 + 0.04 * accent.2, fill_k);
    round_rect(ctx, cx, cy, hw, hh, radius);
    let _ = ctx.fill();
    ctx.set_source_rgba(accent.0, accent.1, accent.2, edge_k);
    ctx.set_line_width(1.0);
    round_rect(ctx, cx, cy, (hw - 1.0).max(1.0), (hh - 1.0).max(1.0), radius);
    let _ = ctx.stroke();
    // the accent TAB — its own little capsule, just inside the left rim.
    let tab_h = hh * 0.55;
    ctx.set_source_rgba(
        accent.0,
        accent.1,
        accent.2,
        (0.55 + 0.30 * breath) * alpha,
    );
    round_rect(
        ctx,
        cx - hw + 4.0 + NOTIFY_TAB * 0.5,
        cy,
        NOTIFY_TAB * 0.5,
        tab_h,
        NOTIFY_TAB * 0.5,
    );
    let _ = ctx.fill();
}

/// THE ICON CHIP — the crisp hairline-bordered badge a card's wedge mark sits in, centred on
/// (cx, cy): a rounded square with a faint accent-tinted dark fill and a clean accent hairline. A
/// designed home for the mark; the mark itself is drawn crisp on top by the caller. Fades with the
/// card's alpha, so the badge never outlives its glyph.
fn chip_box(
    ctx: &gtk::cairo::Context,
    cx: f64,
    cy: f64,
    half: f64,
    accent: (f64, f64, f64),
    alpha: f64,
) {
    ctx.set_source_rgba(0.02, 0.10, 0.11, 0.55 * alpha);
    round_rect(ctx, cx, cy, half, half, half * 0.37);
    let _ = ctx.fill();
    ctx.set_source_rgba(accent.0, accent.1, accent.2, 0.34 * alpha);
    ctx.set_line_width(1.0);
    round_rect(ctx, cx, cy, half - 1.0, half - 1.0, half * 0.37);
    let _ = ctx.stroke();
}

/// The ranged track-bar under a value: a quiet rail, the fill up to `fill`, and a tick at the old
/// value's position so a change reads as a movement rather than a number swap.
fn track_bar(
    ctx: &gtk::cairo::Context,
    x0: f64,
    x1: f64,
    y: f64,
    fill: f64,
    prev_fill: f64,
    accent: (f64, f64, f64),
) {
    let (x0, x1) = (x0.min(x1), x0.max(x1));
    let h = 3.0;
    ctx.set_source_rgba(accent.0, accent.1, accent.2, 0.16);
    round_rect(ctx, (x0 + x1) * 0.5, y, (x1 - x0) * 0.5, h * 0.5, h * 0.5);
    let _ = ctx.fill();
    let fx = x0 + (x1 - x0) * fill.clamp(0.0, 1.0);
    if fx > x0 + 0.5 {
        ctx.set_source_rgba(accent.0, accent.1, accent.2, 0.9);
        round_rect(ctx, (x0 + fx) * 0.5, y, (fx - x0) * 0.5, h * 0.5, h * 0.5);
        let _ = ctx.fill();
    }
    if prev_fill >= 0.0 {
        ctx.set_source_rgba(accent.0, accent.1, accent.2, 0.55);
        round_rect(ctx, x0 + (x1 - x0) * prev_fill.clamp(0.0, 1.0), y, 1.0, h * 0.9, 0.8);
        let _ = ctx.fill();
    }
}

/// The ↑/↓ cue beside a ranged value: a small arrow in the change's direction.
fn dir_arrow(ctx: &gtk::cairo::Context, cx: f64, cy: f64, size: f64, dir: i8, accent: (f64, f64, f64)) {
    let up = dir > 0;
    ctx.set_source_rgba(accent.0, accent.1, accent.2, 0.85);
    ctx.set_line_width(1.6);
    ctx.set_line_cap(gtk::cairo::LineCap::Round);
    ctx.set_line_join(gtk::cairo::LineJoin::Round);
    let tip = if up { cy - size * 0.5 } else { cy + size * 0.5 };
    ctx.move_to(cx, tip);
    ctx.line_to(cx - size * 0.45, if up { tip + size * 0.42 } else { tip - size * 0.42 });
    ctx.move_to(cx, tip);
    ctx.line_to(cx + size * 0.45, if up { tip + size * 0.42 } else { tip - size * 0.42 });
    ctx.move_to(cx, tip);
    ctx.line_to(cx, if up { cy + size * 0.5 } else { cy - size * 0.5 });
    let _ = ctx.stroke();
}

// ── text ───────────────────────────────────────────────────────────────────────────────────────

/// Set the card face. Monospace, normal weight — the same face family the Windows rasterizer asks
/// for, resolved through fontconfig here.
fn face(ctx: &gtk::cairo::Context, px: f64) {
    ctx.select_font_face(
        FONT,
        gtk::cairo::FontSlant::Normal,
        gtk::cairo::FontWeight::Normal,
    );
    ctx.set_font_size(px);
}

/// `text_extents` is fallible in cairo-rs (a context with no surface cannot measure); every caller
/// here has a real surface, and an unmeasurable string is empty for drawing purposes anyway.
fn extents(ctx: &gtk::cairo::Context, text: &str) -> gtk::cairo::TextExtents {
    ctx.text_extents(text)
        .unwrap_or_else(|_| gtk::cairo::TextExtents::new(0.0, 0.0, 0.0, 0.0, 0.0, 0.0))
}

/// The vertical baseline that centres `text`'s ink box on `cy`.
fn centered_baseline(ctx: &gtk::cairo::Context, text: &str, cy: f64) -> f64 {
    let ext = extents(ctx, text);
    cy - ext.height() * 0.5 - ext.y_bearing()
}

/// One left-anchored label row: `x` is the text column's left edge, `cy` the row's centre, `k` the
/// strength (1 = full accent, as the value headline gets). Every label on a card is the accent
/// colour at its own strength, like the Windows renderer — no second colour to read as a different
/// kind of information.
fn label(
    ctx: &gtk::cairo::Context,
    text: &str,
    x: f64,
    cy: f64,
    px: f64,
    k: f64,
    alpha: f64,
) -> f64 {
    if text.is_empty() {
        return 0.0;
    }
    face(ctx, px);
    let baseline = centered_baseline(ctx, text, cy);
    ctx.set_source_rgba(ACCENT.0, ACCENT.1, ACCENT.2, k * alpha);
    ctx.move_to(x, baseline);
    let _ = ctx.show_text(text);
    // a thin white core keeps the mark legible over a bright game without a second pass of AA text.
    ctx.set_source_rgba(1.0, 1.0, 1.0, (k * 0.16 * alpha).min(0.2));
    ctx.move_to(x, baseline);
    let _ = ctx.show_text(text);
    x_advance(ctx, text)
}

fn x_advance(ctx: &gtk::cairo::Context, text: &str) -> f64 {
    extents(ctx, text).x_advance()
}

/// Greedy word wrap to `max_w`, capped at `max_lines`, with the last line ellipsized when it still
/// doesn't fit. The Windows renderer wraps the value into ≤3 body lines; same contract here, so both
/// surfaces show the same text for the same slot.
fn wrap(ctx: &gtk::cairo::Context, text: &str, max_w: f64, max_lines: usize) -> Vec<String> {
    face(ctx, BODY_PX);
    let mut lines: Vec<String> = Vec::new();
    let mut current = String::new();
    for word in text.split_whitespace() {
        let candidate = if current.is_empty() {
            word.to_string()
        } else {
            format!("{current} {word}")
        };
        if x_advance(ctx, &candidate) <= max_w || current.is_empty() {
            current = candidate;
        } else {
            lines.push(std::mem::take(&mut current));
            current = word.to_string();
            if lines.len() == max_lines {
                break;
            }
        }
    }
    if !current.is_empty() && lines.len() < max_lines {
        lines.push(current);
    }
    // ellipsize the last line when the text still overflows the cap.
    if lines.len() == max_lines {
        let last = lines.last().cloned().unwrap_or_default();
        let joined_len = lines.join(" ").len();
        if joined_len < text.split_whitespace().collect::<Vec<_>>().join(" ").len() {
            let mut trimmed = last;
            while !trimmed.is_empty() && x_advance(ctx, &format!("{trimmed}…")) > max_w {
                trimmed.pop();
            }
            if lines.len() == 1 {
                trimmed.pop();
            }
            if let Some(slot) = lines.last_mut() {
                *slot = format!("{}…", trimmed.trim_end());
            }
        }
    }
    lines
}

// ── the wedge marks the notification engine can attach ────────────────────────────────────────
//
// The notification engine maps its kinds to eleven marks (see `notifs::kind_glyph`) plus Ask. Those
// are the ones a card can ever show, so those are the ones this file draws — completely, with no
// gap where a card would render an empty chip. The radial wheel's wider mark set is a different
// surface with its own parity work; it keeps its text presentation until that lands.

/// Draw a card's wedge mark centred on (cx, cy) at radius `r`, in the accent at strength `k`.
/// Stroked vector marks, not ink: cards are chrome, and a glow here reads as blur over a game.
fn glyph(ctx: &gtk::cairo::Context, g: WedgeGlyph, cx: f64, cy: f64, r: f64, k: f64) {
    if g == WedgeGlyph::Blank {
        return;
    }
    ctx.set_source_rgba(ACCENT.0, ACCENT.1, ACCENT.2, k);
    ctx.set_line_width(1.7);
    ctx.set_line_cap(gtk::cairo::LineCap::Round);
    ctx.set_line_join(gtk::cairo::LineJoin::Round);
    ctx.new_path();
    match g {
        WedgeGlyph::Target => {
            // DPI reticle: a ring, cross-hair ticks, and a centre dot.
            ctx.arc(cx, cy, r * 0.72, 0.0, std::f64::consts::TAU);
            for (dx, dy) in [(1.0, 0.0), (-1.0, 0.0), (0.0, 1.0), (0.0, -1.0)] {
                ctx.move_to(cx + dx * r * 0.78, cy + dy * r * 0.78);
                ctx.line_to(cx + dx * r * 1.05, cy + dy * r * 1.05);
            }
        }
        WedgeGlyph::Scroll => {
            // A detent wheel above a wide chevron: the wheel alone reads as a map pin, so the
            // direction mark under it is what says "this scrolls".
            ctx.arc(cx, cy - r * 0.30, r * 0.52, 0.0, std::f64::consts::TAU);
            ctx.move_to(cx - r * 0.62, cy + r * 0.36);
            ctx.line_to(cx, cy + r * 0.78);
            ctx.line_to(cx + r * 0.62, cy + r * 0.36);
        }
        WedgeGlyph::Pulse => {
            // Polling: three rising bars — a tiny spectrum.
            for (i, h) in [0.42, 0.72, 1.0].iter().enumerate() {
                let x = cx + (i as f64 - 1.0) * r * 0.52;
                ctx.move_to(x, cy + r * 0.62);
                ctx.line_to(x, cy + r * 0.62 - r * 1.2 * h);
            }
        }
        WedgeGlyph::Sun => {
            // Brightness: a disc with radiating rays.
            ctx.arc(cx, cy, r * 0.38, 0.0, std::f64::consts::TAU);
            for i in 0..8 {
                let a = i as f64 * std::f64::consts::FRAC_PI_4;
                ctx.move_to(cx + a.cos() * r * 0.58, cy + a.sin() * r * 0.58);
                ctx.line_to(cx + a.cos() * r * 0.96, cy + a.sin() * r * 0.96);
            }
        }
        WedgeGlyph::Battery => {
            // A cell: rounded body, terminal nub, charge bars.
            round_rect(ctx, cx - r * 0.10, cy, r * 0.62, r * 0.40, 2.0);
            ctx.move_to(cx + r * 0.56, cy - r * 0.18);
            ctx.line_to(cx + r * 0.56, cy + r * 0.18);
            ctx.move_to(cx - r * 0.48, cy - r * 0.16);
            ctx.line_to(cx - r * 0.48, cy + r * 0.16);
            ctx.move_to(cx - r * 0.30, cy + r * 0.16);
            ctx.line_to(cx - r * 0.30, cy - r * 0.16);
            ctx.move_to(cx - r * 0.02, cy + r * 0.16);
            ctx.line_to(cx - r * 0.02, cy - r * 0.16);
        }
        WedgeGlyph::ProfileDot => {
            // A profile: a ringed dot over a baseline plate.
            ctx.arc(cx, cy - r * 0.22, r * 0.34, 0.0, std::f64::consts::TAU);
            ctx.move_to(cx - r * 0.80, cy + r * 0.60);
            ctx.line_to(cx + r * 0.80, cy + r * 0.60);
            ctx.move_to(cx - r * 0.34, cy + r * 0.30);
            ctx.line_to(cx + r * 0.34, cy + r * 0.30);
        }
        WedgeGlyph::WindowStack => {
            // Layer: two overlapping window rects, the back one offset up-right.
            round_rect(ctx, cx + r * 0.22, cy - r * 0.22, r * 0.56, r * 0.44, 2.0);
            round_rect(ctx, cx - r * 0.16, cy + r * 0.20, r * 0.56, r * 0.44, 2.0);
        }
        WedgeGlyph::Terminal => {
            // A shell: a prompt chevron and a caret on a baseline rule.
            ctx.move_to(cx - r * 0.72, cy - r * 0.52);
            ctx.line_to(cx - r * 0.16, cy);
            ctx.line_to(cx - r * 0.72, cy + r * 0.52);
            ctx.move_to(cx + r * 0.06, cy + r * 0.52);
            ctx.line_to(cx + r * 0.72, cy + r * 0.52);
        }
        WedgeGlyph::Screen => {
            // A monitor on a stand with a power dot on the panel.
            round_rect(ctx, cx, cy - r * 0.20, r * 0.72, r * 0.48, 2.5);
            ctx.move_to(cx, cy + r * 0.28);
            ctx.line_to(cx, cy + r * 0.60);
            ctx.move_to(cx - r * 0.34, cy + r * 0.66);
            ctx.line_to(cx + r * 0.34, cy + r * 0.66);
            ctx.move_to(cx + r * 0.16, cy - r * 0.20);
            ctx.line_to(cx + r * 0.16, cy - r * 0.52);
        }
        WedgeGlyph::SidePlate => {
            // A swappable module: a chip frame with a grid of button pips.
            round_rect(ctx, cx, cy, r * 0.82, r * 0.56, 2.5);
            for (i, j) in [(0, 0), (1, 0), (0, 1), (1, 1)] {
                let (dx, dy) = (
                    cx + (i as f64 - 0.5) * r * 0.44,
                    cy + (j as f64 - 0.5) * r * 0.28,
                );
                ctx.rectangle(dx - r * 0.10, dy - r * 0.08, r * 0.20, r * 0.16);
            }
        }
        WedgeGlyph::Ask => {
            // A clean question mark: an arc head over a baseline dot.
            ctx.arc(cx, cy - r * 0.16, r * 0.40, std::f64::consts::PI * 0.92, std::f64::consts::PI * 2.35);
            ctx.move_to(cx + r * 0.06, cy + r * 0.16);
            ctx.line_to(cx, cy + r * 0.40);
            ctx.move_to(cx, cy + r * 0.72);
            ctx.line_to(cx, cy + r * 0.80);
        }
        // Any other mark can only reach a weave surface, not a card; a card would show an empty
        // chip, so draw nothing rather than a wrong glyph. (The engine maps only the marks above.)
        _ => return,
    }
    let _ = ctx.stroke();
    // Marks that carry a filled centre (the reticle's pupil, the ask's dot) get it as a fill, since
    // a stroke leaves them hollow at this size.
    match g {
        WedgeGlyph::Target | WedgeGlyph::Ask | WedgeGlyph::SidePlate => {
            let (dx, dy) = match g {
                WedgeGlyph::Target => (cx, cy),
                WedgeGlyph::Ask => (cx, cy + r * 0.76),
                _ => (0.0, 0.0),
            };
            if g != WedgeGlyph::SidePlate {
                ctx.new_path();
                ctx.arc(dx, dy, r * 0.10, 0.0, std::f64::consts::TAU);
                ctx.set_source_rgba(ACCENT.0, ACCENT.1, ACCENT.2, k);
                let _ = ctx.fill();
            }
        }
        _ => {}
    }
}

// ── the notification column ────────────────────────────────────────────────────────────────────

/// The card's shape, from the ONE spec that sizes the box. The value is wrapped to ≤3 lines first,
/// because the line count is part of the shape — the box grows with its content, by construction.
fn card_shape(ctx: &gtk::cairo::Context, slot: &NotifySlot) -> (crate::notifs::CardShape, Vec<String>) {
    let text_w = card_text_width();
    if slot.is_ask {
        // an ask's body carries the answer grammar (already one row per line).
        let lines: Vec<String> = slot
            .prev
            .lines()
            .map(str::trim)
            .filter(|line| !line.is_empty())
            .map(str::to_string)
            .collect();
        return (
            crate::notifs::CardShape {
                is_ask: true,
                lines: lines.len().max(1),
                has_track: false,
                has_prev: false,
            },
            lines,
        );
    }
    let body = if slot.value.trim().is_empty() {
        Vec::new()
    } else {
        wrap(ctx, slot.value.trim(), text_w, 3)
    };
    (
        crate::notifs::CardShape {
            is_ask: false,
            lines: body.len().max(1),
            has_track: slot.fill >= 0.0,
            has_prev: !slot.prev.trim().is_empty(),
        },
        body,
    )
}

/// The text column's usable width inside a card (the shared spec's inset, mirrored).
fn card_text_width() -> f64 {
    2.0 * (STACK_HALF - 1.0) - f64::from(crate::notifs::TEXT_DX) - 12.0
}

/// Draw ONE stack card at body-centre (cx, cy) with full height `h`. Mirrors
/// `overlay.rs::draw_stack_card`: the chrome, the glyph chip anchored to the headline cluster, then
/// either the ask layout (question + grammar rows) or the value hierarchy (title, wrapped value,
/// track-bar, prev row). Every y comes from `notifs::card_layout`, the same spec that sized the box.
fn draw_stack_card(
    ctx: &gtk::cairo::Context,
    cx: f64,
    cy: f64,
    h: f64,
    frame: u32,
    slot: &NotifySlot,
) {
    let a = slot.alpha.clamp(0.0, 1.0);
    if a <= 0.004 {
        return;
    }
    // the coalesce BUMP: a quick pop on the chrome plus a brighter tab breath, so a card that just
    // updated visibly lands again. The text stays put (re-laying it per frame would be waste).
    let pop = (slot.scale - 1.0).max(0.0);
    let breath =
        (0.82 + 0.18 * neuron::effects::breathe_shape(frame as f32 * 0.05)) * (1.0 + pop * 2.5);
    let grow = pop as f64 * 6.0;
    let (shape, body) = card_shape(ctx, slot);
    let lay = crate::notifs::card_layout(shape);
    let hh = (h * 0.5).max(8.0) + grow;
    let hw = STACK_HALF - 1.0 + grow;
    card_frame(ctx, cx, cy, hw, hh, ACCENT, breath as f64, slot.panel, f64::from(a));
    let top = cy - hh;
    let chip_x = cx - hw + f64::from(crate::notifs::CHIP_DX);
    let tx = cx - hw + f64::from(crate::notifs::TEXT_DX);
    let chip_y = top + f64::from(lay.chip_cy);
    chip_box(
        ctx,
        chip_x,
        chip_y,
        f64::from(crate::notifs::CHIP_HALF),
        ACCENT,
        f64::from(a),
    );
    glyph(
        ctx,
        slot.glyph,
        chip_x,
        chip_y,
        f64::from(crate::notifs::CHIP_GLYPH_R),
        0.92 * f64::from(a),
    );
    if slot.is_ask {
        // THE ASK SLOT: the question prominent, the answer grammar on its own legible rows.
        label(
            ctx,
            &slot.value,
            tx,
            top + f64::from(lay.body0_cy),
            ASK_Q_PX,
            0.95,
            f64::from(a),
        );
        for (i, line) in body.iter().enumerate() {
            label(
                ctx,
                line,
                tx,
                top + f64::from(lay.grammar0_cy) + i as f64 * f64::from(lay.body_step),
                ASK_GRAMMAR_PX,
                0.62,
                f64::from(a),
            );
        }
        return;
    }
    // title near the top, then the wrapped value, then track + prev.
    if !slot.title.trim().is_empty() {
        label(
            ctx,
            slot.title.trim(),
            tx,
            top + f64::from(lay.title_cy),
            TITLE_PX,
            0.58,
            f64::from(a),
        );
    }
    let value_top = top + f64::from(lay.body0_cy);
    if body.is_empty() {
        label(ctx, slot.value.trim(), tx, value_top, BODY_PX, 1.0, f64::from(a));
    } else {
        for (i, line) in body.iter().enumerate() {
            let ly = value_top + i as f64 * f64::from(lay.body_step);
            let w = label(ctx, line, tx, ly, BODY_PX, 1.0, f64::from(a));
            if i == 0 && slot.dir != 0 {
                dir_arrow(
                    ctx,
                    tx + w + NOTIFY_ARROW * 0.5,
                    ly,
                    NOTIFY_ARROW * 0.46,
                    slot.dir,
                    (
                        ACCENT.0 * f64::from(a),
                        ACCENT.1 * f64::from(a),
                        ACCENT.2 * f64::from(a),
                    ),
                );
            }
        }
    }
    if slot.fill >= 0.0 {
        track_bar(
            ctx,
            tx,
            tx + card_text_width(),
            top + f64::from(lay.track_cy),
            f64::from(slot.fill),
            f64::from(slot.prev_fill),
            (
                ACCENT.0 * f64::from(a),
                ACCENT.1 * f64::from(a),
                ACCENT.2 * f64::from(a),
            ),
        );
    }
    if !slot.prev.trim().is_empty() {
        // tiny and dim, trailing under the value — the "was 800" line.
        label(
            ctx,
            slot.prev.trim(),
            tx,
            top + f64::from(lay.prev_cy),
            PREV_PX,
            0.40,
            f64::from(a),
        );
    }
}

/// THE DIGEST CARD — the calm-during-chaos summary (>1 note live): a big COUNT in the same icon
/// column a stack card's chip occupies (so collapsing Stack→Digest doesn't shift the left edge), a
/// row of the DISTINCT source marks in small chips sliding open with `reveal`, and the latest note's
/// title/value line under them. Mirrors `overlay.rs::draw_digest_card`.
fn draw_digest_card(
    ctx: &gtk::cairo::Context,
    cx: f64,
    cy: f64,
    frame: u32,
    digest: &DigestView,
) {
    let a = f64::from(digest.alpha.clamp(0.0, 1.0));
    let rv = f64::from(digest.reveal.clamp(0.0, 1.0));
    let breath = 0.82 + 0.18 * neuron::effects::breathe_shape(frame as f32 * 0.05);
    card_frame(
        ctx,
        cx,
        cy,
        STACK_HALF - 1.0,
        DIGEST_H * 0.5,
        ACCENT,
        breath as f64,
        true,
        a,
    );
    let count_cx = cx - STACK_HALF + 1.0 + f64::from(crate::notifs::CHIP_DX);
    label(
        ctx,
        &digest.count.to_string(),
        count_cx - 14.0,
        cy - 4.0,
        DIGEST_COUNT_PX,
        1.0,
        a,
    );
    let row_x0 = cx - STACK_HALF + 1.0 + f64::from(crate::notifs::TEXT_DX);
    let row_y = cy - 14.0;
    for (i, g) in digest.glyphs.iter().enumerate() {
        let gx = row_x0 + i as f64 * DIGEST_STEP * rv;
        let ga = a * rv;
        chip_box(ctx, gx, row_y, DIGEST_CHIP, ACCENT, ga);
        glyph(ctx, *g, gx, row_y, DIGEST_CHIP * 0.72, 0.9 * ga);
    }
    let line_a = a * rv;
    label(ctx, &digest.title, row_x0, cy + 7.0, TITLE_PX, 0.58, line_a);
    label(ctx, &digest.value, row_x0, cy + 25.0, BODY_PX, 1.0, line_a);
}

/// THE `+N MORE` TAIL PILL — a quiet rounded chip closing a stack that overflowed past the visible
/// cards, so a burst reads as "...and N others" without another full card crowding the column.
fn draw_tail_pill(ctx: &gtk::cairo::Context, cx: f64, cy: f64, frame: u32, n: u32) {
    let breath = 0.82 + 0.18 * neuron::effects::breathe_shape(frame as f32 * 0.05);
    card_frame(
        ctx,
        cx,
        cy,
        STACK_HALF - 1.0,
        STACK_TAIL_H * 0.5,
        ACCENT,
        breath as f64,
        false,
        1.0,
    );
    face(ctx, PREV_PX + 2.0);
    let text = format!("+{n} more");
    let w = x_advance(ctx, &text);
    label(ctx, &text, cx - w * 0.5, cy, PREV_PX + 2.0, 0.66, 1.0);
}

/// THE NOTIFICATION COLUMN — cards from the user's placement corner, newest nearest it. Digest mode
/// with a live summary draws the one summary card and nothing else.
fn draw_notify_stack(ctx: &gtk::cairo::Context, frame: &Frame, h: f64) {
    let cx = COLUMN_CX;
    let top_corner = frame.top_corner;
    let anchor = if top_corner { 6.0 } else { h - 6.0 };
    if frame.notification_mode == 2 {
        if let Some(digest) = frame
            .digest
            .as_ref()
            .filter(|digest| digest.count > 1)
        {
            let cy = if top_corner {
                anchor + DIGEST_H * 0.5
            } else {
                anchor - DIGEST_H * 0.5
            };
            draw_digest_card(ctx, cx, cy, frame.frame, digest);
            return;
        }
    }
    let mut deepest = 0.0f64;
    for slot in &frame.slots {
        let (shape, _) = card_shape(ctx, slot);
        let full = crate::notifs::card_layout(shape).height as f64;
        let card_h = full * (1.0 - slot.collapse.clamp(0.0, 1.0) as f64);
        deepest = deepest.max(slot.y as f64 + card_h);
        if slot.alpha <= 0.004 {
            continue;
        }
        let cy = if top_corner {
            anchor + slot.y as f64 + card_h * 0.5
        } else {
            anchor - slot.y as f64 - card_h * 0.5
        };
        draw_stack_card(ctx, cx, cy, card_h, frame.frame, slot);
    }
    if frame.tail > 0 {
        let pill_cy = if top_corner {
            anchor + deepest + STACK_CARD_GAP + STACK_TAIL_H * 0.5
        } else {
            anchor - deepest - STACK_CARD_GAP - STACK_TAIL_H * 0.5
        };
        draw_tail_pill(ctx, cx, pill_cy, frame.frame, frame.tail);
    }
}

// ── the weave surfaces ─────────────────────────────────────────────────────────────────────────

/// A quiet radial guide: the hairline circle the wedges sit on, plus its softer outer echo. The
/// radial's structure (wedges, values, meters) is drawn by [`draw_weave`]; this is its chassis.
fn weave_ring(ctx: &gtk::cairo::Context, radius: f64, k: f64) {
    ctx.set_line_width(1.2);
    ctx.set_source_rgba(ACCENT.0, ACCENT.1, ACCENT.2, 0.30 * k);
    ctx.new_path();
    ctx.arc(WEAVE_CENTER, WEAVE_CENTER, radius, 0.0, std::f64::consts::TAU);
    let _ = ctx.stroke();
    ctx.set_line_width(1.0);
    ctx.set_source_rgba(ACCENT.0, ACCENT.1, ACCENT.2, 0.12 * k);
    ctx.new_path();
    ctx.arc(WEAVE_CENTER, WEAVE_CENTER, radius * 1.16, 0.0, std::f64::consts::TAU);
    let _ = ctx.stroke();
}

/// One radial wedge's block: a chip for the title (and value under it), centred on the wedge's
/// angle at `radius`. Rounded, hairline, accent — the same chrome vocabulary as a card, at a smaller
/// scale, so the wheel reads as a set of instruments rather than loose text on a circle.
fn weave_chip(ctx: &gtk::cairo::Context, cx: f64, cy: f64, title: &str, value: Option<&str>, alpha: f64) {
    face(ctx, TITLE_PX);
    let tw = x_advance(ctx, title);
    let vw = value.map_or(0.0, |v| {
        face(ctx, BODY_PX);
        x_advance(ctx, v)
    });
    let w = tw.max(vw) + 20.0;
    let h = if value.is_some() { 46.0 } else { 26.0 };
    ctx.set_source_rgba(0.012, 0.06, 0.07, 0.72 * alpha);
    round_rect(ctx, cx, cy, w * 0.5, h * 0.5, 8.0);
    let _ = ctx.fill();
    ctx.set_source_rgba(ACCENT.0, ACCENT.1, ACCENT.2, 0.30 * alpha);
    ctx.set_line_width(1.0);
    round_rect(ctx, cx, cy, w * 0.5 - 1.0, h * 0.5 - 1.0, 8.0);
    let _ = ctx.stroke();
    let tx = cx - w * 0.5 + 10.0;
    label(ctx, title, tx, cy - if value.is_some() { 8.0 } else { 0.0 }, TITLE_PX, 0.72, alpha);
    if let Some(value) = value {
        label(ctx, value, tx, cy + 11.0, BODY_PX, 1.0, alpha);
    }
}

fn draw_weave(ctx: &gtk::cairo::Context, frame: &Frame) {
    let Some(mode) = frame.mode.as_ref() else {
        return;
    };
    // The guide circle, except where the mode brings its own ring: the dial's gauge is that ring, and
    // drawing both would put two hairlines a few pixels apart for no reason.
    if !matches!(mode, WeaveMode::Dial { .. }) {
        weave_ring(ctx, 176.0, 1.0);
    }
    match mode {
        WeaveMode::Radial { sectors, widgets, .. } => {
            let count = f64::from((*sectors).max(1));
            for (index, widget) in widgets.iter().enumerate() {
                let angle = index as f64 * std::f64::consts::TAU / count
                    - std::f64::consts::FRAC_PI_2;
                let x = WEAVE_CENTER + 176.0 * angle.cos();
                let y = WEAVE_CENTER + 176.0 * angle.sin();
                // Wedges that can reach a card mark draw it; the rest show their text alone until the
                // wheel's wider mark set lands (see `glyph`).
                if !matches!(widget.glyph, WedgeGlyph::Blank) && card_glyph(widget.glyph) {
                    glyph(ctx, widget.glyph, x, y - 30.0, 11.0, 0.85);
                }
                weave_chip(ctx, x, y + 14.0, &widget.title, widget.value.as_deref(), 0.95);
            }
        }
        WeaveMode::Ask {
            label: question,
            options,
            detail,
        } => {
            ctx.set_source_rgba(0.012, 0.06, 0.07, 0.78);
            round_rect(
                ctx,
                WEAVE_CENTER,
                WEAVE_CENTER - 250.0,
                300.0,
                54.0,
                12.0,
            );
            let _ = ctx.fill();
            label(
                ctx,
                question,
                WEAVE_CENTER - 280.0,
                WEAVE_CENTER - 258.0,
                ASK_Q_PX,
                1.0,
                1.0,
            );
            label(
                ctx,
                detail,
                WEAVE_CENTER - 280.0,
                WEAVE_CENTER - 234.0,
                TITLE_PX,
                0.62,
                0.9,
            );
            for (index, option) in options.iter().enumerate() {
                let angle = index as f64 * std::f64::consts::TAU / options.len().max(1) as f64
                    - std::f64::consts::FRAC_PI_2;
                let x = WEAVE_CENTER + 150.0 * angle.cos();
                let y = WEAVE_CENTER + 150.0 * angle.sin();
                weave_chip(ctx, x, y, option, None, 1.0);
            }
        }
        WeaveMode::Dial { value, device, fill, .. } => {
            // a round-capped gauge rail with the fill sweeping from the top-left gap, the value in
            // the middle and the device under it.
            ctx.set_line_width(8.0);
            ctx.set_line_cap(gtk::cairo::LineCap::Round);
            ctx.set_source_rgba(ACCENT.0, ACCENT.1, ACCENT.2, 0.14);
            ctx.new_path();
            ctx.arc(WEAVE_CENTER, WEAVE_CENTER, 150.0, 2.36, 2.36 + 4.72);
            let _ = ctx.stroke();
            ctx.set_source_rgba(ACCENT.0, ACCENT.1, ACCENT.2, 0.95);
            ctx.new_path();
            ctx.arc(
                WEAVE_CENTER,
                WEAVE_CENTER,
                150.0,
                2.36,
                2.36 + 4.72 * f64::from(fill.clamp(0.0, 1.0)),
            );
            let _ = ctx.stroke();
            face(ctx, 40.0);
            let vw = x_advance(ctx, value);
            label(
                ctx,
                value,
                WEAVE_CENTER - vw * 0.5,
                WEAVE_CENTER,
                40.0,
                1.0,
                1.0,
            );
            label(
                ctx,
                device,
                WEAVE_CENTER - 60.0,
                WEAVE_CENTER + 26.0,
                TITLE_PX,
                0.62,
                0.9,
            );
        }
        WeaveMode::Control { net, out, bt, .. } => {
            weave_chip(ctx, WEAVE_CENTER, WEAVE_CENTER - 150.0, net, None, 1.0);
            weave_chip(ctx, WEAVE_CENTER, WEAVE_CENTER, out, None, 1.0);
            weave_chip(ctx, WEAVE_CENTER, WEAVE_CENTER + 150.0, bt, None, 1.0);
        }
        WeaveMode::Glyph { .. } => {
            if let Some(hint) = &frame.hint {
                ctx.set_source_rgba(0.012, 0.06, 0.07, 0.78);
                round_rect(ctx, WEAVE_CENTER, WEAVE_CENTER - 230.0, 190.0, 34.0, 10.0);
                let _ = ctx.fill();
                label(
                    ctx,
                    &hint.view.title,
                    WEAVE_CENTER - 170.0,
                    WEAVE_CENTER - 230.0,
                    ASK_GRAMMAR_PX,
                    f64::from(hint.confidence),
                    1.0,
                );
            }
        }
        WeaveMode::Map { .. } => {
            label(
                ctx,
                "TELEPORT",
                WEAVE_CENTER - 45.0,
                WEAVE_CENTER - 210.0,
                TITLE_PX,
                0.8,
                1.0,
            );
        }
        WeaveMode::Twin { hint, .. } => {
            label(ctx, hint, WEAVE_CENTER - 80.0, WEAVE_CENTER + 200.0, TITLE_PX, 0.72, 0.9);
        }
        WeaveMode::NotifyStack => return,
    }
    // the drawn path — a double stroke: a wide translucent pass under a crisp core, which is Cairo's
    // stand-in for the ink glow. Cheap, and it keeps the stroke reading as light rather than paint.
    if let Some(&(x, y)) = frame.points.first() {
        ctx.set_line_cap(gtk::cairo::LineCap::Round);
        ctx.set_line_join(gtk::cairo::LineJoin::Round);
        ctx.set_source_rgba(ACCENT.0, ACCENT.1, ACCENT.2, 0.16);
        ctx.set_line_width(12.0);
        ctx.new_path();
        ctx.move_to(WEAVE_CENTER + x as f64, WEAVE_CENTER + y as f64);
        for &(x, y) in frame.points.iter().skip(1) {
            ctx.line_to(WEAVE_CENTER + x as f64, WEAVE_CENTER + y as f64);
        }
        let _ = ctx.stroke_preserve();
        ctx.set_source_rgba(ACCENT.0, ACCENT.1, ACCENT.2, 0.94);
        ctx.set_line_width(3.0);
        let _ = ctx.stroke();
    }
    if let Some(hit) = frame.recognized {
        ctx.set_line_width(2.0);
        ctx.set_source_rgba(ACCENT.0, ACCENT.1, ACCENT.2, if hit { 0.95 } else { 0.3 });
        ctx.new_path();
        ctx.arc(WEAVE_CENTER, WEAVE_CENTER, 205.0, 0.0, std::f64::consts::TAU);
        let _ = ctx.stroke();
    }
}

/// Whether `g` is one of the marks [`glyph`] draws. The radial asks before drawing so a wedge shows
/// its text alone rather than an empty chip.
fn card_glyph(g: WedgeGlyph) -> bool {
    matches!(
        g,
        WedgeGlyph::Target
            | WedgeGlyph::Scroll
            | WedgeGlyph::Pulse
            | WedgeGlyph::Sun
            | WedgeGlyph::Battery
            | WedgeGlyph::ProfileDot
            | WedgeGlyph::WindowStack
            | WedgeGlyph::Terminal
            | WedgeGlyph::Screen
            | WedgeGlyph::SidePlate
            | WedgeGlyph::Ask
    )
}

fn draw(ctx: &gtk::cairo::Context, frame: &Frame, h: f64) {
    ctx.set_operator(gtk::cairo::Operator::Clear);
    let _ = ctx.paint();
    ctx.set_operator(gtk::cairo::Operator::Over);
    ctx.set_antialias(gtk::cairo::Antialias::Good);
    let Some(mode) = frame.mode.as_ref() else {
        return;
    };
    if matches!(mode, WeaveMode::NotifyStack) {
        draw_notify_stack(ctx, frame, h);
        return;
    }
    draw_weave(ctx, frame);
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Save through GdkPixbuf, which the app already links: cairo-rs only exposes `write_to_png`
    /// behind a feature the shipping app has no reason to enable. Test-only glue — the renderer has
    /// no PNG path of its own.
    fn write_png(surface: &mut gtk::cairo::ImageSurface, path: &std::path::Path) {
        let (w, h) = (surface.width(), surface.height());
        // copy the ARGB32 surface into a pixbuf by hand: gdk-pixbuf's from_surface lives in the
        // Cairo interop module this build does not pull in, and reading the surface's stride
        // directly is the whole of it.
        let stride = surface.stride() as usize;
        let data = surface.data().expect("surface data");
        let bytes: &[u8] = &data;
        let mut rgb = Vec::with_capacity((w * h * 3) as usize);
        for y in 0..h {
            for x in 0..w {
                let i = y as usize * stride + x as usize * 4;
                let (b, g, r) = (bytes[i], bytes[i + 1], bytes[i + 2]);
                rgb.extend_from_slice(&[r, g, b]);
            }
        }
        let rowstride = w as usize * 3;
        let pixbuf = gtk::gdk::gdk_pixbuf::Pixbuf::from_bytes(
            &gtk::glib::Bytes::from_owned(rgb),
            gtk::gdk::gdk_pixbuf::Colorspace::Rgb,
            false,
            8,
            w,
            h,
            rowstride as i32,
        );
        pixbuf
            .savev(path.to_str().expect("utf-8 path"), "png", &[])
            .unwrap_or_else(|err| panic!("write {}: {err}", path.display()));
    }

    /// RENDER HARNESS — writes each surface to a PNG so the design can be looked at without a device,
    /// a game, or a capture in flight. Manual, like the live clipboard probe:
    ///
    /// ```text
    /// cargo test -p neuron-app --bin neuron-app -- --ignored overlay_render --nocapture
    /// ```
    ///
    /// Output goes to `$NEURON_OVERLAY_SHOTS` (default `/tmp/neuron-overlay`). It draws through the
    /// same `draw` the window uses, so a PNG here is what the surface looks like — which is the only
    /// way to review this renderer without an armed session.
    #[test]
    #[ignore = "render harness — writes PNGs for visual review"]
    fn overlay_render_harness() {
        use crate::overlay::{WedgeView, Tone};
        let dir = std::env::var_os("NEURON_OVERLAY_SHOTS")
            .map(std::path::PathBuf::from)
            .unwrap_or_else(|| std::path::PathBuf::from("/tmp/neuron-overlay"));
        std::fs::create_dir_all(&dir).expect("shot dir");

        let save = |name: &str, w: i32, h: i32, f: &dyn Fn(&gtk::cairo::Context)| {
            let mut surface = gtk::cairo::ImageSurface::create(gtk::cairo::Format::ARgb32, w, h)
                .expect("surface");
            {
                let ctx = gtk::cairo::Context::new(&surface).expect("context");
                // A stand-in for what the overlay actually sits on: a mid-dark game frame, not
                // transparency. The cards are translucent by design, and reviewing them over black
                // would flatter them.
                let sky = gtk::cairo::LinearGradient::new(0.0, 0.0, 0.0, h as f64);
                sky.add_color_stop_rgb(0.0, 0.16, 0.19, 0.24);
                sky.add_color_stop_rgb(1.0, 0.07, 0.08, 0.11);
                ctx.set_source(&sky).expect("gradient");
                let _ = ctx.paint();
                f(&ctx);
            }
            let path = dir.join(name);
            write_png(&mut surface, &path);
            println!("{}", path.display());
        };

        // THE NOTIFICATION COLUMN — the three card shapes side by side in one column: a ranged
        // change (track + arrow + prev), a discrete one, and an ask, with a tail pill closing it.
        let ranged = NotifySlot {
            ident: "dpi".into(),
            rev: 1,
            title: "dpi".into(),
            value: "1600".into(),
            prev: "was 800".into(),
            glyph: WedgeGlyph::Target,
            dir: 1,
            fill: 0.75,
            prev_fill: 0.25,
            panel: true,
            is_ask: false,
            y: 0.0,
            alpha: 1.0,
            scale: 1.0,
            collapse: 0.0,
            bump: 0.0,
        };
        let discrete = NotifySlot {
            ident: "profile".into(),
            title: "profile".into(),
            value: "Sniper".into(),
            prev: "\u{2190} Default".into(),
            glyph: WedgeGlyph::ProfileDot,
            dir: 0,
            fill: -1.0,
            prev_fill: -1.0,
            y: 96.0,
            ..ranged.clone()
        };
        let ask = NotifySlot {
            ident: "ask".into(),
            title: "ask".into(),
            value: "restart the daemon?".into(),
            prev: "yes | no".into(),
            glyph: WedgeGlyph::Ask,
            dir: 0,
            fill: -1.0,
            prev_fill: -1.0,
            panel: false,
            is_ask: true,
            y: 176.0,
            ..ranged.clone()
        };
        let mut column = Frame {
            mode: Some(WeaveMode::NotifyStack),
            slots: vec![ranged, discrete, ask],
            notification_mode: 0,
            tail: 2,
            top_corner: true,
            frame: 12,
            ..Frame::default()
        };
        column.slots[0].scale = 1.06;
        column.slots[0].bump = 0.6;
        save("notify-column.png", COLUMN_W, 420, &|ctx| {
            draw(ctx, &column, 420.0);
        });

        // THE DIGEST CARD — the calm summary of a burst.
        let mut digest = DigestView::none();
        digest.count = 4;
        digest.glyphs = vec![
            WedgeGlyph::Target,
            WedgeGlyph::Sun,
            WedgeGlyph::Terminal,
            WedgeGlyph::Screen,
        ];
        digest.title = "polling rate".into();
        digest.value = "1000 Hz".into();
        digest.alpha = 1.0;
        digest.reveal = 1.0;
        let digest_frame = Frame {
            mode: Some(WeaveMode::NotifyStack),
            slots: Vec::new(),
            digest: Some(digest),
            notification_mode: 2,
            tail: 0,
            top_corner: true,
            frame: 30,
            ..Frame::default()
        };
        save("notify-digest.png", COLUMN_W, 140, &|ctx| {
            draw(ctx, &digest_frame, 140.0);
        });

        // THE WEDGE MARKS — every card mark in one row, at the size a card uses and at digest size.
        save("glyphs.png", 460, 64, &|ctx| {
            let marks = [
                WedgeGlyph::Target,
                WedgeGlyph::Scroll,
                WedgeGlyph::Pulse,
                WedgeGlyph::Sun,
                WedgeGlyph::Battery,
                WedgeGlyph::ProfileDot,
                WedgeGlyph::WindowStack,
                WedgeGlyph::Terminal,
                WedgeGlyph::Screen,
                WedgeGlyph::SidePlate,
                WedgeGlyph::Ask,
            ];
            for (i, g) in marks.iter().enumerate() {
                chip_box(ctx, 28.0 + i as f64 * 40.0, 32.0, 19.0, ACCENT, 1.0);
                glyph(ctx, *g, 28.0 + i as f64 * 40.0, 32.0, 13.0, 0.92);
            }
        });

        // THE RADIAL — four wedges around the ring, the drawn path still live.
        let widgets = vec![
            WedgeView {
                glyph: WedgeGlyph::Target,
                title: "dpi".into(),
                value: Some("1600".into()),
                tone: Tone::Plain,
                meter: None,
            },
            WedgeView {
                glyph: WedgeGlyph::Sun,
                title: "brightness".into(),
                value: Some("40%".into()),
                tone: Tone::Plain,
                meter: None,
            },
            WedgeView {
                glyph: WedgeGlyph::Terminal,
                title: "macro".into(),
                value: Some("running".into()),
                tone: Tone::Plain,
                meter: None,
            },
            WedgeView {
                glyph: WedgeGlyph::Scroll,
                title: "scroll".into(),
                value: None,
                tone: Tone::Plain,
                meter: None,
            },
        ];
        let radial = Frame {
            mode: Some(WeaveMode::Radial {
                sectors: 4,
                widgets,
                fans: Vec::new(),
            }),
            points: vec![(-40.0, 10.0), (0.0, 40.0), (60.0, 20.0)],
            frame: 20,
            ..Frame::default()
        };
        save("weave-radial.png", WEAVE, WEAVE, &|ctx| {
            draw(ctx, &radial, WEAVE as f64);
        });

        // THE DIAL and the ASK WHEEL.
        let dial = Frame {
            mode: Some(WeaveMode::Dial {
                value: "62%".into(),
                device: "brightness".into(),
                fill: 0.62,
                glow: 0.0,
                mic: false,
                muted: false,
            }),
            frame: 8,
            ..Frame::default()
        };
        save("weave-dial.png", WEAVE, WEAVE, &|ctx| {
            draw(ctx, &dial, WEAVE as f64);
        });
        let wheel = Frame {
            mode: Some(WeaveMode::Ask {
                label: "which profile?".into(),
                options: vec!["default".into(), "sniper".into(), "chill".into()],
                detail: "the macro asked".into(),
            }),
            frame: 8,
            ..Frame::default()
        };
        save("weave-ask.png", WEAVE, WEAVE, &|ctx| {
            draw(ctx, &wheel, WEAVE as f64);
        });
    }

    /// The wrapped value never exceeds the card's text column, and never exceeds three lines — the
    /// same contract the Windows renderer's wrapping honours, so both surfaces show the same text.
    #[test]
    fn value_wrap_respects_the_column_and_the_line_cap() {
        let surface =
            gtk::cairo::ImageSurface::create(gtk::cairo::Format::ARgb32, 8, 8).expect("surface");
        let ctx = gtk::cairo::Context::new(&surface).expect("context");
        let width = card_text_width();
        let long = "a very long confirmation value that should wrap across several lines and then be \
                    ellipsized rather than drawn past the card edge";
        let lines = wrap(&ctx, long, width, 3);
        assert!(lines.len() <= 3, "line cap held: {lines:?}");
        for line in &lines {
            face(&ctx, BODY_PX);
            assert!(
                x_advance(&ctx, line) <= width + 1.0,
                "line fits the column: {line:?}"
            );
        }
    }

    /// A short value is one line, unwrapped and un-ellipsized — the wrap must not touch text that
    /// already fits.
    #[test]
    fn short_value_is_untouched() {
        let surface =
            gtk::cairo::ImageSurface::create(gtk::cairo::Format::ARgb32, 8, 8).expect("surface");
        let ctx = gtk::cairo::Context::new(&surface).expect("context");
        assert_eq!(wrap(&ctx, "1600", card_text_width(), 3), vec!["1600"]);
    }

    /// Every mark the notification engine can attach is drawable — the completeness rule: a card may
    /// never show an empty chip. If `notifs::kind_glyph` grows, this test is the reminder to port it.
    #[test]
    fn every_card_glyph_is_drawn_here() {
        use neuron::confirm::Kind;
        for kind in Kind::ALL {
            let glyph = crate::notifs::kind_glyph(kind);
            assert!(
                card_glyph(glyph),
                "{kind:?} maps to {glyph:?}, which this renderer does not draw"
            );
        }
    }
}
