// SPDX-FileCopyrightText: 2026 Woflo Labs
// SPDX-License-Identifier: GPL-3.0-or-later
// Additional permission: Neuron-Woflo exception; see repository-root LICENSE.md.

//! The region selector: a drag over the whole screen, on Linux.
//!
//! # Why a selection overlay and not a crop of a frozen frame
//!
//! The order matters. The rect is chosen FIRST and the screen is captured AFTER, so the selector itself is
//! never in the picture — which is the whole reason a region selector exists. Freezing a frame to drag over
//! would also mean the desktop keeps changing while the user reads it, and the crop would show a stale
//! desktop.
//!
//! # Why the request crosses a channel
//!
//! GTK 4 requires every call on the thread that initialised it, and the thread that wants a region is the
//! screenshot worker — not the one that owns the toolkit. So the worker posts a request and blocks on the
//! reply, while the thread that already pumps GTK (`overlay_linux`'s 16 ms tick) builds the selector window
//! and runs a nested event loop until the drag ends. The worker never touches GTK; the toolkit thread never
//! blocks on anything but the drag.
//!
//! # Bounded, always
//!
//! The nested loop has its own deadline and the waiting worker has a matching one, so a selector that never
//! receives its release — a compositor that swallowed the button-up, a mouse that left the machine — costs
//! the user one timeout and nothing else. Escape cancels, which is the convention every screenshot tool
//! uses and the only keyboard affordance available here.
//!
//! # Drawing
//!
//! A dimmed screen with a clear rectangle cut out of it, a one-pixel edge, and a live size readout on the
//! cursor. That is the whole design: the selected region is the only bright thing on screen, so the user can
//! see exactly what they are about to capture. Anything more would be decoration on the one interaction that
//! has to be right on the first try.

use gtk::prelude::*;
use neuron::screenshot::Rect;
use std::sync::mpsc::{channel, Sender};
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant};

/// GDK's Escape keysym. GDK hands key events over wrapped in a `Key` newtype that derefs to the keysym,
/// and Escape has been `0xFF1B` in X11 keysyms — the numbering GDK still uses — for as long as GDK has had
/// keysyms. The binding exposes no named variants, so the value is named here, once, with its provenance.
const ESCAPE_KEYSYM: u32 = 0xFF1B;

/// How long a selection may take before it is abandoned. Long enough for a deliberate drag, short enough
/// that a lost button-up cannot leave the app showing a dimmed screen indefinitely.
const TIMEOUT: Duration = Duration::from_secs(60);

/// How long the caller waits for a reply, allowing for the toolkit thread being busy for a moment.
/// Longer than [`TIMEOUT`], so the SELECTOR's own deadline is what ends a stuck selection rather than a
/// race between two clocks.
fn wait() -> Duration {
    TIMEOUT + Duration::from_secs(5)
}

/// Pending requests, drained by the toolkit thread's tick.
static REQUESTS: OnceLock<Mutex<Vec<Sender<Option<Rect>>>>> = OnceLock::new();

fn requests() -> &'static Mutex<Vec<Sender<Option<Rect>>>> {
    REQUESTS.get_or_init(|| Mutex::new(Vec::new()))
}

/// Ask for a region, from a thread that does not own GTK. `None` if the user cancelled, the selector could
/// not be built, or nobody answered in time — never a guessed rectangle.
pub fn select_region() -> Option<Rect> {
    // The request is drained by the toolkit thread's GTK tick, so the tick has to EXIST before the
    // request is posted. It used to be created only as a side effect of a card or weave surface being
    // built, which meant a region selection on a fresh session — no card, no weave, nothing — posted
    // into a queue nobody drained until the 65 s timeout. The selector now guarantees the pump it
    // depends on, rather than inheriting one from an unrelated subsystem.
    crate::overlay::linux::ensure_gtk_tick();
    let (reply, answer) = channel();
    requests()
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .push(reply);
    match answer.recv_timeout(wait()) {
        Ok(rect) => rect,
        Err(_) => {
            // Drop the request so a late reply has nowhere to go, and take the selector down with it.
            requests()
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .clear();
            None
        }
    }
}

