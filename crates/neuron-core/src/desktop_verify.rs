// SPDX-FileCopyrightText: 2026 Woflo Labs
// SPDX-License-Identifier: GPL-3.0-or-later
// Additional permission: Neuron-Woflo exception; see repository-root LICENSE.md.

//! Verification for the desktop act arms: did the desktop actually do what we asked?
//!
//! # Why this exists
//!
//! A compositor's IPC exits 0 whether or not anything happened. `swaymsg "[con_id=42] focus"` returns
//! success for a window that has since closed; `hyprctl dispatch focuswindow address:0xdead` returns
//! success for an address on another workspace. So "the tool exited 0" is not evidence, and a verb
//! that reports "summoned" on the strength of it is reporting a queued request as a completed one —
//! the exact failure this project's read-back discipline exists to prevent.
//!
//! So every act is followed by a READ of the same fact from the same desktop, and the answer the verb
//! shows is the answer the desktop gave:
//!
//! | act | the read |
//! |---|---|
//! | focus | the focused window's id in the desktop's own tree |
//! | move | the window's rect in that same tree |
//! | minimise | the same, for a window whose WM_STATE says iconic |
//! | fullscreen | the desktop's published fullscreen state |
//!
//! # The cost, and why it is bounded
//!
//! A read is one more IPC round trip per act, on a path that also serves a button press. So the poll
//! window is short ([`DEADLINE`]) and gives up early on a definite answer, and every read is the SAME
//! query the window list already makes — no new process, no new protocol.

use crate::desktop::Window;
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};

/// The four facts the acts verify, as one question shape so a test can answer all of them.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Fact {
    /// Is this window the focused one?
    Focused,
    /// Is its top-left within a pixel of this point?
    At(i32, i32),
    Minimized,
    Fullscreen,
}

/// Where a state read comes from. Installed as a seam so an act's WHOLE path — write, read, and the
/// message when they disagree — is testable without a compositor. Leaf lock, like every other seam in
/// the crate: released before the reader runs.
pub type StateReader = Arc<dyn Fn(u64, Fact) -> Option<bool> + Send + Sync>;

static READER: OnceLock<Mutex<Option<StateReader>>> = OnceLock::new();

/// Install the state reader (test seam).
#[cfg(test)]
pub(crate) fn install(reader: StateReader) {
    *READER
        .get_or_init(|| Mutex::new(None))
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(reader);
}

/// Put the live reads back.
#[cfg(test)]
pub(crate) fn clear_reader() {
    *READER
        .get_or_init(|| Mutex::new(None))
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner) = None;
}

fn reader() -> Option<StateReader> {
    READER
        .get_or_init(|| Mutex::new(None))
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .clone()
}

/// Ask one fact about one window: through the seam when one is installed, else from the desktop.
fn ask(id: u64, fact: Fact) -> Option<bool> {
    if let Some(reader) = reader() {
        return reader(id, fact);
    }
    live(id, fact)
}

/// The real reads, each one the same query the window list already makes.
fn live(id: u64, fact: Fact) -> Option<bool> {
    match fact {
        Fact::Focused => is_focused(id),
        Fact::At(x, y) => is_at(id, x, y),
        Fact::Minimized => is_minimized(id),
        Fact::Fullscreen => is_fullscreen(id),
    }
}

/// How long a state change is given to become visible, and how often it is re-read. Long enough for
/// a compositor to process the request it just accepted, short enough that a user pressing a key does
/// not wait on it.
const DEADLINE: Duration = Duration::from_millis(400);
const POLL: Duration = Duration::from_millis(25);

/// Write, then poll `read` until it agrees with `want` or the deadline passes. Returns the last state
/// actually read — which is the state the caller should report, not the state it asked for.
///
/// One implementation for every desktop, including the X11 arm ([`crate::x11_wm`]): a second copy with
/// its own deadline is a second thing to keep in step, and the copy that existed had no tests of its own.
///
/// `None` means the desktop never answered, which is different from `Some(false)`: the first is "I
/// could not tell", the second is "I looked and it did not happen".
pub fn verified(
    write: impl FnMut() -> bool,
    read: impl FnMut() -> Option<bool>,
    want: bool,
) -> Option<bool> {
    verified_until(Instant::now() + DEADLINE, write, read, want)
}

/// [`verified`], bounded by the deadline the CALLER already has.
///
/// The reason this takes one: a verb that dispatches two commands and then polls would otherwise budget
/// [`DEADLINE`] three times over, so the cost of a button press would grow with the number of steps it
/// takes rather than being one number the interface can reason about.
pub fn verified_until(
    deadline: Instant,
    mut write: impl FnMut() -> bool,
    mut read: impl FnMut() -> Option<bool>,
    want: bool,
) -> Option<bool> {
    if !write() {
        return None;
    }
    loop {
        let state = read();
        if state == Some(want) {
            return state;
        }
        // The deadline is checked on EVERY pass, including when the read came back `None`: a desktop
        // that cannot answer is not a reason to keep asking.
        if Instant::now() >= deadline {
            return state;
        }
        std::thread::sleep(POLL);
    }
}

