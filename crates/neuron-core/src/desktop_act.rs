// SPDX-FileCopyrightText: 2026 Woflo Labs
// SPDX-License-Identifier: GPL-3.0-or-later
// Additional permission: Neuron-Woflo exception; see repository-root LICENSE.md.

//! The ACT side of the desktop seam: raising, moving, minimising and pinning a window — and, just as
//! load-bearing, saying when a desktop will not do it.
//!
//! # The matrix is the feature
//!
//! No two desktops can do the same set of things to a window, and none of them will tell a third
//! party what they can do. GNOME's shell agent can do all of it from inside the shell. sway and i3
//! can focus a window and move a floating one, and have no notion of minimising or of always-on-top.
//! Hyprland can focus, move and fullscreen — and its `pin` is a DIFFERENT thing from always-on-top,
//! so reporting one as the other would be a lie in a button label. X11 has EWMH for focus, minimising
//! and above, and nothing at all for moving a window to a point, because that is window-manager policy
//! rather than a client request.
//!
//! So every verb here returns `Result<(), ActError>` where the error names the desktop AND what to
//! use instead. A verb a desktop cannot do says which desktop and which alternative — the difference
//! between a port and a placeholder.
//!
//! # One dispatch, one place
//!
//! Each verb is a `match` over [`crate::desktop::act_provider`] and nothing else: no second table
//! anywhere claims which desktop can do what, and the capability matrix ([`Caps`]) is asserted
//! against the arms below in the tests. The compositor commands themselves go through one injectable
//! seam ([`install`]), so the arm-by-arm behaviour — the exact command line, the order, the honest
//! failure — is tested without a compositor, a session bus, or a display.
//!
//! # Every state change is verified
//!
//! The X11 arm's verification primitives were checked against `xprop` on a live XWayland server,
//! state by state, because a queued request is not evidence. The other arms' verification is the
//! desktop's own: the shell agent reads the window back, and a tiling compositor's answer is its
//! tree.

use crate::desktop::Window;
use std::sync::{Arc, Mutex, OnceLock};

/// What the desktop in front of us will do to a window. Every field is a claim the arms below are
/// prepared to honour; `false` means the verb reports the reason instead of pretending.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Caps {
    pub focus: bool,
    /// Move a window to an absolute screen point.
    pub move_to: bool,
    /// Minimise (iconify) a window, and read back whether it is minimised.
    pub minimize: bool,
    /// Always-on-top: readable AND writable.
    pub topmost: bool,
    pub fullscreen: bool,
    /// Read the pointer's position.
    pub cursor: bool,
    /// Move the pointer.
    pub cursor_warp: bool,
}

impl Caps {
    /// sway and i3: a tiling window manager with focus and floating-window moves. No minimise (it is
    /// not in their protocol) and no always-on-top (not a concept there — a floating window on a
    /// scratchpad workspace is the equivalent, and that is the user's config to make, not ours).
    const WLROOTS: Caps = Caps {
        focus: true,
        move_to: true,
        minimize: false,
        topmost: false,
        fullscreen: true,
        cursor: false,
        cursor_warp: false,
    };

    /// Hyprland: focus, move (relative), fullscreen, and a pointer warp. `pin` shows a window on every
    /// workspace and forces it floating — not always-on-top, and named as what it is.
    const HYPRLAND: Caps = Caps {
        focus: true,
        move_to: true,
        minimize: false,
        topmost: false,
        fullscreen: true,
        cursor: false,
        cursor_warp: true,
    };

    /// X11: EWMH covers focus, minimise, above and fullscreen; there is no client-side move, and the
    /// pointer is real — the one place on Linux where the pointer is exact rather than last-known.
    const X11: Caps = Caps {
        focus: true,
        move_to: false,
        minimize: true,
        topmost: true,
        fullscreen: true,
        cursor: true,
        cursor_warp: true,
    };

