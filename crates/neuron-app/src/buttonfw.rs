// SPDX-FileCopyrightText: 2026 Woflo Labs
// SPDX-License-Identifier: GPL-3.0-or-later
// Additional permission: Neuron-Woflo exception; see repository-root LICENSE.md.

//! Keeps connected devices' firmware button functions in step with the live binds (see
//! `neuron::buttons` for the model). One serial worker owns every write so requests can't
//! interleave on a device's control pipe; the live loop only posts the rules it wants.

use neuron::controls::ControlRef;
use neuron::engine::Rule;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::Mutex;

/// What the firmware should hold: the latest rule set, the held cast trigger, and whether a
/// press-to-bind capture wants the factory functions back while it listens.
struct Want {
    rules: Vec<Rule>,
    held: Option<ControlRef>,
    capturing: bool,
}

static WANT: Mutex<Option<Want>> = Mutex::new(None);
/// Serializes synchronous stance restores with the background planner. The quarantine flag and
/// firmware table describe one process-wide transaction, so two passes must never clear or write
/// through each other.
static OPERATIONS: Mutex<()> = Mutex::new(());
static SHUTTING_DOWN: AtomicBool = AtomicBool::new(false);
/// Monotonic sequence for pause/resume requests so an older queued resume can never undo a newer
/// emergency pause requested without waiting on `OPERATIONS`.
static PAUSE_SEQ: AtomicU64 = AtomicU64::new(0);

/// Why an armed stance is waiting: a device's button functions could not be verified, so input
/// stays disarmed until a retry restores every device to stock. `None` = not waiting.
static HOLD: Mutex<Option<String>> = Mutex::new(None);
/// When the held stance last tried to recover.
static HOLD_TRIED: Mutex<Option<std::time::Instant>> = Mutex::new(None);
/// How often a held stance retries; a sleeping wireless mouse answers again once it wakes.
const HOLD_RETRY: std::time::Duration = std::time::Duration::from_secs(5);

/// The reason an armed stance is waiting on button custody, if it is.
pub fn arm_hold() -> Option<String> {
    HOLD.lock().unwrap_or_else(std::sync::PoisonError::into_inner).clone()
}

fn set_hold(reason: Option<String>) {
    *HOLD.lock().unwrap_or_else(std::sync::PoisonError::into_inner) = reason;
}

/// The seated side plate's layer (`plate:12-button`), as the mouse announced it.
static PLATE: Mutex<Option<String>> = Mutex::new(None);

/// A plate was seated or removed: a button two plates bind differently needs re-planning.
pub fn set_plate(layer: Option<String>) {
    let mut p = PLATE.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
    if *p != layer {
        *p = layer;
        drop(p);
        reapply();
    }
}

fn want() -> std::sync::MutexGuard<'static, Option<Want>> {
    WANT.lock().unwrap_or_else(std::sync::PoisonError::into_inner)
}

/// Post the live rule set (on dispatch start and every reload) and bring devices to it.
pub fn set_rules(rules: Vec<Rule>, held: Option<ControlRef>) {
    let capturing = want().as_ref().is_some_and(|w| w.capturing);
    *want() = Some(Want { rules, held, capturing });
    kick();
}

/// Re-apply the current plan: a device connected, woke, or dropped its volatile functions.
pub fn reapply() {
    if want().is_some() {
        kick();
    }
}

/// Capture is listening: put every button back to its factory key so the pressed button is
/// identified by its stock usage, not whatever it is currently bound to emit.
pub fn capture_started() {
    if let Some(w) = want().as_mut() {
        w.capturing = true;
    }
    kick();
}

/// Capture finished: bring the binds back.
pub fn capture_ended() {
    if let Some(w) = want().as_mut() {
        w.capturing = false;
    }
    kick();
}

/// Stop scheduling button work. The shutdown owner restores stock after other device I/O stops.
pub fn begin_shutdown() {
    SHUTTING_DOWN.store(true, Ordering::SeqCst);
    neuron::buttons::begin_private_pool_quarantine();
    *want() = None;
}

