// SPDX-FileCopyrightText: 2026 Woflo Labs
// SPDX-License-Identifier: GPL-3.0-or-later
// Additional permission: Neuron-Woflo exception; see repository-root LICENSE.md.

//! Press-to-bind capture — the core primitive behind the project's strongest UX rule:
//! **the user PRESSES the control they want; we never hardcode a button.** (See the memory note:
//! "DONT HARD CODE IT TO FUCKING THUMB 2".)
//!
//! Historically this logic lived in the CLI (`main.rs::capture_keypress` / `vk_name`, used by the
//! `sniper` bind flow). The GUI needs the exact same primitive for press-to-bind on every panel
//! (sniper, gesture/radial triggers, button remaps), so it is lifted here into the headless core
//! where both the CLI and the Slint app can call it.
//!
//! The capture surface is [`capture_keypress_until`] — wait for any newly-pressed virtual-key
//! (keyboard key OR mouse button, since `GetAsyncKeyState` covers `VK_LBUTTON`/`VK_RBUTTON`/
//! `VK_MBUTTON`/`VK_XBUTTON1`/2). This is the baseline-then-detect loop: snapshot what is already
//! held, then return the first key that transitions *down* afterwards. **ESC always cancels**
//! (returns `None`). It backs the GUI's chord capture and the sequence recorder; the PERSISTED
//! binds (rules, the cast trigger) capture device controls via `controls::listen` instead — the
//! `Trigger::Input` page/usage/pid namespace, not VKs.
//!
//! Plus friendly-name helpers so the UI shows "Mouse 5 (thumb 2)" / "'1'" / "Phone Mute" — never a
//! raw hex code:
//! * [`vk_name`] — name a captured virtual-key.
//! * [`usage_name`] — name a HID `(page, usage)` device control (re-exported from [`controls`] so
//!   callers have one import for both capture surfaces).
//!
//! # Safety / threading
//! Capture only *reads* input state (`GetAsyncKeyState`) — it never synthesises input, so it is
//! **not** gated by `action::input_armed()` and is always safe to run (even in `--safe` mode). It
//! is a blocking poll loop; a GUI must run it on a worker thread (it polls ~8 ms and returns as soon
//! as a key is pressed or ESC cancels), or use [`capture_keypress_until`] to abort it from the UI
//! thread.

pub use crate::controls::usage_name;

#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) struct KeyObservation {
    pub sequence: u64,
    pub at: f64,
    pub pid: Option<crate::registry::CanonicalPid>,
    pub page: u16,
    pub usage: u16,
    pub down: bool,
}

/// Mouse virtual-keys (`GetAsyncKeyState` codes): L/R/Middle + the two X-buttons (thumb 1/2).
/// Used by [`is_mouse_vk`] (the sequence recorder's keyboard-only filter).
pub const MOUSE_VKS: [i32; 5] = [
    0x01, // VK_LBUTTON
    0x02, // VK_RBUTTON
    0x04, // VK_MBUTTON
    0x05, // VK_XBUTTON1 (thumb 1 / "Mouse 4")
    0x06, // VK_XBUTTON2 (thumb 2 / "Mouse 5")
];

/// Windows virtual-key for ESC, the universal "cancel capture" key.
pub const VK_ESCAPE: i32 = 0x1B;

/// True if `vk` is one of the mouse buttons (vs a keyboard key).
#[must_use]
pub fn is_mouse_vk(vk: i32) -> bool {
    MOUSE_VKS.contains(&vk)
}

/// Friendly, human-facing name for a captured virtual-key. Mouse buttons read as the gamer-familiar
/// "Mouse 4 (thumb 1)" / "Mouse 5 (thumb 2)"; digits and letters quote their character; anything
/// else falls back to a transparent `VK 0x..` (we never hide the real value — the design motto).
///
/// This is the name a press-to-bind UI shows the moment the user releases the control.
#[must_use]
pub fn vk_name(vk: i32) -> String {
    match vk {
        0x01 => "Left Mouse".into(),
        0x02 => "Right Mouse".into(),
        0x03 => "Cancel".into(),
        0x04 => "Middle Mouse".into(),
        0x05 => "Mouse 4 (thumb 1)".into(),
        0x06 => "Mouse 5 (thumb 2)".into(),
        0x08 => "Backspace".into(),
        0x09 => "Tab".into(),
        0x0D => "Enter".into(),
        0x10 => "Shift".into(),
        0x11 => "Ctrl".into(),
        0x12 => "Alt".into(),
        0x14 => "Caps Lock".into(),
        VK_ESCAPE => "Esc".into(),
        0x20 => "Space".into(),
        0x25 => "Left".into(),
        0x26 => "Up".into(),
        0x27 => "Right".into(),
        0x28 => "Down".into(),
        v if (0x30..=0x39).contains(&v) => format!("'{}'", (v as u8) as char), // '0'..'9'
        v if (0x41..=0x5A).contains(&v) => format!("'{}'", (v as u8) as char), // 'A'..'Z'
        v if (0x70..=0x7B).contains(&v) => format!("F{}", v - 0x6F),           // F1..F12
        v => format!("VK 0x{v:02X}"),
    }
}