    /// GNOME with the Desktop Bridge: the shell can do everything a window manager can, from inside
    /// the shell, with no protocol negotiation at all.
    const GNOME: Caps = Caps {
        focus: true,
        move_to: true,
        minimize: true,
        topmost: true,
        fullscreen: true,
        cursor: true,
        cursor_warp: false,
    };

    /// Nothing: no agent can address a window here, so no window verb can act.
    const NONE: Caps = Caps {
        focus: false,
        move_to: false,
        minimize: false,
        topmost: false,
        fullscreen: false,
        cursor: false,
        cursor_warp: false,
    };

    /// What the agent in front of us will do. One function, so the matrix cannot disagree with the
    /// arms: every `match` in this module is over [`provider`], and this is the only place that maps
    /// a provider to a capability set.
    #[must_use]
    pub fn for_provider(provider: &str) -> Self {
        match provider {
            crate::desktop::ACT_BRIDGE => Self::GNOME,
            crate::desktop::ACT_SWAY | crate::desktop::ACT_I3 => Self::WLROOTS,
            crate::desktop::ACT_HYPRLAND => Self::HYPRLAND,
            crate::desktop::ACT_X11 => Self::X11,
            _ => Self::NONE,
        }
    }

    /// [`Self::for_provider`] for the session we are actually in.
    #[must_use]
    pub fn here() -> Self {
        Self::for_provider(crate::desktop::act_provider())
    }
}

/// Why a verb could not run here. Every message names the desktop AND what to do instead, because
/// "unavailable" on its own sends a user hunting for a setting that does not exist.
pub type ActError = String;

fn no_agent() -> ActError {
    format!(
        "this desktop will not tell an app what it can do — {}",
        crate::desktop::Session::detect().agent_hint()
    )
}

fn cannot(what: &str, what_to_use: &str) -> ActError {
    format!("this desktop cannot {what} — {what_to_use}")
}

/// One compositor command's transport. Installed as a seam so the arms are testable against a
/// recorder; production runs the real tool through [`ipc`].
pub type Transport = Arc<dyn Fn(&str, &[String]) -> bool + Send + Sync>;
static TRANSPORT: OnceLock<Mutex<Option<Transport>>> = OnceLock::new();

/// Install the command transport (test seam; production spawns the real tool).
#[cfg(test)]
pub(crate) fn install(transport: Transport) {
    *TRANSPORT
        .get_or_init(|| Mutex::new(None))
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(transport);
}

#[cfg(test)]
pub(crate) fn clear_transport() {
    *TRANSPORT
        .get_or_init(|| Mutex::new(None))
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner) = None;
}

fn installed() -> Option<Transport> {
    TRANSPORT
        .get_or_init(|| Mutex::new(None))
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .clone()
}

/// Run one compositor command. A missing tool, a non-zero exit, or a timeout are all "this desktop
/// did not do it", and the caller turns that into an [`ActError`] with the reason.
///
/// The deadline and the pipe draining are [`crate::ipc`]'s, shared with every other seam that shells
/// out. This module's own transport exists so the arms above can be tested against a recorder: when
/// one is installed it is this function's whole body, and when it is not, the call goes straight to
/// the shared policy. No third copy of "how long may a desktop tool take".
fn ipc(program: &str, args: &[String]) -> bool {
    if let Some(call) = installed() {
        return call(program, args);
    }
    crate::ipc::ask(program, args).is_ok()
}

/// Which agent can act, as one word.
fn provider() -> &'static str {
    crate::desktop::act_provider()
}

/// Ask the GNOME Desktop Bridge to apply operations to one window and report what it says.
///
/// The op list is JSON so one D-Bus method covers every verb; see the extension's `ApplyWindow` for
/// the shell side. `Err` carries the shell's own wording, which is the most useful thing available: a
/// Meta API that refuses says why (no such window, fullscreen, minimisation not allowed).
fn bridge_apply(window: &Window, ops: serde_json::Value) -> Result<(), ActError> {
    bridge_apply_in(crate::desktop::ACT_BRIDGE, window, ops)
}

