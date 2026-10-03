// SPDX-FileCopyrightText: 2026 Woflo Labs
// SPDX-License-Identifier: GPL-3.0-or-later
// Additional permission: Neuron-Woflo exception; see repository-root LICENSE.md.

//! The pointer position this session last showed a GTK client, process-wide.
//!
//! # Why this exists
//!
//! A Wayland compositor tells a client about pointer motion only on that client's own surfaces —
//! there is no "where is the pointer" request, by design. So a third-party overlay that wants to
//! know where the cursor is has exactly one honest source: what its own toolkit last saw, plus the
//! other GTK clients on the display feeding the same slot.
//!
//! That is why this is a shared slot and not a field on the overlay: neuron's overlay is not the only
//! GTK client on a user's session, and every one of them receives pointer motion the compositor would
//! otherwise keep to itself.
//!
//! # What it is NOT
//!
//! It is not a position oracle. When nothing has moved the pointer since this process started, the
//! answer is `None` — not `(0, 0)`, which is a real place a pointer can be and would make a hover
//! pick act on the top-left corner of the screen. A pointer sitting still over a native game produces
//! no motion at all, and that staleness is inherent: the honest consequence is that a pointer-anchored
//! verb on a non-GTK fullscreen client cannot resolve, and says so.
//!
//! The X11 arms do not use this: `XQueryPointer` is exact, and an exact answer always wins.

use std::sync::{Mutex, OnceLock};
use std::time::Instant;

/// One observation: where, and when we were told. The timestamp is not for staleness heuristics —
/// it exists so a diagnostic can say how old an answer is, which is the difference between "the
/// pointer is here" and "the pointer was here eleven minutes ago, in the lock screen".
#[derive(Clone, Copy)]
struct Seen {
    at: (i32, i32),
    when: Instant,
}

static LAST: OnceLock<Mutex<Option<Seen>>> = OnceLock::new();

fn slot() -> &'static Mutex<Option<Seen>> {
    LAST.get_or_init(|| Mutex::new(None))
}

/// Record a pointer position. Cheap enough to call on every motion event, and deliberately not
/// arm-gated: observing where a pointer is is not synthesising input.
pub fn note(x: i32, y: i32) {
    *slot().lock().unwrap_or_else(std::sync::PoisonError::into_inner) =
        Some(Seen { at: (x, y), when: Instant::now() });
}

/// The last position any GTK client on this display reported, or `None` if none has.
#[must_use]
pub fn last() -> Option<(i32, i32)> {
    slot().lock().ok().and_then(|guard| guard.map(|seen| seen.at))
}

/// [`last`] plus how long ago it was reported, for a diagnostic that wants to be honest about age.
#[must_use]
pub fn last_with_age() -> Option<((i32, i32), std::time::Duration)> {
    slot()
        .lock()
        .ok()
        .and_then(|guard| guard.map(|seen| (seen.at, seen.when.elapsed())))
}

/// Forget the last position. For a diagnostic that must not inherit an answer from before.
pub fn clear() {
    *slot().lock().unwrap_or_else(std::sync::PoisonError::into_inner) = None;
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The slot is process-wide, so these tests take the suite's standard lock discipline.
    static LOCK: Mutex<()> = Mutex::new(());

    /// The whole point of the module: an unknown pointer is `None`, never a coordinate.
    #[test]
    fn an_unseen_pointer_is_absent_rather_than_the_origin() {
        let _guard = LOCK.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        clear();
        assert_eq!(last(), None, "a guess of (0,0) would make a hover pick hit the screen corner");
        note(640, 480);
        assert_eq!(last(), Some((640, 480)));
        // The age travels with the answer, so a caller can say how fresh it is.
        let ((x, y), age) = last_with_age().expect("a reading");
        assert_eq!((x, y), (640, 480));
        assert!(age < std::time::Duration::from_secs(5), "{age:?}");
        clear();
        assert_eq!(last(), None);
    }
}