use std::cell::Cell;

thread_local! {
    /// While set on a thread, [`key_down`] reports every key as UP *without* the per-key
    /// `GetAsyncKeyState` syscall. Why: the lighting page's TILE GRID re-renders ~16 effect
    /// thumbnails every ~90ms, and three of them (reactive/ripple/comet) scan all 256 virtual-keys
    /// per frame — ~765 `GetAsyncKeyState` syscalls per tick (measured ~180µs *each effect*) purely
    /// to drive live keyboard reactivity in postage-stamp previews that don't need it. The SELECTED
    /// effect's big preview and the device stream still scan live on their own paths; only the
    /// thumbnail pass suppresses it. Thread-local, so worker-thread capture loops are unaffected.
    static SUPPRESS_KEY_READS: Cell<bool> = const { Cell::new(false) };
}

/// RAII guard returned by [`suppress_key_reads`]: live key reads on THIS thread report UP until it
/// drops (panic-safe). Scope it around a hot render that does not need real key state.
pub struct KeyReadGuard(bool, std::marker::PhantomData<std::rc::Rc<()>>);
impl Drop for KeyReadGuard {
    fn drop(&mut self) {
        SUPPRESS_KEY_READS.with(|s| s.set(self.0));
    }
}

/// Suppress live keyboard reads on the current thread for the lifetime of the returned guard — so a
/// hot, reactivity-irrelevant render (the lighting tile grid) skips the per-key `GetAsyncKeyState`
/// syscalls entirely. See [`SUPPRESS_KEY_READS`].
#[must_use]
pub fn suppress_key_reads() -> KeyReadGuard {
    KeyReadGuard(SUPPRESS_KEY_READS.with(|s| s.replace(true)), std::marker::PhantomData)
}

pub(crate) fn key_reads_suppressed() -> bool {
    SUPPRESS_KEY_READS.with(std::cell::Cell::get)
}

pub(crate) fn key_reads_scripted() -> bool {
    SCRIPTED_KEYS.with(|s| s.borrow().is_some())
}

thread_local! {
    /// While set on a thread, [`key_down`] and [`macro_key_down`] report this down-state instead of
    /// the OS's. Lets an offline renderer drive the live-input patterns from a recorded or authored
    /// key script; it only changes what a read returns and never synthesizes input.
    static SCRIPTED_KEYS: std::cell::RefCell<Option<[bool; 256]>> = const { std::cell::RefCell::new(None) };
}

/// RAII guard returned by [`script_key_reads`]: key reads on THIS thread return the scripted state
/// until it drops. Every key starts UP.
pub struct ScriptedKeys(());

impl ScriptedKeys {
    /// Set one virtual-key's scripted state. Out-of-range keys are ignored.
    pub fn set(&self, vk: i32, down: bool) {
        if let Ok(i) = usize::try_from(vk) {
            SCRIPTED_KEYS.with(|s| {
                if let Some(keys) = s.borrow_mut().as_mut() {
                    if let Some(slot) = keys.get_mut(i) {
                        *slot = down;
                    }
                }
            });
        }
    }
}

impl Drop for ScriptedKeys {
    fn drop(&mut self) {
        SCRIPTED_KEYS.with(|s| *s.borrow_mut() = None);
    }
}

/// Replace live key reads on the current thread with a scripted state for the guard's lifetime.
/// Macro keys read as UP while it is active.
#[must_use]
pub fn script_key_reads() -> ScriptedKeys {
    SCRIPTED_KEYS.with(|s| *s.borrow_mut() = Some([false; 256]));
    ScriptedKeys(())
}

fn scripted_key(vk: i32) -> Option<bool> {
    SCRIPTED_KEYS.with(|s| {
        s.borrow().as_ref().map(|keys| usize::try_from(vk).ok().and_then(|i| keys.get(i).copied()).unwrap_or(false))
    })
}

