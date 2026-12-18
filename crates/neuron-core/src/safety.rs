// SPDX-FileCopyrightText: 2026 Woflo Labs
// SPDX-License-Identifier: GPL-3.0-or-later
// Additional permission: Neuron-Woflo exception; see repository-root LICENSE.md.

//! Process-wide runtime safety state.
//!
//! This is the single in-process source of truth for Neuron's live authority:
//! input/process side-effects and device writes. Platform helpers, the GUI, the CLI daemon, and the
//! Macro Host mirror should route through this module instead of each owning a separate flag.

use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Mutex, MutexGuard};

// The low bit is armed. A disarm expires every token from the preceding armed interval.
static INPUT_EPOCH: AtomicU64 = AtomicU64::new(0);
static INPUT_STOPPING: AtomicBool = AtomicBool::new(false);
static INPUT_GATE_TRANSITION: Mutex<()> = Mutex::new(());
static WRITES_PAUSED: AtomicBool = AtomicBool::new(false);

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SafetyState {
    pub input_armed: bool,
    pub writes_paused: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RuntimeMode {
    Observe,
    Device,
    Input,
    Live,
}

impl RuntimeMode {
    #[must_use]
    pub fn from_state(s: SafetyState) -> Self {
        match (s.writes_paused, s.input_armed) {
            (true, false) => RuntimeMode::Observe,
            (false, false) => RuntimeMode::Device,
            (true, true) => RuntimeMode::Input,
            (false, true) => RuntimeMode::Live,
        }
    }

    #[must_use]
    pub fn state(self) -> SafetyState {
        match self {
            RuntimeMode::Observe => SafetyState {
                input_armed: false,
                writes_paused: true,
            },
            RuntimeMode::Device => SafetyState {
                input_armed: false,
                writes_paused: false,
            },
            RuntimeMode::Input => SafetyState {
                input_armed: true,
                writes_paused: true,
            },
            RuntimeMode::Live => SafetyState {
                input_armed: true,
                writes_paused: false,
            },
        }
    }
}

pub fn set_input_armed(on: bool) {
    #[cfg(test)]
    assert!(!on, "unit tests may never arm real input");
    let _transition = INPUT_GATE_TRANSITION.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
    if on && !INPUT_STOPPING.load(Ordering::SeqCst) {
        INPUT_EPOCH.fetch_or(1, Ordering::SeqCst);
    } else {
        crate::intercept::disarm_input_with(|| {
            let old = INPUT_EPOCH.load(Ordering::SeqCst);
            INPUT_EPOCH.store(disarmed_epoch(old), Ordering::SeqCst);
        });
    }
}

pub fn input_armed() -> bool {
    INPUT_EPOCH.load(Ordering::SeqCst) & 1 != 0 && !INPUT_STOPPING.load(Ordering::SeqCst)
}

/// Close admission for the rest of this process lifetime without waiting for a driver call.
/// A bounded shutdown worker still performs the ordinary disarm and releases owed input.
pub fn prohibit_input_on_exit() {
    INPUT_STOPPING.store(true, Ordering::SeqCst);
}

fn disarmed_epoch(old: u64) -> u64 {
    old.wrapping_add(old & 1)
}

/// Captures input authority for one operation. Re-arming never renews an old operation.
#[cfg(any(windows, target_os = "linux"))]
#[derive(Clone, Copy)]
pub(crate) struct InputEpoch(u64);

#[cfg(any(windows, target_os = "linux"))]
impl InputEpoch {
    pub(crate) fn capture() -> Option<Self> {
        let epoch = INPUT_EPOCH.load(Ordering::SeqCst);
        (epoch & 1 != 0 && !INPUT_STOPPING.load(Ordering::SeqCst)).then_some(Self(epoch))
    }

    pub(crate) fn is_current(self) -> bool {
        self.0 == INPUT_EPOCH.load(Ordering::SeqCst) && !INPUT_STOPPING.load(Ordering::SeqCst)
    }
}

/// Hold the arm transition lock across one live input-authorized device operation.
/// Disarm waits for the operation to finish; a stale worker cannot start after disarm.
pub fn while_input_armed() -> Option<MutexGuard<'static, ()>> {
    let guard = INPUT_GATE_TRANSITION.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
    input_armed().then_some(guard)
}

pub fn set_writes_paused(paused: bool) {
    WRITES_PAUSED.store(paused, Ordering::SeqCst);
}

pub fn writes_paused() -> bool {
    WRITES_PAUSED.load(Ordering::SeqCst)
}

pub fn set_state(state: SafetyState) {
    set_input_armed(state.input_armed);
    set_writes_paused(state.writes_paused);
}

#[must_use]
pub fn state() -> SafetyState {
    SafetyState {
        input_armed: input_armed(),
        writes_paused: writes_paused(),
    }
}

#[must_use]
pub fn mode() -> RuntimeMode {
    RuntimeMode::from_state(state())
}

pub fn set_mode(mode: RuntimeMode) {
    set_state(mode.state());
}