/// Serve every pending request. Called from the toolkit thread's tick, because that is where GTK already
/// runs for this app.
///
/// One request at a time: two simultaneous region selectors would be two drags fighting over one pointer,
/// and the second caller is far better served by waiting for the next tick than by competing for the mouse.
pub fn serve_pending() -> bool {
    let next = {
        let mut queue = requests()
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if queue.is_empty() {
            return false;
        }
        queue.remove(0)
    };
    let _ = next.send(run_selector());
    true
}

/// Build the selector, pump GTK until the drag ends, and answer.
///
/// Everything here runs on the toolkit thread. The nested loop is the same `main_iteration_do` work the tick
/// already does, bounded by [`TIMEOUT`] so it always returns.
fn run_selector() -> Option<Rect> {
    if !gtk::is_initialized() && gtk::init().is_err() {
        return None;
    }
    let display = gtk::gdk::Display::default()?;
    // The selector covers every monitor: a region can straddle two, and a selector that only covered the
    // primary would make that impossible to select. The rect it returns is in the same virtual coordinates
    // the capture uses, so a cross-monitor drag works without conversion.
    let window = gtk::Window::new(gtk::WindowType::Popup);
    window.set_decorated(false);
    window.set_resizable(false);
    window.set_app_paintable(true);
    window.set_keep_above(true);
    // Focusable, for Escape: a key-press event only arrives at a widget that can take focus, and this
    // selector is the only thing on screen while it lives.
    window.set_accept_focus(true);
    window.set_focus_on_map(true);
    window.set_skip_taskbar_hint(true);
    window.set_skip_pager_hint(true);
    window.set_type_hint(gtk::gdk::WindowTypeHint::Notification);

    // The layer-shell arm, decided BEFORE the monitors are read because the decision needs their count.
    //
    // A layer surface binds to ONE output, so it cannot span a multi-monitor virtual desktop — and
    // spanning is what makes a region selector a selector. So the arm engages only on a SINGLE-output
    // session, which is the common sway/Hyprland laptop case and the one where a toplevel is at its
    // worst: the compositor tiles a 1920x1080 window into the user's layout (resizing whatever was
    // there), puts it in alt-tab, and lets the shell close it. With the layer arm the compositor
    // anchors the surface to the output's four edges, keeps it out of the window tree entirely, and
    // the selection rect needs no offset because the layer surface IS the output.
    //
    // Multi-monitor keeps the GTK toplevel. Its placement is best-effort on Wayland (the post-map
    // `move_` below), which is a stated limitation rather than a silent one — and it is the only way
    // a drag across two outputs can be selected at all.
    let mut placed_as_layer = false;
    if display.n_monitors() == 1 {
        placed_as_layer = crate::layer_shell::place(&window, crate::layer_shell::Edge::Centred, 0);
    }

    let monitors: Vec<gtk::gdk::Rectangle> = (0..display.n_monitors())
        .filter_map(|index| display.monitor(index))
        .map(|monitor| monitor.geometry())
        .collect();
    let monitors = if monitors.is_empty() {
        let fallback = display.primary_monitor().or_else(|| display.monitor(0))?.geometry();
        vec![fallback]
    } else {
        monitors
    };
    let left = monitors.iter().map(|m| m.x()).min().unwrap_or(0);
    let top = monitors.iter().map(|m| m.y()).min().unwrap_or(0);
    let right = monitors.iter().map(|m| m.x() + m.width()).max().unwrap_or(0);
    let bottom = monitors.iter().map(|m| m.y() + m.height()).max().unwrap_or(0);
    window.set_default_size(right - left, bottom - top);
    // The draw and rect math below assumes the window's top-left IS the virtual desktop's (left, top),
    // so the window has to be put there. Correct by luck at (0,0) — the common single-monitor layout —
    // and wrong on any layout whose leftmost monitor has negative coordinates, where the capture region
    // would be offset from the selection. On Wayland a post-map move is a request the protocol has no
    // answer for, so this is best-effort there; on X11 it is the window manager's to honour.
    //
    // Skipped for a layer surface: the compositor placed it (Edge::Centred on the one output), and the
    // selection's coordinate space is the surface's own — which the rect math reads from the monitor
    // geometry, so no offset is needed or wanted.
    if !placed_as_layer {
        window.move_(left, top);
    }
    if let Some(screen) = gtk::prelude::GtkWindowExt::screen(&window) {
        if let Some(visual) = screen.rgba_visual() {
            window.set_visual(Some(&visual));
        }
    }

    let state = std::rc::Rc::new(std::cell::RefCell::new(State::default()));
    let area = gtk::DrawingArea::new();
    area.set_size_request(right - left, bottom - top);
    window.add(&area);

    {
        let state = state.clone();
        let origin = (left, top);
        area.connect_draw(move |_, ctx| {
            let state = state.borrow();
            let (w, h) = (f64::from(right - left), f64::from(bottom - top));
            // The dim: everything outside the selection, so the selected part is the only bright thing on
            // screen and the user can see exactly what they are about to capture.
            ctx.set_source_rgba(0.0, 0.0, 0.0, 0.45);
            if let Some(rect) = state.rect {
                let selection = selection_rect(&state, origin, rect, (w, h));
                let (x, y, rw, rh) = selection;
                // Four bands around the selection, which is cheaper and sharper than a mask.
                ctx.rectangle(0.0, 0.0, w, h);
                ctx.rectangle(x, y, rw, rh);
                ctx.set_fill_rule(gtk::cairo::FillRule::EvenOdd);
                let _ = ctx.fill();
                ctx.set_source_rgba(1.0, 1.0, 1.0, 0.9);
                ctx.set_line_width(1.0);
                ctx.rectangle(x + 0.5, y + 0.5, rw - 1.0, rh - 1.0);
                let _ = ctx.stroke();
                state.readout(ctx, x, y, rw, rh);
            } else {
                let _ = ctx.fill();
                state.hint(ctx, w, h);
            }
            gtk::glib::Propagation::Proceed
        });
    }

    // Escape cancels, through a key-press event — this build binds GTK 3, where a key controller object does
    // not exist and a widget takes key events directly. The handler is on the WINDOW, not the drawing area:
    // a GtkDrawingArea is not focusable, so a toplevel with no focusable child delivers key events to
    // itself and never down to the area — which made "esc to cancel" unreachable code on every platform,
    // while the window sat there focusable with nothing listening. The window never takes focus away from
    // the user's application; it only needs somewhere for Escape to arrive.
    {
        let state = state.clone();
        window.connect_key_press_event(move |_, event| {
            use gtk::gdk::EventType as T;
            if event.event_type() == T::KeyPress && *event.keyval() == ESCAPE_KEYSYM {
                let mut state = state.borrow_mut();
                state.cancelled = true;
                state.done = true;
                gtk::glib::Propagation::Stop
            } else {
                gtk::glib::Propagation::Proceed
            }
        });
        window.add_events(gtk::gdk::EventMask::KEY_PRESS_MASK);
    }

    // The drag itself: `GestureDrag` reports the anchor, then a delta per update, then the end — which is
    // exactly a rubber-band selection, and is the primitive every GTK drag is built from.
    //
    // A press with no drag ends with an empty rect, which the answer below refuses — so a stray click cannot
    // capture nothing, without needing a second gesture for that case.
    {
        let origin = (left, top);
        let drag = gtk::GestureDrag::new(&area);
        drag.set_button(0);
        // Each handler takes its own clone of what it shares: a gesture connects several closures and a
        // `move` closure that reused one capture would take it from the next handler.
        let press_state = state.clone();
        let press_area = area.clone();
        drag.connect_drag_begin(move |_, x, y| {
            let corner = (x.floor() as i32 + origin.0, y.floor() as i32 + origin.1);
            let mut state = press_state.borrow_mut();
            state.anchor = Some(corner);
            state.last = corner;
            state.rect = None;
            drop(state);
            press_area.queue_draw();
        });
        let move_state = state.clone();
        let move_area = area.clone();
        drag.connect_drag_update(move |_, dx, dy| {
            let mut state = move_state.borrow_mut();
            let Some((ax, ay)) = state.anchor else { return };
            // GTK reports a DELTA since the last update, so the corner is accumulated from the last one —
            // which is why a drag that wanders outside the window still reports where the pointer is.
            let (last_x, last_y) = state.last;
            let corner = (last_x + dx.round() as i32, last_y + dy.round() as i32);
            state.last = corner;
            state.rect = Some(normalise(ax, ay, corner.0, corner.1));
            drop(state);
            move_area.queue_draw();
        });
        let end_state = state.clone();
        let end_area = area.clone();
        drag.connect_drag_end(move |_, x, y| {
            let mut state = end_state.borrow_mut();
            if let Some((ax, ay)) = state.anchor.take() {
                state.rect = Some(normalise(
                    ax,
                    ay,
                    x.floor() as i32 + origin.0,
                    y.floor() as i32 + origin.1,
                ));
            }
            state.done = true;
            drop(state);
            end_area.queue_draw();
        });
    }

    window.present();
    let deadline = Instant::now() + TIMEOUT;
    while Instant::now() < deadline {
        // The same pump the tick does, run until the drag ends. `false` = do not block, so the loop's own
        // deadline is what ends this.
        while gtk::events_pending() {
            gtk::main_iteration_do(false);
        }
        if state.borrow().done {
            break;
        }
        std::thread::sleep(Duration::from_millis(8));
    }

    let state = state.borrow();
    let answer = if state.cancelled { None } else { state.rect.filter(|r| (r.right - r.left) > 0 && (r.bottom - r.top) > 0) };
    drop(state);
    // Hidden rather than destroyed: the last reference drops with this function, which is what ends the
    // grab, and `gtk_window_destroy` is an unsafe call in this binding for no gain here.
    window.hide();
    answer
}

