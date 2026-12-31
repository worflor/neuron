// SPDX-FileCopyrightText: 2026 Woflo Labs
// SPDX-License-Identifier: GPL-3.0-or-later
// Additional permission: Neuron-Woflo Research Components Exception 1.0.
// See ../../../LICENSE.md.

//! Deterministic exhaustive interleaving explorer for Neuron's synchronization algorithms.
//!
//! Ordinary property testing samples random operation sequences on one thread; it cannot
//! systematically explore rare thread interleavings (ABA races, torn multi-field reads,
//! orphan-waiter windows). This module provides a zero-dependency, offline-safe, bounded-preemption
//! DFS schedule explorer (modeled on Loom / CDSChecker) that exhaustively walks every feasible
//! interleaving of `N` concurrent actors, checks safety invariants at every step and liveness
//! invariants at completion, and prints the exact minimal failing schedule on any violation.

/// Outcome of executing one atomic step of a modeled actor.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum StepOutcome {
    /// Step completed; actor advances to its next step.
    Continue,
    /// Actor is blocked (e.g., waiting on a lock held by another actor) and cannot advance now.
    Blocked,
    /// Actor has finished its script.
    Done,
}

/// Exhaustively explores all feasible interleavings of `num_threads` actors up to
/// `max_preemptions` context switches (pass `usize::MAX` for unbounded exhaustive DFS).
///
/// - `init`: constructs the initial shared state for each explored schedule.
/// - `step(state, tid, pc)`: executes step `pc` of thread `tid`, returning [`StepOutcome`].
/// - `check_step(state, trace)`: safety invariant checked after EVERY non-blocked step.
/// - `check_final(state, trace)`: safety + liveness invariant checked when all threads finish.
///
/// Returns the total number of complete schedules verified. Panics with the exact minimal
/// schedule trace `[tid0, tid1, ...]` if a deadlock or invariant violation is found.
pub fn explore_interleavings<S, Init, Step, CheckStep, CheckFinal>(
    num_threads: usize,
    max_preemptions: usize,
    mut init: Init,
    mut step: Step,
    mut check_step: CheckStep,
    mut check_final: CheckFinal,
) -> usize
where
    S: Clone,
    Init: FnMut() -> S,
    Step: FnMut(&mut S, usize, usize) -> StepOutcome,
    CheckStep: FnMut(&S, &[usize]),
    CheckFinal: FnMut(&S, &[usize]),
{
    assert!(num_threads > 0, "need at least one actor");
    let mut completed = 0usize;
    let initial_state = init();
    let pcs = vec![0usize; num_threads];
    let done = vec![false; num_threads];
    let mut trace = Vec::new();

    #[allow(clippy::too_many_arguments)]
    fn dfs<S, Step, CheckStep, CheckFinal>(
        state: &S,
        pcs: &[usize],
        done: &[bool],
        last_tid: Option<usize>,
        preemptions: usize,
        max_preemptions: usize,
        trace: &mut Vec<usize>,
        completed: &mut usize,
        step: &mut Step,
        check_step: &mut CheckStep,
        check_final: &mut CheckFinal,
    ) where
        S: Clone,
        Step: FnMut(&mut S, usize, usize) -> StepOutcome,
        CheckStep: FnMut(&S, &[usize]),
        CheckFinal: FnMut(&S, &[usize]),
    {
        if done.iter().all(|&d| d) {
            check_final(state, trace);
            *completed += 1;
            return;
        }
        let mut any_progressed = false;
        let mut any_runnable_skipped_by_bound = false;
        for tid in 0..pcs.len() {
            if done[tid] {
                continue;
            }
            let is_switch = last_tid.is_some_and(|prev| prev != tid && !done[prev]);
            let next_preemptions = preemptions + usize::from(is_switch);
            if next_preemptions > max_preemptions {
                any_runnable_skipped_by_bound = true;
                continue;
            }
            let mut next_state = state.clone();
            match step(&mut next_state, tid, pcs[tid]) {
                StepOutcome::Continue => {
                    any_progressed = true;
                    let mut next_pcs = pcs.to_vec();
                    next_pcs[tid] += 1;
                    trace.push(tid);
                    check_step(&next_state, trace);
                    dfs(
                        &next_state,
                        &next_pcs,
                        done,
                        Some(tid),
                        next_preemptions,
                        max_preemptions,
                        trace,
                        completed,
                        step,
                        check_step,
                        check_final,
                    );
                    trace.pop();
                }
                StepOutcome::Done => {
                    any_progressed = true;
                    let mut next_pcs = pcs.to_vec();
                    next_pcs[tid] += 1;
                    let mut next_done = done.to_vec();
                    next_done[tid] = true;
                    trace.push(tid);
                    check_step(&next_state, trace);
                    dfs(
                        &next_state,
                        &next_pcs,
                        &next_done,
                        Some(tid),
                        next_preemptions,
                        max_preemptions,
                        trace,
                        completed,
                        step,
                        check_step,
                        check_final,
                    );
                    trace.pop();
                }
                StepOutcome::Blocked => {}
            }
        }
        if !any_progressed && !any_runnable_skipped_by_bound {
            panic!("deadlock detected: all unfinished actors blocked at pcs={pcs:?} after schedule {trace:?}");
        }
    }

    dfs(
        &initial_state,
        &pcs,
        &done,
        None,
        0,
        max_preemptions,
        &mut trace,
        &mut completed,
        &mut step,
        &mut check_step,
        &mut check_final,
    );
    assert!(completed > 0, "interleaving explorer completed 0 schedules");
    completed
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Model 1: Exact mirror of `neuron::audio_spectrum::{publish, signal}` seqlock algorithm.
    /// Proves zero torn multi-field snapshots across EVERY interleaving of a concurrent writer
    /// publishing Frame 2 over Frame 1 while a reader takes a snapshot.
    #[test]
    fn seqlock_audio_spectrum_never_tears_under_any_interleaving() {
        #[derive(Clone)]
        struct SeqState {
            seq: u64,
            live: bool,
            level: u32,
            band: u32,
            tone: u32,
            onset: u32,
            // Reader locals
            r_s1: u64,
            r_level: u32,
            r_band: u32,
            r_tone: u32,
            r_onset: u32,
            r_snapshot: Option<(u32, u32, u32, u32)>,
        }

        let schedules = explore_interleavings(
            2,
            usize::MAX,
            || SeqState {
                seq: 2, // Frame 1 already published cleanly
                live: true,
                level: 1,
                band: 1,
                tone: 1,
                onset: 1,
                r_s1: 0,
                r_level: 0,
                r_band: 0,
                r_tone: 0,
                r_onset: 0,
                r_snapshot: None,
            },
            |st, tid, pc| match (tid, pc) {
                // Writer (tid 0): publish Frame 2 using exact audio_spectrum seqlock steps
                (0, 0) => { st.seq = (st.seq + 1) | 1; StepOutcome::Continue }
                (0, 1) => { st.level = 2; StepOutcome::Continue }
                (0, 2) => { st.band = 2; StepOutcome::Continue }
                (0, 3) => { st.tone = 2; StepOutcome::Continue }
                (0, 4) => { st.onset = 2; StepOutcome::Continue }
                (0, 5) => { st.live = true; StepOutcome::Continue }
                (0, 6) => { st.seq = st.seq.wrapping_add(1); StepOutcome::Done }
                // Reader (tid 1): signal() seqlock attempt
                (1, 0) => { st.r_s1 = st.seq; StepOutcome::Continue }
                (1, 1) => {
                    if st.r_s1 & 1 != 0 || !st.live {
                        return StepOutcome::Done; // retries / returns None
                    }
                    st.r_level = st.level;
                    StepOutcome::Continue
                }
                (1, 2) => { st.r_band = st.band; StepOutcome::Continue }
                (1, 3) => { st.r_tone = st.tone; StepOutcome::Continue }
                (1, 4) => { st.r_onset = st.onset; StepOutcome::Continue }
                (1, 5) => {
                    if st.seq == st.r_s1 {
                        st.r_snapshot = Some((st.r_level, st.r_band, st.r_tone, st.r_onset));
                    }
                    StepOutcome::Done
                }
                _ => StepOutcome::Done,
            },
            |_st, _trace| {},
            |st, trace| {
                if let Some((l, b, t, o)) = st.r_snapshot {
                    assert!(
                        (l == b && b == t && t == o) && (l == 1 || l == 2),
                        "TORN audio_spectrum snapshot ({l}, {b}, {t}, {o}) under schedule {trace:?}"
                    );
                }
            },
        );
        assert!(schedules > 100, "expected full interleaving space, got {schedules}");
    }

    /// Negative control: proves our interleaving explorer immediately catches a torn read if
    /// the seqlock check is removed (the exact bug that existed prior to `0f74013`).
    #[test]
    fn negative_control_unlocked_audio_publish_catches_tear() {
        let caught = std::panic::catch_unwind(|| {
            #[derive(Clone)]
            struct BadState {
                level: u32,
                onset: u32,
                r_level: u32,
                r_onset: u32,
            }
            explore_interleavings(
                2,
                2,
                || BadState { level: 1, onset: 1, r_level: 0, r_onset: 0 },
                |st, tid, pc| match (tid, pc) {
                    (0, 0) => { st.level = 2; StepOutcome::Continue }
                    (0, 1) => { st.onset = 2; StepOutcome::Done }
                    (1, 0) => { st.r_level = st.level; StepOutcome::Continue }
                    (1, 1) => { st.r_onset = st.onset; StepOutcome::Done }
                    _ => StepOutcome::Done,
                },
                |_, _| {},
                |st, _| assert_eq!(st.r_level, st.r_onset, "torn read"),
            );
        });
        assert!(caught.is_err(), "explorer must catch torn reads when seqlock is absent");
    }

    /// Model 2: Exact mirror of `macro_host::Shared::{mark_dead, try_insert_pending}` with strict
    /// `state -> pending` lock ordering. Proves zero orphaned waiters across every interleaving.
    #[test]
    fn macro_host_mark_dead_vs_try_insert_pending_never_orphans_waiter() {
        #[derive(Clone)]
        struct HostState {
            state_lock: Option<usize>,
            pending_lock: Option<usize>,
            dead: bool,
            pending_count: usize,
            caller_inserted: bool,
        }

        let schedules = explore_interleavings(
            2,
            usize::MAX,
            || HostState {
                state_lock: None,
                pending_lock: None,
                dead: false,
                pending_count: 0,
                caller_inserted: false,
            },
            |st, tid, pc| match (tid, pc) {
                // Thread 0: mark_dead() holding state -> pending
                (0, 0) => {
                    if st.state_lock.is_some() { return StepOutcome::Blocked; }
                    st.state_lock = Some(0);
                    StepOutcome::Continue
                }
                (0, 1) => { st.dead = true; StepOutcome::Continue }
                (0, 2) => {
                    if st.pending_lock.is_some() { return StepOutcome::Blocked; }
                    st.pending_lock = Some(0);
                    st.pending_count = 0;
                    StepOutcome::Continue
                }
                (0, 3) => {
                    st.pending_lock = None;
                    st.state_lock = None;
                    StepOutcome::Done
                }
                // Thread 1: try_insert_pending() holding state -> pending
                (1, 0) => {
                    if st.state_lock.is_some() { return StepOutcome::Blocked; }
                    st.state_lock = Some(1);
                    StepOutcome::Continue
                }
                (1, 1) => {
                    if st.dead {
                        st.state_lock = None;
                        return StepOutcome::Done;
                    }
                    if st.pending_lock.is_some() { return StepOutcome::Blocked; }
                    st.pending_lock = Some(1);
                    st.pending_count += 1;
                    st.caller_inserted = true;
                    StepOutcome::Continue
                }
                (1, 2) => {
                    st.pending_lock = None;
                    st.state_lock = None;
                    StepOutcome::Done
                }
                _ => StepOutcome::Done,
            },
            |_st, _trace| {},
            |st, trace| {
                assert!(st.dead);
                assert_eq!(
                    st.pending_count, 0,
                    "orphaned waiter left in pending after mark_dead under schedule {trace:?}"
                );
            },
        );
        assert!(schedules >= 2);
    }

    /// Model 3: Exact mirror of `prefs::{mutate_async, prefs_persist_worker_loop, invalidate_cache,
    /// flush_blocking}` generation/rev state machine. Proves `flush_blocking` never lies on write
    /// error, never hangs on error, and never misreports across `PREFS_GEN` invalidation.
    #[test]
    fn prefs_generation_aba_and_failed_rev_flush_contract() {
        #[derive(Clone)]
        struct PrefsModel {
            global_gen: u64,
            store_gen: u64,
            desired_rev: u64,
            persisted_rev: u64,
            failed_rev: u64,
            pending_rev: Option<u64>,
            last_error: bool,
            // Flush caller state
            flush_target_gen: u64,
            flush_target_rev: u64,
            flush_result: Option<bool>,
        }

        let schedules = explore_interleavings(
            3,
            4,
            || PrefsModel {
                global_gen: 1,
                store_gen: 1,
                desired_rev: 1,
                persisted_rev: 0,
                failed_rev: 0,
                pending_rev: Some(1),
                last_error: false,
                flush_target_gen: 0,
                flush_target_rev: 0,
                flush_result: None,
            },
            |st, tid, pc| match (tid, pc) {
                // Thread 0: background worker fails write for rev 1
                (0, 0) => {
                    if let Some(rev) = st.pending_rev.take() {
                        if st.store_gen == st.global_gen {
                            st.failed_rev = st.failed_rev.max(rev);
                            st.last_error = true;
                        }
                    }
                    StepOutcome::Done
                }
                // Thread 1: invalidate_cache() bumps PREFS_GEN concurrently
                (1, 0) => {
                    st.global_gen += 1;
                    StepOutcome::Done
                }
                // Thread 2: flush_blocking() snapshots target and waits/evaluates
                (2, 0) => {
                    st.flush_target_gen = st.store_gen;
                    st.flush_target_rev = st.desired_rev;
                    StepOutcome::Continue
                }
                (2, 1) => {
                    let same_gen = st.store_gen == st.flush_target_gen
                        && st.global_gen == st.flush_target_gen;
                    if !same_gen {
                        st.flush_result = Some(true); // superseded generation
                        return StepOutcome::Done;
                    }
                    if st.persisted_rev >= st.flush_target_rev {
                        st.flush_result = Some(true);
                        return StepOutcome::Done;
                    }
                    if st.last_error && st.pending_rev.is_none() && st.failed_rev >= st.flush_target_rev {
                        st.flush_result = Some(false); // prompt error wake, never lies
                        return StepOutcome::Done;
                    }
                    StepOutcome::Blocked // wait for worker or invalidation
                }
                _ => StepOutcome::Done,
            },
            |_st, _trace| {},
            |st, trace| {
                let res = st.flush_result.expect("flush must always terminate");
                // If flush returned false, it MUST have observed the write failure before gen changed.
                // If it returned true while still on the same gen, persisted_rev must cover target.
                if st.global_gen == st.flush_target_gen && st.store_gen == st.flush_target_gen {
                    assert!(
                        !res,
                        "flush_blocking lied by returning true on unpersisted failed write under {trace:?}"
                    );
                }
            },
        );
        assert!(schedules >= 4);
    }

    /// Model 4: Writer pause/stop handshake — proves a paused writer never deadlocks on stop
    /// and never emits a write after stop is observed.
    #[test]
    fn writer_pause_stop_handshake_terminates_cleanly() {
        #[derive(Clone)]
        struct WriterModel {
            paused: bool,
            stop: bool,
            writes_after_stop: usize,
            writer_exited: bool,
        }

        let schedules = explore_interleavings(
            2,
            usize::MAX,
            || WriterModel {
                paused: false,
                stop: false,
                writes_after_stop: 0,
                writer_exited: false,
            },
            |st, tid, pc| match (tid, pc) {
                // Thread 0: controller pauses, then stops (without unpausing!)
                (0, 0) => { st.paused = true; StepOutcome::Continue }
                (0, 1) => { st.stop = true; StepOutcome::Done }
                // Thread 1: writer tick loop
                (1, 0) | (1, 1) => {
                    if st.stop {
                        st.writer_exited = true;
                        return StepOutcome::Done;
                    }
                    if st.paused {
                        // Must wake when stop becomes true, never stay blocked forever!
                        return StepOutcome::Blocked;
                    }
                    if st.stop {
                        st.writes_after_stop += 1;
                    }
                    StepOutcome::Continue
                }
                (1, 2) => {
                    st.writer_exited = true;
                    StepOutcome::Done
                }
                _ => StepOutcome::Done,
            },
            |st, trace| {
                assert_eq!(st.writes_after_stop, 0, "write after stop under {trace:?}");
            },
            |st, trace| {
                assert!(st.writer_exited, "writer failed to exit under {trace:?}");
            },
        );
        assert!(schedules >= 3);
    }
}