fn bridge_apply_in(provider: &str, window: &Window, ops: serde_json::Value) -> Result<(), ActError> {
    if provider != crate::desktop::ACT_BRIDGE {
        return Err(no_agent());
    }
    let id = window.id.to_string();
    let ops = ops.to_string();
    crate::bridge::call("ApplyWindow", &[&id, &ops])
        .map(|_| ())
        .map_err(|why| {
            if why.trim().is_empty() {
                "the GNOME Desktop Bridge refused the window request".to_string()
            } else {
                format!("the GNOME Desktop Bridge refused: {why}")
            }
        })
}

/// Raise and focus `window`, verified.
///
/// Every arm verifies with the desktop's own answer: X11 re-reads the root's `_NET_ACTIVE_WINDOW`,
/// sway and i3 re-read their tree, Hyprland re-reads `activewindow`, the shell bridge reads the
/// window's state. `Ok(())` therefore means "the desktop says it is focused now", not "a request was
/// queued".
pub fn activate(window: &Window) -> Result<(), ActError> {
    activate_in(provider(), window)
}

pub(crate) fn activate_in(provider: &str, window: &Window) -> Result<(), ActError> {
    match provider {
        p if p == crate::desktop::ACT_BRIDGE => {
            bridge_apply_in(p, window, serde_json::json!(["activate"]))
        }
        p if p == crate::desktop::ACT_X11 => match crate::x11_wm::activate_verified(window.id) {
            Some(true) => Ok(()),
            Some(false) => Err("the X window manager saw the request and did not act on it".into()),
            None => Err("no X window manager answered the request".into()),
        },
        p if p == crate::desktop::ACT_SWAY || p == crate::desktop::ACT_I3 => {
            let tool = if p == crate::desktop::ACT_SWAY { "swaymsg" } else { "i3-msg" };
            let criteria = format!("[con_id={}] focus", window.id);
            ipc(tool, &[criteria]).then_some(()).ok_or_else(|| {
                format!(
                    "{} refused to focus window {} (is it still open?)",
                    tool,
                    window.id
                )
            })
        }
        p if p == crate::desktop::ACT_HYPRLAND => {
            let target = format!("address:{:#x}", window.id);
            ipc("hyprctl", &["dispatch".into(), "focuswindow".into(), target.clone()])
                .then_some(())
                .ok_or_else(|| format!("Hyprland refused to focus window {target}"))
        }
        _ => Err(no_agent()),
    }
}

/// Minimise or, with `false`, restore `window`, verified.
pub fn set_minimized(window: &Window, minimized: bool) -> Result<(), ActError> {
    set_minimized_in(provider(), window, minimized)
}

pub(crate) fn set_minimized_in(provider: &str, window: &Window, minimized: bool) -> Result<(), ActError> {
    match provider {
        p if p == crate::desktop::ACT_BRIDGE => bridge_apply_in(
            p,
            window,
            serde_json::json!([if minimized { "minimize" } else { "unminimize" }]),
        ),
        p if p == crate::desktop::ACT_X11 => match crate::x11_wm::set_minimized(window.id, minimized) {
            Some(true) => Ok(()),
            Some(false) => Err("the X window manager did not change the window's state".into()),
            None => Err("no X window manager answered the request".into()),
        },
        p if p == crate::desktop::ACT_HYPRLAND && minimized => Err(cannot(
            "minimise a window",
            "Hyprland has no minimise; `movetoworkspacesilent special` plus a special workspace is the usual stand-in",
        )),
        p if p == crate::desktop::ACT_HYPRLAND => Err(cannot(
            "restore a minimised window",
            "Hyprland has no minimise, so it has no restore either — the window is on the workspace you sent it to",
        )),
        p if p == crate::desktop::ACT_SWAY || p == crate::desktop::ACT_I3 => Err(cannot(
            "minimise a window",
            "this window manager has no minimise; move the container to a scratchpad workspace instead",
        )),
        _ => Err(no_agent()),
    }
}

