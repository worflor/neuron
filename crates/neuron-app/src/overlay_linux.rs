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
/// How far a layer-shell surface sits from the edge it hugs, in pixels — the same breathing room the
/// X11 popup placement gives the notification column, and the margin the compositor clamps to the
/// output when the screen is too small to honour it.
const LAYER_MARGIN: i32 = 40;
// `From` is not const, so a const initializer keeps the cast.
#[allow(clippy::cast_lossless)]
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

/// What a command does to the window being up or down.
///
/// Pure, because "does the second notification appear at all" is the bug this exists for: visibility
/// lived only in the `hide` arm of the command match, so nothing could ever raise a window again.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Visibility {
    Raise,
    Lower,
    Stay,
}

/// The command's visibility effect. Every command that gives the surface something to draw raises it —
/// including a plain `Push`, because a weave surface that was hidden and is now given points would
/// otherwise draw into nothing — and only `End` and `Quit` take it down.
#[must_use]
fn visibility_of(cmd: &Cmd) -> Visibility {
    match cmd {
        Cmd::End | Cmd::Quit => Visibility::Lower,
        Cmd::Push(_) | Cmd::Hint(_) | Cmd::Recognized(_) | Cmd::Begin(_) | Cmd::Stack(..) => {
            Visibility::Raise
        }
    }
}

static NEXT_ID: AtomicU64 = AtomicU64::new(1);
static QUEUE: OnceLock<Mutex<VecDeque<(u64, Cmd)>>> = OnceLock::new();

fn send(id: u64, cmd: Cmd) {
    // The proof tap renders here rather than in `apply`, so a proof run needs no window, no GTK tick and
    // no event loop — it is a harness for looking at frames, and on a machine with no display those are
    // the only thing it can give. The frames come out of the same `draw` the window uses.
    record(&cmd);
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
    /// the animation tick, for the same breath curve the Windows renderer ticks.
    tick: u32,
}

/// Make this window transparent to the pointer, on every backend.
///
/// # Why `set_pass_through` alone is a lie
///
/// `gdk_window_set_pass_through(TRUE)` sets one bit on the `GdkWindow`, and the single reader of that bit
/// is `point_in_input_window` — a coordinate hit-test used to re-pick which child window owns an event
/// that has *already* arrived at this toplevel. That is an X11-shaped model. The Wayland backend never
/// runs it: `pointer_handle_button` in `gdk/wayland/gdkdevice-wayland.c` takes the compositor's hit-test
/// answer verbatim (`event->button.window = seat->pointer_info.focus`) and delivers to it. There is no
/// `pass_through` field in any backend directory of the GTK 3.24 tree, no vfunc for it, and no MR
/// proposing one. So on Wayland the call is a no-op that reads as success.
///
/// The consequence for this overlay was the whole surface eating input: a 900×900 always-on-top square
/// centred on the pointer, invisible to the user, swallowing every click in that square.
///
/// # What actually works
///
/// An EMPTY, NON-NULL input region. `gtk_widget_input_shape_combine_region` reaches
/// `gdk_wayland_window_input_shape_combine_region`, which stores the region and `wl_region_from_cairo_region`
/// turns an empty one into a valid EMPTY `wl_region` — and `wl_surface_set_input_region` with an empty
/// region means, per the protocol, "input events happening outside of this region will try the next surface
/// in the server surface stack". GTK declares this supported on Wayland
/// (`gdk_wayland_display_supports_input_shapes` returns TRUE).
///
/// `None` is the opposite of what is wanted: it resets the region to infinite, i.e. the whole surface eats
/// input. Hence `Some(&empty)`.
///
/// `set_pass_through` is still called, because on X11 it is the correct and only route, and it costs one bit.
fn make_input_transparent(window: &gtk::Window) {
    if let Some(surface) = window.window() {
        surface.set_pass_through(true);
    }
    // `input_shape_combine_region` needs the widget to own a GdkWindow; before realize it does not, and
    // the call would be a no-op warning. `connect_realize` and `raise` are both past that point.
    let empty = gtk::cairo::Region::create();
    window.input_shape_combine_region(Some(&empty));
}

