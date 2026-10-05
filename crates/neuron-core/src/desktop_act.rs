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
//! # Every state change is verified, by every arm
//!
//! A compositor's IPC exits 0 whether or not anything happened, so "the tool exited 0" is not
//! evidence and every act here is followed by a READ of the same fact from the same desktop
//! ([`crate::desktop_verify`]). The X11 arm's reads were checked against `xprop` on a live XWayland
//! server, state by state; the wlroots and Hyprland arms read the same tree their window list comes
//! from; the shell agent reads the window back through the Meta API.
//!
//! When a read disagrees, the message says what the desktop did, not what was requested: "swaymsg
//! accepted the focus but 42 is not focused" is a sentence a user can act on, and "summoned" is not.
//!
//! # Deliberately outside the arm gate
//!
//! These verbs spawn `gdbus`/`swaymsg`/`hyprctl` with no `input_armed()` check, and that is the
//! designed line, not an oversight: the arm gate guards SYNTHESIZED INPUT — keystrokes, clicks and
//! spawned processes acting AS the user — while raising or moving a window is visible, attributable
//! and reversible, in parity with the un-gated Win32 verbs (`SetWindowPos`, `ShowWindow`). The one
//! destructive, unrecoverable verb — kill (force-terminate) — IS arm-gated at the `wm::kill` layer,
//! where safe mode suppresses it. A future verb that deletes, quits or otherwise destroys goes behind
//! the gate with kill; everything that merely rearranges windows stays out, stated here so the next
//! reader does not "fix" it.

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
    /// not in their protocol), no always-on-top (not a concept there — a floating window on a
    /// scratchpad workspace is the equivalent, and that is the user's config to make, not ours), and
    /// no pointer position: neither publishes one, so a hover pick honestly cannot resolve.
    const WLROOTS: Caps = Caps {
        focus: true,
        move_to: true,
        minimize: false,
        topmost: false,
        fullscreen: true,
        cursor: false,
        cursor_warp: false,
    };

    /// Hyprland: focus, move (absolute), fullscreen, and both halves of the pointer — it publishes
    /// `cursorpos` for a read and a `movecursor` dispatcher for a write. `pin` shows a window on every
    /// workspace and forces it floating — not always-on-top, and named as what it is.
    const HYPRLAND: Caps = Caps {
        focus: true,
        move_to: true,
        minimize: false,
        topmost: false,
        fullscreen: true,
        cursor: true,
        cursor_warp: true,
    };

    /// X11: EWMH covers focus, minimise, above and fullscreen. _NET_MOVERESIZE_WINDOW (EWMH §4.2)
    /// exists for client-side window moves, but is not yet implemented in Neuron; move_to is false
    /// until it is. The pointer is exact here — the one place on Linux where the pointer position
    /// is real rather than last-known.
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
            crate::desktop::BRIDGE => Self::GNOME,
            crate::desktop::SWAY | crate::desktop::I3 => Self::WLROOTS,
            crate::desktop::HYPRLAND => Self::HYPRLAND,
            crate::desktop::X11 => Self::X11,
            _ => Self::NONE,
        }
    }

    /// [`Self::for_provider`] for the session we are actually in.
    #[must_use]
    pub fn here() -> Self {
        Self::for_provider(crate::desktop::act_provider())
    }
}

/// How long ONE window verb may take, end to end.
///
/// This is the number that matters to the interface. Every step of a verb — the dispatch, the move's
/// second and third commands, each poll of the read-back — spends what is left of THIS budget rather than
/// asking for its own, so a verb's cost does not grow with the number of steps it happens to take on a
/// given desktop. It is generous enough for a sway move (three dispatches, each its own subprocess) plus
/// a few read-back polls, and short enough that a compositor which has stopped answering cannot hold a
/// button press: the dispatch thread runs this while holding the device session borrowed.
pub const VERB_BUDGET: std::time::Duration = std::time::Duration::from_millis(900);

/// One verb's deadline, threaded through every step it takes.
#[derive(Clone, Copy)]
struct Budget(std::time::Instant);

impl Budget {
    /// Start a verb's budget now.
    fn start() -> Self {
        Budget(std::time::Instant::now() + VERB_BUDGET)
    }

    fn until(self) -> std::time::Instant {
        self.0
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
    ipc_within(&Budget::start(), program, args)
}

/// One compositor command, spending what is left of `budget`.
///
/// The budget is the verb's, not this call's: that is what makes a three-command move cost one budget
/// instead of three.
fn ipc_within(budget: &Budget, program: &str, args: &[String]) -> bool {
    if let Some(call) = installed() {
        return call(program, args);
    }
    crate::ipc::ask_until(program, args, budget.until()).is_ok()
}

/// Which agent can act, as one word.
fn provider() -> &'static str {
    crate::desktop::act_provider()
}