/// The selection in progress.
#[derive(Default)]
struct State {
    anchor: Option<(i32, i32)>,
    /// Where the pointer is now, accumulated from the drag's deltas. GTK reports motion as a delta since
    /// the last update, so without this the rubber band would follow the wrong corner.
    last: (i32, i32),
    rect: Option<Rect>,
    done: bool,
    cancelled: bool,
}

impl State {
    /// The live size readout, drawn inside the selection so it cannot fall outside the captured area.
    fn readout(&self, ctx: &gtk::cairo::Context, x: f64, y: f64, w: f64, h: f64) {
        let Some(rect) = self.rect else { return };
        let (w_px, h_px) = (rect.right - rect.left, rect.bottom - rect.top);
        let text = format!("{w_px} × {h_px}");
        ctx.select_font_face("Sans", gtk::cairo::FontSlant::Normal, gtk::cairo::FontWeight::Bold);
        ctx.set_font_size(13.0);
        let Ok(extents) = ctx.text_extents(&text) else { return };
        // Keep the label inside the selection: a readout outside it would land in the dimmed area and read
        // as part of the desktop rather than as part of the selection.
        let pad = 6.0;
        let box_w = extents.width() + pad * 2.0;
        let box_h = extents.height() + pad * 2.0;
        let bx = (x + 8.0).min(x + w - box_w - 8.0).max(x + 8.0);
        let by = if y + 8.0 + box_h <= y + h {
            y + 8.0
        } else {
            (y + h - box_h - 8.0).max(y + 8.0)
        };
        ctx.set_source_rgba(0.0, 0.0, 0.0, 0.72);
        let _ = ctx.rectangle(bx, by, box_w, box_h);
        let _ = ctx.fill();
        ctx.set_source_rgba(1.0, 1.0, 1.0, 0.95);
        ctx.move_to(bx + pad - extents.x_bearing(), by + pad - extents.y_bearing());
        let _ = ctx.show_text(&text);
    }