/// Read the current pressed state of one virtual-key. Reads only (never injects), so it is safe
/// regardless of the input-arm gate. Returns `false` immediately (no syscall) while a
/// [`suppress_key_reads`] guard is active on this thread.
#[cfg(windows)]
#[must_use]
pub fn key_down(vk: i32) -> bool {
    if SUPPRESS_KEY_READS.with(std::cell::Cell::get) {
        return false;
    }
    if let Some(down) = scripted_key(vk) {
        return down;
    }
    // the suite never reads the real keyboard: a key held while it runs would change what it checks
    if cfg!(test) {
        return false;
    }
    use windows_sys::Win32::UI::Input::KeyboardAndMouse::GetAsyncKeyState;
    // SAFETY: GetAsyncKeyState is a pure read of the async key state for a valid VK in 0..256.
    unsafe { (GetAsyncKeyState(vk) as u16 & 0x8000) != 0 }
}
#[cfg(target_os = "linux")]
#[must_use]
pub fn key_down(vk: i32) -> bool {
    if SUPPRESS_KEY_READS.with(std::cell::Cell::get) {
        return false;
    }
    if let Some(down) = scripted_key(vk) {
        return down;
    }
    if cfg!(test) {
        return false;
    }
    crate::linux_input::physical_key_down(vk)
}
#[cfg(not(any(windows, target_os = "linux")))]
pub fn key_down(vk: i32) -> bool {
    if SUPPRESS_KEY_READS.with(|s| s.get()) {
        return false;
    }
    scripted_key(vk).unwrap_or(false)
}

/// Held-state bitmask for the Razer macro keys — bit `i` = the i-th macro key (M(i+1)) currently held.
/// The macro keys arrive on Razer's Driver-Mode `0x04` HID report (decoded by `neuron-app::macrokeys`),
/// NOT as Windows virtual-keys, so `GetAsyncKeyState`/[`key_down`] never sees them. This mask is the
/// macro-key analogue of the OS async key state: SHARED, STATELESS held-state. Each lighting consumer
/// (the device animate loop AND the GUI hero preview run the same effect at once) keeps its OWN `prev[]`
/// and detects its own down-edges off this shared state, so neither drains the other — exactly how the
/// VK path already works (a consume-once queue would let one consumer steal the press from the other).
static MACRO_HELD: std::sync::atomic::AtomicU8 = std::sync::atomic::AtomicU8::new(0);
static KEY_TRANSITIONS: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

const KEY_OBSERVATION_CAPACITY: usize = 512;
struct ObservationRing {
    events: std::collections::VecDeque<KeyObservation>,
    sequence: u64,
    dropped: u64,
}
static KEY_OBSERVATIONS: std::sync::OnceLock<std::sync::Mutex<ObservationRing>> =
    std::sync::OnceLock::new();

fn observation_ring() -> &'static std::sync::Mutex<ObservationRing> {
    KEY_OBSERVATIONS.get_or_init(|| {
        std::sync::Mutex::new(ObservationRing {
            events: std::collections::VecDeque::with_capacity(KEY_OBSERVATION_CAPACITY),
            sequence: 0,
            dropped: 0,
        })
    })
}

impl ObservationRing {
    fn push(
        &mut self,
        pid: Option<crate::registry::CanonicalPid>,
        page: u16,
        usage: u16,
        down: bool,
        at: f64,
    ) {
        self.sequence = self.sequence.wrapping_add(1);
        let event = KeyObservation {
            sequence: self.sequence,
            at,
            pid,
            page,
            usage,
            down,
        };
        if self.events.len() == KEY_OBSERVATION_CAPACITY {
            self.events.pop_front();
            self.dropped = self.dropped.saturating_add(1);
        }
        self.events.push_back(event);
    }

    fn read(&self, cursor: &mut u64, suppressed: bool) -> (Vec<KeyObservation>, u64, u64) {
        if suppressed {
            *cursor = self.sequence;
            return (Vec::new(), 0, self.dropped);
        }
        let first = self
            .events
            .front()
            .map_or_else(|| self.sequence.saturating_add(1), |e| e.sequence);
        let missed = first.saturating_sub(cursor.saturating_add(1));
        if missed > 0 {
            *cursor = first - 1;
        }
        let events: Vec<_> = self
            .events
            .iter()
            .copied()
            .filter(|e| e.sequence > *cursor)
            .collect();
        if let Some(last) = events.last() {
            *cursor = last.sequence;
        }
        (events, missed, self.dropped)
    }
}