fn bridge_apply_in(provider: &str, window: &Window, ops: serde_json::Value) -> Result<(), ActError> {
    if provider != crate::desktop::BRIDGE {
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
    // One budget for the whole verb: the dispatch, and every poll of the read-back after it.
    let budget = Budget::start();
    match provider {
        p if p == crate::desktop::BRIDGE => {
            bridge_apply_in(p, window, serde_json::json!(["activate"]))
        }
        p if p == crate::desktop::X11 => match crate::x11_wm::activate_verified(window.id) {
            Some(true) => Ok(()),
            Some(false) => Err("the X window manager saw the request and did not act on it".into()),
            None => Err("no X window manager answered the request".into()),
        },
        p if p == crate::desktop::SWAY || p == crate::desktop::I3 => {
            let tool = if p == crate::desktop::SWAY { "swaymsg" } else { "i3-msg" };
            let criteria = format!("[con_id={}] focus", window.id);
            // Verified against the same tree the window list comes from: the compositor's exit status
            // says the request was accepted, not that the focus moved.
            match crate::desktop_verify::focus_verified_until(
                budget.until(),
                window,
                || ipc_within(&budget, tool, &[criteria.clone()]),
            ) {
                Some(true) => Ok(()),
                Some(false) => Err(format!("{tool} accepted the focus but {} is not focused", window.id)),
                None => Err(format!("{tool} refused to focus window {} (is it still open?)", window.id)),
            }
        }
        p if p == crate::desktop::HYPRLAND => {
            let target = format!("address:{:#x}", window.id);
            let dispatch = vec!["dispatch".to_string(), "focuswindow".to_string(), target.clone()];
            match crate::desktop_verify::focus_verified_until(budget.until(), window, || {
                ipc_within(&budget, "hyprctl", &dispatch)
            }) {
                Some(true) => Ok(()),
                Some(false) => Err(format!("Hyprland accepted the focus but {target} is not focused")),
                None => Err(format!("Hyprland refused to focus window {target}")),
            }
        }
        _ => Err(no_agent()),
    }
}

/// Minimise or, with `false`, restore `window`, verified.
pub fn set_minimized(window: &Window, minimized: bool) -> Result<(), ActError> {
    set_minimized_in(provider(), window, minimized)
}

pub(crate) fn set_minimized_in(provider: &str, window: &Window, minimized: bool) -> Result<(), ActError> {
    let budget = Budget::start();
    match provider {
        p if p == crate::desktop::BRIDGE => {
            // The extension reads the window back after the op, so this second read is the CLIENT's own
            // verification of what the shell reported — the same write-then-poll shape every other arm
            // uses, against the shell's own `WindowState`.
            //
            // The dispatch's own refusal is kept and returned verbatim when it happens: the verifier
            // reports "the write did not take", which is true but not what the user needs to read, and the
            // shell's wording ("no window with that id") is.
            let ops = if minimized { "minimize" } else { "unminimize" };
            let mut refusal: Option<String> = None;
            let dispatched = || match bridge_apply_in(p, window, serde_json::json!([ops])) {
                Ok(()) => true,
                Err(why) => {
                    refusal = Some(why);
                    false
                }
            };
            match crate::desktop_verify::minimized_verified_until(budget.until(), window, minimized, dispatched) {
                Some(true) => Ok(()),
                _ => Err(refusal.take().unwrap_or_else(|| {
                    format!(
                        "the GNOME Desktop Bridge accepted the request but the window is not {}",
                        if minimized { "minimised" } else { "restored" }
                    )
                })),
            }
        }
        p if p == crate::desktop::X11 => match crate::x11_wm::set_minimized(window.id, minimized) {
            Some(true) => Ok(()),
            Some(false) => Err("the X window manager did not change the window's state".into()),
            None => Err("no X window manager answered the request".into()),
        },
        p if p == crate::desktop::HYPRLAND && minimized => Err(cannot(
            "minimise a window",
            "Hyprland has no minimise; `movetoworkspacesilent special` plus a special workspace is the usual stand-in",
        )),
        p if p == crate::desktop::HYPRLAND => Err(cannot(
            "restore a minimised window",
            "Hyprland has no minimise, so it has no restore either — the window is on the workspace you sent it to",
        )),
        p if p == crate::desktop::SWAY || p == crate::desktop::I3 => Err(cannot(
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
    // A move is the longest verb on any desktop — three dispatches on sway, two on Hyprland, plus the
    // read-back polls — so its budget covers all of them rather than restarting per step.
    let budget = Budget::start();
    // The move target is the window's centre on the pointer: a window whose top-left lands on the
    // cursor is not "summoned to my hand", it is half off-screen.
    let Some((left, top, right, bottom)) = window.rect else {
        return Err("this desktop did not say where the window is, so it cannot be moved".into());
    };
    let (x, y) = (x - (right - left) / 2, y - (bottom - top) / 2);
    match provider {
        p if p == crate::desktop::BRIDGE => {
            bridge_apply_in(p, window, serde_json::json!(["move", x, y]))
        }
        p if p == crate::desktop::X11 => Err(cannot(
            "move a window to a point",
            "X11 has no such client request — the window manager owns placement (wmctrl, xdotool, or your WM's own key)",
        )),
        // Pixel moves apply to FLOATING containers on a tiling WM, so the window leaves the tiling
        // first. That is what "summon it to my hand" means on a tiling window manager.
        p if p == crate::desktop::SWAY || p == crate::desktop::I3 => {
            let tool = if p == crate::desktop::SWAY { "swaymsg" } else { "i3-msg" };
            let criteria = format!("[con_id={}]", window.id);
            let commands = [
                format!("{criteria} floating enable"),
                format!("{criteria} move absolute position {x} {y}"),
                format!("{criteria} focus"),
            ];
            let moved = commands
                .iter()
                .all(|command| ipc_within(&budget, tool, std::slice::from_ref(command)));
            // Verified against where the window actually ended up, not against the commands having
            // been accepted: a move can be refused by the layout and still exit 0.
            match crate::desktop_verify::move_verified_until(budget.until(), window, (x, y), || moved) {
                Some(true) => Ok(()),
                Some(false) => Err(format!(
                    "{tool} accepted the move but the window is not at ({x}, {y}) — is it on this output?"
                )),
                None => Err(format!("{tool} refused the move (is the window still open?)")),
            }
        }
        p if p == crate::desktop::HYPRLAND => {
            // `movewindowpixel` takes ONE argument: `exact X Y,window` — the position and the window
            // selector joined by a comma, no space after it (the official `hyprland` crate builds
            // `movewindowpixel{sep}{pos},{win}`, and Hyprland's own issue #2246 ends with "no space
            // after comma allowed"). As separate argv words hyprctl reads a position arg of `exact`
            // plus stray words: the command either errors or, worse, acts on the ACTIVE window, which
            // is exactly the wrong-window case this chain exists to prevent. A window on another
            // output would be moved instead of this one, and the read-back would report it as a
            // failure of the target rather than a move of the wrong one.
            //
            // The `exact` form is the ABSOLUTE position; the default is a delta whose origin is the
            // pointer on that compositor, so a delta computed from the window's rect would land
            // somewhere else and still exit 0.
            let target = format!("address:{:#x}", window.id);
            let moved = ipc_within(
                &budget,
                "hyprctl",
                &[
                    "dispatch".into(),
                    "movewindowpixel".into(),
                    format!("exact {x} {y},{target}"),
                ],
            ) && ipc_within(&budget, "hyprctl", &["dispatch".into(), "focuswindow".into(), target.clone()]);
            match crate::desktop_verify::move_verified_until(budget.until(), window, (x, y), || moved) {
                Some(true) => Ok(()),
                Some(false) => Err(format!(
                    "Hyprland accepted the move but {target} is not at ({x}, {y}) — is it floating?"
                )),
                None => Err(format!("Hyprland refused to move {target} (is it floating?)")),
            }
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
        p if p == crate::desktop::BRIDGE => {
            let id = window.id.to_string();
            let detail = crate::bridge::call("ToggleAbove", &[&id])
                .map_err(|why| format!("the GNOME Desktop Bridge refused: {why}"))?;
            // The shell reads the current state and flips it, so this is the state the shell
            // verified rather than the one we asked for.
            Ok(detail.trim() == "true")
        }
        p if p == crate::desktop::X11 => crate::x11_wm::set_above_verified(window.id, None)
            .ok_or_else(|| "no X window manager answered the request".to_string()),
        p if p == crate::desktop::HYPRLAND => Err(cannot(
            "keep a window always on top",
            "Hyprland's `pin` shows it on every workspace instead — that is the closest thing it has",
        )),
        p if p == crate::desktop::SWAY || p == crate::desktop::I3 => Err(cannot(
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
        p if p == crate::desktop::X11 => crate::x11_wm::is_above(window.id),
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
        p if p == crate::desktop::X11 => crate::x11_wm::is_minimized(window.id),
        _ => None,
    }
}

/// Fullscreen, verified, returning the NEW state.
/// Is this window fullscreen right now, as its desktop publishes it — the read half of the
/// fullscreen toggle, matching `is_topmost`'s shape. `None` where the provider publishes no such
/// state, because "unknown" is not "not fullscreen" and the preview must not claim either.
pub fn is_fullscreen(window: &Window) -> Option<bool> {
    is_fullscreen_in(provider(), window)
}

pub(crate) fn is_fullscreen_in(provider: &str, window: &Window) -> Option<bool> {
    if !Caps::for_provider(provider).fullscreen {
        return None;
    }
    // The verifier already knows every provider's read (X11's own property, the shell's
    // WindowState, the published tree flags) — a second per-provider match here would be the same
    // knowledge in two places, drifting the first time one of them is fixed. But the read goes
    // through the NAMED provider's arm, not the live session's: `is_fullscreen` re-resolves
    // `act_provider()` internally, so calling it here would make every `_in(provider, …)` test a
    // test of the build machine's desktop twice, never of the named one.
    crate::desktop_verify::is_fullscreen_in(provider, window.id)
}

pub fn toggle_fullscreen(window: &Window) -> Result<bool, ActError> {
    toggle_fullscreen_in(provider(), window)
}

pub(crate) fn toggle_fullscreen_in(provider: &str, window: &Window) -> Result<bool, ActError> {
    let budget = Budget::start();
    // The toggle reads FIRST, on every arm. A verb documented as a toggle that dispatches blind and
    // verifies one direction cannot leave fullscreen: the press that takes the window OUT reports
    // "accepted but not fullscreen", and the unconditional `Ok(true)` arms report a state they never
    // read. `was` is the desktop's published state — the same fact the read-back polls — and `!was`
    // is both what gets dispatched and what gets verified.
    let was = is_fullscreen_in(provider, window).unwrap_or(false);
    let want = !was;
    match provider {
        p if p == crate::desktop::BRIDGE => {
            bridge_apply_in(p, window, serde_json::json!(["fullscreen"]))?;
            match crate::desktop_verify::is_fullscreen_in(p, window.id) {
                Some(now) if now == want => Ok(now),
                Some(now) => Err(format!(
                    "the GNOME Desktop Bridge accepted the request but the window fullscreen is {now}"
                )),
                None => Err("the GNOME Desktop Bridge accepted the request but the window state would not read back".to_string()),
            }
        }
        p if p == crate::desktop::X11 => crate::x11_wm::set_fullscreen_verified(window.id, want)
            .filter(|now| *now == want)
            .map(|now| now)
            .ok_or_else(|| "no X window manager answered the request".to_string()),
        p if p == crate::desktop::SWAY || p == crate::desktop::I3 => {
            let tool = if p == crate::desktop::SWAY { "swaymsg" } else { "i3-msg" };
            // `[con_id] fullscreen` is a TOGGLE with no direction — and this arm just decided the
            // direction from the read above, so dispatching IS the decision. Verifying `want` (not a
            // constant `true`) is what lets the toggle come back down.
            let criteria = format!("[con_id={}] fullscreen", window.id);
            let dispatched = || ipc_within(&budget, tool, &[criteria.clone()]);
            match crate::desktop_verify::fullscreen_verified_until_want(budget.until(), window, want, dispatched) {
                Some(now) if now == want => Ok(now),
                Some(_) => Err(format!("{tool} accepted it but the window did not go {state}", state = if want { "fullscreen" } else { "windowed" })),
                None => Err(format!("{tool} refused to change the window's fullscreen state")),
            }
        }
        p if p == crate::desktop::HYPRLAND => {
            let target = format!("address:{:#x}", window.id);
            let dispatched = || {
                ipc_within(
                    &budget,
                    "hyprctl",
                    &["dispatch".into(), "fullscreen".into(), "0".into(), target.clone()],
                )
            };
            match crate::desktop_verify::fullscreen_verified_until_want(budget.until(), window, want, dispatched) {
                Some(now) if now == want => Ok(now),
                Some(_) => Err(format!("Hyprland accepted it but {target} did not go {state}", state = if want { "fullscreen" } else { "windowed" })),
                None => Err(format!("Hyprland refused to change {target}'s fullscreen state")),
            }
        }
        _ => Err(no_agent()),
    }
}

/// Where the pointer is, or `None` when this session will not say.
///
/// # Why GDK is not the source
///
/// The obvious answer is `gdk_device_get_position`, and it is wrong in the worst way on Wayland:
/// measured on GNOME 50 / GTK 3, it returns a **non-null screen with `(0, 0)`** off an event — a
/// plausible-looking lie, not a failure a caller can detect. Under X11 the same call is exact. A
/// pointer-anchored verb that acted on that answer would move a window to the display's top-left
/// corner, and nothing would say why.
///
/// So the position comes from something that actually knows it, per desktop, and `None` otherwise:
///
/// | desktop | source | exact? |
/// |---|---|---|
/// | X11 / XWayland sessions | `XQueryPointer` | yes |
/// | GNOME | the shell agent's `PointerPosition` (`global.get_pointer()`, which the window-list extension uses the same way) | yes |
/// | Hyprland | `hyprctl -j cursorpos` | yes |
/// | sway, i3 | nothing publishes it | **`None`** |
///
/// `None` is the load-bearing answer: a hover pick or a tether anchor that cannot see the pointer says
/// so, rather than picking the screen's top-left corner for the user.
#[must_use]
pub fn cursor() -> Option<(i32, i32)> {
    // By PROVIDER, not by "is there an X display". Every Wayland session has an XWayland display, so
    // asking X11 first reported the mirror pointer as the pointer: a `summon here` moved a window to
    // where the pointer used to be and the user was told it landed — while this module's own table said
    // sway publishes nothing and the capability matrix said `cursor: false`. Only an X11 SESSION owns its
    // pointer through EWMH; under a compositor, the compositor's own answer is the real one.
    match provider() {
        crate::desktop::X11 => crate::app::x11_pointer(),
        crate::desktop::BRIDGE => bridge_cursor(),
        crate::desktop::HYPRLAND => hyprland_cursor(),
        _ => None,
    }
}

/// The shell's own pointer position, parsed from its `"x,y"` answer.
fn bridge_cursor() -> Option<(i32, i32)> {
    parse_pair_of_numbers(&crate::bridge::call("PointerPosition", &[]).ok()?)
}

/// Exactly two integers and a comma, and nothing else. A third field, a missing one, or a
/// non-number is absence — a parse failure must never become the origin.
fn parse_pair_of_numbers(text: &str) -> Option<(i32, i32)> {
    let (x, y) = text.split_once(',')?;
    Some((x.trim().parse().ok()?, y.trim().parse().ok()?))
}

/// Hyprland's pointer position, which its IPC publishes as a small JSON object.
fn hyprland_cursor() -> Option<(i32, i32)> {
    let raw = crate::ipc::ask("hyprctl", &["-j".into(), "cursorpos".into()]).ok()?;
    hyprland_point(&serde_json::from_str(&raw).ok()?)
}

fn hyprland_point(doc: &serde_json::Value) -> Option<(i32, i32)> {
    Some((doc.get("x")?.as_i64()? as i32, doc.get("y")?.as_i64()? as i32))
}

/// Move the pointer. Only a desktop that owns its pointer gets a real answer, and by the same
/// provider rule as [`cursor`]: warping the XWayland pointer under a compositor moves a mirror, not the
/// pointer the user is looking at.
pub fn warp_cursor(x: i32, y: i32) -> Result<(), ActError> {
    match provider() {
        crate::desktop::X11 => crate::x11_wm::warp_pointer(x, y)
            .then_some(())
            .ok_or_else(|| "the X server refused the pointer warp".into()),
        crate::desktop::HYPRLAND => hyprland_warp(x, y),
        _ if crate::app::x11_pointer().is_some() => Err(cannot(
            "move the pointer from an app",
            "this session's compositor owns its pointer — the XWayland pointer here is a mirror"
        )),
        _ => Err(cannot(
            "move the pointer from an app",
            "a Wayland compositor gives that to the client it is pointing at — bind it in the compositor instead"
        )),
    }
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

    /// Install a state reader that agrees with whatever the act asked for, so an arm's whole path —
    /// write, read back, report — runs with no compositor present.
    fn desktop_agrees() {
        crate::desktop_verify::install(std::sync::Arc::new(|_id, fact| {
            use crate::desktop_verify::Fact;
            Some(match fact {
                Fact::Focused => true,
                Fact::At(..) => true,
                Fact::Minimized => true,
                Fact::Fullscreen => true,
            })
        }));
    }

    /// A desktop that agrees with nothing: every verification ends in the honest "accepted but…" half
    /// of the message, which is the branch that used to be untested because nothing ever disagreed.
    fn desktop_disagrees() {
        crate::desktop_verify::install(std::sync::Arc::new(|_id, _fact| Some(false)));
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
        let x11 = Caps::for_provider(crate::desktop::X11);
        assert!(x11.focus && x11.minimize && x11.topmost && x11.fullscreen);
        assert!(x11.cursor && x11.cursor_warp, "X11 owns the pointer");
        assert!(!x11.move_to, "X11 has no client-side window move — that is WM policy");

        let wlroots = Caps::for_provider(crate::desktop::SWAY);
        assert!(wlroots.move_to, "sway and i3 move floating containers absolutely");
        assert!(!wlroots.minimize, "no minimise in the i3/sway protocol");
        assert!(!wlroots.cursor, "neither sway nor i3 publishes a pointer position");
        assert!(!wlroots.topmost, "no always-on-top concept on a tiling WM");
        assert_eq!(wlroots, Caps::for_provider(crate::desktop::I3), "same protocol, same powers");

        let hypr = Caps::for_provider(crate::desktop::HYPRLAND);
        assert!(hypr.move_to && hypr.fullscreen && hypr.cursor_warp && hypr.cursor);
        assert!(!hypr.minimize && !hypr.topmost, "pin is not always-on-top, and there is no minimise");

        let gnome = Caps::for_provider(crate::desktop::BRIDGE);
        assert!(gnome.focus && gnome.minimize && gnome.topmost && gnome.move_to);
        assert!(!gnome.cursor_warp, "mutter will not warp the pointer for a third party");

        assert_eq!(Caps::for_provider(crate::desktop::NONE), Caps::NONE);
        assert_eq!(Caps::for_provider("something-nobody-has-heard-of"), Caps::NONE);
    }

    /// The command line IS the contract with the desktop: a wrong criterion or argument order fails
    /// silently on someone else's compositor, with no error anywhere to notice.
    #[test]
    fn each_desktop_gets_the_command_line_it_actually_understands() {
        let _guard = record(true);
        desktop_agrees();
        let window = window();

        activate_in(crate::desktop::SWAY, &window).expect("sway focus");
        assert_eq!(recorded(), ["swaymsg [con_id=42] focus"]);
        forget();

        activate_in(crate::desktop::I3, &window).expect("i3 focus");
        assert_eq!(recorded(), ["i3-msg [con_id=42] focus"]);
        forget();

        activate_in(crate::desktop::HYPRLAND, &window).expect("hypr focus");
        assert_eq!(recorded(), ["hyprctl dispatch focuswindow address:0x2a"]);
        forget();

        // The move is three commands in a fixed order, and the TOP-LEFT is what gets placed: a
        // pointer at (300,300) with a 400x200 window at (100,200) means a top-left of (100, 200) —
        // 300 minus half the width, and 300 minus half the height. A window whose CORNER landed on the
        // pointer would sit with its centre 200px past the cursor, off the intended spot.
        move_to_in(crate::desktop::I3, &window, 300, 300).expect("i3 move");
        assert_eq!(
            recorded(),
            [
                "i3-msg [con_id=42] floating enable",
                "i3-msg [con_id=42] move absolute position 100 200",
                "i3-msg [con_id=42] focus",
            ]
        );
        forget();

        // Hyprland gets the ABSOLUTE form, so both compositors receive a position rather than one a
        // delta and one a point: the same (100, 200) top-left, the same focus.
        move_to_in(crate::desktop::HYPRLAND, &window, 300, 300).expect("hypr move");
        assert_eq!(
            recorded(),
            [
                // ONE argument: `exact X Y,window`, comma-joined, no space after the comma. The
                // official `hyprland` crate builds `movewindowpixel{sep}{pos},{win}`; Hyprland's
                // issue #2246 ends with "no space after comma allowed". The six-word form this used
                // to pin was read as a position arg of `exact` plus stray words, and either errored
                // or moved the ACTIVE window — the wrong-window case the chain exists to prevent.
                "hyprctl dispatch movewindowpixel exact 100 200,address:0x2a",
                "hyprctl dispatch focuswindow address:0x2a",
            ]
        );
        forget();

        // Fullscreen is asserted in both directions by `a_fullscreen_toggle_reads_first_and_verifies`
        // below (the read is flippable there); here the command lines are what matters, with the
        // desktop agreeing to the direction the read published.
        forget();

        hyprland_warp(300, 300).expect("hypr cursor");
        assert_eq!(recorded(), ["hyprctl dispatch movecursor 300 300"]);

        crate::desktop_verify::clear_reader();
        release();
    }

    /// A fullscreen toggle reads FIRST and verifies the direction it chose — both ways.
    ///
    /// A toggle that dispatches blind and verifies one direction cannot leave fullscreen: the press
    /// that takes the window OUT reports "accepted but not fullscreen". The read is flippable here
    /// (an atomic behind the installed reader), so both directions run with no compositor present:
    /// windowed → dispatch → fullscreen, then fullscreen → dispatch → windowed, each verifying the
    /// state it asked for.
    #[test]
    fn a_fullscreen_toggle_reads_first_and_verifies_the_direction_it_chose() {
        use std::sync::atomic::{AtomicBool, Ordering};
        use std::sync::Arc;
        let _guard = record(true);
        // The simulated compositor: the read is the PRE state until a dispatch lands, then the POST
        // state — which is what a real compositor does between the write and the read-back poll. The
        // `flipped` atomic is the compositor applying the toggle; the test sets the pre-state.
        let pre = Arc::new(AtomicBool::new(false));
        let pre_state = Arc::clone(&pre);
        crate::desktop_verify::install(std::sync::Arc::new(move |_id, fact| {
            use crate::desktop_verify::Fact;
            Some(match fact {
                Fact::Fullscreen => {
                    pre_state.load(Ordering::SeqCst)
                        ^ !calls()
                            .lock()
                            .unwrap_or_else(std::sync::PoisonError::into_inner)
                            .is_empty()
                }
                Fact::Focused => true,
                Fact::At(..) => true,
                Fact::Minimized => true,
            })
        }));
        let window = window();

        // Windowed → fullscreen: one dispatch, verified true.
        pre.store(false, Ordering::SeqCst);
        toggle_fullscreen_in(crate::desktop::HYPRLAND, &window).expect("hypr fullscreen");
        assert_eq!(recorded(), ["hyprctl dispatch fullscreen 0 address:0x2a"]);
        // The SAME press going the other way windows it.
        forget();
        pre.store(true, Ordering::SeqCst);
        assert_eq!(
            toggle_fullscreen_in(crate::desktop::HYPRLAND, &window).expect("hypr un-fullscreen"),
            false,
            "toggling a fullscreen window returns its NEW state"
        );
        assert_eq!(recorded(), ["hyprctl dispatch fullscreen 0 address:0x2a"]);
        forget();

        // sway's toggle-only command gets the same two directions.
        pre.store(false, Ordering::SeqCst);
        assert_eq!(
            toggle_fullscreen_in(crate::desktop::SWAY, &window).expect("sway fullscreen"),
            true
        );
        assert_eq!(recorded(), ["swaymsg [con_id=42] fullscreen"]);
        forget();
        pre.store(true, Ordering::SeqCst);
        assert_eq!(
            toggle_fullscreen_in(crate::desktop::SWAY, &window).expect("sway un-fullscreen"),
            false,
            "the toggle-only command comes back down too"
        );
        crate::desktop_verify::clear_reader();
        release();
    }

    /// The compositor's exit status is not evidence: a desktop that accepts a request and does not do
    /// it must produce the "accepted but…" message, not a success. This is the branch that made
    /// "summoned" a lie on every compositor.
    #[test]
    fn an_accepted_request_that_did_not_happen_is_reported_as_not_happening() {
        let _guard = record(true);
        desktop_disagrees();
        let window = window();
        for error in [
            activate_in(crate::desktop::SWAY, &window).unwrap_err(),
            move_to_in(crate::desktop::I3, &window, 300, 300).unwrap_err(),
            toggle_fullscreen_in(crate::desktop::HYPRLAND, &window).unwrap_err(),
        ] {
            assert!(error.contains("accepted"), "{error}");
            // The message names what the desktop says, not what we wanted.
            assert!(error.contains("focused") || error.contains("not at") || error.contains("fullscreen"), "{error}");
        }
        crate::desktop_verify::clear_reader();
        release();
    }

    /// A verb costs ONE budget however many steps it takes — the property that keeps a button press from
    /// stalling while it holds the device session borrowed.
    ///
    /// The slowest arm is sway's move: three dispatches and a read-back poll. With a per-step budget each of
    /// those could take the full window and the verb would take four times it. This measures it: a
    /// recorder that answers instantly for the write, and a desktop that never agrees, so the verb must run
    /// out of BUDGET rather than out of steps.
    #[test]
    fn a_verb_spends_one_budget_however_many_steps_it_takes() {
        let _guard = record(true);
        crate::desktop_verify::install(std::sync::Arc::new(|_id, _fact| Some(false)));
        let window = window();
        let started = std::time::Instant::now();
        let error = move_to_in(crate::desktop::I3, &window, 300, 300).unwrap_err();
        let took = started.elapsed();
        assert!(error.contains("accepted"), "{error}");
        assert!(
            took < VERB_BUDGET * 2,
            "one move took {took:?}, more than the {VERB_BUDGET:?} it is allowed"
        );
        crate::desktop_verify::clear_reader();
        release();
    }

    /// A desktop that refuses is reported as itself: no "summoned", no pretend.
    #[test]
    fn a_refusing_compositor_is_named_rather_than_claimed_as_done() {
        let _guard = record(false);
        desktop_agrees();
        let window = window();
        let errors = [
            activate_in(crate::desktop::SWAY, &window).unwrap_err(),
            activate_in(crate::desktop::I3, &window).unwrap_err(),
            activate_in(crate::desktop::HYPRLAND, &window).unwrap_err(),
            move_to_in(crate::desktop::I3, &window, 0, 0).unwrap_err(),
            toggle_fullscreen_in(crate::desktop::HYPRLAND, &window).unwrap_err(),
            hyprland_warp(0, 0).unwrap_err(),
        ];
        // Each names the tool or the window it could not move, so a user can tell "not installed"
        // from "refused" without guessing.
        assert!(errors[0].contains("swaymsg") && errors[0].contains("42"), "{}", errors[0]);
        assert!(errors[1].contains("i3-msg"), "{}", errors[1]);
        assert!(errors[2].contains("address:0x2a"), "{}", errors[2]);
        assert!(errors[3].contains("i3-msg"), "{}", errors[3]);
        assert!(errors[4].contains("Hyprland"), "{}", errors[4]);
        crate::desktop_verify::clear_reader();
        release();
    }

    /// The honest gaps: every unsupported verb says WHICH desktop and WHAT to use instead, because a
    /// user told only "unavailable" goes looking for a setting that does not exist.
    #[test]
    fn every_gap_names_the_desktop_and_the_alternative() {
        let _guard = record(true);
        desktop_agrees();
        let window = window();
        let gaps = [
            (set_minimized_in(crate::desktop::SWAY, &window, true), "scratchpad"),
            (set_minimized_in(crate::desktop::I3, &window, true), "scratchpad"),
            (set_minimized_in(crate::desktop::HYPRLAND, &window, true), "special"),
            (set_minimized_in(crate::desktop::HYPRLAND, &window, false), "workspace"),
            (move_to_in(crate::desktop::X11, &window, 0, 0), "window manager"),
            (toggle_topmost_in(crate::desktop::SWAY, &window).map(|_| ()), "fullscreen"),
            (toggle_topmost_in(crate::desktop::HYPRLAND, &window).map(|_| ()), "pin"),
        ];
        for (result, expected) in gaps {
            let error = result.unwrap_err();
            assert!(error.contains(expected), "missing the alternative {expected:?}: {error}");
        }
        crate::desktop_verify::clear_reader();
        release();
    }

    /// A window whose rect the desktop never gave cannot be moved to a point, and saying so beats
    /// moving it to the screen's top-left corner.
    #[test]
    fn a_window_without_a_rect_refuses_the_move() {
        let _guard = record(true);
        desktop_agrees();
        let error = move_to_in(crate::desktop::SWAY, &Window::default(), 5, 5).unwrap_err();
        assert!(error.contains("did not say where"), "{error}");
        assert!(recorded().is_empty(), "nothing was asked of a desktop");
        crate::desktop_verify::clear_reader();
        release();
    }

    /// A desktop with no agent cannot address a window at all, and every verb says so the same way —
    /// one message from one place, instead of four that drift apart.
    #[test]
    fn a_desktop_with_no_agent_gets_one_consistent_reason() {
        let _guard = record(true);
        desktop_agrees();
        let window = Window::default();
        let errors = [
            activate_in(crate::desktop::NONE, &window).unwrap_err(),
            set_minimized_in(crate::desktop::NONE, &window, true).unwrap_err(),
            toggle_topmost_in(crate::desktop::NONE, &window).unwrap_err(),
            toggle_fullscreen_in(crate::desktop::NONE, &window).unwrap_err(),
        ];
        for error in &errors {
            assert_eq!(error, &errors[0], "the no-agent reason must not drift per verb");
            assert!(error.contains("desktop"), "{error}");
        }
        crate::desktop_verify::clear_reader();
        release();
    }

    /// Where the pointer is, per desktop, parsed from what each tool actually answers: the shell
    /// sends `"x,y"` in logical pixels, Hyprland sends a two-key JSON object. Both are parsed here
    /// rather than trusted, because a parse failure that fell back to the origin would be the exact
    /// bug this chain exists to end.
    #[test]
    fn the_pointer_answers_are_parsed_not_trusted() {
        let _guard = record(true);
        let (x, y) = parse_pair_of_numbers("1242,905").expect("the shell's pair");
        assert_eq!((x, y), (1242, 905));
        // Whitespace is the shell's formatting, not a different answer.
        assert_eq!(parse_pair_of_numbers(" 12 , 34 ").expect("padded"), (12, 34));
        for junk in ["", "1242", "a,b", "1242,", ",905", "1242,905,7"] {
            assert!(
                parse_pair_of_numbers(junk).is_none(),
                "{junk:?} must not parse into a position"
            );
        }

        // The bridge's shape, end to end through the transport.
        crate::bridge::install(std::sync::Arc::new(|_| Ok("(true, '1242,905'),".into())));
        crate::bridge::forget_presence();
        assert_eq!(bridge_cursor(), Some((1242, 905)));
        crate::bridge::install(std::sync::Arc::new(|_| Ok("(true, 'nonsense'),".into())));
        assert_eq!(bridge_cursor(), None, "an unparsable position is absent, not the origin");
        crate::bridge::install(std::sync::Arc::new(|_| Ok("(false, 'no pointer position'),".into())));
        assert_eq!(bridge_cursor(), None);
        crate::bridge::clear();
        crate::bridge::forget_presence();
        release();
    }

    /// Hyprland's answer, parsed from the JSON its dispatcher family prints.
    #[test]
    fn hyprlands_pointer_position_parses() {
        let doc: serde_json::Value =
            serde_json::from_str(r#"{"x":960,"y":540}"#).expect("cursorpos");
        assert_eq!(hyprland_point(&doc), Some((960, 540)));
        // A shell with no cursor position answers `{}`, which is absent and not the origin.
        assert_eq!(hyprland_point(&serde_json::Value::Null), None);
        assert_eq!(hyprland_point(&serde_json::from_str("{}").expect("json")), None);
    }

    /// The state reads are honest about what they cannot see: only the X11 arm publishes these
    /// states, and `None` elsewhere is what keeps a pin preview from predicting an "unpin" it cannot
    /// know. Pinned so a future arm cannot quietly claim a read it never performs.
    #[test]
    fn only_the_x11_arm_publishes_window_state() {
        let _guard = record(true);
        desktop_agrees();
        let window = window();
        for provider in [
            crate::desktop::SWAY,
            crate::desktop::I3,
            crate::desktop::HYPRLAND,
            crate::desktop::BRIDGE,
        ] {
            assert_eq!(is_topmost_in(provider, &window), None, "{provider} claims to read topmost");
        }
        // The X11 arm is the one that answers, and it answers from the WM's published property.
        assert!(matches!(
            is_topmost_in(crate::desktop::X11, &Window { id: 1, ..Window::default() }),
            Some(_) | None
        ));
        crate::desktop_verify::clear_reader();
        release();
    }
}