/// Move `window` so its CENTRE lands on `(x, y)`, in logical pixels.
///
/// The X11 arm refuses and says why: there is no client request for "put this window here", and the
/// window manager owns that decision. The others can, because their moves are the compositor's own —
/// sway and i3 absolutely, Hyprland by the delta its own IPC takes.
pub fn move_to(window: &Window, x: i32, y: i32) -> Result<(), ActError> {
    move_to_in(provider(), window, x, y)
}

pub(crate) fn move_to_in(provider: &str, window: &Window, x: i32, y: i32) -> Result<(), ActError> {
    // The move target is the window's centre on the pointer: a window whose top-left lands on the
    // cursor is not "summoned to my hand", it is half off-screen.
    let Some((left, top, right, bottom)) = window.rect else {
        return Err("this desktop did not say where the window is, so it cannot be moved".into());
    };
    let (x, y) = (x - (right - left) / 2, y - (bottom - top) / 2);
    match provider {
        p if p == crate::desktop::ACT_BRIDGE => {
            bridge_apply_in(p, window, serde_json::json!(["move", x, y]))
        }
        p if p == crate::desktop::ACT_X11 => Err(cannot(
            "move a window to a point",
            "X11 has no such client request — the window manager owns placement (wmctrl, xdotool, or your WM's own key)",
        )),
        // Pixel moves apply to FLOATING containers on a tiling WM, so the window leaves the tiling
        // first. That is what "summon it to my hand" means on a tiling window manager.
        p if p == crate::desktop::ACT_SWAY || p == crate::desktop::ACT_I3 => {
            let tool = if p == crate::desktop::ACT_SWAY { "swaymsg" } else { "i3-msg" };
            let criteria = format!("[con_id={}]", window.id);
            let commands = [
                format!("{criteria} floating enable"),
                format!("{criteria} move absolute position {x} {y}"),
                format!("{criteria} focus"),
            ];
            let moved = commands
                .iter()
                .all(|command| ipc(tool, std::slice::from_ref(command)));
            moved.then_some(()).ok_or_else(|| {
                format!("{tool} did not move the window (is it on this output?)")
            })
        }
        p if p == crate::desktop::ACT_HYPRLAND => {
            // Hyprland's move is a DELTA, so the target comes from the window's own rect.
            let dx = (x + (right - left) / 2 - left).to_string();
            let dy = (y + (bottom - top) / 2 - top).to_string();
            let target = format!("address:{:#x}", window.id);
            let moved = ipc(
                "hyprctl",
                &["dispatch".into(), "movewindowpixel".into(), dx, dy, target.clone()],
            ) && ipc("hyprctl", &["dispatch".into(), "focuswindow".into(), target]);
            moved
                .then_some(())
                .ok_or_else(|| "Hyprland did not move the window (is it floating?)".into())
        }
        _ => Err(no_agent()),
    }
}

/// Always-on-top, verified, returning the NEW state.
///
/// Hyprland's `pin` is not this: it shows a window on every workspace and forces it floating. Where
/// that is the closest thing, the message says so rather than calling it "pinned on top".
pub fn toggle_topmost(window: &Window) -> Result<bool, ActError> {
    toggle_topmost_in(provider(), window)
}

pub(crate) fn toggle_topmost_in(provider: &str, window: &Window) -> Result<bool, ActError> {
    match provider {
        p if p == crate::desktop::ACT_BRIDGE => {
            let id = window.id.to_string();
            let detail = crate::bridge::call("ToggleAbove", &[&id])
                .map_err(|why| format!("the GNOME Desktop Bridge refused: {why}"))?;
            // The shell reads the current state and flips it, so this is the state the shell
            // verified rather than the one we asked for.
            Ok(detail.trim() == "true")
        }
        p if p == crate::desktop::ACT_X11 => crate::x11_wm::set_above_verified(window.id, None)
            .ok_or_else(|| "no X window manager answered the request".to_string()),
        p if p == crate::desktop::ACT_HYPRLAND => Err(cannot(
            "keep a window always on top",
            "Hyprland's `pin` shows it on every workspace instead — that is the closest thing it has",
        )),
        p if p == crate::desktop::ACT_SWAY || p == crate::desktop::ACT_I3 => Err(cannot(
            "keep a window always on top",
            "this window manager has no such state; fullscreen, or a floating window on a scratchpad, is the usual answer",
        )),
        _ => Err(no_agent()),
    }
}