pub(crate) fn observe_key_edge(
    pid: Option<crate::registry::CanonicalPid>,
    page: u16,
    usage: u16,
    down: bool,
) {
    let mut ring = observation_ring()
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let at = crate::pattern::render_epoch().elapsed().as_secs_f64();
    ring.push(pid, page, usage, down, at);
}

/// Attach at the current head so a newly activated pattern never replays old typing.
pub(crate) fn key_observation_head() -> u64 {
    observation_ring()
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .sequence
}

pub(crate) fn key_observation_now() -> f64 {
    crate::pattern::render_epoch().elapsed().as_secs_f64()
}

/// Read all observations after `cursor`; overflow is reported as the skipped sequence count.
pub(crate) fn key_observations_since(cursor: &mut u64) -> (Vec<KeyObservation>, u64, u64) {
    let ring = observation_ring()
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    ring.read(
        cursor,
        crate::capture::SUPPRESS_KEY_READS.with(std::cell::Cell::get),
    )
}


#[cfg(windows)]
static KEY_WAKE_EVENTS: std::sync::Mutex<Vec<isize>> = std::sync::Mutex::new(Vec::new());

/// One subscriber's event for raw-input state changes. Each watcher gets its own event so a
/// transition can wake every consumer, even when several capture windows are listening.
#[cfg(windows)]
pub struct KeyTransitionWake(isize);

#[cfg(windows)]
impl KeyTransitionWake {
    #[must_use]
    pub fn handle(&self) -> windows_sys::Win32::Foundation::HANDLE {
        self.0 as windows_sys::Win32::Foundation::HANDLE
    }
}

#[cfg(windows)]
impl Drop for KeyTransitionWake {
    fn drop(&mut self) {
        let mut events = KEY_WAKE_EVENTS.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        events.retain(|&h| h != self.0);
        // SAFETY: the handle was created by subscribe_key_transitions, and is no longer visible
        // to the producer while the registry lock is held.
        unsafe { windows_sys::Win32::Foundation::CloseHandle(self.handle()); }
    }
}

/// Subscribe a capture window to held-state transitions from the input listener.
#[cfg(windows)]
#[must_use]
pub fn subscribe_key_transitions() -> Option<KeyTransitionWake> {
    // SAFETY: unnamed, initially clear auto-reset event with no security descriptor.
    let handle = unsafe {
        windows_sys::Win32::System::Threading::CreateEventW(
            std::ptr::null(), 0, 0, std::ptr::null(),
        )
    };
    if handle.is_null() {
        return None;
    }
    let wake = KeyTransitionWake(handle as isize);
    KEY_WAKE_EVENTS.lock().unwrap_or_else(std::sync::PoisonError::into_inner).push(wake.0);
    Some(wake)
}

/// A shared change stamp for lighting consumers that sample key state. Each consumer retains its
/// own last stamp, so the device stream and preview can both observe the same transition.
#[must_use]
pub fn key_transition_generation() -> u64 {
    KEY_TRANSITIONS.load(std::sync::atomic::Ordering::Acquire)
}

/// Called by the input listener on a real keyboard down/up transition.
pub fn note_key_transition() {
    KEY_TRANSITIONS.fetch_add(1, std::sync::atomic::Ordering::Release);
    #[cfg(windows)]
    {
        let events = KEY_WAKE_EVENTS.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        for &handle in events.iter() {
            // SAFETY: each handle is held open by its subscriber while present in the registry.
            unsafe { windows_sys::Win32::System::Threading::SetEvent(
                handle as windows_sys::Win32::Foundation::HANDLE,
            ); }
        }
    }
}

/// Store the live macro-key held mask — called by the macro-key reader on EVERY `0x04` report,
/// including an all-released report (mask `0`), so RELEASES propagate and the next press re-detects.
pub fn set_macro_held(mask: u8) {
    let old = MACRO_HELD.swap(mask, std::sync::atomic::Ordering::Relaxed);
    if old != mask {
        for i in 0..6 {
            let was_down = old & (1 << i) != 0;
            let down = mask & (1 << i) != 0;
            if was_down != down {
                observe_key_edge(None, 0xFF00, 0x20 + i as u16, down);
            }
        }
        note_key_transition();
    }
}