/// Restore every device's factory functions after active device I/O has stopped.
pub fn restore_all() -> Result<(), String> {
    let _operation = OPERATIONS.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
    restore_stock_now(true)
}

/// Request a write-gate transition without waiting on `OPERATIONS`.
///
/// Pausing closes admission immediately (lock-free) so a stalled peripheral op cannot delay the
/// kill-switch; resuming only mints a sequence token so [`set_stance_with_seq`] clears the gate
/// after `OPERATIONS` drains and stock custody verifies (and only if no newer request superseded
/// it).
pub fn request_writes_paused(paused: bool) -> u64 {
    let seq = PAUSE_SEQ.fetch_add(1, Ordering::SeqCst).wrapping_add(1);
    if paused {
        neuron::writes::set_writes_paused(true);
    }
    seq
}

/// Move the app's input and write gates with firmware button custody ordered around them.
pub fn set_stance(armed: bool, paused: bool) -> Result<(), String> {
    let seq = request_writes_paused(paused);
    set_stance_with_seq(armed, Some((seq, paused)))
}

/// Move the input gate and optionally apply a sequenced write-gate transition.
///
/// Passing `None` leaves `writes_paused` untouched so an input arm/disarm transition can never
/// race and overwrite a concurrent pause request.
pub fn set_stance_with_seq(armed: bool, pause: Option<(u64, bool)>) -> Result<(), String> {
    let _operation = OPERATIONS.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
    if SHUTTING_DOWN.load(Ordering::SeqCst) {
        return Err("button firmware is shutting down".into());
    }
    set_hold(None);
    neuron::buttons::begin_private_pool_quarantine();
    neuron::action::arm_input(false);
    if let Some((seq, true)) = pause {
        if PAUSE_SEQ.load(Ordering::SeqCst) == seq {
            neuron::writes::set_writes_paused(true);
        }
    }
    if let Err(e) = restore_stock_now(false) {
        if armed {
            set_hold(Some(e.clone()));
            kick();
        }
        return Err(e);
    }
    if let Some((seq, false)) = pause {
        if PAUSE_SEQ.load(Ordering::SeqCst) == seq && !SHUTTING_DOWN.load(Ordering::SeqCst) {
            neuron::writes::set_writes_paused(false);
        }
    }
    if armed && arm_if_running() {
        reapply();
    }
    Ok(())
}

fn arm_if_running() -> bool {
    if SHUTTING_DOWN.load(Ordering::SeqCst) {
        return false;
    }
    neuron::action::arm_input(true);
    if SHUTTING_DOWN.load(Ordering::SeqCst) {
        neuron::action::arm_input(false);
        return false;
    }
    true
}

fn restore_stock_now(exiting: bool) -> Result<(), String> {
    neuron::buttons::begin_private_pool_quarantine();
    let mut failures = Vec::new();
    let devices = devices()?;
    for d in devices {
        if !exiting && SHUTTING_DOWN.load(Ordering::SeqCst) {
            return Err("button firmware is shutting down".into());
        }
        let restore = || -> anyhow::Result<()> {
            let _gate = if exiting { crate::host::require_io_gate(d.pid)? } else { None };
            neuron::buttons::restore_stock_safety(&d)
        };
        if let Err(e) = restore() {
            failures.push(format!("pid={:04x} unit={}: {e}", d.pid, d.dpi_unit));
        }
    }
    if failures.is_empty() {
        neuron::buttons::clear_private_pool_quarantine();
        Ok(())
    } else {
        Err(failures.join("; "))
    }
}

/// A pass is queued and hasn't started: further requests ride on it, since every pass reads the
/// latest want.
static QUEUED: AtomicBool = AtomicBool::new(false);