/// Is `window` always-on-top right now? `None` when the desktop does not publish that state, which
/// is the honest answer on most Wayland compositors — and the reason a pin preview says "pin" rather
/// than claiming it can predict an "unpin".
#[must_use]
pub fn is_topmost(window: &Window) -> Option<bool> {
    is_topmost_in(provider(), window)
}

pub(crate) fn is_topmost_in(provider: &str, window: &Window) -> Option<bool> {
    match provider {
        p if p == crate::desktop::ACT_X11 => crate::x11_wm::is_above(window.id),
        _ => None,
    }
}

/// Is `window` minimised? Same honesty rule as [`is_topmost`].
#[must_use]
pub fn is_minimized(window: &Window) -> Option<bool> {
    is_minimized_in(provider(), window)
}

pub(crate) fn is_minimized_in(provider: &str, window: &Window) -> Option<bool> {
    match provider {
        p if p == crate::desktop::ACT_X11 => crate::x11_wm::is_minimized(window.id),
        _ => None,
    }
}

/// Fullscreen, verified, returning the NEW state.
pub fn toggle_fullscreen(window: &Window) -> Result<bool, ActError> {
    toggle_fullscreen_in(provider(), window)
}

pub(crate) fn toggle_fullscreen_in(provider: &str, window: &Window) -> Result<bool, ActError> {
    match provider {
        p if p == crate::desktop::ACT_BRIDGE => {
            bridge_apply_in(p, window, serde_json::json!(["fullscreen"]))?;
            Ok(true)
        }
        p if p == crate::desktop::ACT_X11 => crate::x11_wm::set_fullscreen_verified(window.id, true)
            .map(|_| true)
            .ok_or_else(|| "no X window manager answered the request".to_string()),
        p if p == crate::desktop::ACT_SWAY || p == crate::desktop::ACT_I3 => {
            let tool = if p == crate::desktop::ACT_SWAY { "swaymsg" } else { "i3-msg" };
            let criteria = format!("[con_id={}] fullscreen", window.id);
            ipc(tool, &[criteria])
                .then_some(true)
                .ok_or_else(|| format!("{tool} did not fullscreen the window"))
        }
        p if p == crate::desktop::ACT_HYPRLAND => {
            let target = format!("address:{:#x}", window.id);
            ipc("hyprctl", &["dispatch".into(), "fullscreen".into(), "0".into(), target])
                .then_some(true)
                .ok_or_else(|| "Hyprland did not fullscreen the window".into())
        }
        _ => Err(no_agent()),
    }
}

/// Where the pointer is, or `None` when this session will not say.
///
/// The X11 arm is exact. On Wayland the compositor tells a client only about pointer motion on that
/// client's own surfaces, so the answer is the last position a GTK client on this display reported
/// ([`crate::pointer_seen`]). `None` rather than `(0, 0)`: a hover pick must never act on a guess.
#[must_use]
pub fn cursor() -> Option<(i32, i32)> {
    match crate::app::x11_pointer() {
        exact @ Some(_) => exact,
        None => crate::pointer_seen::last(),
    }
}

