// SPDX-FileCopyrightText: 2026 Woflo Labs
// SPDX-License-Identifier: GPL-3.0-or-later
// Additional permission: Neuron-Woflo exception; see repository-root LICENSE.md.

//! Device-event listener — the channel Synapse reads for its instant OSD. A Razer wireless mouse
//! PUSHES a HID input report when its ONBOARD buttons change state (DPI button → "DPI is now X",
//! scroll-stage button → "stage N", plug/unplug → a `05 0c` power poke). Our transport only ever did
//! feature get/set (pull), so nothing in Neuron heard these — this listens and turns them into
//! confirmations, event-driven, no polling.
//!
//! Report format (captured live from a Naga V2 Pro on its readable `up=0x0001 u=0x0000` collection):
//!   `05 02 <dpiX:u16be> <dpiY:u16be> …` → DPI changed
//!   `05 3a <stage:u8> …`                → scroll/sensitivity stage changed
//!   `05 0c 00 …`                        → power/charge state changed (STATELESS poke; same bytes for
//!                                          plug and unplug — "read me"). On it we SETTLE the charge
//!                                          state (poll until it latches) then feed `vitals`.
//!   `05 0e <plate_id:u8> …`             → a swappable SIDE PLATE was attached/detached. `plate_id`
//!                                          is a hardware strap-code (0=detached); resolved to a label
//!                                          via the registry `[side_plates]` map, de-dup'd on change.
//!   `05 11 <state:u8> …`                → an AUDIO device's capacitive TAP-MUTE toggled (Razer Seiren
//!                                          V3 Mini family, pid 0x056a; captured live 2026-07-08).
//!                                          `state` 0=live/green, 1=muted/red. This vocabulary is now
//!                                          FAMILY knowledge on the `razer-audio` dialect
//!                                          (`Dialect::default_event_for`), not a hardcoded arm here —
//!                                          a def's own `[events]` table (`DeviceDef::event_for`)
//!                                          still OVERRIDES it per device when one is present. The
//!                                          firmware owns the mute+LED self-contained; we bridge it to
//!                                          the OS capture mute so the tap drives the UI pill + apps
//!                                          (the role a Synapse install used to play). See
//!                                          `bridge_mic_mute`.
//! De-dup for the DPI/scroll echoes lives in `confirm`; the battery/charge edge logic + throttle live
//! in `neuron::vitals`. A hotplug MONITOR re-arms collections after a dongle replug. The 04/05 MOUSE
//! arms above (DPI/scroll/power/plate) remain a hardcoded vocabulary pinned to the Naga V2 Pro family
//! — only the `05 11` mute event has moved to the registry `[events]` map so far; the rest move the
//! same way as their defs grow `[events]` entries.
//!
//! DRIVER-MODE BUTTON EVENTS — a SECOND report family, the `04` lead byte, captured live off the Naga
//! V2 Pro (pid 0x00A8) 2026-07-07. In driver mode (`device_mode` 0x03) the firmware STOPS acting on its
//! own onboard DPI/scroll/profile buttons; it DEFERS them to the resident software as bare "the button
//! happened" events (Synapse silently implements the semantics). While neuron holds the driver lease
//! for its lighting stream that duty is OURS or those buttons go dead:
//!   `04 52 …` → DPI-stage button      `04 57 …` → scroll-sensitivity button
//!   `04 50 …` → profile button        `04 00 …` → ANY button's release (buf[1]=0x00 — ignored)
//! The event carries NO stage index and NO direction — software owns the cycle. `decode` maps the code
//! to an [`Intent`] and hands it to a single SERIAL worker that — gated on a FRESH `device_mode==0x03`
//! read — fulfills it through `neuron::intent::run_shared_intent`, the same cycle policy the CLI/GUI
//! use. This is neuron honouring the driver-mode custody contract: hold the lease, own the buttons.
//!
//! `NEURON_HIDWATCH=1` additionally logs every raw report as hex (for decoding new devices) and the
//! (otherwise-silent) battery-read failures.

mod basilisk;

use neuron::registry::EventKind;
use neuron::transport::DevicePath;
use std::collections::{HashMap, HashSet};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Condvar, Mutex, OnceLock};
use std::thread;
use std::time::{Duration, Instant};

struct DeviceMutations {
    state: Mutex<DeviceMutationState>,
    idle: Condvar,
}

struct DeviceMutationState {
    closed: bool,
    active: usize,
}

pub(crate) struct DeviceMutation<'a>(&'a DeviceMutations);

impl Drop for DeviceMutation<'_> {
    fn drop(&mut self) {
        let mut state = self.0.state.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        state.active -= 1;
        if state.active == 0 {
            self.0.idle.notify_all();
        }
    }
}

impl DeviceMutations {
    const fn new() -> Self {
        Self {
            state: Mutex::new(DeviceMutationState { closed: false, active: 0 }),
            idle: Condvar::new(),
        }
    }

    fn begin(&self) -> Option<DeviceMutation<'_>> {
        let mut state = self.state.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        if state.closed {
            return None;
        }
        state.active += 1;
        Some(DeviceMutation(self))
    }

    fn close(&self) {
        self.state.lock().unwrap_or_else(std::sync::PoisonError::into_inner).closed = true;
    }

    fn wait(&self, timeout: Duration) -> bool {
        let state = self.state.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        let (state, _) = self.idle.wait_timeout_while(state, timeout, |state| state.active != 0)
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        state.active == 0
    }
}

static DEVICE_MUTATIONS: DeviceMutations = DeviceMutations::new();

/// Hold through a background device operation that can change firmware state or custody.
pub(crate) fn begin_device_mutation() -> Option<DeviceMutation<'static>> {
    DEVICE_MUTATIONS.begin()
}

/// Close admission before waiting for background device mutations to finish.
pub(crate) fn close_device_mutations() {
    DEVICE_MUTATIONS.close();
}

/// Report whether all admitted operations finished before the deadline.
pub(crate) fn wait_for_device_mutations(timeout: Duration) -> bool {
    DEVICE_MUTATIONS.wait(timeout)
}

/// Settle window for the device-push BATCHER. Every pushed settings-report (dpi / scroll / side plate)
/// joins a batch and waits this much quiet before the batch is decided. Two jobs in one window:
///   • absorbs a side plate's seating BOUNCE (the strap flickers `00`↔`01` before it settles) — the
///     last value per kind wins, so `confirm` only ever sees the settled code; and
///   • collects the wake/reconnect burst (the device re-announces dpi+scroll+plate together) so the
///     burst can be recognized and silenced as a STATE SYNC rather than carded as user actions.
/// ~220ms is comfortably longer than any observed bounce / wake burst yet short enough that a real
/// change's card still feels immediate.
const BATCH_SETTLE: Duration = Duration::from_millis(220);
/// How long a side-plate code must hold before it is believed. The strap codes are contact
/// patterns (2-button 1, 12-button 3, 6-button 4), so a plate sliding on reads a PARTIAL code
/// first: a 12-button seated slowly reported 1, the 2-button's code, for longer than
/// [`BATCH_SETTLE`]. A batch holding a plate waits this long instead.
#[cfg(not(test))]
const PLATE_SETTLE: Duration = Duration::from_millis(700);
// The tests seat a partial code for longer than BATCH_SETTLE and must stay well inside this on
// a loaded machine, so the gap between the two windows is generous.
#[cfg(test)]
const PLATE_SETTLE: Duration = Duration::from_millis(600);
/// The "a human physically couldn't" threshold. A person cannot change two DISTINCT states within this
/// span — DPI and scroll are separate buttons, and a plate swap is a multi-second physical act — but
/// the firmware emits its whole wake-announce within a few ms. So a batch holding ≥2 DISTINCT kinds
/// whose FIRST reports land inside this span is unambiguously a device sync, never user input → learn
/// it silently. Kept well under the ~250ms+ a genuine two-button sequence takes, so it can NEVER
/// false-trigger on real actions; a lone change (one kind) always cards.
const BURST_SPAN: Duration = Duration::from_millis(150);
/// How often the hotplug monitor re-enumerates to catch a dongle replug / hub glitch / sleep-wake.
const HOTPLUG_POLL: Duration = Duration::from_secs(20);

/// How many INITIAL-PASS readers still owe an authoritative mute-seed attempt.
///
/// `arm_new` sets this BEFORE spawning any reader (a fast reader must not be able to drive it to
/// zero while we're still discovering the collection whose seed actually matters), and each counted
/// reader decrements it exactly once when its attempt completes. Whoever takes it to ZERO signals
/// `Readiness::MicBridge`. A plain per-reader signal would let the FIRST reader to finish — often an
/// unrelated mouse dialect doing a no-op seed — release the gate while the mic's real seed is still
/// in flight, letting the `mic_mute` reconcile unit publish a PRE-bridge mute. Only initial-pass
/// readers participate (`gate_seed`), so later hotplug arms can never underflow it.
static SEED_PENDING: AtomicUsize = AtomicUsize::new(0);

/// One counted reader's seed attempt finished — it ran, or definitively could not. The last one out
/// opens the readiness gate. See [`SEED_PENDING`].
///
/// SATURATING on purpose. The counter's correctness otherwise rests on a distributed discipline —
/// exactly one gated enumeration, and exactly one `seed_done` per counted reader — that a future
/// retry path or a second startup route could violate silently. A plain `fetch_sub` past zero would
/// wrap to `usize::MAX` and strand the gate for good (the reconcile timeout would mask it, so nobody
/// would ever notice). Saturating makes the worst case "an extra call does nothing", and only the
/// real 1→0 transition ever signals.
fn seed_done() {
    let prev = SEED_PENDING.fetch_update(Ordering::SeqCst, Ordering::SeqCst, |n| {
        Some(n.saturating_sub(1))
    });
    if prev == Ok(1) {
        crate::reconcile::signal_ready(crate::reconcile::Readiness::MicBridge);
    }
}

/// Will a reader armed for this collection attempt an AUTHORITATIVE hardware-mute seed?
///
/// THE ONE definition — `arm_new`'s countdown and `spawn_reader`'s seed path must agree EXACTLY or
/// the `MicBridge` gate breaks in one of two silent ways: under-count and it opens before the mic's
/// real seed has run (the launch race returns), over-count and it never opens without the reconcile
/// timeout. Both sites call THIS, so the invariant can't drift as reader eligibility evolves.
fn will_attempt_seed(dialect: Option<&'static dyn neuron::dialect::Dialect>, product: &str) -> bool {
    dialect.is_some() && !product.is_empty()
}

/// Verbose discovery logging (`NEURON_HIDWATCH=1`), read once and cached.
fn verbose() -> bool {
    static V: OnceLock<bool> = OnceLock::new();
    *V.get_or_init(|| std::env::var("NEURON_HIDWATCH").ok().as_deref() == Some("1"))
}

/// Arm the listener: a reader thread per readable, event-carrying collection of each connected Razer
/// DPI-mouse, plus a hotplug monitor that re-arms after replug. Never fails the app.
pub fn start() {
    debug_assert!(
        crate::glue::ui_installed(),
        "startup-order contract: glue::install_ui must run before hidwatch::start — early mute events would silently drop (main.rs wiring)"
    );
    let _ = neuron::registry::shared(); // load now, so a load error surfaces at startup

    // Armed collection paths — shared so the monitor and the reader threads (which remove their own
    // path on exit) agree on what's live, so a REPLUG re-arms instead of staying deaf.
    let armed: Arc<Mutex<HashSet<DevicePath>>> = Arc::new(Mutex::new(HashSet::new()));
    // MicBridge readiness. Who owns the signal depends on what the initial pass actually learned —
    // and the three cases are genuinely different; collapsing them (an earlier version signalled
    // unconditionally, a later one treated every zero alike) is what reopened the launch race.
    //
    // A registry that will not load yields an EMPTY pid set, which `arm_new` reports as `Some(0)`
    // — enumeration worked, nothing matched. That is the honest read, and the monitor below keeps
    // retrying the load, so a transient failure costs one pass instead of the whole session.
    match arm_new(&mouse_event_pids(), &armed, true) {
        // ENUMERATION FAILED — we learned nothing. Claiming readiness here would release the
        // `mic_mute` unit to read a possibly PRE-bridge OS mute, which is exactly the race this
        // exists to kill. Stay silent: the unit's own timeout backstops it, and the monitor's next
        // pass re-arms (its bridge then corrects the pill via `notify_hardware_mute`).
        None => {
            if verbose() {
                eprintln!("[hidwatch] initial enumerate failed — MicBridge left to the reconcile timeout");
            }
        }
        // Enumeration OK and nothing will EVER seed (no hardware-mute mic present): the OS mute is
        // ALREADY truth, so say so now rather than make the unit wait out its full timeout.
        Some(0) => crate::reconcile::signal_ready(crate::reconcile::Readiness::MicBridge),
        // Seeds are pending: the LAST reader to finish its attempt opens the gate (see `seed_done`).
        // Signalling per-reader would let the FIRST one — often an unrelated mouse dialect doing a
        // no-op seed — release it while the mic's real seed is still in flight.
        Some(_) => {}
    }

    // The OS tells us the instant a device interface arrives; the poll below is only the backstop.
    let wake = spawn_hotplug_notifier();
    let mut topology = hid_topology_snapshot();

    let mon = armed;
    crate::worker::spawn_detached("neuron-hidwatch-mon", move || loop {
        // Wait for a device-arrival notification, or fall through on the backstop interval. The
        // poll ALONE used to be the mechanism, which meant every dongle replug, hub glitch, or
        // sleep/wake left the mouse's event readers unarmed for up to HOTPLUG_POLL — and the
        // Naga's side-plate keys ride those readers, so the plate went dead for up to 20s and
        // then silently came back. The notification collapses that to the settle delay.
        //
        // With NO notifier (a platform without a backend, or a registration the OS refused) the
        // wait is the plain interval — the pre-existing behaviour. Blocking here is not optional:
        // this arm is what paces the loop, so a missing notifier must still sleep rather than spin.
        let woken = if let Some(rx) = wake.as_ref() { rx.recv_timeout(HOTPLUG_POLL).is_ok() } else {
            thread::sleep(HOTPLUG_POLL);
            false
        };
        if woken {
            // USB enumeration fires a burst of arrivals (one per interface/collection) and the
            // collections are not all openable at the first one. Let the device settle, then drain
            // the rest of the burst so it costs ONE arm pass rather than one per interface.
            thread::sleep(HOTPLUG_SETTLE);
            if let Some(rx) = wake.as_ref() {
                while rx.try_recv().is_ok() {}
            }
        }
        if let Some(next) = hid_topology_snapshot() {
            if topology.as_ref() != Some(&next) {
                // The notifier already invalidated a signalled change. This comparison is the
                // backstop for missed notifications and unavailable notifier registration.
                if !woken {
                    neuron::sensa::hid_topology_changed();
                    #[cfg(windows)]
                    neuron::hid_haptics::hid_topology_changed();
                }
                topology = Some(next);
                // a device came or went: the device list and adoption follow without a scan press
                crate::glue::request_device_scan();
            }
        }
        // Recomputed EVERY pass, never captured once: the pid set is derived from the registry, and
        // the registry can both arrive late (a load that failed at startup) and change (a device
        // that adopts itself at runtime). A snapshot taken in `start` would freeze both out until
        // the next app restart.
        //
        // `gate_seeds = false`: the MicBridge countdown belongs to the INITIAL pass only — it has
        // long since run out (or been backstopped by the reconcile timeout) by the time a hotplug
        // arm lands, and decrementing it here would underflow. A late-arriving mic still corrects
        // the pill through its own bridge → `notify_hardware_mute` push.
        arm_new(&mouse_event_pids(), &mon, false);
    });
}

fn hid_topology_snapshot() -> Option<HashSet<DevicePath>> {
    neuron::transport::enumerate().ok().map(|infos| infos.into_iter().map(|i| i.path).collect())
}

/// The Razer DPI-mouse pids whose EVENT collections this module owns, read fresh from the current
/// registry snapshot. An unloadable registry yields an EMPTY set rather than an error: the two
/// family-general arm paths (a def's declared `[events]` pipe, a dialect's push vocabulary) do not
/// consult this set at all, so the mic bridge still arms while the mouse paths simply wait for the
/// registry to show up.
///
/// RAZER-dialect DPI mice only — `arm_new`'s shape path and `decode`'s 04/05 arms both speak the
/// razer push vocabulary, so membership here must mean "this pid's family is razer", not merely
/// "this pid has DPI". Without the dialect filter, a future non-razer DPI def (e.g. hidpp) would
/// arm here and have its reports parsed as razer bytes — a foreign `05 02` misread as a DPI
/// announce could even trigger a reconcile write.
///
/// OWNED EVENT pids, not just mode pids: a `HyperSpeed` receiver exposes its own sideband collections
/// under the DONGLE's pid (`event_alias_pids`), and the mouse's driver-mode side-plate events ride
/// there — those collections belong to THIS reader, not macrokeys.
fn mouse_event_pids() -> HashSet<u16> {
    let r = neuron::registry::shared();
    r.devices
        .iter()
        .filter(|d| d.dialect == "razer" && d.supports(neuron::registry::Capability::Dpi))
        .flat_map(neuron::registry::DeviceDef::owned_event_pids)
        .collect()
}

// ── HOTPLUG NOTIFIER ────────────────────────────────────────────────────────────────────────────
//
// Windows will TELL us when a HID interface arrives (`WM_DEVICECHANGE`), which turns the arm pass
// from a 20-second poll into a reaction. This is a message-only window on its own thread whose
// entire job is to nudge the monitor loop; it never touches device state itself, so the arm logic
// stays in one place and the unsafe surface stays this small.
//
// The poll is KEPT as a backstop, deliberately: notification delivery depends on the pump staying
// alive and on the OS classing the change as an interface arrival, and neither is worth betting
// the side plate on. Belt and braces — the notifier makes it fast, the poll makes it certain.

/// How long to let a freshly-arrived device settle before enumerating. USB brings interfaces up
/// over several milliseconds and a collection can be present but not yet openable at the first
/// notification; enumerating too eagerly just fails and waits for the backstop.
const HOTPLUG_SETTLE: Duration = Duration::from_millis(250);

/// The monitor's wake sender. Process-global because there is exactly one notifier and one
/// monitor, both owned by [`start`] — the same single-owner model the rest of this module uses.
static NOTIFY_TX: Mutex<Option<std::sync::mpsc::Sender<()>>> = Mutex::new(None);

/// Announce a device-interface change to the monitor loop. Never blocks and never panics: a full
/// or disconnected channel just means the monitor is already about to run a pass.
fn notify_hotplug() {
    if let Some(tx) = NOTIFY_TX
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .as_ref()
    {
        let _ = tx.send(());
    }
}