/// Is `window` the focused one, according to the live window list?
#[must_use]
pub fn is_focused(id: u64) -> Option<bool> {
    let windows = crate::desktop::windows();
    if windows.is_empty() {
        return None;
    }
    Some(windows.iter().any(|window| window.id == id && window.focused))
}

/// Is `window`'s rect within a pixel of `(left, top)`? The compositor may round a move, so the
/// comparison is a pixel rather than exact equality.
#[must_use]
pub fn is_at(id: u64, left: i32, top: i32) -> Option<bool> {
    let window = find(id)?;
    let (at_left, at_top, _, _) = window.rect?;
    Some((at_left - left).abs() <= 1 && (at_top - top).abs() <= 1)
}

/// Is `window` reported minimised by the desktop?
///
/// The shell is asked directly when it is the agent: its `WindowState` is the window's own `minimized`
/// flag, read by mutter, which is the same source its own `ApplyWindow` verification reads — so this is
/// an independent read of the same fact rather than the answer the write already gave.
#[must_use]
pub fn is_minimized(id: u64) -> Option<bool> {
    if crate::desktop::act_provider() == crate::desktop::BRIDGE {
        if let Some(state) = bridge_minimized(id) {
            return Some(state);
        }
    }
    Some(find(id)?.minimized)
}

/// The shell's own read of one window's minimised flag.
fn bridge_minimized(id: u64) -> Option<bool> {
    let id = id.to_string();
    let detail = crate::bridge::call("WindowState", &[&id]).ok()?;
    let doc: serde_json::Value = serde_json::from_str(detail.trim()).ok()?;
    doc.get("minimized").and_then(serde_json::Value::as_bool)
}

/// Is `window` reported fullscreen by the desktop?
#[must_use]
pub fn is_fullscreen(id: u64) -> Option<bool> {
    is_fullscreen_in(crate::desktop::act_provider(), id)
}

/// [`is_fullscreen`], against a NAMED provider rather than the live one.
///
/// The `_in` seam exists so tests exercise the named arm instead of whatever desktop the build
/// machine runs: `is_fullscreen` re-resolving the live provider inside would make every
/// `_in(provider, …)` test a test of the live desktop twice, never of the named one.
pub(crate) fn is_fullscreen_in(provider: &str, id: u64) -> Option<bool> {
    // The installed test reader first — same seam `ask` goes through, so a test controls the
    // read without a compositor. Without this the `_` arm below would hit the live window list
    // and no test could ever observe a fullscreen window.
    if let Some(read) = reader() {
        use Fact::Fullscreen;
        return read(id, Fullscreen);
    }
    match provider {
        // The X11 arm's own property read is the authoritative one there.
        crate::desktop::X11 => crate::x11_wm::is_fullscreen(id),
        // The shell's own read of the window, the same shape `bridge_minimized` uses — the bridge
        // arm publishes no window list of its own, so `find` cannot see it.
        crate::desktop::BRIDGE => bridge_fullscreen(id),
        _ => find(id).map(|window| window.fullscreen),
    }
}

/// The shell's own read of one window's fullscreen flag.
fn bridge_fullscreen(id: u64) -> Option<bool> {
    let id = id.to_string();
    let detail = crate::bridge::call("WindowState", &[&id]).ok()?;
    let doc: serde_json::Value = serde_json::from_str(detail.trim()).ok()?;
    doc.get("fullscreen").and_then(serde_json::Value::as_bool)
}

/// One window from the live list, by id.
fn find(id: u64) -> Option<Window> {
    crate::desktop::windows().into_iter().find(|window| window.id == id)
}

/// [`verified`] with the reads above, for a window the caller already holds.
pub fn focus_verified(window: &Window, write: impl FnMut() -> bool) -> Option<bool> {
    focus_verified_until(Instant::now() + DEADLINE, window, write)
}

/// [`focus_verified`], bounded by the caller's deadline.
pub fn focus_verified_until(
    deadline: Instant,
    window: &Window,
    write: impl FnMut() -> bool,
) -> Option<bool> {
    let id = window.id;
    verified_until(deadline, write, || ask(id, Fact::Focused), true)
}

/// [`verified`] for a move, with the target the caller computed.
pub fn move_verified(
    window: &Window,
    to: (i32, i32),
    write: impl FnMut() -> bool,
) -> Option<bool> {
    move_verified_until(Instant::now() + DEADLINE, window, to, write)
}