struct Surface {
    window: gtk::Window,
    area: gtk::DrawingArea,
    frame: Rc<RefCell<Frame>>,
    /// which shape this window is: a centred square for the weave surfaces, a full-height column for
    /// the notification stack. Chosen by the first command and kept for the window's life.
    column: bool,
    /// Whether the window is up. Derived from the command stream rather than assumed: `show_all` is
    /// needed the first time (the child drawing area starts hidden) and only `show` afterwards.
    shown: bool,
    /// The window's height in pixels, which the proof tap needs to render a frame the same size the
    /// window is.
    height: i32,
    /// The window's last top-left, so a placement that has not changed asks the window manager for
    /// nothing. A card stack pushes this command every tick, and a move request per tick is a
    /// ConfigureRequest per tick on X11 and a request the Wayland protocol has no way to satisfy.
    origin: Option<(i32, i32)>,
    /// The layer-shell edge this surface is anchored to, when the compositor supports the protocol.
    /// `None` on the GTK-window arm — the fallback arm, and the one whose placement this struct's
    /// `origin` cache is for.
    layer_edge: Option<crate::layer_shell::Edge>,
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
        // The layer-shell arm, asked BEFORE the window is realized — the C contract is that
        // `gtk_layer_init_for_window` must precede realize, and after realize the surface maps as an
        // ordinary toplevel and nothing here can fix it. On a compositor that supports the protocol
        // (sway, Hyprland, KDE, the wlroots family) this is what makes the surface an overlay at all:
        // compositor-placed, anchored to an edge, absent from the window tree so a tiling compositor
        // cannot tile it into the user's layout and the shell cannot close it. Verified against a live
        // headless sway: the surface negotiates (`is_layer_window`), takes the requested anchors and
        // margins, and does NOT appear in `swaymsg -t get_tree`.
        //
        // On GNOME — which has never implemented the protocol — `supported()` is false, the window stays
        // a toplevel, and the GTK-window arm below is the documented fallback. Mutter places it and the
        // shell manages it; the honest statement of that is in `docs/STATUS.md`, not in a comment that
        // claims a surface which is not one.
        #[cfg(target_os = "linux")]
        if crate::layer_shell::supported() {
            let edge = if column {
                crate::layer_shell::Edge::TopLeft
            } else {
                crate::layer_shell::Edge::Centred
            };
            if !crate::layer_shell::place(&window, edge, LAYER_MARGIN) {
                // A compositor that said yes and then refused the surface is not a session this arm
                // covers; the window maps as a toplevel and the caller must know which one it got.
                eprintln!("[neuron] layer-shell said supported but the surface was not placed; \\
                           the overlay maps as a plain toplevel on this session");
            }
        }
        window.connect_realize(|window| {
            make_input_transparent(window);
        });
        let area = gtk::DrawingArea::new();
        area.set_size_request(w, h);
        window.add(&area);
        let frame = Rc::new(RefCell::new(Frame::default()));
        let draw_frame = frame.clone();
        area.connect_draw(move |_, ctx| {
            // A panic inside a glib signal marshal is an ABORT, not an unwind: the marshaller is
            // `extern "C"` and does not catch. So the draw is contained here, where a failed frame is one
            // missed frame, rather than left to take the process — and the phoenix — down with it. Every
            // other callback in this app is walled the same way; this one was not.
            let drawn = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                let mut frame = draw_frame.borrow_mut();
                frame.tick = frame.tick.wrapping_add(1);
                draw(ctx, &frame, f64::from(h));
            }));
            if drawn.is_err() {
                eprintln!("[neuron] an overlay frame failed to draw; the surface keeps its last one");
            }
            gtk::glib::Propagation::Proceed
        });
        let borrowed_window = window.clone();
        Some(Self {
            window,
            area,
            frame,
            column,
            height: h,
            shown: false,
            origin: None,
            layer_edge: if crate::layer_shell::is_layer_window(&borrowed_window) {
                Some(if column {
                    crate::layer_shell::Edge::TopLeft
                } else {
                    crate::layer_shell::Edge::Centred
                })
            } else {
                None
            },
        })
    }

    /// Put the window on screen, once, and keep the bookkeeping honest.
    ///
    /// Visibility is a function of the command stream, not a one-way transition at creation: a GTK window
    /// starts hidden, `End` hides it, and a later `Begin`/`Stack` has to raise it again. Showing once at
    /// creation and hiding on the first `End` — which is what this did, and there was no `show()` at all
    /// — means every card after the first is drawn into a window nobody can see, and those cards are the
    /// only proof a user has that a write landed.
    fn raise(&mut self) {
        if self.shown {
            self.window.show();
            return;
        }
        self.window.show_all();
        self.shown = true;
        // Re-apply the input region AFTER showing, not once at realize. See `make_input_transparent`: on
        // Wayland GTK destroys the surface when a window is hidden and does not re-send the region to
        // the replacement, so a surface raised for the second time in its life is an ordinary input-eating
        // rectangle again. That is upstream bug 4166, still open, and it is the difference between a
        // notification stack that works and one that eats every click below it.
        make_input_transparent(&self.window);
    }

    /// Take it down, keeping the flag so a later `raise` goes back through `show_all`.
    fn lower(&mut self) {
        if !self.shown {
            return;
        }
        self.window.hide();
        self.shown = false;
    }

    /// Move the window only when it is not already there.
    /// Move the window only when it is not already there.
    ///
    /// The `origin` cache is not an optimisation only. On Wayland a post-map move does nothing at all
    /// (the Wayland backend skips the move branch for a `GDK_WINDOW_TYPE_TOPLEVEL`), so re-issuing one
    /// per tick would be a ConfigureRequest per tick on X11 and a discarded call per tick here. Both
    /// are waste; the cache is what makes the placement a decision rather than a poll.
    fn move_to(&mut self, at: (i32, i32)) {
        // A layer surface is placed by the compositor through its anchors and margins, which decided
        // where it goes at map time. `gtk_window_move` is a call the layer protocol has no answer for,
        // so the compositor owns this and the overlay's own origin bookkeeping is not consulted.
        if self.layer_edge.is_some() {
            return;
        }
        if self.origin == Some(at) {
            return;
        }
        self.window.move_(at.0, at.1);
        self.origin = Some(at);
        // Once, and only when it happens: the user has seen a card land somewhere the pointer is not,
        // and silence about why is the part that makes it look like a bug.
        if self.shown && wayland_session() {
            eprintln!(
                "[neuron] this compositor keeps a mapped window where it put it (Wayland has no \\
                 post-map move), so the overlay stays where its first placement put it"
            );
        }
    }

    /// Centre the weave square on the pointer, or on the monitor's middle when this session will not
    /// say where the pointer is.
    ///
    /// The question goes to [`neuron::desktop_act::cursor`] — the same seam the hover picks and the
    /// tether use — rather than to GDK, because GDK's answer off an event is `(0, 0)` with a valid
    /// screen on Wayland (measured on GNOME 50 / GTK 3), which is a plausible lie: the square landed
    /// in the display's top-left corner on every Wayland session. The seam knows which desktops can
    /// answer at all, and refuses honestly on the ones that cannot.
    fn center_on_pointer(&mut self) {
        let Some(at) = weave_origin(neuron::desktop_act::cursor(), primary_monitor().as_ref().map(monitor_rect))
        else {
            return;
        };
        self.move_to(at);
    }

    /// Put the card column on `place` (fractions of the monitor): the column block is centred on x,
    /// clamped on-screen, and the cards grow DOWN from the top half or UP from the bottom half — the
    /// same corner rule the Windows renderer uses, so a corner placement hugs that corner and a
    /// centre placement sits centred.
    fn place_column(&mut self, place: (f32, f32)) {
        let Some(bounds) = primary_monitor().as_ref().map(monitor_rect) else {
            return;
        };
        self.frame.borrow_mut().top_corner = place.1 < 0.5;
        self.move_to((column_x(place.0, bounds), bounds.y));
    }

    fn apply(&mut self, cmd: Cmd) {
        // Placement work (`center_on_pointer` / `place_column`) runs OUTSIDE the frame borrow: it
        // reaches into GDK and reads back the placement, and a RefCell must not be live across it.
        let mut place = None;
        let mut recenter = false;
        let visibility = visibility_of(&cmd);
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
                Cmd::End | Cmd::Quit => {}
            }
        }
        // Raise BEFORE placing, so the first frame is already where it belongs: a window moved while
        // hidden is a request the window manager may answer only after the map, which reads as a card
        // that lands in the wrong place for a moment.
        match visibility {
            Visibility::Raise => self.raise(),
            Visibility::Lower => self.lower(),
            Visibility::Stay => {}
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

pub(crate) fn ensure_gtk_tick() {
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
                // A region selector asked for a drag. This is the only thread that may touch GTK, so the
                // request is served here rather than by the caller; the selector runs its own bounded
                // pump and answers through the channel it was sent with.
                crate::overlay_region_linux::serve_pending();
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
            if let Some(surface) = all.get_mut(&id) {
                surface.apply(cmd);
            } else {
                let monitor_h = gtk::gdk::Display::default()
                    .and_then(|display| display.primary_monitor().or_else(|| display.monitor(0)))
                    .map_or(WEAVE, |monitor| monitor.geometry().height());
                if let Some(mut surface) = Surface::new(want_column, monitor_h) {
                    ensure_gtk_tick();
                    surface.apply(cmd);
                    all.insert(id, surface);
                }
            }
        }
    });
}