/// Whether the `i`-th macro key (M(i+1)) is currently held — the macro-key analogue of [`key_down`].
/// Returns `false` (no read) while a [`suppress_key_reads`] guard is active on this thread, the SAME
/// suppression `key_down` honours, so the lighting tile-grid thumbnails skip the macro scan too. `i ≥ 8`
/// is always `false` (the mask is 8 bits). Pure read of shared state — safe regardless of the input gate.
pub fn macro_key_down(i: usize) -> bool {
    if SUPPRESS_KEY_READS.with(std::cell::Cell::get) || SCRIPTED_KEYS.with(|s| s.borrow().is_some()) {
        return false;
    }
    i < 8 && (MACRO_HELD.load(std::sync::atomic::Ordering::Relaxed) & (1 << i)) != 0
}

/// Snapshot which of all 256 virtual-keys are currently down — the *baseline* a capture starts
/// from, so a key already held when capture begins is ignored (we only detect a fresh press).
#[cfg(any(windows, target_os = "linux"))]
fn baseline() -> [bool; 256] {
    let mut b = [false; 256];
    for (vk, slot) in b.iter_mut().enumerate() {
        *slot = key_down(vk as i32);
    }
    b
}

/// Wait for the user to press ANY key or mouse button and return its virtual-key — cancellable:
/// returns `None` if ESC is pressed OR `stop` is set from another thread (a GUI flips it to abort
/// the capture, e.g. the user closed the bind dialog). Keys already held when capture starts are
/// ignored (baseline-then-detect). The GUI's press-to-bind owns an `Arc<AtomicBool>` and clones it
/// into the capture worker. Blocking; run on a worker thread in a GUI.
#[cfg(any(windows, target_os = "linux"))]
pub fn capture_keypress_until(stop: &std::sync::atomic::AtomicBool) -> Option<i32> {
    capture_filtered_until(stop, |_| true)
}
#[cfg(not(any(windows, target_os = "linux")))]
pub fn capture_keypress_until(_stop: &std::sync::atomic::AtomicBool) -> Option<i32> {
    None
}