fn kick() {
    static TX: crate::worker::Service<()> = crate::worker::Service::new();
    if SHUTTING_DOWN.load(Ordering::SeqCst) {
        return;
    }
    if QUEUED.swap(true, Ordering::AcqRel) {
        return;
    }
    let tx = crate::worker::service_sender(&TX, "neuron-buttons", |rx| {
        crate::worker::drain(rx, "neuron-buttons", |()| {
            QUEUED.store(false, Ordering::Release);
            sync();
        });
    });
    match tx {
        Some(tx) if tx.send(()).is_ok() => {}
        _ => QUEUED.store(false, Ordering::Release),
    }
}

/// Live dispatch stopped: binds are off, so every button goes back to its factory function.
pub fn stop() {
    if SHUTTING_DOWN.load(Ordering::SeqCst) {
        return;
    }
    if let Err(e) = set_stance_with_seq(false, None) {
        eprintln!("[buttons] stop restore failed: {e}");
    }
    *want() = None;
}
/// The arm state the last pass planned under.
static ARMED: AtomicBool = AtomicBool::new(false);

/// Called every live tick: a change of the input arm gate re-plans, because a firmware-performed
/// bind is still neuron making a key happen and must stop while input is disarmed.
pub fn tick() {
    let armed = neuron::action::input_armed();
    if ARMED.swap(armed, Ordering::AcqRel) != armed {
        kick();
    }
    if arm_hold().is_some() {
        let mut tried = HOLD_TRIED.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        if tried.is_none_or(|t| t.elapsed() >= HOLD_RETRY) {
            *tried = Some(std::time::Instant::now());
            drop(tried);
            kick();
        }
    }
}

/// One pass: every connected, button-capable device to the plan the latest want implies. Binds
/// are only planned while input is armed and no capture is listening; otherwise factory.
fn sync() {
    let _operation = OPERATIONS.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
    if SHUTTING_DOWN.load(Ordering::SeqCst) {
        return;
    }
    let target = want().as_ref().map(|w| (w.rules.clone(), w.held, w.capturing));
    let Some((rules, held, capturing)) = target else {
        return;
    };
    let plate = PLATE.lock().unwrap_or_else(std::sync::PoisonError::into_inner).clone();
    let mut taken = std::collections::BTreeSet::new();
    let mut groups: std::collections::BTreeMap<u16, Vec<(neuron::device::Device, Vec<neuron::buttons::ButtonPlan>)>> = std::collections::BTreeMap::new();
    let devices = match devices() {
        Ok(devices) => devices,
        Err(e) => {
            let reason = format!("device discovery failed: {e}");
            fail_closed(&reason);
            return;
        }
    };
    let live = !capturing && neuron::action::input_armed() && !neuron::writes::writes_paused();
    for d in devices {
        let plan = if live {
            neuron::buttons::plan_for(&d.def, &rules, held, neuron::buttons::Plate::Seated(plate.as_deref()), &mut taken)
        } else {
            neuron::buttons::plan(&d.def, &[], None, &mut taken)
        };
        let pid = d.def.modes.first().map_or(d.pid, |m| m.product_id);
        groups.entry(neuron::registry::CanonicalPid::of(pid).get()).or_default().push((d, plan));
    }
    let mut whole_stock_verified = !live;
    for group in groups.values() {
        let mut inconsistent = false;
        for (d, plan) in group {
            if SHUTTING_DOWN.load(Ordering::SeqCst) {
                return;
            }
            // A firmware-custody device only runs its button functions in normal mode.
            neuron::writes::ensure_custody(d);
            let expected = plan.iter().filter(|p| p.role != neuron::buttons::Role::Stock).count();
            let stock = plan.iter().all(|p| p.role == neuron::buttons::Role::Stock);
            let applied = if stock {
                neuron::buttons::restore_stock_safety(d).map(|()| 0)
            } else {
                neuron::buttons::apply_live(d, plan)
            };
            match applied {
                Ok(n) if n == expected => crate::flight::trace("buttons", "firmware functions applied", n as u64),
                Ok(n) => {
                    inconsistent = true;
                    crate::flight::trace("buttons", "firmware functions partially applied", n as u64);
                    eprintln!("[buttons] pid={:04x}: applied {n} of {expected} planned functions", d.pid);
                }
                Err(e) => {
                    inconsistent = true;
                    crate::flight::trace("buttons", "firmware functions not applied", u64::from(d.pid));
                    eprintln!("[buttons] pid={:04x}: {e}", d.pid);
                }
            }
            if live && (!neuron::action::input_armed() || neuron::writes::writes_paused()) {
                inconsistent = true;
                break;
            }
        }
        if inconsistent {
            // `performs` is pid-scoped, so a same-model unit cannot retain a firmware-performed
            // record when another unit of that model failed to accept its plan.
            if !neuron::action::input_armed() || neuron::writes::writes_paused() {
                neuron::buttons::begin_private_pool_quarantine();
            }
            let mut restore_failures = Vec::new();
            for (d, _) in group {
                if SHUTTING_DOWN.load(Ordering::SeqCst) {
                    return;
                }
                if let Err(e) = neuron::buttons::restore_stock_safety(d) {
                    restore_failures.push(format!("pid={:04x} unit={}: {e}", d.pid, d.dpi_unit));
                }
            }
            if !restore_failures.is_empty() {
                whole_stock_verified = false;
                fail_closed(&format!("same-PID stock restore failed: {}", restore_failures.join("; ")));
            } else if !neuron::action::input_armed() || neuron::writes::writes_paused() {
                // The next serialized whole-inventory stock pass owns clearing quarantine after
                // every physical unit verifies stock.
                neuron::buttons::begin_private_pool_quarantine();
            }
        }
        if live && (!neuron::action::input_armed() || neuron::writes::writes_paused()) { break; }
    }
    let can_clear_hold =
        !capturing && !neuron::writes::writes_paused() && (!groups.is_empty() || arm_hold().is_none());
    if whole_stock_verified && can_clear_hold && !SHUTTING_DOWN.load(Ordering::SeqCst) {
        neuron::buttons::clear_private_pool_quarantine();
        // Every device verified stock: a stance that was waiting on custody arms now.
        if arm_hold().is_some() && !neuron::action::input_armed() && arm_if_running() {
            set_hold(None);
            crate::flight::trace("buttons", "held stance armed after stock verified", 0);
        }
    }
}