/// Start the OS device-arrival notifier. `None` means the monitor runs on its poll alone — the
/// pre-existing behaviour, so every failure here degrades to "slower", never to "broken".
#[cfg(windows)]
fn spawn_hotplug_notifier() -> Option<std::sync::mpsc::Receiver<()>> {
    let (tx, rx) = std::sync::mpsc::channel();
    *NOTIFY_TX
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(tx);
    if !crate::worker::spawn_detached("neuron-hidwatch-notify", || unsafe { notifier_pump() }) {
        *NOTIFY_TX.lock().unwrap_or_else(std::sync::PoisonError::into_inner) = None;
        return None;
    }
    Some(rx)
}

#[cfg(windows)]
fn schedule_resume_reassert() {
    static RESUME_PENDING: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);
    if RESUME_PENDING
        .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
        .is_err()
    {
        return;
    }
    crate::worker::spawn_guarded(
        "neuron-resume-reassert",
        || RESUME_PENDING.store(false, Ordering::Release),
        || {
            std::thread::sleep(Duration::from_millis(1500));
            neuron::sensa::suspend_resume_reset();
            neuron::hid_haptics::hid_topology_changed();
            notify_hotplug();
            if let Some(_mutation) = begin_device_mutation() {
                basilisk::recover_all_on_resume();
            }
            startup_reassert();
        },
    );
}

#[cfg(not(windows))]
fn spawn_hotplug_notifier() -> Option<std::sync::mpsc::Receiver<()>> {
    // No backend yet — the monitor's poll is the whole mechanism on this platform.
    None
}

/// The notifier thread: a message-only window registered for HID device-interface changes, then a
/// message pump for the life of the process.
#[cfg(windows)]
unsafe fn notifier_pump() {
    use windows_sys::Win32::Devices::HumanInterfaceDevice::GUID_DEVINTERFACE_HID;
    use windows_sys::Win32::System::Power::RegisterSuspendResumeNotification;
    use windows_sys::Win32::UI::WindowsAndMessaging::{
        CreateWindowExW, DefWindowProcW, DispatchMessageW, GetMessageW, RegisterClassW,
        RegisterDeviceNotificationW, TranslateMessage, DBT_DEVICEARRIVAL,
        DBT_DEVICEREMOVECOMPLETE, DBT_DEVTYP_DEVICEINTERFACE, DEVICE_NOTIFY_WINDOW_HANDLE,
        DEV_BROADCAST_DEVICEINTERFACE_W, MSG, WM_DEVICECHANGE, WNDCLASSW,
        WS_EX_NOACTIVATE, WS_EX_TOOLWINDOW, WS_POPUP,
    };

    unsafe extern "system" fn wndproc(
        hwnd: windows_sys::Win32::Foundation::HWND,
        msg: u32,
        wparam: windows_sys::Win32::Foundation::WPARAM,
        lparam: windows_sys::Win32::Foundation::LPARAM,
    ) -> windows_sys::Win32::Foundation::LRESULT {
        const WM_POWERBROADCAST: u32 = 0x0218;
        const PBT_APMRESUMESUSPEND: u32 = 0x0007;
        const PBT_APMRESUMEAUTOMATIC: u32 = 0x0012;

        // ARRIVAL and REMOVE-COMPLETE both matter: an arrival is a pipe to arm, and a completed
        // removal is the first half of a replug (and the moment a stale reader's path frees up),
        // so re-enumerating on it keeps `armed` honest without waiting for the backstop.
        if msg == WM_DEVICECHANGE
            && (wparam as u32 == DBT_DEVICEARRIVAL || wparam as u32 == DBT_DEVICEREMOVECOMPLETE)
        {
            neuron::sensa::hid_topology_changed();
            neuron::hid_haptics::hid_topology_changed();
            notify_hotplug();
        } else if msg == WM_POWERBROADCAST
            && (wparam as u32 == PBT_APMRESUMESUSPEND || wparam as u32 == PBT_APMRESUMEAUTOMATIC)
        {
            schedule_resume_reassert();
        }
        unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) }
    }

    let class: Vec<u16> = "NeuronHidHotplug\0".encode_utf16().collect();
    let mut wc: WNDCLASSW = std::mem::zeroed();
    wc.lpfnWndProc = Some(wndproc);
    wc.lpszClassName = class.as_ptr();
    // A zero return means the class already exists (a previous `start`) — harmless, and
    // CreateWindowExW below still resolves it by name.
    RegisterClassW(&raw const wc);

    // Hidden unowned top-level window (never HWND_MESSAGE) so both WM_DEVICECHANGE and
    // RegisterSuspendResumeNotification deliver S0ix + S3 power-resume transitions reliably.
    let hwnd = CreateWindowExW(
        WS_EX_TOOLWINDOW | WS_EX_NOACTIVATE,
        class.as_ptr(),
        class.as_ptr(),
        WS_POPUP,
        0,
        0,
        0,
        0,
        std::ptr::null_mut(),
        std::ptr::null_mut(),
        std::ptr::null_mut(),
        std::ptr::null(),
    );
    if hwnd.is_null() {
        if verbose() {
            eprintln!("[hidwatch] hotplug window failed — falling back to the poll backstop");
        }
        return;
    }

    let power_handle = RegisterSuspendResumeNotification(hwnd.cast(), DEVICE_NOTIFY_WINDOW_HANDLE);
    if power_handle == 0 && verbose() {
        eprintln!("[hidwatch] suspend/resume notification refused — relying on WM_POWERBROADCAST");
    }

    let mut filter: DEV_BROADCAST_DEVICEINTERFACE_W = std::mem::zeroed();
    filter.dbcc_size = std::mem::size_of::<DEV_BROADCAST_DEVICEINTERFACE_W>() as u32;
    filter.dbcc_devicetype = DBT_DEVTYP_DEVICEINTERFACE;
    // Scoped to the HID interface class: this module only ever arms HID collections, so a volume
    // mount or a network adapter must not cost an enumeration.
    filter.dbcc_classguid = GUID_DEVINTERFACE_HID;
    let handle = RegisterDeviceNotificationW(
        hwnd.cast(),
        std::ptr::addr_of!(filter).cast(),
        DEVICE_NOTIFY_WINDOW_HANDLE,
    );
    if handle.is_null() {
        if verbose() {
            eprintln!("[hidwatch] device notification refused — falling back to the poll backstop");
        }
        return;
    }

    // Pump for the life of the process. The registration and the window are deliberately NEVER
    // torn down: this thread is detached and lives as long as the app, so there is no shutdown
    // path that could leave a dangling notification handle.
    let mut msg: MSG = std::mem::zeroed();
    while GetMessageW(&raw mut msg, std::ptr::null_mut(), 0, 0) > 0 {
        TranslateMessage(&raw const msg);
        DispatchMessageW(&raw const msg);
    }
}

/// Enumerate and spawn a reader for any event-carrying mouse collection not already armed.
///
/// `None` means ENUMERATION ITSELF FAILED — we learned nothing, which is NOT the same as "there is
/// nothing to arm" and must never be read as one (see `start`). `Some(n)` = enumeration succeeded and
/// `n` newly-armed readers will each attempt an AUTHORITATIVE hardware-mute seed.
///
/// `gate_seeds` makes those `n` readers participate in the [`SEED_PENDING`] countdown that opens the
/// `MicBridge` readiness gate — true only for the INITIAL pass; a later hotplug arm must not touch a
/// countdown that has already run out.
fn arm_new(
    mouse_pids: &HashSet<u16>,
    armed: &Arc<Mutex<HashSet<DevicePath>>>,
    gate_seeds: bool,
) -> Option<usize> {
    let infos = match neuron::transport::enumerate() {
        Ok(v) => v,
        Err(_) => return None, // enumeration failed — say so; do NOT report it as "nothing found"
    };
    // PHASE 1 — decide and claim, spawning NOTHING yet. The seed countdown must be fully known before
    // any reader starts: a fast reader could otherwise finish its seed and drive the count to zero,
    // opening the readiness gate, while we are still discovering the collection whose seed matters.
    let reg = neuron::registry::shared();
    let mut to_spawn = Vec::new();
    for info in infos {
        // Three ways a readable collection earns a reader — each carries its OWN vendor/shape gate,
        // so there is no blanket VID filter above them (an earlier `vid != RAZER_VID continue` made
        // the two family-general paths a lie: a non-razer family's event pipe would be dropped before
        // it was ever checked). Now the emergence in the doc matches the code — a pipe arms purely
        // from what claims it:
        //   • a DPI-mouse's sibling generic-desktop collection (undefined usage `u=0x0000`) or a
        //     vendor page — the 04/05 button/settings reports; gated to the Razer DPI-mouse pid set
        //     (`mouse_pids`), which is itself Razer-only, so this path stays Razer by construction;
        //   • ANY registry def's declared event-pipe (`DeviceDef::event_pipe_matches`) — the PER-
        //     DEVICE override from `[events]` DATA; vendor-matched (`vendor_id == info.vid`) so a pid
        //     collision across vendors can't mis-arm;
        //   • ANY dialect's FAMILY-wide push vocabulary (`neuron::dialect::event_dialect_for`) — the
        //     dialect's own `claims` carries its vendor/shape signature (razer-audio pins Razer VID +
        //     000c/0001/64B), so a future non-Razer family with an events pipe arms here too, from
        //     SHAPE alone, with no def anywhere.
        // Skip the OS-protected mouse collection + plain media keys (0-length feature report).
        let is_mouse_event = info.vid == neuron::dialect::RAZER_VID
            && mouse_pids.contains(&info.pid)
            && ((info.usage_page == 0x0001 && info.usage == 0x0000) || info.usage_page >= 0xFF00);
        // Readers outlive this pass, so each owns a clone of its definition.
        let event_def = reg.devices.iter().find(|d| {
            d.vendor_id == info.vid
                && d.product_ids().any(|p| p == info.pid)
                && d.event_pipe_matches(info.usage_page, info.usage, info.feature_len)
        }).cloned();
        let event_dialect = neuron::dialect::event_dialect_for(&info);
        if !(is_mouse_event || event_def.is_some() || event_dialect.is_some()) {
            continue;
        }
        // claim this collection (HashSet::insert is false if already armed → skip)
        if !armed.lock().unwrap_or_else(std::sync::PoisonError::into_inner).insert(info.path.clone()) {
            continue;
        }
        // The SAME predicate `spawn_reader`'s seed path uses — see `will_attempt_seed`.
        let will_seed = will_attempt_seed(event_dialect, &info.product);
        to_spawn.push((info, event_def, event_dialect, will_seed));
    }
    let audio_seeds = to_spawn.iter().filter(|(_, _, _, seed)| *seed).count();
    // PHASE 2 — arm the countdown FIRST, then spawn. Now no reader can outrun the discovery above.
    if gate_seeds && audio_seeds > 0 {
        SEED_PENDING.store(audio_seeds, Ordering::SeqCst);
    }
    let spawned = to_spawn.len();
    for (info, event_def, event_dialect, will_seed) in to_spawn {
        let basilisk_container = basilisk::container(&info);
        let unit_key = neuron::transport::unit_key(&info);
        let has_group = neuron::transport::has_physical_group(&info);
        spawn_reader(
            info.pid,
            info.path.clone(),
            basilisk_container,
            unit_key,
            has_group,
            armed.clone(),
            event_def,
            event_dialect,
            info.product.clone(),
            gate_seeds && will_seed,
        );
    }
    if verbose() && spawned > 0 {
        eprintln!("[hidwatch] armed {spawned} collection(s)");
    }
    // A (re)connected device came up with its factory button functions: bring the binds back.
    if spawned > 0 {
        crate::buttonfw::reapply();
    }
    // Wake silent USB layout pads automatically (skips BT and already-streaming pads; gated by `safety::gate_write`).
    crate::worker::spawn_detached("neuron-pad-wake", neuron::layout::wake_silent_pads);
    Some(audio_seeds)
}

fn spawn_reader(
    pid: u16,
    path: DevicePath,
    basilisk_container: Option<String>,
    unit_key: String,
    has_group: bool,
    armed: Arc<Mutex<HashSet<DevicePath>>>,
    def: Option<neuron::registry::DeviceDef>,
    dialect: Option<&'static dyn neuron::dialect::Dialect>,
    product: String,
    // `gate_seed`: this reader is one of the INITIAL pass's counted seeds — it must call `seed_done`
    // exactly once when its authoritative-seed attempt completes (or definitively can't run), so the
    // last one out opens the `MicBridge` gate. See `SEED_PENDING`.
    gate_seed: bool,
) {
    let tag = format!("pid={pid:04x}");
    // Record this collection's product string in the emergent capability surface (see
    // `hardware_mute_products`'s doc) THE MOMENT a dialect-claimed events collection arms — before we
    // know it will ever push anything — so glue's capability check can resolve it as soon as it's
    // live. The insertion RULE (empty never lands; the write facet only on a proven setter) lives in
    // `note_audio_capability`, where tests pin it.
    if let Some(d) = dialect {
        note_audio_capability(d, &product);
    }
    // `armed` claimed this collection's path in `arm_new` before this spawn — the release below is
    // the ONE place that un-claims it (on open failure, on read-loop exit, on a spawn refusal/panic),
    // so the monitor can always retry a stranded claim instead of a collection going deaf forever.
    let release_armed = armed;
    let release_path = path.clone();
    crate::worker::spawn_guarded(
        "neuron-hidwatch",
        move || {
            release_armed
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .remove(&release_path);
            // Drop the mute-edge baseline too, so a replug of this path re-seeds from a fresh
            // authoritative read instead of comparing against a stale pre-unplug value.
            forget_mute_baseline(&release_path);
            if let Some((unit_id, canon, remaining)) = deferred_router()
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .release(&release_path)
            {
                neuron::controls::inject_event(neuron::controls::ControlEvent {
                    pid: Some(canon),
                    stream: neuron::controls::Stream::Deferred(unit_id),
                    hits: remaining,
                    raw: Vec::new(),
                });
            }
        },
        move || {
            // Input posture, same as the macro-key reader: this thread is where a mouse's vendor
            // event reports (DPI/scroll-stage/side buttons) first become visible to us, and it lives
            // blocked in a HID read — prompt wake-up is the entire job.
            neuron::timing::boost_input_thread();
            let reader = match neuron::transport::open_reader(&path) {
                Ok(r) => r,
                Err(e) => {
                    if verbose() {
                        eprintln!("[hidwatch] {tag}: not readable ({e})");
                    }
                    // This counted seed will never run — settle the countdown anyway, or the gate
                    // would wait on a reader that has already given up.
                    if gate_seed {
                        seed_done();
                    }
                    return; // release un-claims `path`; the monitor retries later
                }
            };
            deferred_router()
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .register(pid, &path, &unit_key, has_group);
            if verbose() {
                eprintln!("[hidwatch] LISTENING {tag}");
            }
            // AUTHORITATIVE SEED: a best-effort one-shot read of the current mute state, ONCE per arm,
            // so the UI is correct from launch — not only after the first tap. Opens its own FEATURE
            // transport on the same collection (the reader handle above is INPUT-only); any failure
            // (device asleep, not this family) is silently skipped — this is a seed, not a requirement.
            // Runs on this reader's own thread, before the read loop starts, so it costs no extra thread.
            // THE seed path — gated by the SAME `will_attempt_seed` predicate `arm_new` counted with,
            // so the countdown and this can never drift apart.
            if will_attempt_seed(dialect, &product) {
                if let Some(d) = dialect {
                    if let Ok(t) = neuron::transport::open_path(&path) {
                        if let Some(muted) = d.read_audio_mute(t.as_ref()) {
                            // Seed the mute-edge baseline from this authoritative read BEFORE the
                            // reader loop runs, so the device's first report is compared against real
                            // prior state instead of being fired as a phantom tap (a startup /
                            // reconnect heartbeat is not a user action). `bridge_mic_mute` mirrors it
                            // to the OS; this records what the HW edge detector should treat as "was".
                            seed_mute_baseline(&path, muted);
                            bridge_mic_mute(&product, muted);
                        }
                    }
                }
                // This collection's bridge step has now COMPLETED — it either seeded the OS mute from
                // hardware truth, or definitively could not (asleep / unreadable / not this family),
                // which waiting longer cannot improve. Settle the countdown EITHER WAY; the LAST
                // counted reader to get here opens the `MicBridge` gate. `start()` deliberately does
                // not pre-signal while any seed is pending — that would release the `mic_mute` unit
                // to read the PRE-bridge OS mute, the exact race the reconciler exists to kill.
                if gate_seed {
                    seed_done();
                }
            }
            let mut buf = [0u8; 64];
            loop {
                match neuron::transport::classify_read(reader.read(&mut buf)) {
                    neuron::transport::ReadStep::Data(n) if n > 0 => {
                        if verbose() {
                            eprint!("[hidwatch] {tag} n={n} ");
                            for b in &buf[..n] {
                                eprint!("{b:02x} ");
                            }
                            eprintln!();
                        }
                        decode(
                            &buf[..n],
                            pid,
                            &path,
                            basilisk_container.as_deref(),
                            def.as_ref(),
                            dialect,
                            &product,
                        );
                        // lazy battery freshness — piggyback on activity (the device is awake; it's
                        // sending reports), throttled, off-thread so a slow open never stalls reads.
                        if neuron::vitals::due(pid, false) {
                            // `due` already advanced the throttle (claimed the read slot). If the
                            // read never runs — thread refused OR the worker panicked — the slot
                            // must be released to the SHORT stale-retry, not left claimed for the
                            // full interval: `done(None)` marks it stale. A completed read reports
                            // its own success/failure inside the worker.
                            crate::worker::spawn_notify(
                                "neuron-hidwatch-batt",
                                move || if let Some((b, c)) = read_battery(pid) {
                                    neuron::vitals::observe(pid, b, c, false);
                                    true
                                } else {
                                    neuron::vitals::mark_stale(pid);
                                    if verbose() {
                                        eprintln!("[hidwatch] pid={pid:04x}: battery read failed");
                                    }
                                    false
                                },
                                move |ran| {
                                    if ran.is_none() {
                                        neuron::vitals::mark_stale(pid);
                                    }
                                },
                            );
                        }
                    }
                    neuron::transport::ReadStep::Data(_) | neuron::transport::ReadStep::Idle => {}
                    neuron::transport::ReadStep::Gone => {
                        // unplugged / device gone — release un-claims `path` so the monitor re-arms.
                        if verbose() {
                            eprintln!("[hidwatch] {tag}: closed");
                        }
                        // Its volatile button functions are gone with it; re-apply covers a link
                        // (cable or dongle) that is still connected.
                        let instance = neuron::transport::path_instance(&path.as_os_str().to_string_lossy());
                        neuron::buttons::forget_instance(pid, &instance);
                        crate::buttonfw::reapply();
                        return;
                    }
                }
            }
        },
    );
}