/// Core capture loop: snapshot the baseline, then poll until a key passing `accept` transitions
/// down (returns its VK), ESC is pressed, or `stop` is set (both return `None`).
#[cfg(any(windows, target_os = "linux"))]
fn capture_filtered_until(
    stop: &std::sync::atomic::AtomicBool,
    accept: impl Fn(i32) -> bool,
) -> Option<i32> {
    use std::time::Duration;
    let base = baseline();
    loop {
        if key_down(VK_ESCAPE) || stop.load(std::sync::atomic::Ordering::Relaxed) {
            return None;
        }
        // VK 0 is unassigned; scan 1..256 and return the first newly-pressed accepted key.
        for vk in 1..256 {
            if vk != VK_ESCAPE && accept(vk) && key_down(vk) && !base[vk as usize] {
                return Some(vk);
            }
        }
        std::thread::sleep(Duration::from_millis(8));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn scripted_key_reads_report_the_script_and_clear_on_drop() {
        {
            let keys = script_key_reads();
            assert!(!key_down(0x41));
            keys.set(0x41, true);
            keys.set(300, true);
            assert!(key_down(0x41));
            assert!(!key_down(0x42));
            assert!(!macro_key_down(0));
            keys.set(0x41, false);
            assert!(!key_down(0x41));
            keys.set(0x41, true);
        }
        assert!(SCRIPTED_KEYS.with(|s| s.borrow().is_none()));
        let _quiet = suppress_key_reads();
        let keys = script_key_reads();
        keys.set(0x41, true);
        assert!(!key_down(0x41), "suppression outranks a script");
    }

    #[test]
    fn key_observation_readers_attach_at_head_are_independent_and_report_overflow() {
        let mut ring = ObservationRing { events: std::collections::VecDeque::new(), sequence: 0, dropped: 0 };
        ring.push(None, 0x07, 0x09, true, 0.0);
        let mut first = ring.sequence;
        let mut second = ring.sequence;
        ring.push(None, 0x07, 0x04, true, 1.0);
        ring.push(None, 0x07, 0x04, false, 1.01);
        let (a, missed_a, _) = ring.read(&mut first, false);
        let (b, missed_b, _) = ring.read(&mut second, false);
        assert_eq!(missed_a, 0);
        assert_eq!(missed_b, 0);
        assert_eq!(a, b);
        assert_eq!(a.iter().map(|e| e.down).collect::<Vec<_>>(), [true, false]);
        let mut late = 0;
        for i in 0..KEY_OBSERVATION_CAPACITY + 3 { ring.push(None, 0x07, i as u16, true, 2.0 + i as f64); }
        let (overflowed, missed, dropped) = ring.read(&mut late, false);
        assert_eq!(missed, 6);
        assert_eq!(dropped, 6);
        assert_eq!(overflowed.len(), KEY_OBSERVATION_CAPACITY);
        assert!(overflowed.windows(2).all(|pair| pair[0].sequence < pair[1].sequence));
    }

    #[test]
    fn suppressed_observation_reader_does_not_replay_suppressed_events() {
        let mut ring = ObservationRing { events: std::collections::VecDeque::new(), sequence: 0, dropped: 0 };
        let mut cursor = ring.sequence;
        ring.push(None, 0x07, 0x05, true, 1.0);
        assert!(ring.read(&mut cursor, true).0.is_empty());
        assert!(ring.read(&mut cursor, false).0.is_empty());
        ring.push(None, 0x07, 0x06, true, 2.0);
        assert!(ring.read(&mut cursor, true).0.is_empty());
        assert!(ring.read(&mut cursor, false).0.is_empty());
    }

    #[test]
    fn mouse_vks_classified() {
        assert!(is_mouse_vk(0x01) && is_mouse_vk(0x05) && is_mouse_vk(0x06));
        assert!(!is_mouse_vk(0x41)); // 'A' is not a mouse button
        assert!(!is_mouse_vk(VK_ESCAPE));
        assert_eq!(MOUSE_VKS.len(), 5);
    }

    #[test]
    fn vk_names_are_friendly_never_raw_for_common_controls() {
        assert_eq!(vk_name(0x05), "Mouse 4 (thumb 1)");
        assert_eq!(vk_name(0x06), "Mouse 5 (thumb 2)");
        assert_eq!(vk_name(0x01), "Left Mouse");
        assert_eq!(vk_name(0x04), "Middle Mouse");
        assert_eq!(vk_name(0x31), "'1'"); // digit
        assert_eq!(vk_name(0x41), "'A'"); // letter
        assert_eq!(vk_name(0x70), "F1");
        assert_eq!(vk_name(0x7B), "F12");
        assert_eq!(vk_name(VK_ESCAPE), "Esc");
        assert_eq!(vk_name(0x20), "Space");
    }

    #[test]
    fn unknown_vk_falls_back_to_transparent_hex() {
        // We never hide the real value — an unmapped VK shows its code, not "?".
        assert_eq!(vk_name(0xFE), "VK 0xFE");
    }

    #[test]
    fn usage_name_reexport_matches_controls() {
        // The HID-control name helper is the same one the listener uses.
        assert_eq!(usage_name(0x0C, 0xE9), "Volume Up");
        assert_eq!(usage_name(0x0B, 0x2F), "Phone Mute");
        assert_eq!(
            usage_name(crate::controls::MIC_TAP.0, crate::controls::MIC_TAP.1),
            "Mic Tap"
        );
        assert_eq!(usage_name(0x0C, 0x99), "?");
    }

    #[test]
    fn key_down_is_safe_to_call_off_windows() {
        // On non-Windows this is a stub; on Windows it is a pure read. Either way: no panic,
        // and it never synthesises input (so it is gate-independent).
        let _ = key_down(0x41);
    }

    #[cfg(windows)]
    #[test]
    fn key_transition_wakes_every_capture_subscriber() {
        use windows_sys::Win32::Foundation::WAIT_OBJECT_0;
        use windows_sys::Win32::System::Threading::WaitForSingleObject;
        let first = subscribe_key_transitions().expect("first wake event");
        let second = subscribe_key_transitions().expect("second wake event");
        note_key_transition();
        // SAFETY: both subscriber handles remain open for these nonblocking waits.
        unsafe {
            assert_eq!(WaitForSingleObject(first.handle(), 0), WAIT_OBJECT_0);
            assert_eq!(WaitForSingleObject(second.handle(), 0), WAIT_OBJECT_0);
        }
    }
}

#[cfg(test)]
mod scoped_key_read_tests {
    use super::*;
    #[test]
    fn nested_suppression_restores_the_outer_guard_after_unwind() {
        let script = script_key_reads(); script.set(0x41, true);
        assert!(key_down(0x41));
        let outer = suppress_key_reads();
        let _ = std::panic::catch_unwind(|| { let _inner = suppress_key_reads(); panic!("failed preview"); });
        assert!(!key_down(0x41));
        drop(outer);
        assert!(key_down(0x41));
    }
}

/// How long a Razer macro-page candidate waits for its possible keyboard twin.
pub const CONTROL_TWIN_SETTLE: std::time::Duration = std::time::Duration::from_millis(80);
/// Brief grace after opening HyperShift Left-Click capture so the opening click cannot bind itself.
pub const LEFT_CLICK_GRACE: std::time::Duration = std::time::Duration::from_millis(180);

/// Options governing which press events [`ControlCaptureSelector`] admits.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct CaptureOptions {
    pub allow_pointer_left: bool,
    pub only_pid: Option<crate::registry::CanonicalPid>,
}