    /// The pre-drag hint, because an empty screen with no explanation is the classic bad affordance.
    fn hint(&self, ctx: &gtk::cairo::Context, w: f64, h: f64) {
        let text = "drag to select · esc to cancel";
        ctx.select_font_face("Sans", gtk::cairo::FontSlant::Normal, gtk::cairo::FontWeight::Normal);
        ctx.set_font_size(15.0);
        let Ok(extents) = ctx.text_extents(&text) else { return };
        let bx = (w - extents.width()) / 2.0;
        let by = h / 2.0;
        ctx.set_source_rgba(0.0, 0.0, 0.0, 0.72);
        let _ = ctx.rectangle(bx - 14.0, by - 6.0, extents.width() + 28.0, extents.height() + 12.0);
        let _ = ctx.fill();
        ctx.set_source_rgba(1.0, 1.0, 1.0, 0.92);
        ctx.move_to(bx - extents.x_bearing(), by - extents.y_bearing());
        let _ = ctx.show_text(&text);
    }
}

/// The selection's position inside the window, which starts at the virtual desktop's top-left.
fn selection_rect(
    state: &State,
    origin: (i32, i32),
    rect: Rect,
    window: (f64, f64),
) -> (f64, f64, f64, f64) {
    let _ = state;
    let x = (f64::from(rect.left - origin.0)).clamp(0.0, window.0);
    let y = (f64::from(rect.top - origin.1)).clamp(0.0, window.1);
    let w = (f64::from(rect.right - rect.left)).clamp(0.0, window.0 - x);
    let h = (f64::from(rect.bottom - rect.top)).clamp(0.0, window.1 - y);
    (x, y, w, h)
}