/// Record an arming, dialect-claimed collection's product string on the emergent capability
/// surface(s): the READ facet always, the WRITE facet only when the arming dialect PROVED a setter
/// (`Dialect::audio_mute_writable` — today never: razer-audio is read-only, hidpp/razer have no audio
/// concept; the plumbing is ready for a future writable family with zero call-site changes).
///
/// The insertion INVARIANT, pinned by tests below: an EMPTY (or blank) product is NEVER inserted.
/// These stores hold needles for `neuron::audio::endpoint_matches_product`, whose contract is that an
/// empty needle identifies nothing — the stores must only ever hold strings that can actually resolve
/// an endpoint, so a nameless collection simply doesn't surface a capability.
fn note_audio_capability(dialect: &dyn neuron::dialect::Dialect, product: &str) {
    let product = product.trim();
    if product.is_empty() {
        return;
    }
    mute_products_store().lock().unwrap_or_else(std::sync::PoisonError::into_inner).insert(product.to_string());
    if dialect.audio_mute_writable() {
        mute_writable_store().lock().unwrap_or_else(std::sync::PoisonError::into_inner).insert(product.to_string());
    }
}

/// The emergent capability surface glue reads: audio-product names discovered from LIVE claiming (a
/// dialect-claimed events collection actually arming), never from any def. Insert-only — a replug
/// re-inserts the same string, harmlessly; nothing is ever removed, so a momentary read race can never
/// see a product vanish mid-session. Lazily created (a `HashSet` can't init a `const` static).
fn mute_products_store() -> &'static Mutex<HashSet<String>> {
    static S: OnceLock<Mutex<HashSet<String>>> = OnceLock::new();
    S.get_or_init(|| Mutex::new(HashSet::new()))
}

/// Snapshot of every USB product string a hardware-mute-pushing collection has armed under, this
/// session. `glue::endpoint_has_hardware_mute` reads this to decide whether an audio endpoint's mute
/// is hardware-owned — discovered from what the dialect layer actually CLAIMED and armed, not from a
/// registry def (a def with its own `[events]` `MuteState` entry is a SEPARATE, additional check there).
pub fn hardware_mute_products() -> Vec<String> {
    mute_products_store().lock().unwrap_or_else(std::sync::PoisonError::into_inner).iter().cloned().collect()
}

/// The WRITE facet's own store, lazily created — mirrors [`mute_products_store`].
fn mute_writable_store() -> &'static Mutex<HashSet<String>> {
    static S: OnceLock<Mutex<HashSet<String>>> = OnceLock::new();
    S.get_or_init(|| Mutex::new(HashSet::new()))
}

/// The emergent WRITE-facet surface: a product lands here ONLY when its arming dialect's
/// `audio_mute_writable()` is true (today: never — see `spawn_reader`; the plumbing is ready for a
/// writable-mute family).
pub fn mute_writable_products() -> Vec<String> {
    mute_writable_store().lock().unwrap_or_else(std::sync::PoisonError::into_inner).iter().cloned().collect()
}

/// Bridge an audio device's firmware tap-mute (its pushed `05 11 <state>`-shaped report) to the
/// OS/Core-Audio capture mute, the shared mic-state provider, and the UI — the `MuteState` handler for
/// [`decode`]. Setting the OS mute lights up the whole chain the resident dispatch loop already
/// watches (Discord/games follow the OS mute the same way Synapse used to drive it), with no extra UI
/// plumbing beyond the two explicit nudges below.
///
/// Off-thread: endpoint resolution + `VolumeCtl::open` do COM enumeration that must never stall this
/// reader loop. Idempotent (setting the mute it already has is harmless), so a duplicate report is a
/// no-op. Cross-platform via the `audio` seam — off Windows endpoint resolution returns `None`, so
/// this compiles and no-ops with zero cfg here.
///
/// Endpoint resolution is BY DEVICE IDENTITY, not a global guess: `find_capture(product)` resolves
/// via the ONE shared identity predicate (`neuron::audio::endpoint_matches_product` — the endpoint's
/// Core-Audio name contains the USB product string, e.g. "Microphone (2- Razer Seiren V3 Mini)"
/// contains "Razer Seiren V3 Mini") — so a second capture device never receives THIS device's mute.
/// `product` is the arming collection's OWN USB product string (not a def's `name`, which may not
/// exist at all for a dialect-only arm). There is deliberately NO fallback to a generic
/// `resolve_capture(None)` guess: an unresolvable event is not bridged (see below).
///
/// ORDER MATTERS: (1) the OS mute FIRST, so any poller that races this reads the already-converged
/// state; (2) `mic_state::publish_hardware` so the shared provider (and anything reading it, like the
/// `miclight` pattern) flips instantly instead of waiting for its own next sample; (3) the UI nudge
/// last, once the truth it will read is already settled.
/// Per-device last-seen hardware mute state — so a repeated / retransmitted / heartbeat mute report
/// doesn't re-fire the tap. Keyed by the collection's [`DevicePath`], NOT the pid: two identical
/// mics share a pid but are distinct paths, and pid-keying would let their reports overwrite each
/// other's baseline (hiding a real tap, or manufacturing an edge as activity alternates).
fn mute_state() -> &'static Mutex<HashMap<DevicePath, bool>> {
    static LAST: OnceLock<Mutex<HashMap<DevicePath, bool>>> = OnceLock::new();
    LAST.get_or_init(|| Mutex::new(HashMap::new()))
}

/// Record the baseline mute state established WITHOUT a user action — the arm-time AUTHORITATIVE
/// SEED's hardware read. Because it seeds the baseline, the FIRST report the reader then decodes is
/// compared against real prior state instead of being taken as an edge on faith, so a startup /
/// reconnect heartbeat can't manufacture a phantom tap.
fn seed_mute_baseline(path: &DevicePath, muted: bool) {
    mute_state()
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .insert(path.clone(), muted);
}

/// Drop a device's baseline when its reader exits, so a stale entry can't linger across a replug.
fn forget_mute_baseline(path: &DevicePath) {
    mute_state()
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .remove(path);
}

/// Did this report's mute state CHANGE from what we last knew for this device? Returns `true` on a
/// genuine flip. A first report with NO prior baseline (a device that couldn't be seeded — asleep /
/// unreadable at arm time) is honestly `true`: we have no state proving it isn't a real tap, and the
/// safe direction for an unseeded device is to surface the user's action, not swallow it. Once a
/// seed OR a first report has established a baseline, every repeat is correctly deduped.
fn mute_state_changed(path: &DevicePath, muted: bool) -> bool {
    match mute_state()
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .insert(path.clone(), muted)
    {
        Some(prev) => prev != muted,
        None => true,
    }
}

/// A PHYSICAL mic tap fires `Trigger::MicTap` and its synthetic raw-Input twin, through the same
/// engine seam a hardware button uses (`dispatch::inject_trigger`), so it composes with `HyperShift`
/// layers / intents / SAFE-mode exactly like any other control. Mirrors the pair the dispatch
/// detector fires — but sourced from the HID edge, so it is immediate and needs no inference.
fn fire_mic_tap(pid: u16) {
    crate::dispatch::inject_trigger(neuron::engine::Trigger::MicTap);
    let (page, usage) = neuron::controls::MIC_TAP;
    // Canonical at the door, like every other producer — this injection site is exactly the one
    // that used to ship a raw link-mode pid and silently fail to match a pid-scoped bind.
    crate::dispatch::inject_trigger(neuron::engine::Trigger::Input {
        page,
        usage,
        pid: Some(neuron::registry::CanonicalPid::of(pid)),
    });
}

fn bridge_mic_mute(product: &str, muted: bool) {
    if product.trim().is_empty() {
        // No USB product string → we cannot identify WHICH capture endpoint pushed this, and a
        // generic guess (resolve_capture(None)) would set the mute on whatever default/first mic that
        // returns — a real WRONG-DEVICE write, not a stale readout. With nothing to match on, the tap
        // is simply not bridged — nothing downstream either: publishing to the shared provider or
        // nudging the UI for a device we can't name would be the same wrong-device lie in softer
        // form. (`find_capture("")` is ALSO a no-match by the predicate's own contract now — this
        // early return is the honest log line + skipping the pointless thread, not the safety.)
        // (A dialect-armed pipe on real Razer hardware always reports a product string.)
        if verbose() {
            eprintln!("[hidwatch] mute event with no product string — not bridged (endpoint unidentifiable)");
        }
        return;
    }
    let product = product.to_string();
    crate::worker::spawn_detached("neuron-hidwatch-mute", move || {
        // DEVICE-PRECISE: only the capture endpoint whose Core-Audio name CONTAINS this device's USB
        // product string. NO resolve_capture(None) fallback — on a name miss (localized/stripped
        // endpoint string) we skip the OS write entirely: an honest no-op beats muting someone else's
        // mic. The UI row still learns of the tap via `notify_hardware_mute`, matched by the SAME
        // product, so a miss here degrades to "OS doesn't follow" for that one device, never a
        // cross-device write.
        if let Some(ep) = neuron::audio::find_capture(&product) {
            if let Some(ctl) = neuron::audio::VolumeCtl::open(&ep.id) {
                // Mirror the hardware mute to the OS. `set_mute` returns whether it actually changed
                // the state — only THEN open the mic-tap self-write window, so the dispatch poll
                // doesn't double-fire on the OS transition we just caused (this bridge already
                // surfaces the physical tap via `fire_mic_tap`). A no-op write (the OS mute already
                // matched hardware — the common launch-seed case) opens no window, so it can't shadow
                // a real tap. ONLY the DEFAULT endpoint arms the process-global window: this bridge is
                // DEVICE-PRECISE, and a secondary mic's transition must not shadow the default's.
                let changed = ctl.set_mute(muted);
                if changed && neuron::audio::is_default_capture_id(&ep.id) {
                    neuron::mic_state::note_self_mute_write();
                }
            }
        }
        neuron::mic_state::publish_hardware(muted);
        crate::glue::notify_hardware_mute(&product, muted);
    });
}

/// Translate one device-pushed report into the right action. De-dup / edge logic live downstream.
/// `def` is the registry def whose event pipe armed this collection (`None` for a plain mouse
/// collection, or a dialect-only arm with no def loaded); `dialect` is the family that PUSHES events
/// on this collection's shape (`None` when neither a def nor a dialect claims it — unreachable in
/// practice, since `arm_new` only spawns a reader when at least one of the three arming conditions
/// holds). Event resolution order: `def.event_for` FIRST (the per-device OVERRIDE) then
/// `dialect.default_event_for` (the family fallback) — so a device with its own `[events]` table
/// always wins over the family's generic vocabulary, and a device with NO def (or an empty auto one)
/// still gets the family's events. `product` is the arming collection's own USB product string, used
/// (not `def.name`, which may not exist) to resolve the OS capture endpoint in `bridge_mic_mute`.
fn decode(
    buf: &[u8],
    pid: u16,
    path: &DevicePath,
    basilisk_container: Option<&str>,
    def: Option<&neuron::registry::DeviceDef>,
    dialect: Option<&'static dyn neuron::dialect::Dialect>,
    product: &str,
) {
    if buf.len() < 6 {
        return;
    }
    // ALIAS COLLECTIONS ON A SHORT LEASH: a receiver-sideband pid carries the paired device's
    // deferred-button events and nothing we should act on twice. The device's own collections
    // (under its link-mode pid) already deliver the mute bridge, the cycle intents, and the 05
    // settings pushes — handling them here too would double-fire every one (two pipes can mirror
    // the same report). Deferred BUTTONS are safe to take from either pipe: they inject a held-
    // set snapshot, and identical snapshots from two pipes produce one edge (HoldEdges diffs).
    if neuron::registry::is_event_alias_pid(pid) {
        if buf[0] == 0x04 {
            inject_deferred_buttons(buf, pid, path);
        }
        return;
    }
    // REGISTRY-DRIVEN EVENTS FIRST (a def's own `[events]` table, e.g. a curated Seiren-class def),
    // else the FAMILY vocabulary (`Dialect::default_event_for`, e.g. razer-audio's `05 11` tap-mute) —
    // ahead of the 04/05 hardcoded families below so either always wins. The resolution chain +
    // payload read are pure (`mute_event_state`) so tests pin them without touching the OS mute.
    if let Some(muted) = mute_event_state(buf, def, dialect) {
        bridge_mic_mute(product, muted);
        // Fire MicTap on the mute-state EDGE only. `mute_event_state` reports the state a report
        // CARRIES, not that it changed — a device that repeats/retransmits an unchanged mute report
        // (or heartbeats it), or the FIRST report after an arm-time seed, would otherwise fire the
        // tap (and its raw-input twin, and any bound
        // actions) again for no user action. Dedup per device against its last seen state.
        if mute_state_changed(path, muted) {
            // THE physical tap fires MicTap — from the HID edge we just decoded (GROUND TRUTH), not
            // by inferring it back out of the OS mute `bridge_mic_mute` is about to write. That write
            // is neuron's OWN, so the dispatch detector declines to credit it to the user (see
            // `mic_state`'s self-write window) — which is what stops a double-fire, and is also why
            // firing HERE is mandatory: without it a physical Seiren tap would run NO MicTap bindings
            // at all. Firing from the HID edge is also INSTANT — no ~400ms cache lag.
            //
            // The launch AUTHORITATIVE SEED reaches `bridge_mic_mute` by a DIFFERENT path (a direct
            // getter read, not this report handler), so it never fires a tap for boot state.
            fire_mic_tap(pid);
        }
        return;
    }
    // 04-FAMILY: the DRIVER-MODE deferred-button vocabulary (see module header). Inject the
    // aggregated held-button snapshot per physical unit into the dispatch spine, which runs all
    // HyperShift/plate/bind evaluation and falls back cleanly via `enqueue_deferred_stock` for
    // unclaimed or pass-through cycle codes (`0x50`/`0x52`/`0x57`).
    if buf[0] == 0x04 {
        inject_deferred_buttons(buf, pid, path);
        return;
    }
    if buf[0] != 0x05 {
        return;
    }
    match buf[1] {
        // DPI changed: X then Y as big-endian u16 (device sets both axes together).
        0x02 => {
            let dpi = u32::from(u16::from_be_bytes([buf[2], buf[3]]));
            if (100..=30_000).contains(&dpi) {
                // The wander this subsystem exists to catch is silent by nature — it happens while
                // the user is away and the only witness is the device's own announce. A breadcrumb
                // costs a pointer store and puts the value in the flight recorder, so the next
                // occurrence is evidence in `neuron-crash.log` rather than a bug report from memory.
                crate::flight::trace("dpi", "device announced dpi", u64::from(dpi));
                let unit = neuron::transport::path_instance(&path.as_os_str().to_string_lossy());
                batch_push_unit(pid, &unit, Push::Dpi(dpi));
                // WAKE-RECONCILE, SECOND TRIGGER. The `05 0c` power poke is NOT emitted on every wake:
                // dpi_trap.log 08:39 (resident app) caught a wake that restored DPI 16000 and announced
                // it (`05 02 3e 80`) with NO `05 0c` — so the power-event trigger never fired and the
                // stale plane sat uncorrected. The DPI-announce is the RELIABLE signal: it fires on
                // every device-side DPI change, including the stale restore itself (the device confesses
                // its own corruption). But unlike the `05 0c` reassert (unconditional), this trigger is
                // ATTRIBUTED: the announce also fires for neuron's own writes and for the user's
                // onboard DPI button, so `maybe_reconcile_announced` heals only a value that
                // `neuron::dpi_origin` can account for to neither. The decision
                // to admit this wake is made SYNCHRONOUSLY via the SAME 5s per-unit `reassert_due`
                // debounce the `05 0c` hook uses: whichever trigger sees a given wake FIRST stamps the
                // window and the other bows out, so one wake never double-fires a reconcile. A trigger
                // that then declines hands the window back (`reassert_release`). The work itself rides
                // an off-thread worker — the classification reads host state, and a reconcile is
                // control-pipe round-trips that must never block this reader.
                if reassert_due(pid, &unit) {
                    let announced = dpi as u16;
                    crate::worker::spawn_detached("neuron-hidwatch-dpi", move || {
                        let Some(_mutation) = begin_device_mutation() else { return };
                        maybe_reconcile_announced(pid, &unit, announced);
                    });
                }
            }
        }
        // Scroll / sensitivity stage changed: 1-based stage in byte[2]. The enabled count is read
        // from the device when the batch flushes (off this reader thread).
        0x3a => {
            let stage = u32::from(buf[2]);
            if stage >= 1 {
                let unit = neuron::transport::path_instance(&path.as_os_str().to_string_lossy());
                batch_push_unit(pid, &unit, Push::Scroll(stage));
            }
        }
        0x09 if basilisk::is_wake_report(pid, buf) => {
            let unit = neuron::transport::path_instance(&path.as_os_str().to_string_lossy());
            if let Some(container) = basilisk_container {
                note_wake(pid, &unit);
                basilisk::queue_recovery(container);
            } else if neuron::action::input_armed()
                && !neuron::writes::writes_paused()
                && reassert_due(pid, &unit)
            {
                let pid_w = pid;
                let unit_w = unit;
                crate::worker::spawn_detached("neuron-hidwatch-wake-fallback", move || {
                    let Some(_mutation) = begin_device_mutation() else { return };
                    maybe_reassert(pid_w, &unit_w);
                });
            }
        }
        // Power/charge poke — STATELESS. Settle the charge state (poll until it latches) then observe
        // as a real EVENT (fires a card even on a freshly-plugged device's first sample). Off-thread.
        //
        // The `05 0c` family ALSO fires on WAKE-from-idle — and that is when the wake-restore trap
        // bites: a device wakes with a STALE factory volatile plane (the Naga self-announced DPI 16000
        // with its stage table reverted while the persisted store stayed clean, 2026-07-07). Trap-proven
        // in BOTH device modes — the restoring source is an unmapped onboard-profile flash, not driver
        // mode — so the heal below is mode-independent. Real Synapse re-asserts config on every wake; we
        // take that duty here. The debounce decision is made SYNCHRONOUSLY on this listener thread (the
        // wake burst emits several 05-events; only the first arms a reconcile), but the reconcile itself
        // — control-pipe round-trips that must never block this reader — rides the SAME off-thread charge
        // worker, sequenced AFTER the settle so two control paths don't contend on the device's one
        // feature channel.
        //
        // KEPT as the BELT even though the `05 02` announce is the reliable wake signal: some wakes DO
        // emit `05 0c`, and one may not announce a DPI change at all (if the restored DPI happens to
        // equal what the volatile plane already held, the device emits no `05 02`). Both triggers funnel
        // into ONE debounced reconcile via the shared `reassert_due` stamps — whichever fires first for
        // a given wake wins the window — so this belt never double-fires against the announce path. The
        // `05 0c` reassert stays UNCONDITIONAL: a power poke is never a user's onboard DPI button, so
        // there is nothing here to attribute and nothing to protect. It is also the only path that
        // still catches a corrupted STAGE TABLE whose active DPI happens to match intent — the
        // announce path judges the announced DPI alone, so the belt is what covers the 2026-07-23
        // factory-table shape.
        0x0c => {
            let unit = neuron::transport::path_instance(&path.as_os_str().to_string_lossy());
            note_wake(pid, &unit);
            let reassert = reassert_due(pid, &unit);
            crate::worker::spawn_detached("neuron-hidwatch-charge", move || {
                let Some(_mutation) = begin_device_mutation() else { return };
                if let Some((b, c)) = settle_charge(pid, &unit) { neuron::vitals::observe(pid, b, c, true) } else {
                    neuron::vitals::mark_stale(pid);
                    if verbose() {
                        eprintln!("[hidwatch] pid={pid:04x}: charge settle read failed");
                    }
                }
                if reassert {
                    maybe_reassert(pid, &unit);
                }
                crate::buttonfw::reapply();
            });
        }
        // SIDE PLATE attached/detached: the swappable plate's hardware strap-code rides in byte[2].
        // Push-only — there is NO getter (a full getter sweep + swap-diff confirmed zero change), so
        // THIS report is the detection. Resolve the strap-code to a human label via the device's
        // registry `[side_plates]` map (id 0 = detached, handled in `plate_label`), then hand it to the
        // batcher — which absorbs the mid-seat bounce AND folds it into the wake-burst sync detection.
        0x0e => {
            let id = buf[2];
            let label = plate_label(pid, id);
            // RAW log stays on every event (discovery still sees the whole bounce under NEURON_HIDWATCH=1).
            if verbose() {
                eprintln!("[hidwatch] pid={pid:04x}: side plate -> {label} (id={id:#04x}) [raw]");
            }
            // Only the SETTLED value reaches `confirm`, and only if the batch isn't a wake-sync burst —
            // the bounce + the burst are both absorbed in the batcher, keeping `confirm` pure.
            let unit = neuron::transport::path_instance(&path.as_os_str().to_string_lossy());
            batch_push_unit(pid, &unit, Push::Plate(id, label));
            // SEAM (next phase): a plate change could also drive a per-plate PROFILE auto-switch.
            // Wire it here, off this same de-dup'd edge, so a swap both cards AND switches in one place.
        }
        _ => {}
    }
}