// ── drawing primitives ─────────────────────────────────────────────────────────────────────────

// ── the notification PROOF TAP ─────────────────────────────────────────────────────────────────
// Windows records composed frames out of its renderer. The Linux renderer draws into a GTK window, whose
// pixels a client cannot read back, so this tap renders each command into an offscreen surface through
// the SAME `draw` the window uses and writes that as a PNG.
//
// That is a real proof and not a substitute for one: it exercises the notification engine, the card
// layout and the renderer together, which is exactly what `--notif-proof` is for. It is not proof of
// VISIBILITY — that only a human looking at the screen can do — and the arm says so when it runs.

/// Where recorded frames go, and how many have been written.
struct ProofTap {
    dir: std::path::PathBuf,
    /// Kept after a disarm, because the harness reads the count AFTER disarming: `proof_disarm` then
    /// `proof_frames` is the order every caller uses, and a disarm that destroyed the counter reported
    /// zero frames for a run that wrote a hundred.
    armed: bool,
    written: u32,
    /// The nearest-neighbour magnification the harness asks for. Applied by the caller's crop on
    /// Windows; on Linux the frames are written at their own size, because a magnified card column is
    /// 1408px wide and nobody reviews that.
    scale: u32,
}

static PROOF: std::sync::OnceLock<Mutex<Option<ProofTap>>> = std::sync::OnceLock::new();