/// `INPUT_ARMED` and `WRITES_PAUSED` are process-global, so every test that sets either one, or
/// that drives a device write and needs writes unpaused, holds this lock.
#[cfg(test)]
pub(crate) static GATE_TEST_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rearming_does_not_renew_an_earlier_epoch() {
        let old = 1;
        let disarmed = disarmed_epoch(old);
        assert_eq!(disarmed & 1, 0);
        assert_ne!(old, disarmed | 1);
        assert_eq!(disarmed_epoch(disarmed), disarmed);
    }
    /// Every test in this module also snapshots on entry and restores on exit via [`Restore`], so
    /// none assumes a clean starting state.
    use super::GATE_TEST_LOCK as TEST_LOCK;

    /// RAII restore: snapshot `state()` when acquired, replay the snapshot in `Drop` — so a panicking
    /// `assert!` mid-test still restores the prior globals instead of leaking an armed/paused state
    /// into whatever runs next in this binary. Per the safety invariant that governs this whole test
    /// module (never leave real input armed), `Drop` additionally forces input OFF regardless of what
    /// was snapshotted: writes are restored to their PRIOR value (this module doesn't own that gate's
    /// "resting" state), but input always ends disarmed.
    struct Restore {
        _lock: std::sync::MutexGuard<'static, ()>,
        _serial: std::sync::MutexGuard<'static, ()>,
        prior_writes_paused: bool,
    }

    impl Restore {
        fn acquire() -> Self {
            // Device-write tests hold the transport lock; taking it first keeps a paused gate out
            // of their way and keeps one lock order (transport, then gate) across the crate.
            let serial = crate::transport::mock::test_lock()
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            let lock = TEST_LOCK.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
            Restore {
                _lock: lock,
                _serial: serial,
                prior_writes_paused: writes_paused(),
            }
        }
    }

    impl Drop for Restore {
        fn drop(&mut self) {
            set_input_armed(false);
            set_writes_paused(self.prior_writes_paused);
        }
    }

    /// Pins the safety state machine directly against [`RuntimeMode::state`]: each stance's
    /// (`writes_paused`, `input_armed`) pair, AND that [`RuntimeMode::from_state`] is its exact inverse —
    /// so a caller that reads back a state via `from_state` always recovers the mode that produced it
    /// (no two modes may share a state, no state may resolve to the wrong mode).
    #[test]
    fn runtime_mode_state_matches_the_tdd_state_machine_and_round_trips() {
        let cases = [
            (RuntimeMode::Observe, SafetyState { input_armed: false, writes_paused: true }),
            (RuntimeMode::Device, SafetyState { input_armed: false, writes_paused: false }),
            (RuntimeMode::Input, SafetyState { input_armed: true, writes_paused: true }),
            (RuntimeMode::Live, SafetyState { input_armed: true, writes_paused: false }),
        ];
        for (mode, expected) in cases {
            assert_eq!(mode.state(), expected, "{mode:?}'s (writes_paused, input_armed) pair");
            assert_eq!(
                RuntimeMode::from_state(expected),
                mode,
                "from_state must invert state() exactly for {mode:?}"
            );
        }
    }

    /// The process-global wiring is exercised only for disarmed stances. Armed stances are covered
    /// by the pure state-machine test above; no test may transiently enable real input.
    #[test]
    fn set_mode_synchronizes_both_gates_when_disarmed() {
        let _r = Restore::acquire();
        for stance in [RuntimeMode::Observe, RuntimeMode::Device] {
            set_mode(stance);
            let expected = stance.state();
            assert_eq!(input_armed(), expected.input_armed, "{stance:?} input_armed getter");
            assert_eq!(writes_paused(), expected.writes_paused, "{stance:?} writes_paused getter");
            assert_eq!(state(), expected, "{stance:?} state() getter");
            assert_eq!(mode(), stance, "{stance:?} round-trips through mode()");
        }
    }

    /// Setting the SAME stance twice must be a no-op the second time — no toggling, no flicker. Covers
    /// both disarmed write stances so idempotency is not accidental symmetry around one value.
    #[test]
    fn set_mode_is_idempotent() {
        let _r = Restore::acquire();
        for mode in [RuntimeMode::Device, RuntimeMode::Observe] {
            set_mode(mode);
            let first = state();
            set_mode(mode);
            let second = state();
            assert_eq!(first, second, "re-applying {mode:?} must not change the gates");
            assert_eq!(second, mode.state(), "{mode:?} still holds its defined state after re-apply");
        }
    }

    /// The two gates are INDEPENDENT primitives — `set_input_armed` must never touch `writes_paused`
    /// and vice versa. `set_mode` is the only thing that moves both together; the raw setters below are
    /// exactly what the GUI's separate "pause writes" toggle and "arm input" control call, so if they
    /// leaked into each other those two independent UI controls would secretly couple.
    #[test]
    fn input_and_write_gates_are_independent() {
        let _r = Restore::acquire();
        set_mode(RuntimeMode::Device); // known baseline: writes_paused=false, input_armed=false

        set_writes_paused(true);
        assert!(writes_paused(), "writes_paused reflects the setter");
        assert!(!input_armed(), "flipping writes_paused must not arm input");

        set_input_armed(false);
        assert!(!input_armed());
        assert!(writes_paused(), "disarming input must not touch writes_paused");
    }

    #[test]
    #[should_panic(expected = "unit tests may never arm real input")]
    fn tests_cannot_arm_input() {
        set_input_armed(true);
    }

    #[test]
    fn live_operation_lease_refuses_while_disarmed() {
        assert!(!input_armed());
        assert!(while_input_armed().is_none());
    }
}