type SeenButtons = std::collections::HashMap<
    (Option<crate::registry::CanonicalPid>, crate::controls::Stream),
    Vec<(u16, u16)>,
>;

/// Shared press-to-bind selector used identically by GUI (`neuron-app`) and CLI (`neuron control capture`).
#[derive(Debug)]
pub struct ControlCaptureSelector {
    macro_candidate: Option<(crate::controls::ControlRef, crate::controls::Stream, std::time::Instant)>,
    options: CaptureOptions,
    armed_at: std::time::Instant,
    seen: SeenButtons,
}

impl ControlCaptureSelector {
    #[must_use]
    pub fn new(options: CaptureOptions, now: std::time::Instant) -> Self {
        Self {
            macro_candidate: None,
            options,
            armed_at: now,
            seen: std::collections::HashMap::new(),
        }
    }

    /// Inspect one incoming [`ControlEvent`], returning the captured [`ControlRef`] once decided.
    /// `suppress_pointer_left` drops Left Click edges (e.g. while hovering/clicking the Cancel UI control).
    pub fn observe(
        &mut self,
        ev: &crate::controls::ControlEvent,
        now: std::time::Instant,
        suppress_pointer_left: bool,
    ) -> Option<crate::controls::ControlRef> {
        if let Some((candidate, cand_stream, at)) = self.macro_candidate {
            if now.saturating_duration_since(at) >= CONTROL_TWIN_SETTLE {
                return Some(candidate);
            }
            let same_source = ev.pid == candidate.pid
                && !matches!(
                    (ev.stream, cand_stream),
                    (crate::controls::Stream::Deferred(a), crate::controls::Stream::Deferred(b)) if a != b
                );
            if !same_source && self.options.only_pid.is_some_and(|w| ev.pid != Some(w)) {
                return None;
            }
        }
        if self.options.only_pid.is_some_and(|w| ev.pid != Some(w)) {
            return None;
        }
        let before = self.seen.insert(ev.bucket(), ev.hits.clone()).unwrap_or_default();
        let left_ready = self.options.allow_pointer_left
            && !suppress_pointer_left
            && now.saturating_duration_since(self.armed_at) >= LEFT_CLICK_GRACE;
        let pointer_left = |h: &(u16, u16)| {
            !left_ready && *h == (0x09, 1) && ev.stream == crate::controls::Stream::Pointer
        };
        let fresh: Vec<(u16, u16)> = ev
            .hits
            .iter()
            .filter(|h| !before.contains(h) && !pointer_left(h))
            // ESC is the universal capture cancel and is never itself captured: the
            // Windows pump checks it before dispatch, but a pump that delivers first
            // (Linux) would otherwise bind it. Excluding it here covers every caller.
            .filter(|h| !(h.0 == 0x07 && h.1 == 0x29))
            .copied()
            .collect();
        let analog = |p: u16| {
            matches!(
                p,
                crate::analog::AXIS_POS_PAGE
                    | crate::analog::AXIS_NEG_PAGE
                    | crate::analog::HAT_PAGE
            )
        };
        let &(page, usage) = fresh.iter().find(|h| !analog(h.0)).or_else(|| fresh.first())?;
        let control = crate::controls::ControlRef {
            page,
            usage,
            pid: ev.pid,
        };
        match self.macro_candidate {
            None if page == crate::controls::RAZER_MACRO_PAGE => {
                self.macro_candidate = Some((control, ev.stream, now));
                None
            }
            Some((candidate, _, at)) if now.saturating_duration_since(at) >= CONTROL_TWIN_SETTLE => {
                Some(candidate)
            }
            Some((candidate, cand_stream, _))
                if page != crate::controls::RAZER_MACRO_PAGE
                    && control.pid == candidate.pid
                    && (cand_stream == ev.stream
                        || matches!(cand_stream, crate::controls::Stream::Deferred(_))) =>
            {
                Some(control)
            }
            Some(_) => None,
            None => Some(control),
        }
    }