fn proof() -> &'static Mutex<Option<ProofTap>> {
    PROOF.get_or_init(|| Mutex::new(None))
}

/// Arm the tap. See [`crate::overlay::proof_arm`].
pub(crate) fn proof_arm(dir: &str, scale: u32) {
    let dir = std::path::PathBuf::from(dir);
    let _ = std::fs::create_dir_all(&dir);
    let mut tap = proof()
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    *tap = Some(ProofTap {
        dir,
        armed: true,
        written: 0,
        scale: scale.max(1),
    });
}

/// How many frames have been written so far.
pub(crate) fn proof_frames() -> u32 {
    proof()
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .as_ref()
        .map_or(0, |tap| tap.written)
}

/// Stop recording. The counter survives, so a caller can read the total after disarming.
pub(crate) fn proof_disarm() {
    if let Some(tap) = proof()
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .as_mut()
    {
        tap.armed = false;
    }
}

/// Render one command offscreen and write it, if the tap is armed. Called from [`send`], so it sees every
/// command the engine produces.
fn record(cmd: &Cmd) {
    // The same shape rule `pump` uses: a stack is the card column, everything else the weave square. The
    // column is as tall as the monitor would be, which is why a recorded column has empty space below it
    // rather than a card that ends mid-window.
    let column = matches!(cmd, Cmd::Stack(..));
    // A fixed height rather than the monitor's: a proof run must not need a display — this path has no
    // window and no GTK tick — and a recorded frame is a picture of the CARDS, which fit well inside 900
    // pixels. Asking GDK here crashed the harness on a headless run with "GDK has not been initialized",
    // which is the whole reason the tap moved out of `apply`.
    let height = WEAVE;
    let (dir, index, scale) = {
        let mut guard = proof()
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let Some(tap) = guard.as_mut().filter(|tap| tap.armed) else {
            return;
        };
        let index = tap.written;
        (tap.dir.clone(), index, tap.scale)
    };
    // The shadow frame is built from the command, exactly as the live one is: a recorder that drew
    // something else would be proof of the recorder.
    let mut frame = Frame::default();
    match cmd {
        Cmd::Begin(mode) => {
            frame.mode = Some(mode.clone());
            frame.top_corner = column;
        }
        Cmd::Push(points) => frame.points.clone_from(points),
        Cmd::Hint(hint) => frame.hint.clone_from(hint),
        Cmd::Recognized(hit) => frame.recognized = Some(*hit),
        Cmd::Stack(slots, mode, _, digest, tail) => {
            frame.mode = Some(WeaveMode::NotifyStack);
            frame.slots.clone_from(slots);
            frame.notification_mode = *mode;
            frame.digest = Some(digest.clone());
            frame.tail = *tail;
            frame.top_corner = column;
        }
        Cmd::End | Cmd::Quit => return,
    }
    let width = if column { COLUMN_W } else { WEAVE };
    let mut surface = match gtk::cairo::ImageSurface::create(gtk::cairo::Format::ARgb32, width, height) {
        Ok(surface) => surface,
        Err(_) => return,
    };
    if let Ok(ctx) = gtk::cairo::Context::new(&surface) {
        ctx.set_source_rgba(0.0, 0.0, 0.0, 0.0);
        let _ = ctx.paint();
        draw(&ctx, &frame, f64::from(height));
    }
    let _ = scale;
    let path = dir.join(format!("frame-{index:04}.png"));
    // Counted only once the file is on disk, so the harness's total is what can be looked at.
    if write_png_surface(&mut surface, &path) {
        if let Some(tap) = proof()
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .as_mut()
        {
            tap.written = tap.written.max(index + 1);
        }
    }
}

/// Write an `ImageSurface` to a PNG. Test-and-harness glue: the shipping renderer has no PNG path, and
/// gdk-pixbuf's `from_surface` lives in the Cairo interop module this build does not enable.
/// Returns whether the file is on disk, so a caller can count what it can show rather than what it tried.
fn write_png_surface(surface: &mut gtk::cairo::ImageSurface, path: &std::path::Path) -> bool {
    let (w, h) = (surface.width(), surface.height());
    let stride = surface.stride() as usize;
    let Ok(data) = surface.data() else { return false };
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
    match pixbuf.savev(path.to_str().unwrap_or_default(), "png", &[]) {
        Ok(()) => true,
        Err(error) => {
            eprintln!("[neuron] proof frame {} not written: {error}", path.display());
            false
        }
    }
}