/// The PURE half of the hardware-mute event path: resolve one pushed report against the two-layer
/// event vocabulary and, when it names a `MuteState`, read the state bit the payload carries
/// (`report[2]`: 0=live, 1=muted). Resolution order is the contract [`decode`] promises — a def's own
/// `[events]` table FIRST (the per-device OVERRIDE), the family vocabulary
/// (`Dialect::default_event_for`) second — so a device with a curated def always wins over the
/// family's generic map, and a device with NO def still speaks via its family. `None` = this report
/// carries no mute event (or is too short to carry the state bit) — the caller falls through to the
/// other report families. No I/O, no globals: the side-effectful bridging stays in
/// [`bridge_mic_mute`], which is why tests can pin this chain without touching the OS mute.
fn mute_event_state(
    buf: &[u8],
    def: Option<&neuron::registry::DeviceDef>,
    dialect: Option<&dyn neuron::dialect::Dialect>,
) -> Option<bool> {
    let event = def
        .and_then(|d| d.event_for(buf))
        .or_else(|| dialect.and_then(|d| d.default_event_for(buf)));
    match event? {
        EventKind::MuteState => (buf.len() >= 3).then(|| buf[2] != 0),
    }
}

#[derive(Default)]
struct DeferredRouter {
    agg: neuron::controls::DeferredAggregator,
    primary_units: HashMap<u32, Vec<(u16, DevicePath)>>,
    by_path_unit: HashMap<String, (u32, neuron::registry::CanonicalPid, bool)>,
}

fn deferred_router() -> &'static Mutex<DeferredRouter> {
    static ROUTER: OnceLock<Mutex<DeferredRouter>> = OnceLock::new();
    ROUTER.get_or_init(|| Mutex::new(DeferredRouter::default()))
}

impl DeferredRouter {
    fn register(&mut self, pid: u16, path: &DevicePath, unit_key: &str, has_group: bool) -> u32 {
        self.register_with_role(
            pid,
            path,
            unit_key,
            has_group,
            !neuron::registry::is_event_alias_pid(pid),
        )
    }

    fn register_with_role(
        &mut self,
        pid: u16,
        path: &DevicePath,
        unit_key: &str,
        has_group: bool,
        is_primary: bool,
    ) -> u32 {
        let path_key = path.as_os_str().to_string_lossy().into_owned();
        let unit_id = if has_group {
            neuron::controls::collection_id(unit_key)
        } else {
            neuron::controls::collection_id(&path_key)
        };
        let canon = neuron::registry::CanonicalPid::of(pid);
        self.by_path_unit.insert(path_key, (unit_id, canon, is_primary));
        if is_primary {
            let paths = self.primary_units.entry(unit_id).or_default();
            if !paths.iter().any(|(p, existing)| *p == pid && existing == path) {
                paths.push((pid, path.clone()));
            }
        }
        unit_id
    }

    fn resolve_unit(&self, pid: u16, path: &DevicePath) -> (u32, neuron::registry::CanonicalPid) {
        let path_key = path.as_os_str().to_string_lossy().into_owned();
        if let Some(&(unit_id, canon, _)) = self.by_path_unit.get(&path_key) {
            return (unit_id, canon);
        }
        (
            neuron::controls::collection_id(&path_key),
            neuron::registry::CanonicalPid::of(pid),
        )
    }

    fn update(
        &mut self,
        pid: u16,
        path: &DevicePath,
        hits: Vec<(u16, u16)>,
    ) -> (u32, neuron::registry::CanonicalPid, Vec<(u16, u16)>) {
        let path_key = path.as_os_str().to_string_lossy().into_owned();
        let (unit_id, canon) = self.resolve_unit(pid, path);
        let merged = self.agg.update(&path_key, unit_id, canon, hits);
        (unit_id, canon, merged)
    }

    fn release(
        &mut self,
        path: &DevicePath,
    ) -> Option<(u32, neuron::registry::CanonicalPid, Vec<(u16, u16)>)> {
        let path_key = path.as_os_str().to_string_lossy().into_owned();
        if let Some((unit_id, _canon, is_primary)) = self.by_path_unit.remove(&path_key) {
            if is_primary {
                if let Some(paths) = self.primary_units.get_mut(&unit_id) {
                    paths.retain(|(_, existing)| existing != path);
                    if paths.is_empty() {
                        self.primary_units.remove(&unit_id);
                    }
                }
            }
        }
        self.agg.release(&path_key)
    }

    fn primary_for_unit(&self, unit_id: u32) -> Option<(u16, DevicePath)> {
        self.primary_units
            .get(&unit_id)
            .and_then(|paths| paths.first().cloned())
    }
}

/// Queue a stock deferred-button cycle intent (`0x50`/`0x52`/`0x57`) onto `unit_id`'s serial
/// button worker after the live dispatch spine has evaluated active/held layers and binds.
pub(crate) fn enqueue_deferred_stock(unit_id: u32, code: u8) -> bool {
    let Some(intent) = button_intent(code) else {
        return false;
    };
    let target = deferred_router()
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .primary_for_unit(unit_id);
    let Some((pid, path)) = target else {
        return false;
    };
    crate::flight::trace("dpi", "deferred button intent", u64::from(code));
    let Some(tx) = button_worker() else {
        return false;
    };
    tx.send((pid, path, intent)).is_ok()
}

/// Inject a driver-mode deferred-button report as bindable `(RAZER_MACRO_PAGE, code)` controls,
/// aggregated per physical unit so sibling/alias collections never release each other's held keys
/// and twin mice remain isolated.
fn inject_deferred_buttons(buf: &[u8], pid: u16, path: &DevicePath) {
    let raw_hits = deferred_hits(buf);
    let (unit_id, canon, hits) = deferred_router()
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .update(pid, path, raw_hits);
    if verbose() {
        eprintln!("[hidwatch] pid={pid:04x} unit={unit_id:08x} deferred buttons hits={hits:02x?}");
    }
    neuron::controls::inject_event(neuron::controls::ControlEvent {
        pid: Some(canon),
        stream: neuron::controls::Stream::Deferred(unit_id),
        hits,
        raw: buf.to_vec(),
    });
}

/// The pure half of [`inject_deferred_buttons`]: all observed deferred-button codes in a `04`
/// report (`0x01` FN/HyperShift, `0x20..=0x5F` side-plate/M keys and DPI/Scroll/Profile buttons).
fn deferred_hits(buf: &[u8]) -> Vec<(u16, u16)> {
    neuron::controls::decode_razer_deferred(buf).unwrap_or_default()
}

/// Map a 04-family deferred-button code to the cycle [`Intent`] it REQUESTS. Pure + table-testable so
/// the vocabulary is pinned without hardware. All three cycle UP: a deferred button carries no
/// direction (the firmware forwards only "pressed"), and a single physical button walks its cycle
/// forward — the same one-way step Synapse's onboard buttons do. buf[1]==0x00 (release) and any
/// unrecognized code fall through to `None` — every real press is a DELIBERATE user act, so there is
/// nothing to debounce; the serial worker's in-order execution is the whole ordering contract (3
/// presses = 3 steps).
///
/// INTERPLAY (DpiCycle): the volatile DPI write `run_shared_intent` makes here itself provokes a
/// device `05 02` DPI-announce, which feeds `maybe_reconcile_announced`. Our own step is never fought
/// because the write recorded itself in `neuron::dpi_origin` first, so the announce classifies as an
/// echo. That used to depend on the announced value happening to be a member of the device's
/// persisted cycle — which meant it also depended on the active profile's `dpi_stages` matching that
/// cycle, and quietly stopped being true for anyone whose stage list had drifted. It no longer
/// depends on either.
pub(crate) fn button_intent(code: u8) -> Option<neuron::action::Intent> {
    use neuron::action::{Direction, Intent};
    match code {
        0x52 => Some(Intent::DpiCycle(Direction::Up)),
        0x57 => Some(Intent::ScrollStageCycle(Direction::Up)),
        0x50 => Some(Intent::ProfileCycle(Direction::Up)),
        _ => None,
    }
}

type DeferredButton = (u16, DevicePath, neuron::action::Intent);

/// The SINGLE deferred-button implementer. Lazily spawned on first press; every mapped press is sent
/// down this one channel so presses execute STRICTLY in order and never race each other on the device's
/// one control pipe (two cycle-writes interleaving would corrupt the step). Returns the send-end; the
/// receive-end lives in the worker loop forever.
// `service_sender` caches the send-end ONLY once the worker actually spawned — so a refused spawn
// (resource exhaustion) can't leave presses flowing into a dead channel forever; the next press
// retries. `None` = the worker can't start right now, so the press is dropped honestly.
fn button_worker() -> Option<std::sync::mpsc::Sender<DeferredButton>> {
    static TX: crate::worker::Service<DeferredButton> = crate::worker::Service::new();
    crate::worker::service_sender(&TX, "neuron-hidwatch-button", |rx| {
        // drain CONTAINS a panic per press (a malformed HID reply slice-indexing, say) so one bad
        // press can't kill the serial button worker for the rest of the run.
        crate::worker::drain(rx, "neuron-hidwatch-button", |(pid, path, intent)| {
            let Some(_mutation) = begin_device_mutation() else { return };
            fulfill_button(pid, &path, intent);
        });
    })
}

/// Fulfill one deferred-button request on the serial worker (never the reader). The DRIVER-MODE GATE:
/// read `device_mode` FRESH per press and act only when it reads 0x03. WHY act only in driver mode — in
/// NORMAL mode (0x00) the firmware acts on the button ITSELF and merely announces the result via the
/// 05-family, so cycling here too would DOUBLE-APPLY; in driver mode the firmware defers and the 04
/// event is a REQUEST we must satisfy. WHY fresh, not cached — the lighting stream's driver lease comes
/// and goes, so a cached mode would either drop presses (stale "normal") or double-apply (stale
/// "driver"); the getter round-trip is cheap next to the write it guards. Past the gate, the request
/// rides the same shared cycle policy the CLI/GUI dispatch use (stage lookup,
/// read-back-verified volatile writes, confirmation cards) so there is one implementation.
///
/// Every exit leaves a flight breadcrumb: a press that does nothing is otherwise invisible.
fn fulfill_button(pid: u16, path: &DevicePath, intent: neuron::action::Intent) {
    let reg = neuron::registry::shared();
    let Some(d) = open_deferred_device(&reg, pid, path) else {
        crate::flight::trace("button", "deferred press dropped: device did not open", u64::from(pid));
        return;
    };
    let mode = neuron::writes::device_mode(&d);
    if !neuron::writes::mode_is_driver(mode) {
        // normal mode (firmware owns the button) or an unanswered getter (asleep link) — not ours.
        crate::flight::trace("button", "deferred press declined: not driver mode", u64::from(mode.unwrap_or(0xFF)));
        if verbose() {
            eprintln!("[hidwatch] pid={pid:04x}: 04-family button ignored (not in driver mode)");
        }
        return;
    }
    let mut devices = neuron::device::DeviceSession::new(&reg);
    let mut cursor = neuron::intent::ProcessProfileCursor;
    if let Some(msg) = neuron::intent::run_deferred_button_intent(&mut devices, &mut cursor, &intent, &d) {
        let failed = msg.contains("skipped") || msg.contains("failed");
        crate::flight::trace(
            "button",
            if failed { "deferred press failed" } else { "deferred press fulfilled" },
            u64::from(pid),
        );
        if failed || verbose() {
            eprintln!("[hidwatch] pid={pid:04x}: 04-family button -> {msg}");
        }
    }
}

fn open_deferred_device(
    reg: &neuron::registry::Registry,
    pid: u16,
    path: &DevicePath,
) -> Option<neuron::device::Device> {
    use neuron::transport;
    let infos = transport::enumerate().ok()?;
    let source = infos.iter().find(|i| i.pid == pid && &i.path == path)?;
    let unit = transport::unit_key(source);
    let (control, def) = infos.iter().find_map(|i| {
        if i.vid != source.vid || i.pid != pid || transport::unit_key(i) != unit {
            return None;
        }
        let def = reg.defs_for_pid(i.vid, i.pid)
            .find(|def| def.dialect == "razer" && def.matches_control(i))?;
        Some((i, def))
    })?;
    neuron::device::Device::open_path(def.clone(), pid, &control.path).ok()
}

/// Resolve a side-plate hardware strap-code to its human label via the device's registry
/// `[side_plates]` table — the id→label map is DATA (the device TOML), never hardcoded here.
/// Strap-code `0` means no plate ("detached"); an UNKNOWN code degrades to a transparent "plate N"
/// rather than lying, so a firmware that adds a plate still reads honestly before the TOML catches up.
fn plate_label(pid: u16, id: u8) -> String {
    if id == 0 {
        return "detached".into();
    }
    neuron::registry::shared()
        .devices
        .iter()
        .find(|d| d.product_ids().any(|p| p == pid))
        .and_then(|d| d.side_plate_label(id))
        .map_or_else(|| format!("plate {id}"), ToString::to_string)
}

/// One device-pushed settings change, on its way into the batch.
enum Push {
    Dpi(u32),
    Scroll(u32),
    Plate(u8, String), // raw strap-code + its resolved label
}

/// The pending batch of device-pushed settings reports inside one device's current settle window. One
/// slot per kind (so a same-kind bounce / rapid re-press collapses to the LATEST value), each
/// remembering the FIRST instant that kind appeared — that first-seen time is what the burst test
/// measures. One of these lives PER DEVICE (keyed by pid) so two armed mice never share a batch.
struct Batch {
    dpi: Option<(Instant, u32)>,
    scroll: Option<(Instant, u32)>,
    plate: Option<(Instant, u8, String)>,
}
impl Batch {
    const EMPTY: Batch = Batch { dpi: None, scroll: None, plate: None };
}

/// One device's batch plus its settle generation and active deadline. Every push for THAT device
/// bumps the generation and pushes its deadline forward; a single persistent `Condvar`-driven
/// scheduler wakes at the earliest deadline and pops due batches without spawning a thread per event.
struct BatchState {
    batch: Batch,
    generation: u64,
    deadline: Option<Instant>,
}

/// The per-pid pending batches, lazily created (a `HashMap` can't initialize a `const` static).
fn batches() -> &'static Mutex<HashMap<(u16, String), BatchState>> {
    static B: OnceLock<Mutex<HashMap<(u16, String), BatchState>>> = OnceLock::new();
    B.get_or_init(|| Mutex::new(HashMap::new()))
}

fn batch_cv() -> &'static std::sync::Condvar {
    static CV: OnceLock<std::sync::Condvar> = OnceLock::new();
    CV.get_or_init(std::sync::Condvar::new)
}

static BATCH_THREAD_STARTED: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);
#[cfg(test)]
static BATCH_SCHEDULER_SPAWNS: AtomicUsize = AtomicUsize::new(0);

/// Armed deadlines + in-flight `flush_batch` calls — incremented when a `(pid, unit)` transitions
/// from idle to armed, transferred to a panic-safe drop guard when popped, and decremented once
/// `flush_batch` finishes. Zero is PROVABLE pipeline quiescence: every card a flush was going to
/// emit has been emitted.
static PENDING_FLUSHES: AtomicUsize = AtomicUsize::new(0);

/// Add a pushed report to `pid`'s batch and (re)arm its settle window. Same-kind repeats overwrite the
/// VALUE but keep the FIRST-seen instant — so a seating bounce or a rapid DPI re-press stays one kind
/// at one moment, never a fake "burst". Every push bumps THAT device's generation so only its final
/// flush acts; a sibling device's batch and generation are untouched.
#[cfg(test)]
fn batch_push(pid: u16, ev: Push) {
    batch_push_at(pid, ev, Instant::now());
}

fn batch_push_unit(pid: u16, unit: &str, ev: Push) {
    batch_push_at_unit(pid, unit, ev, Instant::now());
}

/// The test seam takes the report's arrival instant rather than reading the wall clock.
/// The instant is what the SYNC TEST in [`flush_batch`] measures, so taking it as a parameter is the
/// seam that lets a test stamp a burst deterministically — a loaded test runner can preempt the
/// pushing thread for longer than [`BURST_SPAN`] between calls, which would misfile a stamped-live
/// burst as lone user actions.
#[cfg(test)]
fn batch_push_at(pid: u16, ev: Push, now: Instant) {
    batch_push_at_unit(pid, "", ev, now);
}

#[cfg(test)]
static TEST_BASE_SETTLE_MS: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
#[cfg(test)]
static TEST_PLATE_SETTLE_MS: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