/// A rect from two corners, in any drag direction. Pure, because a drag backwards is the normal case and a
/// selector that only works left-to-right is a selector half the users cannot use.
#[must_use]
fn normalise(ax: i32, ay: i32, bx: i32, by: i32) -> Rect {
    Rect {
        left: ax.min(bx),
        top: ay.min(by),
        right: ax.max(bx),
        bottom: ay.max(by),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A drag can go any of four ways, and the rect is the same region either way. This is the whole
    /// correctness of the selector's geometry, and it is pure.
    #[test]
    fn a_drag_is_the_same_region_in_all_four_directions() {
        let forward = normalise(100, 100, 300, 250);
        assert_eq!(forward, Rect { left: 100, top: 100, right: 300, bottom: 250 });
        assert_eq!(normalise(300, 250, 100, 100), forward, "up and left");
        assert_eq!(normalise(300, 100, 100, 250), forward, "up and right");
        assert_eq!(normalise(100, 250, 300, 100), forward, "down and left");
    }

    /// A click without a drag is not a region. Returning a zero-area rect would hand the caller a capture of
    /// nothing, so the caller asks for a non-empty one and this proves why.
    #[test]
    fn a_click_is_not_a_region() {
        let click = normalise(100, 100, 100, 100);
        assert!(click.right - click.left <= 0 || click.bottom - click.top <= 0, "{click:?}");
    }

    /// A selection is clamped into the window, so a drag that runs off the desktop reports what is on
    /// screen rather than coordinates the capture would then crop from nothing.
    #[test]
    fn a_selection_is_clamped_to_the_surface_it_is_drawn_on() {
        let state = State { rect: Some(Rect { left: -50, top: -20, right: 250, bottom: 180 }), ..State::default() };
        let (x, y, w, h) = selection_rect(&state, (0, 0), state.rect.unwrap(), (200.0, 100.0));
        assert_eq!((x, y, w, h), (0.0, 0.0, 200.0, 100.0), "clamped to the window, not the drag");
    }

    /// With a virtual desktop whose origin is not the screen's, the drawn position is offset by it — which
    /// is why a cross-monitor selection lands where the user dragged rather than at the wrong monitor's
    /// coordinates.
    #[test]
    fn a_virtual_desktop_origin_offsets_the_drawn_selection() {
        let state = State { rect: Some(Rect { left: 2200, top: 100, right: 2400, bottom: 300 }), ..State::default() };
        let (x, y, _, _) = selection_rect(&state, (1920, 0), state.rect.unwrap(), (1920.0, 1080.0));
        assert_eq!((x, y), (280.0, 100.0), "2200 on a desktop starting at 1920 is 280 across");
    }
}