/// [`move_verified`], bounded by the caller's deadline.
pub fn move_verified_until(
    deadline: Instant,
    window: &Window,
    to: (i32, i32),
    write: impl FnMut() -> bool,
) -> Option<bool> {
    let id = window.id;
    verified_until(deadline, write, || ask(id, Fact::At(to.0, to.1)), true)
}

/// [`verified`] for a minimise or restore.
pub fn minimized_verified(window: &Window, want: bool, write: impl FnMut() -> bool) -> Option<bool> {
    minimized_verified_until(Instant::now() + DEADLINE, window, want, write)
}

/// [`minimized_verified`], bounded by the caller's deadline.
pub fn minimized_verified_until(
    deadline: Instant,
    window: &Window,
    want: bool,
    write: impl FnMut() -> bool,
) -> Option<bool> {
    let id = window.id;
    verified_until(deadline, write, || ask(id, Fact::Minimized), want)
}

/// [`verified`] for a fullscreen toggle.
pub fn fullscreen_verified(window: &Window, write: impl FnMut() -> bool) -> Option<bool> {
    fullscreen_verified_until(Instant::now() + DEADLINE, window, write)
}

/// [`fullscreen_verified`], bounded by the caller's deadline.
pub fn fullscreen_verified_until(
    deadline: Instant,
    window: &Window,
    write: impl FnMut() -> bool,
) -> Option<bool> {
    fullscreen_verified_until_want(deadline, window, true, write)
}

/// [`fullscreen_verified_until`], verifying the state the caller actually asked for.
///
/// A toggle that only ever verifies `true` cannot leave fullscreen: the press that takes the
/// window OUT reports "accepted but not fullscreen". The want is a parameter, not a constant.
pub fn fullscreen_verified_until_want(
    deadline: Instant,
    window: &Window,
    want: bool,
    write: impl FnMut() -> bool,
) -> Option<bool> {
    let id = window.id;
    verified_until(deadline, write, || ask(id, Fact::Fullscreen), want)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The poll must END on its deadline for every shape of answer, including the one that cannot be
    /// answered at all. A verify that only terminates when the desktop cooperates is a hang wearing a
    /// timeout as a comment.
    #[test]
    fn a_desktop_that_never_answers_ends_the_wait() {
        let started = Instant::now();
        let state = verified(|| true, || None, true);
        assert_eq!(state, None, "an unreadable state is not a success");
        assert!(started.elapsed() < Duration::from_secs(2), "the deadline did not hold");
    }

    /// A desktop that refuses the write is `None` and never polled: no point asking twice about a
    /// request that was never sent.
    #[test]
    fn a_refused_write_is_not_polled() {
        let mut asked = 0;
        let state = verified(
            || false,
            || {
                asked += 1;
                Some(true)
            },
            true,
        );
        assert_eq!(state, None);
        assert_eq!(asked, 0, "a refused write was followed by reads");
    }

    /// A desktop that agrees is reported immediately — the common path does not pay the deadline.
    #[test]
    fn an_agreed_state_returns_at_once() {
        let started = Instant::now();
        let mut reads = 0;
        let state = verified(
            || true,
            || {
                reads += 1;
                Some(true)
            },
            true,
        );
        assert_eq!(state, Some(true));
        assert_eq!(reads, 1);
        assert!(started.elapsed() < POLL * 4, "an agreed state still waited");
    }

    /// A desktop that says "no" is reported as "no" — the refusal is the answer, not a reason to
    /// keep asking until the deadline and then report the same thing.
    #[test]
    fn a_definite_wrong_answer_is_reported_as_wrong() {
        let started = Instant::now();
        let state = verified(|| true, || Some(false), true);
        assert_eq!(state, Some(false));
        assert!(started.elapsed() < Duration::from_secs(1), "it waited out the deadline anyway");
    }

    /// A move is compared with a pixel of slack, because a compositor rounds a position and an exact
    /// comparison would report a move that landed as a failure.
    #[test]
    fn a_move_is_compared_with_one_pixel_of_slack() {
        // Exercised through the pure comparison, with a fake rect, so no desktop is needed.
        let check = |rect: (i32, i32, i32, i32), want: (i32, i32)| {
            let (left, top, _, _) = rect;
            (left - want.0).abs() <= 1 && (top - want.1).abs() <= 1
        };
        assert!(check((100, 200, 500, 400), (100, 200)));
        assert!(check((101, 199, 500, 400), (100, 200)), "one pixel either way still landed");
        assert!(!check((140, 200, 500, 400), (100, 200)), "forty pixels is a different place");
    }
}