#[cfg(test)]
fn active_settle_durations() -> (Duration, Duration) {
    let b = TEST_BASE_SETTLE_MS.load(Ordering::Acquire);
    let p = TEST_PLATE_SETTLE_MS.load(Ordering::Acquire);
    (
        if b == 0 { BATCH_SETTLE } else { Duration::from_millis(b) },
        if p == 0 { PLATE_SETTLE } else { Duration::from_millis(p) },
    )
}

fn batch_push_at_unit(pid: u16, unit: &str, ev: Push, now: Instant) {
    #[cfg(test)]
    let (base, plate) = active_settle_durations();
    #[cfg(not(test))]
    let (base, plate) = (BATCH_SETTLE, PLATE_SETTLE);
    batch_push_at_unit_with_settle(pid, unit, ev, now, base, plate);
}

fn batch_push_at_unit_with_settle(
    pid: u16,
    unit: &str,
    ev: Push,
    now: Instant,
    base_settle: Duration,
    plate_settle: Duration,
) {
    let key = (pid, unit.to_owned());
    let mut map = batches().lock().unwrap_or_else(std::sync::PoisonError::into_inner);
    if !BATCH_THREAD_STARTED.load(Ordering::Acquire) {
        if crate::worker::spawn_detached("neuron-hidwatch-batch", batch_scheduler_loop) {
            BATCH_THREAD_STARTED.store(true, Ordering::Release);
            #[cfg(test)]
            BATCH_SCHEDULER_SPAWNS.fetch_add(1, Ordering::SeqCst);
        } else {
            return;
        }
    }
    let st = map.entry(key).or_insert_with(|| BatchState {
        batch: Batch::EMPTY,
        generation: 0,
        deadline: None,
    });
    match ev {
        Push::Dpi(v) => {
            let t = st.batch.dpi.map_or(now, |(t, _)| t);
            st.batch.dpi = Some((t, v));
        }
        Push::Scroll(v) => {
            let t = st.batch.scroll.map_or(now, |(t, _)| t);
            st.batch.scroll = Some((t, v));
        }
        Push::Plate(id, label) => {
            let t = st.batch.plate.as_ref().map_or(now, |(t, _, _)| *t);
            st.batch.plate = Some((t, id, label));
        }
    }
    st.generation = st.generation.wrapping_add(1);
    let wait = if st.batch.plate.is_some() { plate_settle } else { base_settle };
    let was_armed = st.deadline.is_some();
    st.deadline = Some(Instant::now() + wait);
    if !was_armed {
        PENDING_FLUSHES.fetch_add(1, Ordering::SeqCst);
    }
    batch_cv().notify_one();
}

/// Single persistent deadline scheduler for all HID batch settles. Parks in `Condvar::wait` with
/// zero polling overhead when idle, wakes at the earliest pending deadline, pops due batches
/// under the `batches()` lock, and runs `flush_batch` outside the lock with panic recovery.
fn batch_scheduler_loop() {
    struct FlushDone;
    impl Drop for FlushDone {
        fn drop(&mut self) {
            PENDING_FLUSHES.fetch_sub(1, Ordering::SeqCst);
        }
    }
    let cv = batch_cv();
    loop {
        let mut due: Vec<(Instant, u16, String, Batch)> = Vec::new();
        {
            let mut map = batches().lock().unwrap_or_else(std::sync::PoisonError::into_inner);
            loop {
                let earliest = map.values().filter_map(|st| st.deadline).min();
                let Some(next_deadline) = earliest else {
                    map = cv.wait(map).unwrap_or_else(std::sync::PoisonError::into_inner);
                    continue;
                };
                let now = Instant::now();
                if next_deadline > now {
                    let (guard, _) = cv
                        .wait_timeout(map, next_deadline - now)
                        .unwrap_or_else(std::sync::PoisonError::into_inner);
                    map = guard;
                    continue;
                }
                for ((pid, unit), st) in map.iter_mut() {
                    if let Some(dl) = st.deadline {
                        if dl <= now {
                            st.deadline = None;
                            let batch = std::mem::replace(&mut st.batch, Batch::EMPTY);
                            due.push((dl, *pid, unit.clone(), batch));
                        }
                    }
                }
                break;
            }
        }
        due.sort_by_key(|(dl, _, _, _)| *dl);
        for (_, pid, unit, batch) in due {
            let _done = FlushDone;
            let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                flush_batch(pid, &unit, batch);
            }));
        }
    }
}

/// Decide a settled batch. The SYNC TEST: ≥2 distinct card-worthy kinds whose first reports landed
/// within [`BURST_SPAN`] is a device state-announce (a human can't touch two distinct settings that
/// fast) → learn every value SILENTLY. Otherwise each present kind is a real user action → `observe_*`
/// it (which still de-dups and cards on a genuine change). A DETACHED plate (id 0) is the "no plate"
/// beat of a swap, never a state worth announcing, so it never counts toward the burst.
fn flush_batch(pid: u16, unit: &str, b: Batch) {
    let mut firsts: Vec<Instant> = Vec::new();
    if let Some((t, _)) = b.dpi {
        firsts.push(t);
    }
    if let Some((t, _)) = b.scroll {
        firsts.push(t);
    }
    if let Some((t, id, _)) = &b.plate {
        if *id != 0 {
            firsts.push(*t);
        }
    }
    let is_sync = firsts.len() >= 2
        && firsts.iter().min().zip(firsts.iter().max())
            .is_some_and(|(lo, hi)| hi.duration_since(*lo) <= BURST_SPAN);

    if is_sync {
        if let Some((_, v)) = b.dpi {
            if unit.is_empty() {
                neuron::confirm::prime_dpi(pid, v);
            } else {
                neuron::confirm::prime_dpi_unit(pid, unit, v);
            }
            // A wake sync is silent as a NOTIFICATION, never as a fact: the view must still show
            // what the device came back holding.
            crate::glue::post_observation(pid, crate::glue::Observed::Dpi(v));
        }
        if let Some((_, v)) = b.scroll {
            neuron::confirm::prime_scroll(pid, v);
        }
        // A state-announce burst is how we learn the plate on wake/replug WITHOUT carding it, and
        // the latch still follows: the binds track the hardware however we found out. Except a
        // burst's "detached": a Naga woken with the 6-button seated announced plate 0, and believing
        // it dropped that plate's binds until the next swap. A real removal arrives on its own.
        if let Some((_, id, label)) = b.plate.filter(|(_, id, _)| *id != 0) {
            neuron::confirm::prime_side_plate(pid, u32::from(id), &label);
            crate::glue::post_observation(pid, crate::glue::Observed::Plate(label.clone()));
            latch_plate_layer(id, &label);
        }
    } else {
        if let Some((_, v)) = b.dpi {
            if unit.is_empty() {
                neuron::confirm::observe_dpi(pid, v);
            } else {
                neuron::confirm::observe_dpi_unit(pid, unit, v);
            }
            crate::glue::post_observation(pid, crate::glue::Observed::Dpi(v));
        }
        if let Some((_, v)) = b.scroll {
            // An unreadable count (asleep link) still cards the stage, on a track that ends at it.
            let count = scroll_stage_count(pid, unit).unwrap_or(v);
            if v <= count {
                neuron::confirm::observe_scroll(pid, v, count);
            }
        }
        if let Some((_, id, label)) = b.plate {
            neuron::confirm::observe_side_plate(pid, u32::from(id), &label);
            crate::glue::post_observation(pid, crate::glue::Observed::Plate(label.clone()));
            latch_plate_layer(id, &label);
        }
    }
}

/// The enabled scroll-stage count (`0x15/0x81`) of the unit that reported the stage, or `None`
/// when that unit is gone, has no such getter, or does not answer.
fn scroll_stage_count(pid: u16, unit: &str) -> Option<u32> {
    let d = open_device_for_unit(pid, unit)?;
    if !d.def.supports(neuron::registry::Capability::SetScrollStage) {
        return None;
    }
    neuron::writes::scroll_stage_count(&d, neuron::capability::Store::Volatile).ok().map(u32::from)
}

/// Make the seated plate the engine's latched context, so a plate-scoped bind is live exactly
/// while its plate is on the mouse. Strap-code `0` is DETACHED and clears the slot — with no plate
/// there are no plate buttons, so leaving the last plate's binds live would be a lie.
///
/// The layer NAME comes from the registry label, so adding a plate is a TOML edit plus a bind.
fn latch_plate_layer(id: u8, label: &str) {
    let layer = (id != 0).then(|| neuron::engine::side_plate_layer(label));
    crate::buttonfw::set_plate(layer.clone());
    crate::dispatch::latch_context(neuron::engine::SLOT_SIDE_PLATE, layer);
}

/// Open `pid`'s control interface (registry cached) and read battery % + charging. On a charge-read
/// error, fall back to the LAST-KNOWN charging state — never a phantom "unplugged" false — so a blip
/// can't fire a spurious charge card, yet the known-good battery % still feeds the edge logic.
fn read_battery(pid: u16) -> Option<(u8, bool)> {
    let d = open_device(pid)?;
    let b = neuron::capability::battery_percent(&d).ok()?;
    let c = neuron::capability::charging(&d)
        .ok()
        .or_else(|| neuron::vitals::last_charging(pid))
        .unwrap_or(false);
    Some((b, c))
}

/// After a `05 0c` poke from `unit`, poll its charge state until it's STABLE (two identical reads) or a cap
/// elapses, reusing ONE open handle — so the card lands as soon as the device latches (snappy) without
/// trusting a fixed magic delay (reliable on slow-latching firmware). Cap: `NEURON_CHARGE_SETTLE_MS`
/// (default 150, min 50).
fn settle_charge(pid: u16, unit: &str) -> Option<(u8, bool)> {
    let d = open_device_for_unit(pid, unit)?;
    let cap_ms = std::env::var("NEURON_CHARGE_SETTLE_MS")
        .ok()
        .and_then(|s| s.parse::<u64>().ok())
        .unwrap_or(150)
        .max(50);
    let deadline = Instant::now() + Duration::from_millis(cap_ms);
    let mut last: Option<bool> = None;
    loop {
        if let Ok(c) = neuron::capability::charging(&d) {
            if last == Some(c) {
                let b = neuron::capability::battery_percent(&d).ok()?;
                return Some((b, c));
            }
            last = Some(c);
        }
        if Instant::now() >= deadline {
            // timeout — best effort: the last read (or the prior known state), plus a battery read.
            let c = last.or_else(|| neuron::vitals::last_charging(pid))?;
            let b = neuron::capability::battery_percent(&d).ok()?;
            return Some((b, c));
        }
        thread::sleep(Duration::from_millis(8));
    }
}

/// STARTUP REASSERT — one detached pass over every connected device with a recorded feel intent,
/// healing it exactly like a wake would ([`reconcile_now`]'s intent-first path, same debounce
/// stamps so a wake burst right after launch can't double-heal). This closes the window the wake
/// triggers can't see: the app was NOT running when the device wandered (power-cycle while the PC
/// was off, another machine, Synapse) — at launch nothing pushes a `05 0c`/`05 02` report, so
/// without this pass the mouse would sit on foreign state until the next sleep/wake.
pub fn startup_reassert() {
    crate::worker::spawn_detached("neuron-feel-reassert", || {
        let Some(_mutation) = begin_device_mutation() else { return };
        let reg = neuron::registry::shared();
        let Ok(infos) = neuron::transport::enumerate() else { return };
        let mut seen: HashSet<(u16, String)> = HashSet::new();
        for i in &infos {
            let unit = i.instance();
            if !seen.insert((i.pid, unit.clone())) {
                continue;
            }
            // only devices the user configured through neuron, and only the razer custody family
            // (the varstore getters the reassert reads are razer-framed).
            if neuron::feel_intent::get_unit(i.pid, &unit).is_none() {
                continue;
            }
            let is_razer = reg
                .devices
                .iter()
                .any(|d| d.product_ids().any(|p| p == i.pid) && d.dialect == "razer");
            if !is_razer {
                continue;
            }
            if !reassert_due(i.pid, &unit) {
                continue; // a wake burst already armed one for this unit
            }
            let _gate = crate::host::io_gate(i.pid);
            if let Some(d) = open_device_for_unit(i.pid, &unit) {
                reconcile_now(i.pid, &d);
            }
        }
    });
}

fn open_device(pid: u16) -> Option<neuron::device::Device> {
    let reg = neuron::registry::shared();
    let def = reg.devices.iter().find(|d| d.product_ids().any(|p| p == pid))?;
    neuron::device::Device::open(def.clone(), pid).ok()
}

/// Open the control pipe belonging to one physical unit, even when another connected unit shares
/// its VID/PID. Event-triggered reconciliation must act on the device that emitted the report.
fn open_device_for_unit(pid: u16, unit: &str) -> Option<neuron::device::Device> {
    let reg = neuron::registry::shared();
    let infos = neuron::transport::enumerate().ok()?;
    for info in infos {
        if info.pid != pid || info.instance() != unit {
            continue;
        }
        // This worker only performs the Razer varstore reconcile. Filter by family before choosing
        // a same-PID definition, then by that family's control-pipe predicate; enumeration order
        // must not route a DPI event through a different protocol family.
        if let Some(def) = reg
            .defs_for_pid(info.vid, info.pid)
            .find(|def| def.dialect == "razer" && def.matches_control(&info))
        {
            return neuron::device::Device::open_path(def.clone(), pid, &info.path).ok();
        }
    }
    None
}

/// WAKE-RECONCILE debounce, SHARED across BOTH wake triggers. The `05 0c` power/wake family fires
/// SEVERAL events per wake burst, and the `05 02` DPI-announce fires on the same wake too; without a
/// shared window each would queue its own reconcile (redundant control-pipe traffic against a
/// just-woken device — and the announce and a power event for the SAME wake would double-fire). One
/// stamp map, so at most one reconcile per pid per window regardless of which trigger saw the wake
/// first.
const REASSERT_DEBOUNCE: Duration = Duration::from_secs(5);

/// Per-unit last-reassert stamps (lazily created — a `HashMap` can't init a `const` static).
fn reassert_stamps() -> &'static Mutex<HashMap<(u16, String), Instant>> {
    static S: OnceLock<Mutex<HashMap<(u16, String), Instant>>> = OnceLock::new();
    S.get_or_init(|| Mutex::new(HashMap::new()))
}

/// Should this physical unit reassert now? True (and stamps the moment) only when the debounce
/// window has elapsed since the last reassert — so a wake BURST arms exactly one. Decided
/// synchronously on the listener thread so the burst is collapsed before any worker spawns.
fn reassert_due(pid: u16, unit: &str) -> bool {
    let mut map = reassert_stamps().lock().unwrap_or_else(std::sync::PoisonError::into_inner);
    let now = Instant::now();
    let key = (pid, unit.to_owned());
    match map.get(&key) {
        Some(&last) if now.duration_since(last) < REASSERT_DEBOUNCE => false,
        _ => {
            map.insert(key, now);
            true
        }
    }
}

/// Per-unit moment of the last `05 0c` power poke — the one unambiguous "this device just woke"
/// signal the firmware gives us.
fn wake_stamps() -> &'static Mutex<HashMap<(u16, String), Instant>> {
    static W: OnceLock<Mutex<HashMap<(u16, String), Instant>>> = OnceLock::new();
    W.get_or_init(|| Mutex::new(HashMap::new()))
}

/// Note that `pid` just announced a power event.
fn note_wake(pid: u16, unit: &str) {
    let mut map = wake_stamps().lock().unwrap_or_else(std::sync::PoisonError::into_inner);
    map.insert((pid, unit.to_owned()), Instant::now());
}

/// Did `pid` wake within the last [`WAKE_CONTEXT`]? Used only to decide whether an announce neuron
/// cannot attribute is more likely the user's hand or the firmware reloading state.
fn recent_wake(pid: u16, unit: &str) -> bool {
    let map = wake_stamps().lock().unwrap_or_else(std::sync::PoisonError::into_inner);
    map.get(&(pid, unit.to_owned())).is_some_and(|t| t.elapsed() < WAKE_CONTEXT)
}

/// How long after a power poke an unattributable DPI announce is read as part of the wake rather
/// than as a person pressing a button. Generous next to a wake burst (a few ms) and far shorter
/// than any session of actual use, so it costs at most one adoption right after a wake.
const WAKE_CONTEXT: Duration = Duration::from_secs(10);

/// Hand back the window [`reassert_due`] just claimed, so another trigger for the SAME wake can
/// still take it.
///
/// The debounce exists to stop a wake burst queueing several reconciles, and it treats the three
/// triggers as interchangeable. They are not: the `05 02` announce is the only one that can decline
/// (an announce that is our own echo, or that matches what the user configured, must heal nothing),
/// and until this existed a declining announce still burned the window — silencing the unconditional
/// `05 0c` belt for the next five seconds. Whoever decides NOT to heal releases, so the claim tracks
/// reconciles actually run rather than glances taken.
fn reassert_release(pid: u16, unit: &str) {
    let mut map = reassert_stamps().lock().unwrap_or_else(std::sync::PoisonError::into_inner);
    map.remove(&(pid, unit.to_owned()));
}

/// Reconcile `pid`'s volatile DPI plane with its persisted truth after a wake — the Synapse duty
/// neuron owes for a device whose onboard-profile flash reloads factory tables on wake (see
/// `writes::reconcile_volatile_with_persisted` for the trap). NO device-mode gate: the reconcile was
/// once gated to driver mode on the assumption a normal-mode wake loads persisted config, but the
/// 2026-07-07 trap DISPROVED that — a NORMAL-mode wake restored the factory volatile table from the
/// unmapped profile store all the same. So it runs on every razer wake; the reconcile's OWN
/// disagreement gate (it writes nothing when the two planes already agree) provides the do-no-harm
/// property the mode gate was only approximating. Runs on the charge worker thread (off the reader).
/// Logs the outcome (a rare, debounced device-integrity event earns a line even without
/// `NEURON_HIDWATCH`; the read/verify inside the write is the safety net so a failure is honest, never a
/// silent corruption).
fn maybe_reassert(pid: u16, unit: &str) {
    let _gate = crate::host::io_gate(pid);
    let Some(d) = open_device_for_unit(pid, unit) else {
        return;
    };
    if d.def.dialect != "razer" {
        return;
    }
    reconcile_now(pid, &d);
}