    #[must_use]
    pub fn settled(&self, now: std::time::Instant) -> Option<crate::controls::ControlRef> {
        self.macro_candidate
            .filter(|(_, _, at)| now.saturating_duration_since(*at) >= CONTROL_TWIN_SETTLE)
            .map(|(control, _, _)| control)
    }
}

#[cfg(test)]
mod selector_tests {
    use super::*;
    use crate::controls::{ControlEvent, RAZER_MACRO_PAGE, Stream};
    use crate::registry::CanonicalPid;

    #[test]
    fn selector_prefers_keyboard_twin_and_commits_lone_macro_after_settle() {
        let t0 = std::time::Instant::now();
        let pid = Some(CanonicalPid::of(0x00A7));
        let mut sel = ControlCaptureSelector::new(CaptureOptions::default(), t0);
        assert!(sel.observe(&ControlEvent {
            pid,
            stream: Stream::Deferred(1),
            hits: vec![(RAZER_MACRO_PAGE, 0x20)],
            raw: Vec::new(),
        }, t0, false).is_none());
        let twin = sel.observe(&ControlEvent {
            pid,
            stream: Stream::RawInput,
            hits: vec![(0x07, 0x1E)],
            raw: Vec::new(),
        }, t0 + std::time::Duration::from_millis(10), false).expect("keyboard twin wins");
        assert_eq!((twin.page, twin.usage, twin.pid), (0x07, 0x1E, pid));

        let mut lone = ControlCaptureSelector::new(CaptureOptions::default(), t0);
        assert!(lone.observe(&ControlEvent {
            pid,
            stream: Stream::Deferred(1),
            hits: vec![(RAZER_MACRO_PAGE, 0x22)],
            raw: Vec::new(),
        }, t0, false).is_none());
        assert!(lone.settled(t0 + std::time::Duration::from_millis(40)).is_none());
        let committed = lone.settled(t0 + CONTROL_TWIN_SETTLE).expect("commits after settle");
        assert_eq!((committed.page, committed.usage, committed.pid), (RAZER_MACRO_PAGE, 0x22, pid));
    }

    #[test]
    fn selector_respects_left_grace_cancel_suppression_and_only_pid() {
        let t0 = std::time::Instant::now();
        let a = CanonicalPid::of(0x00B9);
        let b = CanonicalPid::of(0x0099);
        let mut sel = ControlCaptureSelector::new(
            CaptureOptions { allow_pointer_left: true, only_pid: Some(a) },
            t0,
        );
        // Wrong PID ignored.
        assert!(sel.observe(&ControlEvent {
            pid: Some(b),
            stream: Stream::Pointer,
            hits: vec![(0x09, 4)],
            raw: Vec::new(),
        }, t0 + std::time::Duration::from_secs(1), false).is_none());
        // Already-held baseline ignored.
        assert!(sel.observe(&ControlEvent {
            pid: Some(a),
            stream: Stream::Pointer,
            hits: vec![(0x09, 1)],
            raw: Vec::new(),
        }, t0 + std::time::Duration::from_millis(10), false).is_none());
        // Release baseline.
        assert!(sel.observe(&ControlEvent {
            pid: Some(a),
            stream: Stream::Pointer,
            hits: Vec::new(),
            raw: Vec::new(),
        }, t0 + std::time::Duration::from_millis(20), false).is_none());
        // Left click while hovering/clicking Cancel suppressed even past grace.
        assert!(sel.observe(&ControlEvent {
            pid: Some(a),
            stream: Stream::Pointer,
            hits: vec![(0x09, 1)],
            raw: Vec::new(),
        }, t0 + LEFT_CLICK_GRACE, true).is_none());
        // Release and click elsewhere after grace succeeds.
        let _ = sel.observe(&ControlEvent {
            pid: Some(a),
            stream: Stream::Pointer,
            hits: Vec::new(),
            raw: Vec::new(),
        }, t0 + LEFT_CLICK_GRACE + std::time::Duration::from_millis(5), false);
        let got = sel.observe(&ControlEvent {
            pid: Some(a),
            stream: Stream::Pointer,
            hits: vec![(0x09, 1)],
            raw: Vec::new(),
        }, t0 + LEFT_CLICK_GRACE + std::time::Duration::from_millis(10), false).expect("left captures after grace");
        assert_eq!((got.page, got.usage, got.pid), (0x09, 1, Some(a)));
    }
}