/// A monitor's rectangle in desktop coordinates.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Rect {
    x: i32,
    y: i32,
    width: i32,
    height: i32,
}

/// The primary monitor, or the first one, as this session reports it. `None` when there is no display
/// at all — the honest answer on a headless session, and every placement below then declines.
fn primary_monitor() -> Option<gtk::gdk::Monitor> {
    let display = gtk::gdk::Display::default()?;
    display.primary_monitor().or_else(|| display.monitor(0))
}

fn monitor_rect(monitor: &gtk::gdk::Monitor) -> Rect {
    let geometry = monitor.geometry();
    Rect {
        x: geometry.x(),
        y: geometry.y(),
        width: geometry.width(),
        height: geometry.height(),
    }
}

/// Is this a Wayland session?
///
/// Read from the environment because that is the same question `neuron::desktop` asks and the same answer it
/// acts on: a Wayland session is the one where a mapped window cannot be repositioned, and the one where an
/// input region (not `pass_through`) is what makes a surface transparent to the pointer.
fn wayland_session() -> bool {
    std::env::var_os("WAYLAND_DISPLAY").is_some_and(|display| !display.is_empty())
}

/// Where the weave square's top-left goes: centred on the pointer, or on the monitor's middle when
/// this session will not say where the pointer is.
///
/// Pure, because "where did the square land" is the question a user asks when it landed in a corner, and
/// that was the bug: asking GDK off an event returns `(0, 0)` with a valid screen on Wayland, so the square
/// sat in the display's top-left on every compositor session. [`neuron::desktop_act::cursor`] answers per
/// desktop and refuses honestly on the ones that cannot.
#[must_use]
fn weave_origin(pointer: Option<(i32, i32)>, bounds: Option<Rect>) -> Option<(i32, i32)> {
    let bounds = bounds?;
    let (px, py) = pointer.unwrap_or((bounds.x + bounds.width / 2, bounds.y + bounds.height / 2));
    Some((px - WEAVE / 2, py - WEAVE / 2))
}