/// The DPI-ANNOUNCE (`05 02`) worker. Runs off the reader after the shared [`reassert_due`] debounce
/// admitted this event.
///
/// The announce fires on EVERY device-side DPI change — neuron's own writes coming back, the user's
/// onboard button, and a wake restoring a stale plane — and the report itself carries nothing that
/// tells them apart. It does not have to: [`neuron::dpi_origin::classify`] answers from what was
/// recorded when the write happened, so this is a lookup rather than an inference.
///
///   • [`Origin::Echo`] — a write this process made. Ours; nothing to heal.
///   • [`Origin::Configured`] — what the user's durable record says they want (this is the channel a
///     `neuron dpi …` run in another process arrives on).
///   • [`Origin::Unknown`] — no recorded intent for this device, so nothing to compare and nothing a
///     reassert could write anyway.
///   • [`Origin::Foreign`] — accounted for by neither. Heal it, but only past the custody gate
///     below: attribution can only speak for changes that pass through neuron, and in normal mode
///     the DPI button does not.
///
/// Same `dialect != "razer"` family gate as [`maybe_reassert`]: the varstore getters the reconcile
/// reads are razer-framed, so bail before any read on a non-razer def resolved for this unit.
fn maybe_reconcile_announced(pid: u16, unit: &str, announced: u16) {
    use neuron::dpi_origin::Origin;
    // Classified BEFORE opening the device: the answer is host-side, and a device that has gone back
    // to sleep must not turn "this was our own write" into an open failure.
    let origin = neuron::dpi_origin::classify(pid, unit, announced);
    if origin != Origin::Foreign {
        // Release the window: this glance ran no reconcile, and the `05 0c` belt may still have a
        // real claim on the same wake.
        reassert_release(pid, unit);
        crate::flight::trace("dpi", "announce accounted for; not healed", u64::from(announced));
        if verbose() {
            eprintln!("[hidwatch] pid={pid:04x}: DPI announce {announced} is {origin:?}; no reconcile");
        }
        return;
    }
    let _gate = crate::host::io_gate(pid);
    let Some(d) = open_device_for_unit(pid, unit) else {
        reassert_release(pid, unit);
        return;
    };
    if d.def.dialect != "razer" {
        reassert_release(pid, unit);
        return;
    }
    // THE CUSTODY GATE, and the reason provenance alone is not enough here. Attribution can only
    // account for DPI changes that PASS THROUGH neuron, and which changes those are is decided by
    // the device's mode: in driver mode the firmware defers its DPI button to us (see
    // [`fulfill_button`]), so every legitimate change is one we wrote and stamped, and an
    // unattributed one really is the device moving on its own. In NORMAL mode the firmware walks
    // the cycle ITSELF and merely announces the result — that announce is the user's thumb, and
    // nothing distinguishes it from a stale restore at this point. Healing it would fight them.
    //
    // An UNREADABLE mode is treated as "not ours" for the same reason, and it is not hypothetical:
    // the Naga V2 Pro over its dongle answers `00/84` while awake (0x03, 2026-09-29) but not while
    // the link sleeps, so a press that races the wake declines here and in [`fulfill_button`].
    //
    // Declining here does not leave such a device unprotected: the `05 0c` power poke and
    // `startup_reassert` still reconcile it, and both are WAKE-triggered rather than button-
    // triggered, so neither can be provoked by a press.
    let mode = neuron::writes::device_mode(&d);
    if !neuron::writes::mode_is_driver(mode) {
        reassert_release(pid, unit);
        adopt_unattributable(pid, unit, announced);
        crate::flight::trace(
            "dpi",
            "announce foreign but the button is not ours to attribute",
            u64::from(mode.unwrap_or(0xFF)),
        );
        if verbose() {
            eprintln!(
                "[hidwatch] pid={pid:04x}: DPI announce {announced} foreign, but device_mode={mode:?} is not driver — no reconcile"
            );
        }
        return;
    }
    crate::flight::trace("dpi", "announce foreign; healing", u64::from(announced));
    reconcile_now(pid, &d);
}

/// Learn a DPI neuron could not attribute but has good reason to believe the user chose.
///
/// Declining to HEAL is only half of respecting a firmware-owned DPI button. The recorded intent is
/// what `reassert_feel` enforces on every wake, and it is mode-blind — so leaving it stale means the
/// user's press stands until the mouse next sleeps and is then quietly undone. That is the same
/// symptom as a device that changes its own DPI, produced by neuron instead of by the firmware.
///
/// Two conditions, and both are needed:
///
///   * the value is one of the stages the user THEMSELVES configured. A cycle button can only land
///     on a configured stop, so a value outside the table was not a press — that is the shape the
///     2026-07-07 trap had (factory 16000 against a `[800, 30000]` table), and adopting it would
///     launder a corruption into the record.
///   * no power poke in the last [`WAKE_CONTEXT`]. A restore arrives as part of a wake; a person
///     pressing a button is using a mouse that is already awake. This is the only signal that
///     separates the two, and without it the ambiguity is genuine — a wake that restores the OTHER
///     configured stage is indistinguishable from a press, by construction.
///
/// Records only the active DPI, never the stage table: the table is the user's configuration and a
/// press does not edit it.
fn adopt_unattributable(pid: u16, unit: &str, announced: u16) {
    let Some(intent) = neuron::feel_intent::get_unit(pid, unit) else {
        return; // nothing configured, so nothing to keep coherent
    };
    if !intent.stages.contains(&announced) {
        return;
    }
    if recent_wake(pid, unit) {
        crate::flight::trace("dpi", "not adopted: arrived with a wake", u64::from(announced));
        return;
    }
    match neuron::feel_intent::record_dpi_unit(pid, unit, announced, announced) {
        Ok(()) => {
            crate::flight::trace("dpi", "adopted the user's onboard choice", u64::from(announced));
            if verbose() {
                eprintln!("[hidwatch] pid={pid:04x}: adopted onboard DPI {announced} as intent");
            }
        }
        Err(e) => {
            if verbose() {
                eprintln!("[hidwatch] pid={pid:04x}: adopting onboard DPI {announced} failed: {e}");
            }
        }
    }
}

fn unit_reconcile_lock(pid: u16, unit: &str) -> Arc<Mutex<()>> {
    static LOCKS: OnceLock<Mutex<HashMap<(u16, String), Arc<Mutex<()>>>>> = OnceLock::new();
    let map = LOCKS.get_or_init(|| Mutex::new(HashMap::new()));
    map.lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .entry((pid, unit.to_owned()))
        .or_insert_with(|| Arc::new(Mutex::new(())))
        .clone()
}