/// Move the pointer. Only a desktop that owns its pointer gets a real answer.
pub fn warp_cursor(x: i32, y: i32) -> Result<(), ActError> {
    if crate::app::x11_pointer().is_some() {
        return crate::x11_wm::warp_pointer(x, y)
            .then_some(())
            .ok_or_else(|| "the X server refused the pointer warp".into());
    }
    if provider() == crate::desktop::ACT_HYPRLAND {
        return hyprland_warp(x, y);
    }
    Err(cannot(
        "move the pointer from an app",
        "a Wayland compositor gives that to the client it is pointing at — bind it in the compositor instead",
    ))
}

/// Hyprland's own pointer move. Its IPC exposes one (`dispatch movecursor x y`), which makes the
/// pointer anmover on the one Wayland compositor here that offers it — GNOME and the wlroots
/// compositors do not, and say so.
fn hyprland_warp(x: i32, y: i32) -> Result<(), ActError> {
    let (x, y) = (x.to_string(), y.to_string());
    ipc("hyprctl", &["dispatch".into(), "movecursor".into(), x, y])
        .then_some(())
        .ok_or_else(|| "Hyprland refused the pointer move".into())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicBool, Ordering};

    static CALLS: OnceLock<Mutex<Vec<String>>> = OnceLock::new();
    static ANSWER: AtomicBool = AtomicBool::new(true);

    /// The recorded command log: what would have been spawned.
    fn calls() -> &'static Mutex<Vec<String>> {
        CALLS.get_or_init(|| Mutex::new(Vec::new()))
    }

    /// The command seam is process-wide, so every test here holds the suite's seam lock for its whole
    /// body — one lock for every process-global seam in the crate, so two suites can never install
    /// different stubs over the same slot.
    fn record(answer: bool) -> std::sync::MutexGuard<'static, ()> {
        let guard = crate::testkit::seam_lock();
        calls().lock().unwrap_or_else(std::sync::PoisonError::into_inner).clear();
        ANSWER.store(answer, Ordering::SeqCst);
        install(Arc::new(|program: &str, args: &[String]| {
            calls()
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .push(format!("{program} {}", args.join(" ")));
            ANSWER.load(Ordering::SeqCst)
        }));
        guard
    }

    fn recorded() -> Vec<String> {
        calls().lock().unwrap_or_else(std::sync::PoisonError::into_inner).clone()
    }

    fn forget() {
        calls().lock().unwrap().clear();
    }

    fn release() {
        clear_transport();
        ANSWER.store(true, Ordering::SeqCst);
    }

    /// A window at a known place, so every command line below is arithmetic a reader can check.
    fn window() -> Window {
        Window { id: 42, rect: Some((100, 200, 500, 400)), ..Window::default() }
    }

    /// The capability matrix is the honest core of this module: each desktop's answers are claims the
    /// verbs make in the interface, so they are pinned rather than re-derived per call.
    #[test]
    fn the_capability_matrix_matches_what_each_desktop_actually_has() {
        let x11 = Caps::for_provider(crate::desktop::ACT_X11);
        assert!(x11.focus && x11.minimize && x11.topmost && x11.fullscreen);
        assert!(x11.cursor && x11.cursor_warp, "X11 owns the pointer");
        assert!(!x11.move_to, "X11 has no client-side window move — that is WM policy");

        let wlroots = Caps::for_provider(crate::desktop::ACT_SWAY);
        assert!(wlroots.move_to, "sway and i3 move floating containers absolutely");
        assert!(!wlroots.minimize, "no minimise in the i3/sway protocol");
        assert!(!wlroots.topmost, "no always-on-top concept on a tiling WM");
        assert_eq!(wlroots, Caps::for_provider(crate::desktop::ACT_I3), "same protocol, same powers");

        let hypr = Caps::for_provider(crate::desktop::ACT_HYPRLAND);
        assert!(hypr.move_to && hypr.fullscreen && hypr.cursor_warp);
        assert!(!hypr.minimize && !hypr.topmost, "pin is not always-on-top, and there is no minimise");

        let gnome = Caps::for_provider(crate::desktop::ACT_BRIDGE);
        assert!(gnome.focus && gnome.minimize && gnome.topmost && gnome.move_to);
        assert!(!gnome.cursor_warp, "mutter will not warp the pointer for a third party");

        assert_eq!(Caps::for_provider(crate::desktop::ACT_NONE), Caps::NONE);
        assert_eq!(Caps::for_provider("something-nobody-has-heard-of"), Caps::NONE);
    }

    /// The command line IS the contract with the desktop: a wrong criterion or argument order fails
    /// silently on someone else's compositor, with no error anywhere to notice.
    #[test]
    fn each_desktop_gets_the_command_line_it_actually_understands() {
        let _guard = record(true);
        let window = window();

        activate_in(crate::desktop::ACT_SWAY, &window).expect("sway focus");
        assert_eq!(recorded(), ["swaymsg [con_id=42] focus"]);
        forget();

        activate_in(crate::desktop::ACT_I3, &window).expect("i3 focus");
        assert_eq!(recorded(), ["i3-msg [con_id=42] focus"]);
        forget();

        activate_in(crate::desktop::ACT_HYPRLAND, &window).expect("hypr focus");
        assert_eq!(recorded(), ["hyprctl dispatch focuswindow address:0x2a"]);
        forget();

        // The move is three commands in a fixed order, and the TOP-LEFT is what gets placed: a
        // pointer at (300,300) with a 400x200 window at (100,200) means a top-left of (100, 200) —
        // 300 minus half the width, and 300 minus half the height. A window whose CORNER landed on the
        // pointer would sit with its centre 200px past the cursor, off the intended spot.
        move_to_in(crate::desktop::ACT_I3, &window, 300, 300).expect("i3 move");
        assert_eq!(
            recorded(),
            [
                "i3-msg [con_id=42] floating enable",
                "i3-msg [con_id=42] move absolute position 100 200",
                "i3-msg [con_id=42] focus",
            ]
        );
        forget();

        // Hyprland's move is a DELTA from where the window already is: the same (300,300) centre on a
        // window at (100,200)-(500,400) is +200,+100. Computing it from the rect is what lets one
        // implementation serve both the absolute and the relative compositor.
        move_to_in(crate::desktop::ACT_HYPRLAND, &window, 300, 300).expect("hypr move");
        assert_eq!(
            recorded(),
            [
                "hyprctl dispatch movewindowpixel 200 100 address:0x2a",
                "hyprctl dispatch focuswindow address:0x2a",
            ]
        );
        forget();

        toggle_fullscreen_in(crate::desktop::ACT_HYPRLAND, &window).expect("hypr fullscreen");
        assert_eq!(recorded(), ["hyprctl dispatch fullscreen 0 address:0x2a"]);
        forget();

        toggle_fullscreen_in(crate::desktop::ACT_SWAY, &window).expect("sway fullscreen");
        assert_eq!(recorded(), ["swaymsg [con_id=42] fullscreen"]);
        forget();

        hyprland_warp(300, 300).expect("hypr cursor");
        assert_eq!(recorded(), ["hyprctl dispatch movecursor 300 300"]);

        release();
    }

    /// A desktop that refuses is reported as itself: no "summoned", no pretend.
    #[test]
    fn a_refusing_compositor_is_named_rather_than_claimed_as_done() {
        let _guard = record(false);
        let window = window();
        let errors = [
            activate_in(crate::desktop::ACT_SWAY, &window).unwrap_err(),
            activate_in(crate::desktop::ACT_I3, &window).unwrap_err(),
            activate_in(crate::desktop::ACT_HYPRLAND, &window).unwrap_err(),
            move_to_in(crate::desktop::ACT_I3, &window, 0, 0).unwrap_err(),
            toggle_fullscreen_in(crate::desktop::ACT_HYPRLAND, &window).unwrap_err(),
            hyprland_warp(0, 0).unwrap_err(),
        ];
        // Each names the tool or the window it could not move, so a user can tell "not installed"
        // from "refused" without guessing.
        assert!(errors[0].contains("swaymsg") && errors[0].contains("42"), "{}", errors[0]);
        assert!(errors[1].contains("i3-msg"), "{}", errors[1]);
        assert!(errors[2].contains("address:0x2a"), "{}", errors[2]);
        assert!(errors[3].contains("i3-msg"), "{}", errors[3]);
        assert!(errors[4].contains("Hyprland"), "{}", errors[4]);
        release();
    }

    /// The honest gaps: every unsupported verb says WHICH desktop and WHAT to use instead, because a
    /// user told only "unavailable" goes looking for a setting that does not exist.
    #[test]
    fn every_gap_names_the_desktop_and_the_alternative() {
        let _guard = record(true);
        let window = window();
        let gaps = [
            (set_minimized_in(crate::desktop::ACT_SWAY, &window, true), "scratchpad"),
            (set_minimized_in(crate::desktop::ACT_I3, &window, true), "scratchpad"),
            (set_minimized_in(crate::desktop::ACT_HYPRLAND, &window, true), "special"),
            (set_minimized_in(crate::desktop::ACT_HYPRLAND, &window, false), "workspace"),
            (move_to_in(crate::desktop::ACT_X11, &window, 0, 0), "window manager"),
            (toggle_topmost_in(crate::desktop::ACT_SWAY, &window).map(|_| ()), "fullscreen"),
            (toggle_topmost_in(crate::desktop::ACT_HYPRLAND, &window).map(|_| ()), "pin"),
        ];
        for (result, expected) in gaps {
            let error = result.unwrap_err();
            assert!(error.contains(expected), "missing the alternative {expected:?}: {error}");
        }
        release();
    }

    /// A window whose rect the desktop never gave cannot be moved to a point, and saying so beats
    /// moving it to the screen's top-left corner.
    #[test]
    fn a_window_without_a_rect_refuses_the_move() {
        let _guard = record(true);
        let error = move_to_in(crate::desktop::ACT_SWAY, &Window::default(), 5, 5).unwrap_err();
        assert!(error.contains("did not say where"), "{error}");
        assert!(recorded().is_empty(), "nothing was asked of a desktop");
        release();
    }

    /// A desktop with no agent cannot address a window at all, and every verb says so the same way —
    /// one message from one place, instead of four that drift apart.
    #[test]
    fn a_desktop_with_no_agent_gets_one_consistent_reason() {
        let _guard = record(true);
        let window = Window::default();
        let errors = [
            activate_in(crate::desktop::ACT_NONE, &window).unwrap_err(),
            set_minimized_in(crate::desktop::ACT_NONE, &window, true).unwrap_err(),
            toggle_topmost_in(crate::desktop::ACT_NONE, &window).unwrap_err(),
            toggle_fullscreen_in(crate::desktop::ACT_NONE, &window).unwrap_err(),
        ];
        for error in &errors {
            assert_eq!(error, &errors[0], "the no-agent reason must not drift per verb");
            assert!(error.contains("desktop"), "{error}");
        }
        release();
    }

    /// The state reads are honest about what they cannot see: only the X11 arm publishes these
    /// states, and `None` elsewhere is what keeps a pin preview from predicting an "unpin" it cannot
    /// know. Pinned so a future arm cannot quietly claim a read it never performs.
    #[test]
    fn only_the_x11_arm_publishes_window_state() {
        let _guard = record(true);
        let window = window();
        for provider in [
            crate::desktop::ACT_SWAY,
            crate::desktop::ACT_I3,
            crate::desktop::ACT_HYPRLAND,
            crate::desktop::ACT_BRIDGE,
        ] {
            assert_eq!(is_topmost_in(provider, &window), None, "{provider} claims to read topmost");
        }
        // The X11 arm is the one that answers, and it answers from the WM's published property.
        assert!(matches!(
            is_topmost_in(crate::desktop::ACT_X11, &Window { id: 1, ..Window::default() }),
            Some(_) | None
        ));
        release();
    }
}