/// Disarm and quarantine private keys until custody is verified again. An armed stance is kept
/// as a hold, so the next verified pass arms again.
fn fail_closed(reason: &str) {
    neuron::buttons::begin_private_pool_quarantine();
    if neuron::action::input_armed() || arm_hold().is_some() {
        set_hold(Some(reason.to_string()));
    }
    neuron::action::arm_input(false);
    crate::flight::trace("buttons", "input held: button custody unverified", 0);
    eprintln!("[buttons] input disarmed and private keys quarantined: {reason}");
}

/// Every connected device that can take button functions, each through its live link.
fn devices() -> Result<Vec<neuron::device::Device>, String> {
    let reg = neuron::registry::shared();
    let infos = neuron::transport::enumerate().map_err(|e| format!("HID enumeration failed: {e}"))?;
    let mut out: Vec<neuron::device::Device> = Vec::new();
    for i in &infos {
        let Some(def) = reg.find_for_pipe(i) else { continue };
        if !def.supports(neuron::registry::Capability::ButtonFunction)
            || reg.preferred_link_for(i, &infos).is_some()
            || out.iter().any(|d| d.def.name == def.name && d.dpi_unit == i.instance())
        {
            continue;
        }
        let d = neuron::device::Device::open_path(def.clone(), i.pid, &i.path)
            .map_err(|e| format!("cannot open button device pid={:04x} unit={}: {e}", i.pid, i.instance()))?;
        out.push(d);
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    struct ButtonfwGuard {
        prev_hold: Option<String>,
        prev_paused: bool,
        _deny: neuron::transport::BackendGuard,
        _cwd: crate::testsupport::CwdGuard,
    }

    impl ButtonfwGuard {
        fn new() -> Self {
            let cwd = crate::testsupport::cwd_guard("buttonfw");
            let deny = neuron::transport::deny_hardware();
            let prev_hold = arm_hold();
            let prev_paused = neuron::writes::writes_paused();
            Self {
                prev_hold,
                prev_paused,
                _deny: deny,
                _cwd: cwd,
            }
        }
    }

    impl Drop for ButtonfwGuard {
        fn drop(&mut self) {
            *want() = None;
            set_hold(self.prev_hold.take());
            neuron::action::arm_input(false);
            neuron::writes::set_writes_paused(self.prev_paused);
        }
    }

    #[test]
    fn pause_closes_admission_immediately_and_blocks_stale_resume() {
        struct ResetGate(bool);
        impl Drop for ResetGate {
            fn drop(&mut self) {
                neuron::writes::set_writes_paused(self.0);
            }
        }
        let _cwd = crate::testsupport::cwd_guard("buttonfw_pause_seq");
        let _reset = ResetGate(neuron::writes::writes_paused());
        neuron::writes::set_writes_paused(false);

        // Hold OPERATIONS to simulate a stalled peripheral op while emergency pause fires.
        let op = OPERATIONS.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        let pause_1 = request_writes_paused(true);
        assert!(
            neuron::writes::writes_paused(),
            "pause must close write admission immediately without waiting on OPERATIONS"
        );
        // A resume must not open admission while OPERATIONS is still held.
        let stale_resume = request_writes_paused(false);
        assert!(neuron::writes::writes_paused(), "resume must wait for OPERATIONS to drain");
        // A newer pause supersedes the queued resume.
        let pause_2 = request_writes_paused(true);
        assert!(pause_2 > stale_resume && stale_resume > pause_1);
        drop(op);

        // Running the superseded resume must leave writes paused.
        let _ = set_stance_with_seq(false, Some((stale_resume, false)));
        assert!(
            neuron::writes::writes_paused(),
            "stale resume must never undo a newer pause"
        );
        // Running an input-arm stance transition must not touch writes_paused.
        let _ = set_stance_with_seq(false, None);
        assert!(neuron::writes::writes_paused());
    }

    #[test]
    fn arm_hold_and_capture_state_round_trip_with_raii_cleanup() {
        let _guard = ButtonfwGuard::new();
        set_hold(Some("test hold reason".into()));
        assert_eq!(arm_hold().as_deref(), Some("test hold reason"));
        set_hold(None);
        assert!(arm_hold().is_none());

        set_rules(Vec::new(), None);
        capture_started();
        assert!(want().as_ref().is_some_and(|w| w.capturing));
        capture_ended();
        assert!(!want().as_ref().is_some_and(|w| w.capturing));
    }

    #[test]
    fn set_stance_toggles_pause_gate_while_keeping_input_disarmed() {
        let _guard = ButtonfwGuard::new();
        // Per the input-safety rule, unit tests in the shared binary never arm input.
        // Verify set_stance toggles writes_paused cleanly in both directions while keeping
        // input disarmed and clearing any prior arm hold.
        set_hold(Some("stale hold".into()));
        let res_paused = set_stance(false, true);
        assert!(res_paused.is_ok(), "set_stance(false, true) failed: {res_paused:?}");
        assert!(!neuron::action::input_armed(), "disarmed stance must not arm input");
        assert!(neuron::writes::writes_paused(), "paused stance must set writes_paused");
        assert!(arm_hold().is_none(), "set_stance must clear stale arm hold");

        let res_unpaused = set_stance(false, false);
        assert!(res_unpaused.is_ok(), "set_stance(false, false) failed: {res_unpaused:?}");
        assert!(!neuron::action::input_armed(), "unpausing while disarmed must not arm input");
        assert!(!neuron::writes::writes_paused(), "unpaused stance must clear writes_paused");
    }
}