/// Run the disagreement-gated reconcile against an already-opened, already-family-checked device and
/// log the outcome. Serialized per `(pid, unit)` and re-reads `feel_intent` inside the unit lock so
/// concurrent applies never race wake replay.
pub(super) fn reconcile_now(pid: u16, d: &neuron::device::Device) {
    let unit_lock = unit_reconcile_lock(pid, &d.dpi_unit);
    let _unit_guard = unit_lock.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
    if let Some(intent) = neuron::feel_intent::get_unit(pid, &d.dpi_unit) {
        match neuron::writes::reassert_feel(d, &intent) {
            Ok(items) if !items.is_empty() => {
                eprintln!("[hidwatch] pid={pid:04x}: intent-reassert -> {}", items.join(", "));
            }
            Ok(_) => {
                if verbose() {
                    eprintln!("[hidwatch] pid={pid:04x}: intent-reassert (device already matches)");
                }
            }
            Err(e) => {
                if verbose() {
                    eprintln!("[hidwatch] pid={pid:04x}: intent-reassert failed: {e}");
                }
            }
        }
        return;
    }
    match neuron::writes::reconcile_volatile_with_persisted(d) {
        Ok(items) if !items.is_empty() => {
            eprintln!("[hidwatch] pid={pid:04x}: wake-reconcile -> {}", items.join(", "));
        }
        Ok(_) => {
            if verbose() {
                eprintln!("[hidwatch] pid={pid:04x}: wake-reconcile (stores already agree)");
            }
        }
        Err(e) => {
            if verbose() {
                eprintln!("[hidwatch] pid={pid:04x}: wake-reconcile failed: {e}");
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn closing_device_mutations_rejects_new_work_and_waits_for_admitted_work() {
        let mutations = DeviceMutations::new();
        let first = mutations.begin().unwrap();
        let second = mutations.begin().unwrap();
        mutations.close();
        assert!(mutations.begin().is_none());
        assert!(!mutations.wait(Duration::ZERO));
        drop(first);
        assert!(!mutations.wait(Duration::ZERO));
        drop(second);
        assert!(mutations.wait(Duration::ZERO));
        assert!(mutations.begin().is_none());
    }

    // The Naga V2 Pro's dongle PID — the device that ships the `[side_plates]` map.
    const NAGA_PID: u16 = 0x00A8;

    /// The wake stamp is what separates "the user pressed a button" from "the firmware reloaded
    /// state" on a device whose DPI button neuron cannot attribute. It must decay.
    #[test]
    fn a_wake_is_only_recent_for_as_long_as_the_window_says() {
        const PID: u16 = 0xFE02; // a pid no other test drives
        const UNIT: &str = "wake-test-unit";
        assert!(!recent_wake(PID, UNIT), "a device that never woke must not look freshly woken");
        note_wake(PID, UNIT);
        assert!(recent_wake(PID, UNIT), "a poke just seen is wake context");
        // Stamp it far enough back that the window has certainly closed, without sleeping.
        {
            let mut map = wake_stamps().lock().unwrap();
            map.insert((PID, UNIT.into()), neuron::timing::ago(WAKE_CONTEXT + Duration::from_secs(1)));
        }
        assert!(
            !recent_wake(PID, UNIT),
            "past the window an unattributable announce is a person, not a restore"
        );
        wake_stamps().lock().unwrap().remove(&(PID, UNIT.into()));
    }

    /// A trigger that looks and declines must leave the window for one that would actually heal.
    #[test]
    fn releasing_the_debounce_hands_the_wake_back_to_the_other_triggers() {
        // A pid no other test drives, so the process-global stamp map can't be raced.
        const PID: u16 = 0xFE01;
        const UNIT: &str = "debounce-test-unit";
        reassert_release(PID, UNIT);
        assert!(reassert_due(PID, UNIT), "a fresh unit's first claim must be admitted");
        assert!(
            !reassert_due(PID, UNIT),
            "the debounce still has to collapse a burst into one claim"
        );
        // The announce path's decline: it glanced, healed nothing, and gives the window back.
        reassert_release(PID, UNIT);
        assert!(
            reassert_due(PID, UNIT),
            "after a release the 05 0c belt must still be able to claim this wake"
        );
        reassert_release(PID, UNIT);
    }

    #[test]
    fn same_pid_units_have_independent_wake_debounce() {
        const PID: u16 = 0xFE03;
        const UNIT_A: &str = "same-pid-unit-a";
        const UNIT_B: &str = "same-pid-unit-b";
        reassert_release(PID, UNIT_A);
        reassert_release(PID, UNIT_B);
        assert!(reassert_due(PID, UNIT_A));
        assert!(!reassert_due(PID, UNIT_A), "a unit's burst is collapsed");
        assert!(reassert_due(PID, UNIT_B), "another same-PID unit gets its own claim");
        reassert_release(PID, UNIT_A);
        reassert_release(PID, UNIT_B);
    }

    #[test]
    fn event_reconcile_opens_the_matching_same_pid_unit() {
        use neuron::transport::{install_backend, mock::{MockBackend, MockDevice}};

        let _serial = neuron::transport::mock::test_lock()
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let _backend = neuron::transport::deny_hardware();
        let mut backend = MockBackend::new();
        let path_a = DevicePath::from_str_for_tests("\\\\?\\hid#vid_1532&pid_00a8&mi_02#unit-a");
        let path_b = DevicePath::from_str_for_tests("\\\\?\\hid#vid_1532&pid_00a8&mi_02#unit-b");
        let mut a = MockDevice::razer(NAGA_PID, "Naga A");
        a.info.path = path_a.clone();
        // The curated Naga control pipe is Generic Desktop / Mouse (1/2), not the generic vendor
        // usage used by MockDevice::razer's default shape.
        a.info.usage_page = 0x0001;
        a.info.usage = 0x0002;
        let mut b = MockDevice::razer(NAGA_PID, "Naga B");
        b.info.path = path_b.clone();
        b.info.usage_page = 0x0001;
        b.info.usage = 0x0002;
        backend.with(a);
        backend.with(b);
        let _installed = install_backend(Arc::new(backend));

        let unit_b = neuron::transport::path_instance(&path_b.as_os_str().to_string_lossy());
        let opened = open_device_for_unit(NAGA_PID, &unit_b)
            .expect("the requested same-PID unit should resolve through its own control pipe");
        assert_eq!(
            opened.dpi_unit, unit_b,
            "the event worker must not open the first enumerated same-PID device"
        );
        assert_ne!(
            opened.dpi_unit,
            neuron::transport::path_instance(&path_a.as_os_str().to_string_lossy())
        );
    }

    #[test]
    fn deferred_dpi_button_writes_only_to_the_unit_that_reported_it() {
        use neuron::transport::{install_backend, mock::{MockBackend, MockDevice}};

        let _cwd = crate::testsupport::cwd_guard("deferred_button_identity");
        let _serial = neuron::transport::mock::test_lock().lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let mut backend = MockBackend::new();
        let mut add = |unit| {
            let mut device = MockDevice::razer(NAGA_PID, "Naga V2 Pro")
                .answering(0x00, 0x84, &[0x03, 0])
                .answering(0x04, 0x86, &[1, 1, 1, 1, 3, 32, 3, 32, 0, 0])
                .answering(0x04, 0x85, &[0, 3, 32, 3, 33])
                .answering(0x04, 0x05, &[]);
            device.info.path = DevicePath::from_str_for_tests(&format!(r"\\?\hid#vid_1532&pid_00a8&mi_02#{unit}"));
            device.info.usage_page = 1;
            device.info.usage = 2;
            backend.with(device)
        };
        let first = add("deferred-first");
        let source = add("deferred-source");
        let _installed = install_backend(Arc::new(backend));

        let missing = DevicePath::from_str_for_tests(r"\\?\hid#vid_1532&pid_00a8&mi_02#gone");
        fulfill_button(NAGA_PID, &missing, button_intent(0x52).unwrap());
        assert!(first.asked().is_empty());
        assert!(source.asked().is_empty());

        fulfill_button(NAGA_PID, &source.info.path, button_intent(0x52).unwrap());
        assert!(first.asked().is_empty(), "the other unit was asked {:?}", first.asked());
        let requests = source.asked();
        assert_eq!(requests.first(), Some(&(0x00, 0x84)));
        let write = requests.iter().position(|cmd| *cmd == (0x04, 0x05)).unwrap();
        // The unchanged Y axis fails read-back, without publishing to the shared confirmation sink.
        assert!(requests[write + 1..].contains(&(0x04, 0x85)));
    }

    /// A scroll stage or wake from one of two same-model mice reads its count and charge from
    /// that mouse, and a report with no unit reads nothing.
    #[test]
    fn stage_count_and_charge_read_the_unit_that_reported() {
        use neuron::transport::{install_backend, mock::{MockBackend, MockDevice}};

        let _cwd = crate::testsupport::cwd_guard("reporting_unit_reads");
        let _serial = neuron::transport::mock::test_lock().lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let mut backend = MockBackend::new();
        let mut add = |unit| {
            let mut device = MockDevice::razer(NAGA_PID, "Naga V2 Pro")
                .answering(0x15, 0x81, &[0x01, 0x02])
                .answering(0x07, 0x80, &[0, 200])
                .answering(0x07, 0x84, &[0, 0]);
            device.info.path = DevicePath::from_str_for_tests(&format!(r"\\?\hid#vid_1532&pid_00a8&mi_02#{unit}"));
            device.info.usage_page = 1;
            device.info.usage = 2;
            backend.with(device)
        };
        let first = add("reporting-first");
        let source = add("reporting-source");
        let _installed = install_backend(Arc::new(backend));

        assert_eq!(scroll_stage_count(NAGA_PID, ""), None);
        let unit = neuron::transport::path_instance(&source.info.path.as_os_str().to_string_lossy());
        let _ = scroll_stage_count(NAGA_PID, &unit);
        let _ = settle_charge(NAGA_PID, &unit);
        assert!(first.asked().is_empty(), "the other unit was asked {:?}", first.asked());
        assert!(!source.asked().is_empty(), "the reporting unit is the one read");
    }

    /// Deferred-button classification: plate keys become bindable macro-page hits, the cycle
    /// codes stay with the intent path, zeros are padding, and an all-released report is empty
    /// (the Up edges). This is the seam that turned "unknown 04-family code — dropped" into
    /// first-class side-plate binds.
    #[test]
    fn deferred_hits_bind_plate_and_cycle_buttons_and_release_cleanly() {
        // held plate keys 1+3 (codes 0x20/0x22) + padding
        assert_eq!(
            deferred_hits(&[0x04, 0x20, 0x22, 0x00, 0x00, 0x00]),
            vec![
                (neuron::controls::RAZER_MACRO_PAGE, 0x20),
                (neuron::controls::RAZER_MACRO_PAGE, 0x22)
            ]
        );
        // cycle buttons (0x50 Profile, 0x52 DPI, 0x57 Scroll Mode) are also bindable hits
        assert_eq!(
            deferred_hits(&[0x04, 0x52, 0x00, 0x00, 0x00, 0x00]),
            vec![(neuron::controls::RAZER_MACRO_PAGE, 0x52)]
        );
        assert_eq!(
            deferred_hits(&[0x04, 0x50, 0x57, 0x00, 0x00, 0x00]),
            vec![
                (neuron::controls::RAZER_MACRO_PAGE, 0x50),
                (neuron::controls::RAZER_MACRO_PAGE, 0x57)
            ]
        );
        // all released → empty set → the edge detector raises the Ups
        assert_eq!(deferred_hits(&[0x04, 0x00, 0x00, 0x00, 0x00, 0x00]), vec![]);
        // a byte OUTSIDE the deferred-button region (a status/firmware byte) is never a press
        assert_eq!(deferred_hits(&[0x04, 0x7F, 0x02, 0x00, 0x00, 0x00]), vec![]);
        // FN (0x01) is a real deferred button
        assert_eq!(
            deferred_hits(&[0x04, 0x01, 0x00, 0x00, 0x00, 0x00]),
            vec![(neuron::controls::RAZER_MACRO_PAGE, 0x01)]
        );
    }

    // The per-pid batches and `confirm`'s per-pid baselines for NAGA_PID, plus the global sink, are
    // shared across these tests; serialize the tests that drive `decode` (and read the sink) so their
    // settle threads can't interleave across tests.
    static BATCH_TEST_LOCK: Mutex<()> = Mutex::new(());

    /// A stable test device path for `feed`'s reports (DPI/scroll/plate — none touch the mute-edge
    /// map, so one shared path is fine). Mute-dedup tests build their OWN distinct paths.
    fn test_path() -> neuron::transport::DevicePath {
        neuron::transport::DevicePath::from_str_for_tests("test-decode-pipe")
    }

    // Drive one device-pushed report through the real decode path. `b1` is the report kind byte.
    fn feed(b1: u8, b2: u8, b3: u8) {
        let mut buf = [0u8; 16];
        buf[0] = 0x05;
        buf[1] = b1;
        buf[2] = b2;
        buf[3] = b3;
        decode(&buf, NAGA_PID, &test_path(), None, None, None, "");
    }
    fn plate_report(id: u8) {
        feed(0x0e, id, 0);
    }
    // Wait until every in-flight settle worker has finished — PROVABLE quiescence via the
    // PENDING_FLUSHES count, not a fixed sleep a loaded runner can outrun. When this returns,
    // every card the pipeline was going to emit has been emitted.
    struct FastSettle {
        prev_base: u64,
        prev_plate: u64,
    }
    impl FastSettle {
        fn new(base_ms: u64, plate_ms: u64) -> Self {
            let prev_base = TEST_BASE_SETTLE_MS.swap(base_ms, Ordering::AcqRel);
            let prev_plate = TEST_PLATE_SETTLE_MS.swap(plate_ms, Ordering::AcqRel);
            Self { prev_base, prev_plate }
        }
    }
    impl Drop for FastSettle {
        fn drop(&mut self) {
            TEST_BASE_SETTLE_MS.store(self.prev_base, Ordering::Release);
            TEST_PLATE_SETTLE_MS.store(self.prev_plate, Ordering::Release);
        }
    }

    fn settle() {
        while PENDING_FLUSHES.load(Ordering::SeqCst) > 0 {
            thread::sleep(Duration::from_millis(2));
        }
    }

    #[test]
    fn plate_label_resolves_strap_codes_via_registry() {
        // the id→label map is DATA (the device TOML) — these are the live-verified strap-codes.
        assert_eq!(plate_label(NAGA_PID, 0x01), "2-button");
        assert_eq!(plate_label(NAGA_PID, 0x03), "12-button");
        assert_eq!(plate_label(NAGA_PID, 0x04), "6-button");
        // 0 = no plate; an unknown code degrades to a transparent "plate N", never a wrong label.
        assert_eq!(plate_label(NAGA_PID, 0x00), "detached");
        assert_eq!(plate_label(NAGA_PID, 0x09), "plate 9");
    }

    #[test]
    fn lone_plate_report_settles_and_reaches_confirm() {
        // a single 05 0e <strap_id> is ONE kind alone — never a sync burst — so after the settle
        // window it reaches `confirm` and updates the readout.
        let _g = BATCH_TEST_LOCK.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        let _fast = FastSettle::new(10, 25);
        plate_report(0x03); // 12-button
        settle();
        assert_eq!(neuron::confirm::last_plate(NAGA_PID).as_deref(), Some("12-button"));
    }

    /// The report sequence a Naga V2 Pro sent on 2026-09-30 for a wake and then plate swaps
    /// (2-button = 1, 12-button = 3, 6-button = 4, each swap preceded by a detach): one card per
    /// seated plate, named for it.
    #[test]
    fn recorded_plate_swaps_card_each_plate_by_name() {
        let _g = BATCH_TEST_LOCK.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        let _fast = FastSettle::new(10, 25);
        let (tx, rx) = std::sync::mpsc::channel();
        neuron::confirm::set_sink(Some(tx));
        settle();
        let _ = rx.try_iter().count();
        // the wake burst: scroll, dpi and a detached plate together
        feed(0x09, 0x03, 0x01);
        feed(0x02, 0x03, 0x20);
        plate_report(0);
        settle();
        for id in [3u8, 0, 1, 0, 3, 0, 1, 0, 3, 0, 4] {
            plate_report(id);
            settle();
        }
        let got: Vec<String> = rx
            .try_iter()
            .filter(|c| c.kind == neuron::confirm::Kind::SidePlate)
            .filter_map(|c| match c.shape {
                neuron::confirm::Shape::Discrete { label } => Some(label),
                neuron::confirm::Shape::Ranged { .. } => None,
            })
            .collect();
        neuron::confirm::set_sink(None);
        assert_eq!(got, ["12-button", "2-button", "12-button", "2-button", "12-button", "6-button"]);
    }

    /// A 12-button plate slid on slowly: one contact first (code 1, the 2-button's), the full
    /// pattern later. Only the plate that stays is believed.
    #[test]
    fn a_partial_contact_while_seating_never_names_the_wrong_plate() {
        let _g = BATCH_TEST_LOCK.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        let _fast = FastSettle::new(10, 200);
        let (tx, rx) = std::sync::mpsc::channel();
        neuron::confirm::set_sink(Some(tx));
        neuron::confirm::prime_side_plate(NAGA_PID, 4, &plate_label(NAGA_PID, 4));
        settle();
        let _ = rx.try_iter().count();
        plate_report(0);
        plate_report(1);
        thread::sleep(Duration::from_millis(25)); // longer than base settle, shorter than plate settle
        plate_report(3);
        settle();
        let named: Vec<String> = rx
            .try_iter()
            .filter(|c| c.kind == neuron::confirm::Kind::SidePlate)
            .filter_map(|c| match c.shape {
                neuron::confirm::Shape::Discrete { label } => Some(label),
                neuron::confirm::Shape::Ranged { .. } => None,
            })
            .collect();
        neuron::confirm::set_sink(None);
        assert_eq!(named, ["12-button"]);
    }

    #[test]
    fn a_wake_burst_claiming_no_plate_keeps_the_seated_one() {
        let _g = BATCH_TEST_LOCK.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        let _fast = FastSettle::new(10, 25);
        neuron::confirm::prime_side_plate(NAGA_PID, 4, &plate_label(NAGA_PID, 4));
        let t0 = Instant::now();
        batch_push_at(NAGA_PID, Push::Dpi(800), t0);
        batch_push_at(NAGA_PID, Push::Scroll(3), t0);
        batch_push_at(NAGA_PID, Push::Plate(0, plate_label(NAGA_PID, 0)), t0);
        settle();
        assert_eq!(neuron::confirm::last_plate(NAGA_PID).as_deref(), Some("6-button"));
    }

    #[test]
    fn settle_window_keeps_only_the_last_plate_value() {
        // a seating bounce: the strap flickers detached↔seated before it settles. Same-kind reports
        // overwrite the pending value (keeping first-seen), so only the FINAL stable code reaches
        // `confirm` — the flicker never does, and one kind alone is never mistaken for a sync.
        let _g = BATCH_TEST_LOCK.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        let _fast = FastSettle::new(10, 25);
        plate_report(0); // detached
        plate_report(1); // 2-button
        plate_report(0); // detached
        plate_report(1); // settles here
        settle();
        assert_eq!(neuron::confirm::last_plate(NAGA_PID).as_deref(), Some("2-button"));
    }

    #[test]
    fn wake_burst_is_primed_silently_never_carded() {
        // THE FIX: a wake/reconnect re-announces dpi + scroll + plate in one tight burst (these decode
        // calls land within microseconds — far inside BURST_SPAN). That's a STATE SYNC: zero cards,
        // but the state is still LEARNED (the readout reflects the synced plate).
        let _g = BATCH_TEST_LOCK.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        let _fast = FastSettle::new(10, 25);
        let (tx, rx) = std::sync::mpsc::channel();
        neuron::confirm::set_sink(Some(tx));
        // A wake re-announces the plate that is already on; a different plate in a burst is a swap
        // (`a_plate_swap_burst_cards_the_new_plate`). Seat plate 4 first, drained below.
        neuron::confirm::prime_side_plate(NAGA_PID, 4, &plate_label(NAGA_PID, 4));
        // Drain to QUIESCENCE before the actual test. The confirm sink is process-global, so a
        // straggler worker from a PRIOR test (observed as spurious "got N cards" failures only
        // under load) must be flushed out first. `settle()` waits for PENDING_FLUSHES to hit zero
        // — provable quiescence — and we hold BATCH_TEST_LOCK, so after one settle + drain the
        // only cards the assertion below can see are the ones THIS test's pushes produce.
        settle();
        let _ = rx.try_iter().count();
        // Push the burst with ONE shared instant via the `batch_push_at` seam rather than through
        // `feed`. What this test pins is the burst CLASSIFICATION (≥2 kinds inside BURST_SPAN →
        // silent prime), and a loaded parallel runner can preempt this thread for >150ms between
        // feed calls — real wall-clock stamps would then misfile the burst as lone actions and the
        // test would flake. The feed→push decode per kind is covered by the surrounding tests.
        let t0 = Instant::now();
        batch_push_at(NAGA_PID, Push::Dpi(1600), t0);
        batch_push_at(NAGA_PID, Push::Scroll(3), t0);
        batch_push_at(NAGA_PID, Push::Plate(4, plate_label(NAGA_PID, 4)), t0);
        settle();
        // Judge ONLY the kinds the batch pipeline can emit (Dpi/Scroll/SidePlate). The sink is
        // process-global and the parallel runner's OTHER modules card through it concurrently —
        // the dispatch walkers alone produce dozens of Layer cards — and none of that is this
        // test's claim. BATCH_TEST_LOCK guarantees no other BATCH producer runs, so a card of
        // these three kinds inside the window could only have come from the pushes above.
        // (`a_lone_change_outside_any_burst_still_cards` scopes by kind for the same reason.)
        let cards: Vec<_> = rx
            .try_iter()
            .filter(|c| {
                matches!(
                    c.kind,
                    neuron::confirm::Kind::Dpi
                        | neuron::confirm::Kind::Scroll
                        | neuron::confirm::Kind::SidePlate
                )
            })
            .collect();
        neuron::confirm::set_sink(None);
        assert!(cards.is_empty(), "a wake-burst must prime silently, got {cards:?}");
        assert_eq!(neuron::confirm::last_plate(NAGA_PID).as_deref(), Some("6-button"));
    }


    #[test]
    fn a_plate_swap_burst_cards_the_new_plate() {
        // The Naga announces a new plate only inside a full state burst (dpi + scroll + plate), so a
        // burst whose plate differs from the seated one is a swap and cards that plate once.
        let _g = BATCH_TEST_LOCK.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        let (tx, rx) = std::sync::mpsc::channel();
        neuron::confirm::set_sink(Some(tx));
        neuron::confirm::prime_side_plate(NAGA_PID, 1, &plate_label(NAGA_PID, 1));
        settle();
        let _ = rx.try_iter().count();
        let t0 = Instant::now();
        batch_push_at(NAGA_PID, Push::Dpi(800), t0);
        batch_push_at(NAGA_PID, Push::Scroll(1), t0);
        batch_push_at(NAGA_PID, Push::Plate(3, plate_label(NAGA_PID, 3)), t0);
        settle();
        let plates: Vec<_> = rx.try_iter().filter(|c| c.kind == neuron::confirm::Kind::SidePlate).collect();
        neuron::confirm::set_sink(None);
        assert_eq!(plates.len(), 1, "{plates:?}");
        assert!(matches!(&plates[0].shape, neuron::confirm::Shape::Discrete { label } if label == "12-button"));
    }
    #[test]
    fn a_lone_change_outside_any_burst_still_cards() {
        // the other half of foolproof: a single change is a USER action and must still card. Establish
        // a known baseline first (plate 1), then a DIFFERENT lone plate must produce a card — proving
        // the burst guard never over-suppresses genuine input.
        let _g = BATCH_TEST_LOCK.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        plate_report(1); // 2-button — set the baseline (no sink yet)
        settle();
        let (tx, rx) = std::sync::mpsc::channel();
        neuron::confirm::set_sink(Some(tx));
        plate_report(4); // 6-button, ALONE → a real swap → must card
        settle();
        neuron::confirm::set_sink(None);
        let cards: Vec<_> = rx.try_iter().collect();
        assert!(
            cards.iter().any(|c| c.kind == neuron::confirm::Kind::SidePlate),
            "a lone plate swap must still card; got {cards:?}"
        );
    }

    #[test]
    fn decode_ignores_short_or_foreign_reports() {
        let path = test_path();
        let unit = neuron::transport::path_instance(&path.as_os_str().to_string_lossy());
        let key = (NAGA_PID, unit);
        let before_wake = wake_stamps().lock().unwrap().get(&key).copied();
        decode(&[0x05, 0x0e], NAGA_PID, &path, None, None, None, ""); // too short (< 6) — guarded
        decode(&[0x02, 0x0e, 0x03, 0, 0, 0], NAGA_PID, &path, None, None, None, ""); // neither 04 nor 05 lead — guarded
        let after_wake = wake_stamps().lock().unwrap().get(&key).copied();
        assert_eq!(before_wake, after_wake, "short or foreign reports must not mutate wake state");
    }

    #[test]
    fn basilisk_wake_decode_marks_wake_context_only_on_wake_with_container() {
        const BASILISK_PID: u16 = 0x00B9;
        let path = neuron::transport::DevicePath::from_str_for_tests(
            r"\\?\hid#vid_1532&pid_00b9&mi_02#basilisk-decode-test#{4d1e55b2-f16f-11cf-88cb-001111000030}",
        );
        let unit = neuron::transport::path_instance(&path.as_os_str().to_string_lossy());
        wake_stamps().lock().unwrap().remove(&(BASILISK_PID, unit.clone()));

        // Sleep edge, foreign PID, and container-less wake must not stamp wake context.
        decode(&[0x05, 0x09, 0x02, 0x01, 0, 0], BASILISK_PID, &path, Some("unit-a"), None, None, "");
        assert!(!recent_wake(BASILISK_PID, &unit));
        decode(&[0x05, 0x09, 0x03, 0x01, 0, 0], NAGA_PID, &path, Some("unit-a"), None, None, "");
        assert!(!recent_wake(NAGA_PID, &unit));
        decode(&[0x05, 0x09, 0x03, 0x01, 0, 0], BASILISK_PID, &path, None, None, None, "");
        assert!(!recent_wake(BASILISK_PID, &unit));

        // Wake edge with a Windows Container ID marks wake context (disarmed input means no device write).
        assert!(!neuron::action::input_armed());
        decode(&[0x05, 0x09, 0x03, 0x01, 0, 0], BASILISK_PID, &path, Some("unit-a"), None, None, "");
        assert!(recent_wake(BASILISK_PID, &unit));
        wake_stamps().lock().unwrap().remove(&(BASILISK_PID, unit));
    }

    #[test]
    fn mute_edge_dedups_per_device_and_a_seed_prevents_a_phantom_first_tap() {
        // The two hidwatch mute-edge bugs, pinned. `mute_state_changed` fires only on a genuine flip,
        // keyed by DEVICE PATH (not pid, which two identical mics share), and an arm-time seed means
        // the first report after startup is compared to real prior state, not fired on faith.
        let a = neuron::transport::DevicePath::from_str_for_tests("mic-A");
        let b = neuron::transport::DevicePath::from_str_for_tests("mic-B"); // same model → same pid, different path
        forget_mute_baseline(&a);
        forget_mute_baseline(&b);

        // No seed: the first report has no prior state, so it IS treated as an edge (honest — we
        // can't prove it isn't a real tap on an unseeded device).
        assert!(mute_state_changed(&a, true), "first report with no baseline is an edge");
        assert!(!mute_state_changed(&a, true), "a repeat / heartbeat of the same state is NOT");
        assert!(mute_state_changed(&a, false), "a genuine flip is an edge");

        // A SEED establishes the baseline, so the first REPORT that merely echoes it is NOT a tap —
        // this is what stops a startup/reconnect heartbeat from firing every MicTap binding.
        seed_mute_baseline(&b, true); // arm-time authoritative read said "muted"
        assert!(!mute_state_changed(&b, true), "the first report equals the seed → no phantom tap");
        assert!(mute_state_changed(&b, false), "a real change away from the seed fires");

        // Per-DEVICE: B's activity must not have disturbed A's baseline (pid-keying would alias them).
        assert!(!mute_state_changed(&a, false), "A still remembers its own last state, independent of B");
        forget_mute_baseline(&a);
        forget_mute_baseline(&b);
    }

    #[test]
    fn deferred_button_codes_map_to_their_cycle_intents() {
        use neuron::action::{Direction, Intent};
        // the live-captured 04-family vocabulary, pinned. Each maps to its cycle, stepping UP.
        assert!(matches!(button_intent(0x52), Some(Intent::DpiCycle(Direction::Up))));
        assert!(matches!(button_intent(0x57), Some(Intent::ScrollStageCycle(Direction::Up))));
        assert!(matches!(button_intent(0x50), Some(Intent::ProfileCycle(Direction::Up))));
    }

    // ── the hardware-mute event path, pinned WITHOUT hardware or the OS mute ────────────────────
    // `mute_event_state` is the pure resolution chain `decode` promises; these mint a def from TOML
    // (the only public constructor, same as registry.rs's own tests) and resolve the real
    // razer-audio dialect by its live pipe signature — no stubs, the actual production layers.

    /// The razer-audio family, resolved exactly the way `arm_new` resolves it: by claiming the
    /// Seiren-class pipe shape (Razer VID + usage 000c/0001 + 64-byte feature report).
    fn razer_audio() -> &'static dyn neuron::dialect::Dialect {
        let info = neuron::transport::HidDeviceInfo {
            vid: 0x1532,
            pid: 0x056A,
            usage_page: 0x000C,
            usage: 0x0001,
            feature_len: 64,
            input_len: 0,
            output_len: 0,
            input_reports: std::collections::BTreeMap::new(),
            output_reports: std::collections::BTreeMap::new(),
            feature_reports: std::collections::BTreeMap::new(),
            path: neuron::transport::DevicePath::from_str_for_tests("test-pipe"),
            product: "Razer Seiren V3 Mini".into(),
        };
        neuron::dialect::event_dialect_for(&info).expect("razer-audio claims its own signature")
    }

    /// A minimal def whose `[events]` table names a NON-family lead pair (`05 02`) as MuteState —
    /// distinguishable from razer-audio's family `05 11`, so the tests can see WHICH layer answered.
    fn def_with_events() -> neuron::registry::DeviceDef {
        toml::from_str(
            "name = \"Test Seiren\"\ncodename = \"test-seiren\"\nvendor_id = 5426\ntransaction_id = 0x1F\n\
             [[modes]]\nname = \"wired\"\nproduct_id = 1386\n\
             [control_interface]\nusage_page = 1\nusage = 2\nfeature_report_len = 91\n\
             [commands]\n\
             [events]\nusage_page = 12\nusage = 1\nfeature_len = 64\n\
             [events.reports]\n\"0502\" = \"mute_state\"\n",
        )
        .expect("test def parses")
    }

    #[test]
    fn mute_event_resolves_def_override_first_then_family_fallback() {
        let def = def_with_events();
        let fam = razer_audio();
        // the def's OWN vocabulary answers for a lead pair the family doesn't know: the override layer.
        assert_eq!(
            mute_event_state(&[0x05, 0x02, 0x01, 0, 0, 0], Some(&def), Some(fam)),
            Some(true),
            "a def's [events] entry must resolve even when the family vocabulary is silent"
        );
        // the family vocabulary still answers THROUGH a present-but-silent def: the fallback layer.
        assert_eq!(
            mute_event_state(&[0x05, 0x11, 0x00, 0, 0, 0], Some(&def), Some(fam)),
            Some(false),
            "a family push must survive a def that doesn't name it"
        );
        // a def-less (auto/empty) arm still speaks via its family — the emergence the dialect layer buys.
        assert_eq!(mute_event_state(&[0x05, 0x11, 0x01, 0, 0, 0], None, Some(fam)), Some(true));
        // and a def-only arm needs no dialect.
        assert_eq!(mute_event_state(&[0x05, 0x02, 0x00, 0, 0, 0], Some(&def), None), Some(false));
    }

    #[test]
    fn mute_event_ignores_foreign_short_and_unclaimed_reports() {
        let def = def_with_events();
        let fam = razer_audio();
        // a lead pair NEITHER layer names is not a mute event — decode falls through to 04/05 arms.
        assert_eq!(mute_event_state(&[0x05, 0x3a, 0x01, 0, 0, 0], Some(&def), Some(fam)), None);
        // no def and no dialect (a plain mouse collection) can never produce one.
        assert_eq!(mute_event_state(&[0x05, 0x11, 0x01, 0, 0, 0], None, None), None);
        // too short to carry the state bit → not an event, never a guessed state.
        assert_eq!(mute_event_state(&[0x05, 0x11], None, Some(fam)), None);
    }

    #[test]
    fn capability_surface_never_learns_an_empty_product() {
        // the stores hold needles for `endpoint_matches_product`, whose contract is "empty
        // identifies nothing" — so an arm with a stripped/blank product must surface NO capability.
        let fam = razer_audio();
        note_audio_capability(fam, "");
        note_audio_capability(fam, "   ");
        assert!(
            hardware_mute_products().iter().all(|p| !p.trim().is_empty()),
            "a blank product must never land on the capability surface"
        );
    }

    #[test]
    fn capability_surface_learns_read_facet_but_not_unproven_write() {
        let fam = razer_audio();
        // a unique name so this test owns its entry in the process-shared, insert-only store.
        let product = "Test Capability Mic 7f3a";
        note_audio_capability(fam, product);
        assert!(
            hardware_mute_products().iter().any(|p| p == product),
            "an arming dialect-claimed collection must surface the READ facet"
        );
        // razer-audio is read-only (`audio_mute_writable` = false): the WRITE facet must stay
        // empty of it — the UI renders an indicator, never a toggle that would fight the firmware LED.
        assert!(
            !mute_writable_products().iter().any(|p| p == product),
            "a read-only family must never surface the WRITE facet"
        );
    }

    #[test]
    fn releases_and_unknown_button_codes_map_to_nothing() {
        // buf[1]==0x00 is EVERY button's release — never an action. Unknown codes are unseen deferred
        // buttons — ignored (logged under verbose only), never guessed into a wrong cycle.
        assert!(button_intent(0x00).is_none(), "release must map to nothing");
        for code in [0x01u8, 0x51, 0x53, 0x56, 0x99, 0xff] {
            assert!(button_intent(code).is_none(), "unknown code {code:#04x} must map to nothing");
        }
    }

    // ── HOTPLUG BURST STRESS: the map-mutating entry points under concurrent rapid
    // plug/unplug/re-plug, same pid AND distinct pids at once ──────────────────────────────────
    //
    // `mute_products_store`/`mute_writable_store` (via `note_audio_capability`), `batches` (via
    // `batch_push`, the same function `decode`'s 0x02/0x3a/0x0e arms call), and `reassert_stamps`
    // (via `reassert_due`, the same function `decode`'s 0x02/0x0c arms call) are the four
    // process-global `OnceLock<Mutex<..>>` maps keyed by pid/product. Driven DIRECTLY (not through
    // `decode`) so the burst can never touch a real device: `decode`'s own dpi/charge arms spawn a
    // worker that opens a device BY PID (`maybe_reconcile_announced`/`maybe_reassert` ->
    // `open_device`), which for a REGISTERED pid (e.g. `NAGA_PID`, used by this file's other tests)
    // would attempt a real HID open on whatever hardware happens to be plugged into this machine —
    // exactly the "never touch real hardware" line a test must not cross. Calling `batch_push` and
    // `reassert_due` straight — the same functions `decode` calls into — exercises the identical
    // map code with zero device I/O, registered pid or not. `button_worker`/`fulfill_button`/
    // `open_device`/`read_battery`/`settle_charge` are NOT exercised here: every one of them needs a
    // real (or at least registered) device behind `open_device` to do anything but bail early, so
    // they are out of headless scope — honestly excluded rather than faked.
    #[test]
    fn hotplug_burst_stresses_global_maps_without_corruption() {
        let _g = BATCH_TEST_LOCK.lock().unwrap_or_else(std::sync::PoisonError::into_inner);

        const THREADS: u16 = 16;
        const ITERS: usize = 50;
        // even-indexed threads hammer ONE shared pid — rapid plug/unplug/re-plug of the SAME
        // device; odd-indexed threads each own a distinct pid — several different devices at once.
        // Neither pid range is registered in the real device TOMLs, so `open_device` (were it ever
        // reached from here, which it isn't) would bail before any real HID call.
        const SHARED_PID: u16 = 0xE0FF;
        let fam = razer_audio();

        let handles: Vec<_> = (0..THREADS)
            .map(|t| {
                std::thread::spawn(move || {
                    let pid = if t % 2 == 0 { SHARED_PID } else { 0xE100 + t };
                    let product = format!("burst-mic-{t}");
                    for i in 0..ITERS {
                        // "plug": the arm-time capability learn + a device-pushed settings report,
                        // alternating kind so DPI/scroll/plate each get real traffic across the run.
                        note_audio_capability(fam, &product);
                        reassert_due(pid, &format!("hotplug-unit-{t}"));
                        match i % 3 {
                            0 => batch_push(pid, Push::Dpi(800 + (i as u32 % 100))),
                            1 => batch_push(pid, Push::Scroll(1 + (i as u32 % 3))),
                            _ => batch_push(pid, Push::Plate((i % 5) as u8, format!("plate-{i}"))),
                        }
                    }
                })
            })
            .collect();
        for h in handles {
            h.join().expect("a burst thread must never panic");
        }

        // quiesce: let every settle worker the burst spawned finish flushing.
        settle();

        // no poisoned mutex: a raw `.lock()` on each of the four maps must still succeed.
        assert!(mute_products_store().lock().is_ok(), "mute_products_store poisoned");
        assert!(mute_writable_store().lock().is_ok(), "mute_writable_store poisoned");
        assert!(batches().lock().is_ok(), "batches poisoned");
        assert!(reassert_stamps().lock().is_ok(), "reassert_stamps poisoned");

        // every pid the burst touched settled to a CLEAN (fully-flushed) batch — no half-applied
        // state from the storm survives quiescence, whether the pid was shared or exclusive.
        {
            let map = batches().lock().unwrap_or_else(std::sync::PoisonError::into_inner);
            for t in 0..THREADS {
                let pid = if t % 2 == 0 { SHARED_PID } else { 0xE100 + t };
                let st = map
                    .get(&(pid, String::new()))
                    .unwrap_or_else(|| panic!("pid {pid:#06x} lost its batch entry"));
                assert!(
                    st.batch.dpi.is_none() && st.batch.scroll.is_none() && st.batch.plate.is_none(),
                    "pid {pid:#06x} left a half-flushed batch after quiescence: dpi={:?} scroll={:?} plate={:?}",
                    st.batch.dpi,
                    st.batch.scroll,
                    st.batch.plate.as_ref().map(|(_, id, _)| id),
                );
            }
        }

        // reassert_stamps learned every pid the burst touched — the shared pid plus each distinct
        // one — never a phantom key (a torn write landing under the wrong pid) and never a dropped
        // one (contention on the shared pid losing a write outright).
        {
            let map = reassert_stamps().lock().unwrap_or_else(std::sync::PoisonError::into_inner);
            for t in 0..THREADS {
                let pid = if t % 2 == 0 { SHARED_PID } else { 0xE100 + t };
                assert!(map.contains_key(&(pid, format!("hotplug-unit-{t}"))), "unit {pid:#06x}/{t} must have a reassert stamp");
            }
        }

        // the capability surface learned every thread's product (READ facet), and none of it
        // leaked into the WRITE facet — razer-audio is read-only, the same invariant the
        // single-threaded `capability_surface_learns_read_facet_but_not_unproven_write` test pins.
        let read = hardware_mute_products();
        let write = mute_writable_products();
        for t in 0..THREADS {
            let product = format!("burst-mic-{t}");
            assert!(
                read.contains(&product),
                "product {product} missing from the read facet"
            );
            assert!(
                !write.contains(&product),
                "razer-audio must never surface the write facet"
            );
        }

        // ── FRESH-PID PASS: a normal single-threaded run, on a pid/product the burst never
        // touched, must behave EXACTLY like it would on a clean process — no state the storm left
        // behind corrupts or wedges a later, unrelated arm. Mirrors the existing single-threaded
        // `lone_plate_report_settles_and_reaches_confirm` expectation, computed the same way.
        const FRESH_PID: u16 = 0xE999;
        const FRESH_UNIT: &str = "fresh-unit";
        assert!(
            reassert_due(FRESH_PID, FRESH_UNIT),
            "a pid never seen before (burst or not) must reassert on its first wake"
        );
        batch_push(FRESH_PID, Push::Plate(2, "clean-plate".into()));
        settle();
        assert_eq!(
            neuron::confirm::last_plate(FRESH_PID).as_deref(),
            Some("clean-plate"),
            "a lone plate report on a fresh pid must still settle and reach confirm after the burst"
        );
        let fresh_product = "burst-clean-product";
        note_audio_capability(fam, fresh_product);
        assert!(
            hardware_mute_products().iter().any(|p| p == fresh_product),
            "a fresh product must still land on the capability surface after the burst"
        );

        // Leave the process-global surface as clean as a fresh start. This test drives ~800 async
        // settle/batch workers and populates four shared maps with ~17 pids; `BATCH_TEST_LOCK`
        // serializes test EXECUTION but does not RESET this state, so a straggler worker or a
        // residual map entry would leak into whatever test runs next (e.g. the wake-burst test,
        // which asserts a SILENT prime and would see the stragglers as phantom cards). `settle()`
        // waits for PENDING_FLUSHES to hit zero — provable quiescence, no fixed sleep for a loaded
        // machine to outrun — then clear the maps we filled.
        settle();
        batches().lock().unwrap_or_else(std::sync::PoisonError::into_inner).clear();
        reassert_stamps().lock().unwrap_or_else(std::sync::PoisonError::into_inner).clear();
        mute_products_store().lock().unwrap_or_else(std::sync::PoisonError::into_inner).clear();
        mute_writable_store().lock().unwrap_or_else(std::sync::PoisonError::into_inner).clear();
    }

    #[test]
    fn deferred_router_aggregates_unit_collections_resolves_alias_primary_and_isolates_twins() {
        let mut r = DeferredRouter::default();
        let p_a1 = DevicePath::from_str_for_tests(r"\\?\hid#vid_1532&pid_00a8&mi_01#unit-a");
        let p_a_alias = DevicePath::from_str_for_tests(r"\\?\hid#vid_1532&pid_00a9&mi_02#unit-a");
        let p_b = DevicePath::from_str_for_tests(r"\\?\hid#vid_1532&pid_00a8&mi_01#unit-b");
        let p_nogrp_1 = DevicePath::from_str_for_tests(r"\\?\hid#vid_1532&pid_00a8&mi_01#raw1");
        let p_nogrp_2 = DevicePath::from_str_for_tests(r"\\?\hid#vid_1532&pid_00a8&mi_02#raw2");

        // (a) + (b) Shared physical group: alias collection attaches to the same `unit_id`, while
        // `primary_for_unit` resolves strictly to the non-alias primary pipe even when registered
        // after the alias collection.
        let alias_unit = r.register_with_role(0x00A9, &p_a_alias, "unit:grp-a", true, false);
        assert_eq!(r.primary_for_unit(alias_unit), None);
        let primary_unit = r.register_with_role(0x00A8, &p_a1, "unit:grp-a", true, true);
        assert_eq!(alias_unit, primary_unit);
        assert_eq!(r.primary_for_unit(alias_unit), Some((0x00A8, p_a1.clone())));

        let twin_b = r.register_with_role(0x00A8, &p_b, "unit:grp-b", true, true);
        assert_ne!(twin_b, primary_unit);
        assert_eq!(r.primary_for_unit(twin_b), Some((0x00A8, p_b.clone())));

        // (d) Without OS grouping (`has_group = false`), different paths stay isolated even if
        // `unit_key` fell back identically.
        let ng1 = r.register_with_role(0x00A8, &p_nogrp_1, "shared-instance", false, true);
        let ng2 = r.register_with_role(0x00A8, &p_nogrp_2, "shared-instance", false, true);
        assert_ne!(ng1, ng2);

        // Multi-collection union across primary and alias on unit A; twin B holds its own button.
        let (_, _, hits_a1) = r.update(0x00A8, &p_a1, vec![(neuron::controls::RAZER_MACRO_PAGE, 0x01)]);
        assert_eq!(hits_a1, vec![(neuron::controls::RAZER_MACRO_PAGE, 0x01)]);
        let (u_alias, _, hits_both) =
            r.update(0x00A9, &p_a_alias, vec![(neuron::controls::RAZER_MACRO_PAGE, 0x52)]);
        assert_eq!(u_alias, primary_unit);
        assert_eq!(
            hits_both,
            vec![
                (neuron::controls::RAZER_MACRO_PAGE, 0x01),
                (neuron::controls::RAZER_MACRO_PAGE, 0x52),
            ]
        );
        let (_, _, hits_b) = r.update(0x00A8, &p_b, vec![(neuron::controls::RAZER_MACRO_PAGE, 0x20)]);
        assert_eq!(hits_b, vec![(neuron::controls::RAZER_MACRO_PAGE, 0x20)]);

        // (c) Releasing primary `p_a1` keeps alias `0x52` live and removes `p_a1` from `primary_units`;
        // releasing `p_a_alias` drains unit A to empty while twin B stays untouched.
        let rel_1 = r.release(&p_a1).expect("held hit on p_a1 must emit remaining union");
        assert_eq!(rel_1.0, primary_unit);
        assert_eq!(rel_1.2, vec![(neuron::controls::RAZER_MACRO_PAGE, 0x52)]);
        assert_eq!(r.primary_for_unit(primary_unit), None);

        let rel_2 = r.release(&p_a_alias).expect("held hit on alias must release to empty");
        assert_eq!(rel_2.0, primary_unit);
        assert!(rel_2.2.is_empty());

        let rel_b = r.release(&p_b).expect("twin B remains independent until released");
        assert_eq!(rel_b.0, twin_b);
        assert!(rel_b.2.is_empty());
        assert_eq!(r.primary_for_unit(twin_b), None);
    }

    #[derive(Clone, Debug)]
    enum BatchPropStep {
        PushDpi { unit_idx: u8, dpi: u32 },
        PushScroll { unit_idx: u8, stage: u32 },
        PushPlate { unit_idx: u8, plate_id: u8 },
        PauseMs(u8),
    }

    fn batch_step_strategy() -> proptest::strategy::BoxedStrategy<BatchPropStep> {
        use proptest::prelude::*;
        prop_oneof![
            4 => (0u8..3, 400u32..3200u32).prop_map(|(unit_idx, dpi)| BatchPropStep::PushDpi { unit_idx, dpi }),
            3 => (0u8..3, 1u32..4u32).prop_map(|(unit_idx, stage)| BatchPropStep::PushScroll { unit_idx, stage }),
            3 => (0u8..3, 0u8..4u8).prop_map(|(unit_idx, plate_id)| BatchPropStep::PushPlate { unit_idx, plate_id }),
            2 => (1u8..6u8).prop_map(BatchPropStep::PauseMs),
        ]
        .boxed()
    }

    proptest::proptest! {
        #![proptest_config(proptest::prelude::ProptestConfig::with_cases(20))]
        #[test]
        fn hidwatch_deadline_scheduler_proptest(
            steps in proptest::collection::vec(batch_step_strategy(), 1..25)
        ) {
            let _lock = BATCH_TEST_LOCK.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
            let test_pid: u16 = 0xE777;
            let units = ["prop-u0", "prop-u1", "prop-u2"];
            let base_settle = Duration::from_millis(5);
            let plate_settle = Duration::from_millis(14);
            let mut touched: std::collections::HashSet<&str> = std::collections::HashSet::new();

            for step in steps {
                match step {
                    BatchPropStep::PushDpi { unit_idx, dpi } => {
                        let u = units[usize::from(unit_idx)];
                        touched.insert(u);
                        batch_push_at_unit_with_settle(test_pid, u, Push::Dpi(dpi), Instant::now(), base_settle, plate_settle);
                    }
                    BatchPropStep::PushScroll { unit_idx, stage } => {
                        let u = units[usize::from(unit_idx)];
                        touched.insert(u);
                        batch_push_at_unit_with_settle(test_pid, u, Push::Scroll(stage), Instant::now(), base_settle, plate_settle);
                    }
                    BatchPropStep::PushPlate { unit_idx, plate_id } => {
                        let u = units[usize::from(unit_idx)];
                        touched.insert(u);
                        let label = format!("plate-{plate_id}");
                        batch_push_at_unit_with_settle(test_pid, u, Push::Plate(plate_id, label), Instant::now(), base_settle, plate_settle);
                    }
                    BatchPropStep::PauseMs(ms) => {
                        thread::sleep(Duration::from_millis(u64::from(ms)));
                    }
                }
            }

            // Bounded quiescence wait: PENDING_FLUSHES MUST drop to 0 without leaking.
            let deadline = Instant::now() + Duration::from_secs(2);
            while PENDING_FLUSHES.load(Ordering::SeqCst) > 0 {
                proptest::prop_assert!(Instant::now() < deadline, "hidwatch scheduler wedged with PENDING_FLUSHES > 0");
                thread::sleep(Duration::from_millis(2));
            }
            proptest::prop_assert_eq!(PENDING_FLUSHES.load(Ordering::SeqCst), 0);

            // Single persistent scheduler thread across all pushes & cases.
            proptest::prop_assert!(
                BATCH_SCHEDULER_SPAWNS.load(Ordering::SeqCst) <= 1,
                "expected at most 1 persistent hidwatch scheduler thread"
            );

            // Every touched (pid, unit) must be drained back to Batch::EMPTY with no pending deadline.
            let map = batches().lock().unwrap_or_else(std::sync::PoisonError::into_inner);
            for u in touched {
                let st = map.get(&(test_pid, u.to_owned())).expect("touched key remains in map");
                proptest::prop_assert!(st.deadline.is_none());
                proptest::prop_assert!(st.batch.dpi.is_none());
                proptest::prop_assert!(st.batch.scroll.is_none());
                proptest::prop_assert!(st.batch.plate.is_none());
            }
        }
    }

}