/// The card column's left edge for a placement fraction: the column is centred on the anchor, then pulled
/// back on-screen when the anchor would push it off.
///
/// Pure, because the clamp is the part that is wrong when it is wrong, and it can be tested without a
/// display.
#[must_use]
fn column_x(place_x: f32, bounds: Rect) -> i32 {
    let anchor = bounds.x + (place_x.clamp(0.0, 1.0) * bounds.width as f32) as i32;
    // Centred on the anchor, then clamped to the monitor. No second `.max` for a "leftward pull":
    // the clamp already puts the answer at or above `bounds.x`, so an extra max would read as a
    // safeguard while being dead code — the kind that hides a real bug. At `place_x == 0` the column
    // sits fully on screen, a little right of the anchor.
    //
    // The upper bound is `max(0)`-ed because a monitor NARROWER than the column inverts the range, and
    // `clamp` panics on `min > max`. A narrow monitor is a real thing — a 800×600 panel, a virtual
    // desktop squeezed into one column — and the honest answer for a surface wider than its screen is
    // that it starts at the screen's edge and is clipped by the rest.
    let left = bounds.x;
    let right = bounds.x + (bounds.width - COLUMN_W).max(0);
    (anchor - COLUMN_CX as i32).clamp(left, right)
}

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
    round_rect(ctx, f64::midpoint(x0, x1), y, (x1 - x0) * 0.5, h * 0.5, h * 0.5);
    let _ = ctx.fill();
    let fx = x0 + (x1 - x0) * fill.clamp(0.0, 1.0);
    if fx > x0 + 0.5 {
        ctx.set_source_rgba(accent.0, accent.1, accent.2, 0.9);
        round_rect(ctx, f64::midpoint(x0, fx), y, (fx - x0) * 0.5, h * 0.5, h * 0.5);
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
                let a = f64::from(i) * std::f64::consts::FRAC_PI_4;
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
                    cx + (f64::from(i) - 0.5) * r * 0.44,
                    cy + (f64::from(j) - 0.5) * r * 0.28,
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
        WedgeGlyph::Network => {
            // wifi: nested arcs over a dot (the universal signal fan), opening upward.
            let (ox, oy) = (cx, cy + r * 0.55);
            ctx.arc(ox, oy, r * 0.14, 0.0, std::f64::consts::TAU);
            ctx.move_to(ox + r * 0.40, oy);
            ctx.arc(ox, oy, r * 0.40, std::f64::consts::TAU * 0.62, std::f64::consts::TAU * 0.88);
            ctx.move_to(ox + r * 0.68, oy);
            ctx.arc(ox, oy, r * 0.68, std::f64::consts::TAU * 0.62, std::f64::consts::TAU * 0.88);
            ctx.move_to(ox + r * 0.96, oy);
            ctx.arc(ox, oy, r * 0.96, std::f64::consts::TAU * 0.62, std::f64::consts::TAU * 0.88);
        }
        WedgeGlyph::Ethernet => {
            // an RJ45 plug: a body with a little latch + two contact pins (the wired link).
            let (l, t, rr, bm) = (cx - r * 0.45, cy - r * 0.40, cx + r * 0.45, cy + r * 0.40);
            ctx.move_to(l, t);
            ctx.line_to(rr, t);
            ctx.line_to(rr, bm);
            ctx.line_to(l, bm);
            ctx.close_path();
            for x in [cx - r * 0.15, cx + r * 0.15] {
                ctx.move_to(x, bm);
                ctx.line_to(x, bm + r * 0.22); // latch
            }
            for x in [cx - r * 0.20, cx + r * 0.20] {
                ctx.move_to(x, t);
                ctx.line_to(x, t - r * 0.22); // pins
            }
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
    let grow = f64::from(pop) * 6.0;
    let (shape, body) = card_shape(ctx, slot);
    let lay = crate::notifs::card_layout(shape);
    let hh = (h * 0.5).max(8.0) + grow;
    let hw = STACK_HALF - 1.0 + grow;
    card_frame(ctx, cx, cy, hw, hh, ACCENT, f64::from(breath), slot.panel, f64::from(a));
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
        f64::from(breath),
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
        f64::from(breath),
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
            draw_digest_card(ctx, cx, cy, frame.tick, digest);
            return;
        }
    }
    let mut deepest = 0.0f64;
    for slot in &frame.slots {
        let (shape, _) = card_shape(ctx, slot);
        let full = f64::from(crate::notifs::card_layout(shape).height);
        let card_h = full * (1.0 - f64::from(slot.collapse.clamp(0.0, 1.0)));
        deepest = deepest.max(f64::from(slot.y) + card_h);
        if slot.alpha <= 0.004 {
            continue;
        }
        let cy = if top_corner {
            anchor + f64::from(slot.y) + card_h * 0.5
        } else {
            anchor - f64::from(slot.y) - card_h * 0.5
        };
        draw_stack_card(ctx, cx, cy, card_h, frame.tick, slot);
    }
    if frame.tail > 0 {
        let pill_cy = if top_corner {
            anchor + deepest + STACK_CARD_GAP + STACK_TAIL_H * 0.5
        } else {
            anchor - deepest - STACK_CARD_GAP - STACK_TAIL_H * 0.5
        };
        draw_tail_pill(ctx, cx, pill_cy, frame.tick, frame.tail);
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
        ctx.move_to(WEAVE_CENTER + f64::from(x), WEAVE_CENTER + f64::from(y));
        for &(x, y) in frame.points.iter().skip(1) {
            ctx.line_to(WEAVE_CENTER + f64::from(x), WEAVE_CENTER + f64::from(y));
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
            | WedgeGlyph::Network
            | WedgeGlyph::Ethernet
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

    /// A command that gives the surface something to draw brings it back up, and only the two commands
    /// that end a surface take it down.
    ///
    /// This is the whole of the bug that made every notification after the first invisible: visibility
    /// lived only in the `hide` arm of the command match, so no command could ever raise a window again
    /// — and the confirmation cards are the only proof a user has that a write landed.
    #[test]
    fn a_command_that_draws_raises_the_window_again() {
        let drawing = [
            Cmd::Begin(crate::overlay::WeaveMode::Dial {
                value: "50".into(),
                device: "mouse".into(),
                fill: 0.5,
                glow: 0.0,
                mic: false,
                muted: false,
            }),
            Cmd::Push(vec![(1.0, 2.0)]),
            Cmd::Hint(None),
            Cmd::Recognized(true),
            Cmd::Stack(
                vec![],
                0,
                (0.5, 0.5),
                DigestView {
                    count: 0,
                    glyphs: Vec::new(),
                    title: String::new(),
                    value: String::new(),
                    alpha: 1.0,
                    reveal: 1.0,
                },
                0,
            ),
        ];
        for (index, cmd) in drawing.iter().enumerate() {
            assert_eq!(
                visibility_of(cmd),
                Visibility::Raise,
                "drawing command {index} has to raise the window"
            );
        }
        assert_eq!(visibility_of(&Cmd::End), Visibility::Lower);
        assert_eq!(visibility_of(&Cmd::Quit), Visibility::Lower);
    }

    /// The weave square lands on the pointer, and on the monitor's middle when the desktop cannot say
    /// where the pointer is — never in a corner, which is what asking GDK off an event produced.
    #[test]
    fn the_weave_square_is_centred_on_the_pointer_or_the_middle() {
        let screen = Some(Rect { x: 0, y: 0, width: 1920, height: 1080 });
        assert_eq!(
            weave_origin(Some((1000, 500)), screen),
            Some((1000 - WEAVE / 2, 500 - WEAVE / 2)),
            "on the pointer"
        );
        assert_eq!(
            weave_origin(None, screen),
            Some((960 - WEAVE / 2, 540 - WEAVE / 2)),
            "no pointer means the middle, not the origin"
        );
        // A monitor whose origin is not zero — the second screen of a pair, or an X11 virtual desktop.
        let right = Some(Rect { x: 1920, y: 0, width: 1920, height: 1080 });
        assert_eq!(
            weave_origin(None, right),
            Some((1920 + 960 - WEAVE / 2, 540 - WEAVE / 2)),
            "the middle of THAT monitor"
        );
        // No display at all: no placement, rather than a guess at (0,0).
        assert_eq!(weave_origin(Some((10, 10)), None), None);
    }

    /// The card column is centred on the placement anchor and never pushed off the monitor.
    #[test]
    fn the_card_column_stays_on_the_monitor() {
        let screen = Rect { x: 0, y: 0, width: 1920, height: 1080 };
        let centred = column_x(0.5, screen);
        assert_eq!(
            centred,
            960 - COLUMN_CX as i32,
            "a centre placement centres the column"
        );
        // Both edges: an anchor near either side pulls the column back rather than off-screen.
        assert_eq!(column_x(0.0, screen), 0, "the left anchor sits the column fully on screen");
        assert!(
            column_x(1.0, screen) <= screen.width - COLUMN_W,
            "the right edge stays on screen: {}",
            column_x(1.0, screen)
        );
        assert!(column_x(0.99, screen) >= 0, "and the left edge");
        // Out-of-range fractions are clamped rather than trusted: a placement pref is user data.
        assert_eq!(column_x(-5.0, screen), column_x(0.0, screen));
        assert_eq!(column_x(9.0, screen), column_x(1.0, screen));
        // A monitor narrower than the column: no placement is fully on screen, and `clamp` panics on an
        // inverted range, so this is the case that crashes a small display today.
        let narrow = Rect { x: 0, y: 0, width: 200, height: 600 };
        assert_eq!(column_x(0.5, narrow), 0, "it starts at the edge and is clipped, not a panic");
        let narrow_right = Rect { x: 1000, y: 0, width: 120, height: 600 };
        assert_eq!(column_x(0.5, narrow_right), 1000, "on the far monitor, at ITS edge");
    }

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

    /// WINDOW LIFECYCLE — the regression test for "the overlay never shows".
    ///
    /// `is_visible` is GTK's own answer to "did you ask this window to be on screen", which is exactly the
    /// state this bug lived in: no code called `show()` at all, so every card after the first was drawn
    /// into a window nobody could see. Whether the COMPOSITOR then maps a keep-above window is a separate
    /// question a human answers by looking — this pins the half that is code.
    ///
    /// Needs a display, so it is one of the ignored tests:
    /// ```text
    /// cargo test -p neuron-app --bin neuron-app -- --ignored overlay::linux::tests::a_card_column_comes_back
    /// ```
    #[test]
    #[ignore = "needs a display — drives real GTK windows"]
    fn a_card_column_comes_back_after_it_was_taken_down() {
        if gtk::init().is_err() {
            eprintln!("no display; skipping");
            return;
        }
        let Some(mut surface) = Surface::new(true, 800) else {
            eprintln!("no display; skipping");
            return;
        };
        let digest = DigestView {
            count: 0,
            glyphs: Vec::new(),
            title: String::new(),
            value: String::new(),
            alpha: 1.0,
            reveal: 1.0,
        };
        let stack = |i: u32| Cmd::Stack(vec![], 0, (0.5, 0.02), digest.clone(), i);

        // A GTK window starts hidden, and a card brings it up.
        assert!(!surface.shown, "a fresh surface is not up");
        surface.apply(stack(0));
        assert!(surface.shown && surface.window.is_visible(), "the first card shows");

        // The stack empties: it goes away.
        surface.apply(Cmd::End);
        assert!(!surface.shown && !surface.window.is_visible(), "an empty stack hides");

        // And a LATER card shows again — the case that was broken, and the one a user notices.
        surface.apply(stack(1));
        assert!(surface.shown && surface.window.is_visible(), "the second card shows too");

        surface.apply(Cmd::Quit);
        assert!(!surface.window.is_visible(), "quitting takes it down");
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
            .map_or_else(|| std::path::PathBuf::from("/tmp/neuron-overlay"), std::path::PathBuf::from);
        std::fs::create_dir_all(&dir).expect("shot dir");

        let save = |name: &str, w: i32, h: i32, f: &dyn Fn(&gtk::cairo::Context)| {
            let mut surface = gtk::cairo::ImageSurface::create(gtk::cairo::Format::ARgb32, w, h)
                .expect("surface");
            {
                let ctx = gtk::cairo::Context::new(&surface).expect("context");
                // A stand-in for what the overlay actually sits on: a mid-dark game frame, not
                // transparency. The cards are translucent by design, and reviewing them over black
                // would flatter them.
                let sky = gtk::cairo::LinearGradient::new(0.0, 0.0, 0.0, f64::from(h));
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
            ..ranged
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
            ..ranged
        };
        let mut column = Frame {
            mode: Some(WeaveMode::NotifyStack),
            slots: vec![ranged, discrete, ask],
            notification_mode: 0,
            tail: 2,
            top_corner: true,
            tick: 12,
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
            tick: 30,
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
            tick: 20,
            ..Frame::default()
        };
        save("weave-radial.png", WEAVE, WEAVE, &|ctx| {
            draw(ctx, &radial, f64::from(WEAVE));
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
            tick: 8,
            ..Frame::default()
        };
        save("weave-dial.png", WEAVE, WEAVE, &|ctx| {
            draw(ctx, &dial, f64::from(WEAVE));
        });
        let wheel = Frame {
            mode: Some(WeaveMode::Ask {
                label: "which profile?".into(),
                options: vec!["default".into(), "sniper".into(), "chill".into()],
                detail: "the macro asked".into(),
            }),
            tick: 8,
            ..Frame::default()
        };
        save("weave-ask.png", WEAVE, WEAVE, &|ctx| {
            draw(ctx, &wheel, f64::from(WEAVE));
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

    /// Smoke: every `draw` mode renders without panicking, headless — the paths the
    /// ignored PNG harness exercises, kept green in CI so a panic in any draw arm ships
    /// red instead of silently. Each frame is drawn on its own surface and must paint
    /// visible pixels (alpha), checked per mode: `draw` Clear-paints first, so a
    /// combined surface would only ever prove the LAST mode painted.
    #[test]
    fn every_draw_mode_renders_headless() {
        use crate::overlay::{Tone, WedgeView};
        fn paints(frame: &Frame, w: i32, h: i32) -> bool {
            let mut surface =
                gtk::cairo::ImageSurface::create(gtk::cairo::Format::ARgb32, w, h).expect("surface");
            {
                let ctx = gtk::cairo::Context::new(&surface).expect("context");
                draw(&ctx, frame, f64::from(h));
            }
            surface.flush();
            let data = surface.data().expect("surface data");
            data.iter().skip(3).step_by(4).any(|a| *a > 0)
        }
        let slot = NotifySlot {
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
        let column = Frame {
            mode: Some(WeaveMode::NotifyStack),
            slots: vec![slot],
            notification_mode: 0,
            tail: 0,
            top_corner: true,
            tick: 5,
            ..Frame::default()
        };
        assert!(paints(&column, COLUMN_W, 420), "notify column paints");
        let radial = Frame {
            mode: Some(WeaveMode::Radial {
                sectors: 4,
                widgets: vec![WedgeView {
                    glyph: WedgeGlyph::Sun,
                    title: "brightness".into(),
                    value: Some("40%".into()),
                    tone: Tone::Plain,
                    meter: None,
                }],
                fans: Vec::new(),
            }),
            points: vec![(-40.0, 10.0), (0.0, 40.0)],
            tick: 3,
            ..Frame::default()
        };
        assert!(paints(&radial, WEAVE, WEAVE), "radial paints");
        let dial = Frame {
            mode: Some(WeaveMode::Dial {
                value: "62%".into(),
                device: "brightness".into(),
                fill: 0.62,
                glow: 0.0,
                mic: false,
                muted: false,
            }),
            tick: 8,
            ..Frame::default()
        };
        assert!(paints(&dial, WEAVE, WEAVE), "dial paints");
        let ask = Frame {
            mode: Some(WeaveMode::Ask {
                label: "which profile?".into(),
                options: vec!["default".into(), "sniper".into(), "chill".into()],
                detail: "the macro asked".into(),
            }),
            tick: 8,
            ..Frame::default()
        };
        assert!(paints(&ask, WEAVE, WEAVE), "ask wheel paints");
        let glyph = Frame {
            mode: Some(WeaveMode::Glyph { hint: None }),
            points: vec![(-60.0, 30.0), (0.0, -50.0), (70.0, 20.0)],
            tick: 8,
            ..Frame::default()
        };
        assert!(paints(&glyph, WEAVE, WEAVE), "glyph stroke paints");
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
