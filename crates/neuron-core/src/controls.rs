// SPDX-FileCopyrightText: 2026 Woflo Labs
// SPDX-License-Identifier: GPL-3.0-or-later
// Additional permission: Neuron-Woflo exception; see repository-root LICENSE.md.

//! Control-event listener + decoder — the foundation for remapping. Captures Raw Input
//! (INPUTSINK) from the headset's Consumer (knob/media) and Telephony (mute) collections and
//! decodes each report into semantic `(usage_page, usage)` pairs via `HidP` — so bindings match
//! on *meaning* ("Volume Up", "Phone Mute"), not fragile raw bytes. `watch` prints them;
//! `run` (see `bindings`) dispatches them into actions like "set the real mic's gain".

/// WHICH of a device's independent input streams carried a report.
///
/// A Razer device presents its normal buttons over Raw Input and its DEFERRED buttons (the macro
/// keys, the Naga's side-plate grid) over a separate driver-mode pipe. The two report independently
/// and must never be diffed against each other — a press on one is not a release on the other.
///
/// This used to be encoded by BIT-PACKING a marker into the pid (`0xF000 | pid & 0x0FFF`), which
/// meant the stream and the identity shared one 16-bit namespace: any pid ≥ 0x1000 silently
/// truncated, and two physically different devices could collapse onto one identity in the held
/// registry and in every pid-scoped bind. A `debug_assert` guarded it, and `debug_assert` is
/// compiled out of the build users run. Splitting the stream into its own field means the
/// truncation has nowhere to happen: no mask, no prefix, no reachable collision.
///
/// Every source that reports a full snapshot of ITS OWN controls is its own stream, because one
/// device exposes several (a mouse's pointer, its keyboard collection, its consumer collection):
/// diffing one source's snapshot against another's would read a click as a key's release.
#[derive(Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Debug, Default)]
pub enum Stream {
    /// A source with no finer identity (synthetic observations, tests).
    #[default]
    RawInput,
    /// One physical device's driver-mode deferred-button pipe, by [`collection_id`] of its unit.
    Deferred(u32),
    /// A keyboard's Raw-Input key transitions.
    Keyboard,
    /// A pointer's Raw-Input button transitions.
    Pointer,
    /// One HID collection's reports, by [`collection_id`] of its path.
    Collection(u32),
    /// A pad delivered by a platform pad API, by the hash of its per-pad unique string (`pad.path` on
    /// Windows, display name + node on Linux — see [`pad_stream`]). One id per pad, because held state
    /// is keyed on `(pid, stream)`: a shared bucket let two pads cross-release each other's holds (pad
    /// A holding SOUTH and pad B pressing EAST published one release for A's button and one press for
    /// B's), and one pad's release cleared every pad's held state.
    Pad(u64),
    /// One Linux evdev event node. A device's keyboard and mouse nodes report independent
    /// snapshots even when they share a product id; diffing them together loses held buttons.
    Evdev(u64),
    /// Firmware-assigned private keys, delivered by the keyboard hook ([`crate::buttons`]).
    Private,
    /// Keys the keyboard or mouse hook took and delivered as their device ([`crate::intercept`]).
    Hooked,
}

/// A stable id for one HID collection's device path (FNV-1a over the lowercased path).
#[must_use]
pub fn collection_id(path: &str) -> u32 {
    path.bytes().fold(0x811C_9DC5u32, |h, b| (h ^ u32::from(b.to_ascii_lowercase())).wrapping_mul(0x0100_0193))
}

/// A stable id for one pad's [`Stream::Pad`] bucket (hash of its unique key).
#[must_use]
pub fn pad_stream(key: &str) -> u64 {
    use std::hash::{Hash, Hasher};
    let mut hasher = std::collections::hash_map::DefaultHasher::new();
    key.hash(&mut hasher);
    hasher.finish()
}

/// One decoded control report from a Razer device.
#[derive(Clone, Debug, Default)]
pub struct ControlEvent {
    /// Source device, canonicalized ([`CanonicalPid`]). `None` when the source has no usable pid
    /// — an audio endpoint, or a synthetic injection with no device behind it.
    pub pid: Option<crate::registry::CanonicalPid>,
    /// Which of the device's streams this came from; its own dimension, never packed into `pid`.
    pub stream: Stream,
    pub hits: Vec<(u16, u16)>, // active (usage_page, usage) pairs ("buttons currently down")
    pub raw: Vec<u8>,          // raw HID report bytes (full transparency)
}

impl ControlEvent {
    /// True if this report has a given (page, usage) active.
    #[must_use]
    pub fn has(&self, page: u16, usage: u16) -> bool {
        self.hits.contains(&(page, usage))
    }
    /// True on a "press" (any usage active) vs the matching release report (none active).
    #[must_use]
    pub fn is_press(&self) -> bool {
        !self.hits.is_empty()
    }
    /// The source pid as lowercase hex, or `""` when there is none — the display/log form, and
    /// what the legacy `[[bindings]]` `pid = "0529"` string field matches against.
    #[must_use]
    pub fn pid_hex(&self) -> String {
        self.pid.map(|p| p.to_string()).unwrap_or_default()
    }
    /// The bucket a [`HoldEdges`] diff keys on: identity AND stream, as separate values.
    #[must_use]
    pub fn bucket(&self) -> (Option<crate::registry::CanonicalPid>, Stream) {
        (self.pid, self.stream)
    }
}

/// Synthetic trigger for the Seiren tap-to-mute, detected host-side via the capture
/// endpoint's mute toggling (Core Audio) — no vendor HID needed. Uses the HID private-use
/// page so it can never collide with a real usage.
pub const MIC_TAP: (u16, u16) = (0xF000, 0x01);

/// Synthetic usage page for Razer macro keys (HID private-use range — can never collide with a real
/// usage page). A Razer keyboard in Driver Mode pushes a vendor input report (id `0x04`) carrying the
/// ARRAY of currently-held macro-key codes; each code becomes the *usage* on this page. So a board
/// with N macro keys yields N bindable controls with NO per-device table — the count EMERGES from
/// what the hardware reports. Decoded by the keyboard macro reader, labelled by [`control_label`].
pub const RAZER_MACRO_PAGE: u16 = 0xFF1A;

/// Synthetic page for a mouse's wheel: each notch or tilt is a press and release of one usage, so
/// a wheel binds like a button. Decoded from Raw Input's `RI_MOUSE_WHEEL` / `RI_MOUSE_HWHEEL`.
pub const WHEEL_PAGE: u16 = 0xFE3A;
pub const WHEEL_UP: u16 = 0;
pub const WHEEL_DOWN: u16 = 1;
pub const WHEEL_LEFT: u16 = 2;
pub const WHEEL_RIGHT: u16 = 3;

/// One wheel notch in the units Windows reports (`WHEEL_DELTA`).
pub const WHEEL_NOTCH: i32 = 120;

/// One wheel axis's travel in whole notches. A high-resolution wheel reports a notch as several
/// smaller deltas: the remainder carries until it makes a notch, and a change of direction drops it.
#[derive(Clone, Copy, Debug, Default)]
pub struct WheelAccum {
    rest: i32,
}

impl WheelAccum {
    #[must_use]
    pub const fn new() -> Self {
        Self { rest: 0 }
    }

    /// Add one event's `delta`; returns the signed number of notches it completes.
    pub fn add(&mut self, delta: i16) -> i32 {
        let d = i32::from(delta);
        if d == 0 {
            return 0;
        }
        if self.rest.signum() == -d.signum() {
            self.rest = 0;
        }
        self.rest += d;
        let notches = self.rest / WHEEL_NOTCH;
        self.rest -= notches * WHEEL_NOTCH;
        notches
    }
}

/// The wheel control a movement names: `vertical` for the scroll axis, `delta` its signed amount
/// (positive is up, or right for a tilt). `None` for zero.
#[must_use]
pub fn wheel_usage(vertical: bool, delta: i32) -> Option<u16> {
    match (vertical, delta.signum()) {
        (_, 0) => None,
        (true, 1) => Some(WHEEL_UP),
        (true, _) => Some(WHEEL_DOWN),
        (false, 1) => Some(WHEEL_RIGHT),
        (false, _) => Some(WHEEL_LEFT),
    }
}

/// Reserved Keyboard/Keypad identities for legacy generic modifier keys. They are not HID usages;
/// held-state lookup treats each as a query matching the corresponding left or right usage.
pub const CONTROL_ANY_SHIFT: u16 = 0xE8;
pub const CONTROL_ANY_CTRL: u16 = 0xE9;
pub const CONTROL_ANY_ALT: u16 = 0xEA;

// ── injected HID input sources (broadcast) ──────────────────────────────────────────────────────
// Raw Input only delivers the OS-cooked collections (keyboard/mouse/consumer). Vendor input that
// rides a SEPARATE readable collection — Razer macro keys via the `0x04` report, and any future
// descriptor-parsed controls — is read by dedicated threads and BROADCAST here. Every active
// `listen_until` registers a sink and drains it into the SAME `on_event` path as Raw Input, so an
// injected control is captured (press-to-bind) and dispatched identically to a native one. Broadcast
// (not a single channel) because capture + live-dispatch run concurrent listens that must BOTH see it.
static INJECT: std::sync::Mutex<Vec<(u64, std::sync::mpsc::Sender<Injected>, isize)>> =
    std::sync::Mutex::new(Vec::new());

/// One injected edge plus WHEN it became visible to us — the stamp the latency instrument needs.
///
/// The stamp rides the event rather than being taken when the pump drains it, because the whole
/// point of `latency::INJECT_HOP` is to measure the gap BETWEEN those two moments: a pump that the
/// scheduler left sitting behind a fullscreen game shows up as a large hop and nowhere else. Taking
/// the timestamp at drain time would measure zero by construction and hide exactly the stall we
/// most need to see.
// Listen-loop plumbing: only the Windows input loop drives it so far.
#[cfg_attr(not(windows), allow(dead_code))]
#[derive(Clone, Debug)]
struct Injected {
    ev: ControlEvent,
    /// When the source thread published this edge (the HID read having just returned).
    at: std::time::Instant,
}
#[cfg_attr(not(windows), allow(dead_code))]
static INJECT_GEN: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
/// Events injected BEFORE any listen loop has registered its drain — buffered (not dropped) so the
/// FIRST macro keypress after launch survives the startup race: the macro-key reader (`macrokeys`)
/// can begin calling [`inject_event`] before the live-dispatch listener reaches [`inject_register`]
/// (which it only calls once inside its Raw-Input loop). Without this, those early edges hit an empty
/// sink list and vanished. Drained into the first sink that registers, so no edge is lost and none is
/// delivered twice. Bounded — only the brief startup window (or a host that never opens a listener,
/// e.g. non-Windows) ever leaves events here, and the oldest are dropped past the cap.
static INJECT_PENDING: std::sync::Mutex<Vec<Injected>> = std::sync::Mutex::new(Vec::new());
/// How many pre-registration events to retain (oldest dropped past this). A handful of macro-key
/// edges more than covers the sub-second gap before the listener arms.
const INJECT_PENDING_MAX: usize = 64;

/// Broadcast a control event from an injected HID source (e.g. the macro-key reader) to every active
/// listen loop. Sinks whose loop has ended (the send fails) are pruned. Callable from any thread.
///
/// If NO listen loop has registered a drain yet, the event is BUFFERED into [`INJECT_PENDING`] rather
/// than dropped, and the first sink to register replays it (see [`inject_register`]) — so the very
/// first macro keypress after launch is never lost to the startup race.
pub fn inject_event(ev: ControlEvent) {
    // Injected sources (macro keys / deferred buttons) feed the shared held-state registry too,
    // so they are first-class candidates for held binds (the cast trigger) exactly like a native
    // control. The registry speaks the device's canonical identity — which `ev.pid` now simply IS,
    // with the stream carried alongside it instead of packed into the same 16 bits.
    note_held(&format!("inject:{}:{:?}", ev.pid_hex(), ev.stream), ev.pid, ev.stream, &ev.hits);
    // Stamp BEFORE taking the lock: the stamp means "when this edge became visible to us", and lock
    // acquisition is part of the delivery cost we want the hop to include, not excluded from it.
    let ev = Injected {
        ev,
        at: std::time::Instant::now(),
    };
    let mut sinks = INJECT.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
    if sinks.is_empty() {
        // No drain exists yet — hold the edge until one registers (INJECT lock still held, so a
        // concurrent inject_register either sees this in PENDING or runs after we push a sink).
        let mut pending = INJECT_PENDING.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        pending.push(ev);
        if pending.len() > INJECT_PENDING_MAX {
            // Past the cap, drop the OLDEST — deliberately, not the newest: a listener that arms very
            // late should replay RECENT edges, never a flood of stale ones from seconds ago. Overflow
            // only happens when no listener ever arms (non-Windows, or no device connected), where the
            // buffered events have no consumer anyway — so this is benign, but surface it under debug.
            let overflow = pending.len() - INJECT_PENDING_MAX;
            #[cfg(debug_assertions)]
            eprintln!(
                "[controls] inject buffer at cap ({INJECT_PENDING_MAX}); dropped {overflow} stale pre-listener edge(s)"
            );
            pending.drain(..overflow);
        }
        return;
    }
    sinks.retain(|(_, tx, _)| tx.send(ev.clone()).is_ok());
    // Wake EVERY registered listener NOW so this injected edge is drained on the next wait return,
    // not on the idle timeout (up to ~1s) — it arrives on `inject_rx`, NOT the message queue, so
    // nothing else releases the wait. We already hold the INJECT lock, so signal in place rather
    // than calling `wake_pump` (which re-locks INJECT → self-deadlock). Per-listener events mean a
    // concurrent capture pump AND the resident worker are both released (see `wake_pump`'s note).
    signal_listeners(&sinks);
}

/// Register a drain for one listen loop; the loop drains the receiver each tick into `on_event`,
/// then [`inject_unregister`]s on exit. Returns the registration id + the receiver. Any events that
/// arrived before ANY sink existed are seeded into this fresh receiver first (see [`INJECT_PENDING`]),
/// so the first listener to arm picks up the startup-race edges before its first live tick.
#[cfg_attr(not(windows), allow(dead_code))]
fn inject_register() -> (u64, std::sync::mpsc::Receiver<Injected>, isize) {
    let (tx, rx) = std::sync::mpsc::channel();
    let id = INJECT_GEN.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
    // Each listener gets its OWN wake event (see `wake_pump`'s note): the resident dispatch pump and
    // a transient press-to-bind capture pump can block concurrently, and a single shared auto-reset
    // event releases only ONE waiter — so a command/inject could wake the WRONG pump and strand the
    // intended one until its timeout (up to the ~1s idle cadence). Minted here, closed by
    // `inject_unregister`.
    let wake = create_wake_event();
    // Hold the INJECT lock across the pending drain (same lock order as inject_event: INJECT then
    // PENDING) so the handoff is atomic — an inject_event racing us either buffered into PENDING
    // (we drain it here) or will broadcast to the sink we're about to push. Never lost, never doubled.
    let mut sinks = INJECT.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
    for ev in INJECT_PENDING
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .drain(..)
    {
        let _ = tx.send(ev);
    }
    sinks.push((id, tx, wake));
    (id, rx, wake)
}

/// Drop a listen loop's drain registration (its receiver is gone) and close its wake event.
#[cfg_attr(not(windows), allow(dead_code))]
fn inject_unregister(id: u64) {
    let mut sinks = INJECT.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
    // Remove + close under the INJECT lock so `wake_pump` (which signals every registered handle
    // while holding this same lock) can never race a SetEvent against a handle we're closing.
    if let Some(pos) = sinks.iter().position(|(i, _, _)| *i == id) {
        let (_, _, wake) = sinks.remove(pos);
        close_wake_event(wake);
    }
}

/// Friendly name for the common control usages we expect (printing only).
#[must_use]
pub fn usage_name(page: u16, usage: u16) -> &'static str {
    match (page, usage) {
        MIC_TAP => "Mic Tap",
        (0x0C, 0xE9) => "Volume Up",
        (0x0C, 0xEA) => "Volume Down",
        (0x0C, 0xE2) => "Mute",
        (0x0C, 0xCD) => "Play/Pause",
        (0x0C, 0xB5) => "Next Track",
        (0x0C, 0xB6) => "Prev Track",
        (0x0C, 0xB7) => "Stop",
        (0x0B, 0x2F) => "Phone Mute",
        (0x0B, 0x20) => "Hook Switch",
        // Generic Desktop D-pad and system controls (HID Usage Tables §4), as pads report them.
        (0x01, 0x90) => "D-pad ↑",
        (0x01, 0x91) => "D-pad ↓",
        (0x01, 0x92) => "D-pad →",
        (0x01, 0x93) => "D-pad ←",
        (0x01, 0x85) => "Menu",
        (0x01, 0x86) => "App Menu",
        (0x0C, 0x223) => "Home",
        (0x0C, 0x224) => "Back",
        (0x0C, 0x40) => "Menu",
        _ => "?",
    }
}

/// HID Keyboard/Keypad (page 0x07) usage → a human key name. LAYOUT-INDEPENDENT by construction: a
/// usage names the PHYSICAL key (usage 0x04 is the QWERTY-`A` position on US, AZERTY, or Dvorak
/// alike), so a binding survives a layout switch. Covers the standard 104-key set + F13–F24; an
/// unmapped usage falls through to a hex id in [`control_label`].
fn kbd_usage_name(usage: u16) -> Option<&'static str> {
    Some(match usage {
        0x04..=0x1D => [
            "A", "B", "C", "D", "E", "F", "G", "H", "I", "J", "K", "L", "M", "N", "O", "P", "Q",
            "R", "S", "T", "U", "V", "W", "X", "Y", "Z",
        ][(usage - 0x04) as usize],
        0x1E => "1", 0x1F => "2", 0x20 => "3", 0x21 => "4", 0x22 => "5",
        0x23 => "6", 0x24 => "7", 0x25 => "8", 0x26 => "9", 0x27 => "0",
        0x28 => "Enter", 0x29 => "Esc", 0x2A => "Backspace", 0x2B => "Tab", 0x2C => "Space",
        0x2D => "-", 0x2E => "=", 0x2F => "[", 0x30 => "]", 0x31 => "\\",
        0x33 => ";", 0x34 => "'", 0x35 => "`", 0x36 => ",", 0x37 => ".", 0x38 => "/",
        0x39 => "Caps Lock",
        0x3A..=0x45 => [
            "F1", "F2", "F3", "F4", "F5", "F6", "F7", "F8", "F9", "F10", "F11", "F12",
        ][(usage - 0x3A) as usize],
        0x46 => "Print Screen", 0x47 => "Scroll Lock", 0x48 => "Pause",
        0x49 => "Insert", 0x4A => "Home", 0x4B => "Page Up",
        0x4C => "Delete", 0x4D => "End", 0x4E => "Page Down",
        0x4F => "Right", 0x50 => "Left", 0x51 => "Down", 0x52 => "Up",
        0x53 => "Num Lock", 0x54 => "Numpad /", 0x55 => "Numpad *",
        0x56 => "Numpad -", 0x57 => "Numpad +", 0x58 => "Numpad Enter",
        0x59..=0x61 => [
            "Numpad 1", "Numpad 2", "Numpad 3", "Numpad 4", "Numpad 5", "Numpad 6", "Numpad 7",
            "Numpad 8", "Numpad 9",
        ][(usage - 0x59) as usize],
        0x62 => "Numpad 0", 0x63 => "Numpad .", 0x65 => "Menu",
        0x68..=0x73 => [
            "F13", "F14", "F15", "F16", "F17", "F18", "F19", "F20", "F21", "F22", "F23", "F24",
        ][(usage - 0x68) as usize],
        0xE0 => "Left Ctrl", 0xE1 => "Left Shift", 0xE2 => "Left Alt", 0xE3 => "Left Win",
        0xE4 => "Right Ctrl", 0xE5 => "Right Shift", 0xE6 => "Right Alt", 0xE7 => "Right Win",
        _ => return None,
    })
}

/// THE human label for ANY captured control — the one place a `(page, usage)` becomes UI text.
/// Keyboard keys read by name, mouse/gamepad buttons as "Button N", consumer/telephony via
/// [`usage_name`], and anything unmapped falls back to an EXACT hex id — so even a weird controller
/// or an exotic key stays bindable and legible, never blank.
pub fn control_label(page: u16, usage: u16) -> String {
    match page {
        0x07 => kbd_usage_name(usage).map_or_else(|| format!("Key 0x{usage:02X}"), str::to_string),
        0xFF07 => format!("Scancode 0x{usage:03X}"),
        0x09 => format!("Button {usage}"),
        WHEEL_PAGE => match usage {
            WHEEL_UP => "Wheel up".to_string(),
            WHEEL_DOWN => "Wheel down".to_string(),
            WHEEL_LEFT => "Tilt left".to_string(),
            WHEEL_RIGHT => "Tilt right".to_string(),
            _ => format!("Wheel 0x{usage:02X}"),
        },
        // Razer macro keys: the protocol code → a stable name. M1=0x20.. (EMERGENT: any code the
        // board reports labels itself), FN=0x01, and an unknown code stays bindable as raw hex.
        RAZER_MACRO_PAGE => match usage {
            0x01 => "Macro FN".to_string(),
            0x20..=0x4F => format!("Macro M{}", usage - 0x1F),
            0x50 => "Profile Button".to_string(),
            0x52 => "DPI Button".to_string(),
            0x57 => "Scroll Mode".to_string(),
            _ => format!("Macro 0x{usage:02X}"),
        },
        _ => match (crate::analog::control_label(page, usage).or_else(|| crate::pad::control_label(page, usage)), usage_name(page, usage)) {
            (Some(label), _) => label,
            (None, "?") => format!("0x{page:02X}/0x{usage:02X}"),
            (None, name) => name.to_string(),
        },
    }
}

/// Usage pages we decode from each HID report. Beyond the original Consumer/Telephony, we now also
/// read Generic-Desktop (0x01), Keyboard (0x07, for HID keyboards that report a collection), and
/// Button (0x09, gamepads / multi-button mice / oddball controllers) — so ANY device's controls are
/// bindable, not just the headset knob. (Standard keyboards/mice arrive as their own Raw-Input types,
/// handled separately; an empty page just decodes to nothing, so a comprehensive list is free.)
pub const PROBE_PAGES: [u16; 5] = [0x01, 0x07, 0x09, 0x0B, 0x0C];

/// Whether this host can receive physical controls and synthesize action output. Linux needs
/// access to both evdev and uinput; the GUI uses this to keep its arm control honest.
pub fn live_input_available() -> bool {
    #[cfg(windows)]
    { true }
    #[cfg(target_os = "linux")]
    {
        std::path::Path::new("/dev/input").is_dir()
            && crate::linux_input::output_writable()
            && evdev::enumerate().any(|(_, device)|
                !device.name().is_some_and(|name| name.starts_with("neuron ")))
    }
    #[cfg(not(any(windows, target_os = "linux")))]
    { false }
}

/// Decode a Razer deferred-button HID report (`0x04 ...`) into bindable
/// `(RAZER_MACRO_PAGE, code)` controls. Returns `None` for non-`0x04` reports and `Some(vec![])`
/// when all deferred buttons are released (`0x04 0x00 ...`).
#[must_use]
pub fn decode_razer_deferred(buf: &[u8]) -> Option<Vec<(u16, u16)>> {
    if buf.first() != Some(&0x04) || buf.len() < 2 {
        return None;
    }
    let mut hits: Vec<(u16, u16)> = buf[1..]
        .iter()
        .copied()
        .filter(|&c| c == 0x01 || (0x20..=0x5F).contains(&c))
        .map(|c| (RAZER_MACRO_PAGE, u16::from(c)))
        .collect();
    normalize_hits(&mut hits);
    Some(hits)
}

/// Per-path held controls state stored by [`DeferredAggregator`]: `(unit_id, canon, hits)`.
pub type DeferredPathState = (u32, crate::registry::CanonicalPid, Vec<(u16, u16)>);

/// Per-physical-unit aggregator for Razer `0x04` deferred-button reports across sibling/alias
/// pipes, ensuring one device's unplug or empty report never releases another unit's held controls
/// and mirrored receiver pipes merge into one edge stream per physical unit.
#[derive(Default)]
pub struct DeferredAggregator {
    by_path: std::collections::HashMap<String, DeferredPathState>,
}

impl DeferredAggregator {
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    fn union_for(&self, unit_id: u32, canon: crate::registry::CanonicalPid) -> Vec<(u16, u16)> {
        let mut out = Vec::new();
        for (u, c, hits) in self.by_path.values() {
            if *u == unit_id && *c == canon {
                out.extend_from_slice(hits);
            }
        }
        normalize_hits(&mut out);
        out
    }

    /// Record `hits` reported on `path` for `(unit_id, canon)` and return the combined held set
    /// for `(unit_id, canon)`.
    pub fn update(
        &mut self,
        path: &str,
        unit_id: u32,
        canon: crate::registry::CanonicalPid,
        mut hits: Vec<(u16, u16)>,
    ) -> Vec<(u16, u16)> {
        normalize_hits(&mut hits);
        self.by_path.insert(path.to_string(), (unit_id, canon, hits));
        self.union_for(unit_id, canon)
    }

    /// Drop `path` on reader exit/unplug, returning `(unit_id, canon, remaining_hits)` when `path`
    /// held at least one button (or was registered with non-empty union change).
    pub fn release(&mut self, path: &str) -> Option<DeferredPathState> {
        let (unit_id, canon, removed) = self.by_path.remove(path)?;
        if removed.is_empty() {
            return None;
        }
        Some((unit_id, canon, self.union_for(unit_id, canon)))
    }
}

/// Spawn read-only readers for Razer vendor event collections (`0x0001/0x0000` and `>= 0xFF00`)
/// admitted by the shared registry policy, scoped optionally to `only` device, so `0x04`
/// deferred controls feed [`inject_event`] during standalone CLI `watch` / `control capture`.
#[must_use]
pub fn spawn_razer_deferred_watchers_for(
    stop: std::sync::Arc<std::sync::atomic::AtomicBool>,
    only: Option<crate::registry::CanonicalPid>,
) -> Vec<std::thread::JoinHandle<()>> {
    let Ok(infos) = crate::transport::enumerate() else {
        return Vec::new();
    };
    let reg = crate::registry::shared();
    let agg = std::sync::Arc::new(std::sync::Mutex::new(DeferredAggregator::new()));
    let mut seen_paths = std::collections::HashSet::new();
    let mut handles = Vec::new();
    for info in infos {
        if !reg.is_razer_deferred_collection(&info, only) || !seen_paths.insert(info.path.clone()) {
            continue;
        }
        let unit_id = collection_id(&crate::transport::unit_key(&info));
        let path_key = info.path.as_os_str().to_string_lossy().into_owned();
        let agg = agg.clone();
        let stop = stop.clone();
        if let Ok(h) = crate::worker::spawn_named("neuron-razer-watch", move || {
            let Ok(reader) = crate::transport::open_reader(&info.path) else {
                return;
            };
            let canon = crate::registry::CanonicalPid::of(info.pid);
            let mut buf = [0u8; 64];
            while !stop.load(std::sync::atomic::Ordering::Relaxed) {
                match crate::transport::classify_read(reader.read(&mut buf)) {
                    crate::transport::ReadStep::Data(n) if n > 0 => {
                        if let Some(hits) = decode_razer_deferred(&buf[..n]) {
                            let merged = agg
                                .lock()
                                .unwrap_or_else(std::sync::PoisonError::into_inner)
                                .update(&path_key, unit_id, canon, hits);
                            inject_event(ControlEvent {
                                pid: Some(canon),
                                stream: Stream::Deferred(unit_id),
                                hits: merged,
                                raw: buf[..n].to_vec(),
                            });
                        }
                    }
                    crate::transport::ReadStep::Data(_) | crate::transport::ReadStep::Idle => {}
                    crate::transport::ReadStep::Gone => break,
                }
            }
            if let Some((u, c, remaining)) = agg
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .release(&path_key)
            {
                inject_event(ControlEvent {
                    pid: Some(c),
                    stream: Stream::Deferred(u),
                    hits: remaining,
                    raw: Vec::new(),
                });
            }
        }) {
            handles.push(h);
        }
    }
    handles
}

/// Spawn read-only readers for all eligible Razer vendor event collections (`0x0001/0x0000` and
/// `>= 0xFF00`) for standalone CLI `watch`.
#[must_use]
pub fn spawn_razer_deferred_watchers(
    stop: std::sync::Arc<std::sync::atomic::AtomicBool>,
) -> Vec<std::thread::JoinHandle<()>> {
    spawn_razer_deferred_watchers_for(stop, None)
}

#[cfg(windows)]
pub fn watch(seconds: u64) {
    let mut count = 0u32;
    println!("Watching headset knob / mute / consumer controls for {seconds}s (ESC to stop).");
    println!("Turn the knob, press the mute toggle, tap the mic - events print below:\n");
    let stop = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
    let watchers = spawn_razer_deferred_watchers(stop.clone());
    crate::pad::start_platform_sources();
    win::listen(
        Some(seconds),
        &stop,
        true, // interactive terminal tool — ESC stops the watch, as printed above
        |ev| {
            if !ev.is_press() {
                return; // skip release reports in the printout
            }
            let decoded: Vec<String> = ev
                .hits
                .iter()
                .map(|&(p, u)| format!("{} (0x{p:02X}/0x{u:02X})", control_label(p, u)))
                .collect();
            let hex: String = ev
                .raw
                .iter()
                .take(16)
                .map(|b| format!("{b:02X} "))
                .collect();
            if decoded.is_empty() {
                println!("  [PID {}] {hex}", ev.pid_hex());
            } else {
                println!("  [PID {}] {}   raw: {hex}", ev.pid_hex(), decoded.join(", "));
            }
            count += 1;
        },
        // on_tick: nothing to poll for the watch printout. The returned Duration is the pump-cadence
        // hint (max wait before the next tick); a short one here keeps the printout responsive.
        || std::time::Duration::from_millis(5),
    );
    stop.store(true, std::sync::atomic::Ordering::Relaxed);
    for h in watchers {
        let _ = h.join();
    }
    println!("\ncaptured {count} Razer control event(s).");
}

/// Live pad report: every stick and sensor reading as it changes, for `seconds`. `rumble` makes
/// every button press buzz the pad it came from.
#[cfg(windows)]
pub fn pads(seconds: u64, rumble: bool) {
    static NEVER: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);
    crate::pad::start_platform_sources();
    println!("Pads for {seconds}s (ESC to stop): sticks and sensors print as they change.
");
    let mut last: std::collections::BTreeMap<String, String> = std::collections::BTreeMap::new();
    let mut held: std::collections::HashMap<String, usize> = std::collections::HashMap::new();
    win::listen(
        Some(seconds),
        &NEVER,
        true,
        |ev| {
            let Some(pid) = ev.pid else { return };
            let pid = format!(":{pid}#");
            // A press edge (more controls down than before) buzzes the pad that sent it.
            let before = held.insert(pid.clone(), ev.hits.len()).unwrap_or(0);
            if rumble && ev.hits.len() > before {
                for (path, _) in crate::analog::sticks() {
                    if path.contains(&pid) {
                        let ok = crate::haptics::pulse(&path, crate::haptics::Rumble { low: 0.8, high: 0.8, left_trigger: 0.0, right_trigger: 0.0 }, 150);
                        println!("  press -> rumble {path}: {}", if ok { "sent" } else { "no motor backend" });
                        break;
                    }
                }
            }
        },
        || {
            for (path, s) in crate::analog::sticks() {
                let key = format!("{path} stick {:04x}/{:04x}", s.axes.0, s.axes.1);
                let line = format!("({:+.1}, {:+.1})", s.x, s.y);
                if last.get(&key) != Some(&line) {
                    println!("  {key}: {line}");
                    last.insert(key, line);
                }
            }
            for e in crate::sensors::snapshot() {
                let key = format!("{} {}", e.device, e.key);
                let line = match e.reading {
                    crate::sensors::Reading::Motion { accel, gyro } => format!(
                        "accel ({:+.1}, {:+.1}, {:+.1}) gyro ({:+.1}, {:+.1}, {:+.1})",
                        accel[0], accel[1], accel[2], gyro[0], gyro[1], gyro[2]
                    ),
                    r => crate::sensors::describe(&r),
                };
                if last.get(&key) != Some(&line) {
                    println!("  {key}: {line}");
                    last.insert(key, line);
                }
            }
            std::time::Duration::from_millis(100)
        },
    );
}


/// Live pad report off the evdev source: every pad's sticks as they change, for `seconds`.
///
/// The same shared state the Windows arm prints — [`crate::analog::sticks`] and
/// [`crate::sensors::snapshot`] — so the two platforms report identically and the only difference is
/// where the readings come from.
#[cfg(target_os = "linux")]
pub fn pads(seconds: u64, _rumble: bool) {
    crate::pad_linux::start();
    let (found, skipped) = crate::pad_linux::discover();
    if found.is_empty() {
        println!("no gamepad this session can read.");
    } else {
        for pad in &found {
            println!("  {}", pad.key);
        }
    }
    for reason in &skipped {
        println!("  skipped {reason}");
    }
    if found.is_empty() {
        // The permission answer is the useful one: a pad the user cannot read is invisible above, and
        // the rule that fixes it is one line of packaging.
        println!(
            "  a pad needs read access to its node: packaging/linux/70-neuron.rules grants it to \
             nodes udev marks ID_INPUT_JOYSTICK"
        );
        return;
    }
    let mut last = std::collections::HashMap::new();
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(seconds);
    println!("\nwatching for {seconds}s — move a stick or press a button:");
    while std::time::Instant::now() < deadline {
        for (path, stick) in crate::analog::sticks() {
            let key = format!("{path} stick {:04x}/{:04x}", stick.axes.0, stick.axes.1);
            let line = format!("({:+.2}, {:+.2})", stick.x, stick.y);
            if last.get(&key) != Some(&line) {
                println!("  {key}: {line}");
                last.insert(key, line);
            }
        }
        for entry in crate::sensors::snapshot() {
            println!("  {} {}: {}", entry.device, entry.key, crate::sensors::describe(&entry.reading));
        }
        std::thread::sleep(std::time::Duration::from_millis(100));
    }
    println!("done.");
}

#[cfg(not(any(windows, target_os = "linux")))]
pub fn pads(_seconds: u64, _rumble: bool) {
    println!("pad reporting needs a gamepad API this platform has not got yet");
}



#[cfg(target_os = "linux")]
pub fn watch(seconds: u64) {
    let stop = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
    // Deferred-button pipes are not evdev nodes the pump scans; the watchers read them
    // and inject, exactly as the Windows arm does — without them watch is blind to
    // deferred-only controls (FN, profile/DPI/scroll cycles) on Linux too.
    let watchers = spawn_razer_deferred_watchers(stop.clone());
    crate::pad::start_platform_sources();
    linux::listen(Some(seconds), &stop, true, false, |ev| {
        if ev.is_press() {
            println!("[PID {}] {:?}", ev.pid_hex(), ev.hits);
        }
    }, || std::time::Duration::from_millis(50));
    stop.store(true, std::sync::atomic::Ordering::Relaxed);
    for h in watchers {
        let _ = h.join();
    }
}

#[cfg(not(any(windows, target_os = "linux")))]
pub fn watch(_seconds: u64) {
    println!("control watching is unsupported on this platform");
}



/// Listen for control events, dispatching each to `on_event`, until `seconds` elapse (or
/// forever if `None`) or ESC is pressed. `on_tick` runs once per loop iteration (~5 ms) — the
/// daemon uses it to poll the mic's mute state for tap detection. Reusable by `watch`/`run`.
///
/// This is the CLI daemon's entry point and its behaviour is unchanged — it delegates to
/// [`listen_until`] with a stop flag that is never set. A GUI worker thread should prefer
/// [`listen_until`] so it can stop the loop cleanly from another thread.
#[cfg(windows)]
pub fn listen(
    seconds: Option<u64>,
    on_event: impl FnMut(&ControlEvent),
    mut on_tick: impl FnMut(),
) {
    // A stop flag that is never set: identical behaviour to the historical `listen` (run until
    // `seconds` elapse or ESC). Keeps the CLI daemon path byte-for-byte the same.
    static NEVER: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);
    // `win::listen` speaks the Duration-cadence `on_tick` (the value it waits before the next tick
    // when the blocking-wait pump is active — see `listen_until`'s doc). This plain `listen` keeps
    // ITS OWN unit-less signature (the CLI daemon's `run_listen` has no cadence to offer), so adapt:
    // run the caller's tick, then hand back a short fixed cadence.
    win::listen(seconds, &NEVER, true, on_event, move || {
        on_tick();
        std::time::Duration::from_millis(5)
    });
}

#[cfg(target_os = "linux")]
pub fn listen(seconds: Option<u64>, on_event: impl FnMut(&ControlEvent), mut on_tick: impl FnMut()) {
    static NEVER: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);
    // Grabs, because this is the daemon: it is the input owner when it runs. Which means it must not be
    // run alongside another grabbing pump in the same session — `neuron watch` (below) is the non-grabbing
    // one for that, and the tray subscribes rather than pumping.
    linux::listen(seconds, &NEVER, true, true, on_event, move || {
        on_tick();
        std::time::Duration::from_millis(5)
    });
}

#[cfg(not(any(windows, target_os = "linux")))]
pub fn listen(_seconds: Option<u64>, _on_event: impl FnMut(&ControlEvent), _on_tick: impl FnMut()) {}



/// Stop-signalled variant of [`listen`] — the primitive a GUI worker thread drives. Identical to
/// [`listen`] (registers Raw Input on a hidden top-level window, decodes each report and calls
/// `on_event`, runs `on_tick` each iteration) but the loop also exits as soon as `stop` becomes
/// `true`, and `esc_stops` chooses whether a physical ESC press ends the loop: `true` for an
/// interactive capture ("press a control — ESC cancels"), **`false` for a RESIDENT worker** — a
/// resident engine that died on ESC would silently kill every cast/remap the first time the user
/// closed a game menu (the exact bug this flag exists to prevent).
/// The GUI builds an [`Engine`] (see [`build_runtime`]), spawns a thread, and inside the
/// `on_event` closure turns each [`ControlEvent`] into a [`Trigger`] (via [`event_trigger`]) and
/// calls [`Engine::fire`] — exactly as the CLI daemon does in `run_listen` — then flips `stop`
/// from the UI thread to tear the worker down on profile change / app exit.
///
/// `stop` is borrowed (`'static` is NOT required); the caller owns it — typically an
/// `Arc<AtomicBool>` cloned into the worker thread and held by the UI side. The loop polls it once
/// per ~5 ms iteration, so teardown latency is sub-frame.
///
/// # GUI usage sketch
/// ```no_run
/// # #[cfg(windows)] {
/// use std::sync::{Arc, atomic::{AtomicBool, Ordering}};
/// use std::cell::RefCell;
/// use neuron::controls::{self, event_trigger};
/// use neuron::macros::context::Context;
///
/// // 1. The UI side owns the stop flag and a way to signal the worker.
/// let stop = Arc::new(AtomicBool::new(false));
///
/// // 2. The worker thread builds the unified Engine from the same on-disk configs the CLI uses.
/// let worker_stop = stop.clone();
/// let handle = std::thread::spawn(move || {
///     // ARM input on the live path (the GUI gates this behind its safe-mode toggle):
///     neuron::action::arm_input(true);
///     let rt = RefCell::new(controls::build_runtime());
///     controls::listen_until(
///         None,                 // run until stopped
///         &worker_stop,
///         false,                // RESIDENT worker: a stray ESC press must never kill it
///         |ev| {
///             let Some(trigger) = event_trigger(ev) else {
///                 rt.borrow_mut().engine.release_all();   // release HyperShift edges
///                 return;
///             };
///             // hold any layer this input toggles, then dispatch through the one Engine:
///             let layers: Vec<String> = rt.borrow().engine.resolve(&trigger)
///                 .iter().filter_map(|r| r.layer.clone()).collect();
///             for l in layers { rt.borrow_mut().engine.hold(l); }
///             let ctx = Context::capture();
///             for rule in rt.borrow().engine.resolve(&trigger) {
///                 let _ = rule.action.run_ctx(&ctx);      // run each matched action
///             }
///         },
///         || std::time::Duration::from_millis(50), // on_tick: poll mic-tap / app-switch here;
///                               // the returned Duration is the pump-cadence hint (max wait
///                               // before the next tick when the blocking pump is active)
///     );
/// });
///
/// // 3. To stop the worker cleanly from the UI thread:
/// stop.store(true, Ordering::Relaxed);
/// handle.join().ok();
/// # }
/// ```
#[cfg(windows)]
pub fn listen_until(
    seconds: Option<u64>,
    stop: &std::sync::atomic::AtomicBool,
    esc_stops: bool,
    on_event: impl FnMut(&ControlEvent),
    // The returned Duration is the cadence HINT — "the max time before the pump should call
    // `on_tick` again". When the blocking-wait pump is active (default; `NEURON_PUMP=poll` opts back
    // to the old fixed-sleep), `win::listen` waits at most this long between ticks; the poll path
    // opts out to the legacy fixed 5ms sleep, which ignores the hint.
    on_tick: impl FnMut() -> std::time::Duration,
) {
    win::listen(seconds, stop, esc_stops, on_event, on_tick);
}

/// Inert non-Windows, non-Linux twin of [`listen_until`] (IDENTICAL signature). There is no
/// input source on this platform yet, so `on_event` is NEVER called (no hardware edges to
/// diff). But the resident worker's tick drives reload / inject / profile-apply commands, so
/// this still pumps `on_tick` every ~50 ms (matching the Windows path's `tick % 10` throttle
/// cadence) until `stop` is set or the optional `seconds` budget elapses. `esc_stops` is
/// meaningless without a key source and is ignored. This keeps the GUI's config plumbing live
/// cross-platform while input itself is dormant. (Linux runs the real evdev arm above.)
///
/// NOTE (seam tradeoff): `listen_until` is ONE function with a single stable signature, so a
/// `#[cfg]` pair (Win32 body + inert body) is the right tool here — unlike the multi-primitive
/// window-manager seam, which needed a trait to abstract 22 separate Win32 calls. Both arms keep
/// byte-identical signatures so the caller is platform-agnostic.
#[cfg(target_os = "linux")]
pub fn listen_until(
    seconds: Option<u64>,
    stop: &std::sync::atomic::AtomicBool,
    esc_stops: bool,
    on_event: impl FnMut(&ControlEvent),
    on_tick: impl FnMut() -> std::time::Duration,
) {
    // One listener owns the grabs. This entry point always grants it, because every caller of it wants the
    // FULL pump — the resident dispatcher, the CLI daemon — and there is exactly one of those per process.
    //
    // It used to derive that from `!esc_stops`, so a caller that wanted "resident, but do not touch my
    // keyboard" got a second grabbing listener: two EVIOCGRABs, two replay paths, every keystroke twice.
    // A subscriber that must not grab is [`observe_controls`], and it is passive by construction.
    linux::listen(seconds, stop, esc_stops, true, on_event, on_tick);
}

/// Passive sibling of [`listen_until`]: same pump, but it never GRABS. For a second process
/// (CLI press-to-capture) working beside the resident pump: on Linux both readers receive
/// events the kernel broadcasts — until the resident takes an exclusive grab for a claim,
/// after which this reader sees nothing on that device (the honest limit of coexistence).
/// On Windows Raw Input is broadcast by design, so this is `listen_until` there.
#[cfg(target_os = "linux")]
pub fn listen_passive(
    seconds: Option<u64>,
    stop: &std::sync::atomic::AtomicBool,
    esc_stops: bool,
    on_event: impl FnMut(&ControlEvent),
    on_tick: impl FnMut() -> std::time::Duration,
) {
    linux::listen(seconds, stop, esc_stops, false, on_event, on_tick);
}

#[cfg(windows)]
pub fn listen_passive(
    seconds: Option<u64>,
    stop: &std::sync::atomic::AtomicBool,
    esc_stops: bool,
    on_event: impl FnMut(&ControlEvent),
    on_tick: impl FnMut() -> std::time::Duration,
) {
    win::listen(seconds, stop, esc_stops, on_event, on_tick);
}

#[cfg(not(any(windows, target_os = "linux")))]
pub fn listen_passive(
    seconds: Option<u64>,
    stop: &std::sync::atomic::AtomicBool,
    _esc_stops: bool,
    _on_event: impl FnMut(&ControlEvent),
    mut on_tick: impl FnMut() -> std::time::Duration,
) {
    use std::time::Instant;
    let start = Instant::now();
    while seconds.is_none_or(|s| start.elapsed().as_secs() < s) {
        if stop.load(std::sync::atomic::Ordering::Relaxed) {
            break;
        }
        let _cadence = on_tick();
        std::thread::sleep(std::time::Duration::from_millis(50));
    }
}

// ─────────────────────────── the live spine: configs -> one Engine ───────────────────────────
//

#[cfg(not(any(windows, target_os = "linux")))]
pub fn listen_until(
    seconds: Option<u64>,
    stop: &std::sync::atomic::AtomicBool,
    _esc_stops: bool,
    _on_event: impl FnMut(&ControlEvent),
    mut on_tick: impl FnMut() -> std::time::Duration,
) {
    use std::time::Instant;
    let start = Instant::now();
    while seconds.is_none_or(|s| start.elapsed().as_secs() < s) {
        if stop.load(std::sync::atomic::Ordering::Relaxed) {
            break;
        }
        // The returned Duration is a cadence hint for the future blocking-wait rewrite; this
        // inert loop ignores it and keeps its fixed 50ms poll — no behavior change.
        let _cadence = on_tick();
        std::thread::sleep(std::time::Duration::from_millis(50));
    }
}

// ─────────────────────────── the live spine: configs -> one Engine ───────────────────────────
//
// Historically the run-daemon dispatched control events through `Bindings::dispatch` (this
// module's sibling, `bindings.rs`) while gestures/radial went through `cast.rs` and app-switching
// lived inline in the CLI. That is three code paths for the one primitive the project's keystone
// insight collapses: *something happened (a [`Trigger`]) so do this (an [`Action`])*.
//
// [`build_runtime`] is the bridge: it reads every config source the daemon already loads — the
// `bindings.toml`, the cast `cast.toml` (radial wedges + glyph spells), and the ACTIVE profile's
// `profiles/<name>.rules.toml` spine sidecar plus the always-on `gui.rules.toml` — and folds them
// into ONE [`Engine`] via [`Engine::from_rules`]. The run-daemon then translates each device event
// into a [`Trigger`] and calls [`Engine::fire`], so the SAME dispatcher serves buttons, gestures,
// the radial wheel, app focus, the mic tap and HyperShift layers.
//
// The one config that is deliberately NOT folded into the engine is the app-switch `apps.toml`. It
// is a routing TABLE, not a set of binds: the executor fires every rule that matches a trigger, so
// as rules two overlapping needles applied two profiles back-to-back and the last one won. It rides
// on [`Runtime::app_rules`] and both front ends resolve it through [`AppRules::resolve`] — see
// [`build_runtime_from`]. Backward compatible: the on-disk formats are unchanged.

use crate::action::Action;
use crate::bindings::{Binding, Bindings};
use crate::cast::CastConfig;
use crate::engine::{Engine, Rule, Trigger};
use crate::profile::AppRules;

/// Map ONE decoded control event to the [`Trigger`] the engine matches on. Uses the FIRST active
/// `(page, usage)` hit and carries the source `pid` so a rule can restrict by device. Returns
/// `None` for a release report (no hits).
///
/// NOTE: a real Razer HID report carries the *set* of buttons currently down (an edge-state), so
/// this single-trigger view drops every usage after the first when more than one control is active
/// (the multi-button / HyperShift-hold-plus-press case). The live daemon should prefer
/// [`HoldEdges::edges`], which diffs successive reports into per-button down/up edges. This helper
/// is retained for the watch/printout path and back-compat.
#[must_use]
pub fn event_trigger(ev: &ControlEvent) -> Option<Trigger> {
    let &(page, usage) = ev.hits.first()?;
    Some(hit_trigger(page, usage, ev.pid))
}

/// Map a single decoded `(page, usage)` hit + source pid to its [`Trigger::Input`].
///
/// There is nothing to unpack any more. The deferred-button stream used to ride a synthetic
/// `0xF000 | pid` bucket pid that this function had to strip back off; the stream is now its own
/// field on [`ControlEvent`], so a device's identity arrives here already canonical and whole, from
/// either stream. A pid-scoped bind on a Naga side-plate key and one on its normal buttons name the
/// same device because they ARE the same value.
fn hit_trigger(page: u16, usage: u16, pid: Option<crate::registry::CanonicalPid>) -> Trigger {
    Trigger::Input { page, usage, pid }
}

/// One per-button transition derived from diffing two successive HID reports.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum InputEdge {
    /// A control that was NOT down in the previous report is now down — dispatch this trigger.
    Down(Trigger),
    /// A control that WAS down is now released — release any `HyperShift` layer it activated.
    Up(Trigger),
}

/// Edge-detector for the live dispatch loop. A real Razer control report is the *set of buttons
/// currently down*, reported as an edge — so the daemon must DIFF successive reports to recover
/// each button's individual press/release, rather than reacting to one usage or to an empty report.
///
/// Why this exists (the two bugs it fixes):
/// * **multi-button drop** — [`event_trigger`] kept only `hits.first()`, so a second control held
///   at the same time (a `HyperShift` hold key + another button) never dispatched. [`edges`] yields a
///   [`InputEdge::Down`] for EVERY newly-pressed control.
/// * **stuck / over-eager `HyperShift` release** — the old loop called `release_all()` on any
///   empty-hits report, dropping every held layer the instant ANY button went up. [`edges`] yields
///   a precise [`InputEdge::Up`] only for the control that actually transitioned to released, so a
///   caller can release exactly that input's layer (see [`HoldEdges` usage] in the daemons).
///
/// Per source device (`pid`): the previous down-set is tracked separately, because two devices
/// report independently and a release on one must not look like a release on the other.
#[derive(Default)]
pub struct HoldEdges {
    /// Previously-down `(page, usage)` controls, keyed by (source device, stream) — `None` pid is
    /// the unknown-source bucket. The STREAM is part of the key because one device drives two
    /// independent input streams (see [`Stream`]); before it was a key it was a bit packed into the
    /// pid, which is how a pid >= 0x1000 could have aliased two devices onto one bucket.
    /// Kept sorted/deduped: input reports are tiny, so a compact `Vec` beats a tree here.
    down: DownByStream,
}

type DownByStream = std::collections::HashMap<
    (Option<crate::registry::CanonicalPid>, Stream),
    Vec<(u16, u16)>,
>;

impl HoldEdges {
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Diff this report against the previous one *from the same device* and return the per-button
    /// transitions: a [`InputEdge::Down`] for each newly-pressed control and a [`InputEdge::Up`]
    /// for each newly-released control. Down edges are returned before up edges so a press is
    /// dispatched before a sibling release is processed.
    ///
    /// An empty report (`hits == []`) is the all-released edge for that device: it yields an `Up`
    /// for every control that was down — no more `release_all()`-on-any-empty over-reach.
    pub fn edges(&mut self, ev: &ControlEvent) -> Vec<InputEdge> {
        let pid = ev.pid;
        let mut now = ev.hits.clone();
        normalize_hits(&mut now);
        // Keyed on (identity, stream): the same device's Raw-Input and deferred-button streams
        // report independently, so diffing one against the other would read a press on the grid as
        // a release of a normal button.
        let prev = self.down.entry(ev.bucket()).or_default();
        let mut out = Vec::with_capacity(now.len().saturating_add(prev.len()));
        // down edges: in `now`, not in `prev`.
        for &(p, u) in &now {
            if prev.binary_search(&(p, u)).is_err() {
                out.push(InputEdge::Down(hit_trigger(p, u, pid)));
            }
        }
        // up edges: in `prev`, not in `now`.
        for &(p, u) in prev.iter() {
            if now.binary_search(&(p, u)).is_err() {
                out.push(InputEdge::Up(hit_trigger(p, u, pid)));
            }
        }
        *prev = now;
        out
    }
}

fn normalize_hits(hits: &mut Vec<(u16, u16)>) {
    if hits.len() > 1 {
        hits.sort_unstable();
        hits.dedup();
    }
}

// ── ControlRef: the ONE persisted identity for "a physical control" ────────────────────────────
//
// Historically the cast/weave trigger was a bare Windows virtual-key (`trigger = 6` in cast.toml)
// while every other bind in the product was a `Trigger::Input { page, usage, pid }` rule. That
// split is exactly the "weird side pipeline" a generalist device manager can't afford: a VK is
// device-blind (keyboard '1' and the Naga side-plate '1' are indistinguishable), invisible to the
// device-scoped remap shim, and un-nameable in device terms. `ControlRef` closes the split: it IS
// the `Trigger::Input` identity, made storable by feature configs (cast.toml today).

/// A persisted reference to one physical control, in the SAME field namespace as
/// [`Trigger::Input`]: HID usage `page` + `usage`, optionally scoped to a source device `pid`.
/// The three reserved generic modifier identities represent an either-side query, not a raw HID
/// event usage.
/// Deserializes from either the modern table form (`{ page = 9, usage = 5, pid = 0xa8 }`) or a
/// LEGACY bare virtual-key integer (`trigger = 6`) — old configs keep working unchanged.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, serde::Serialize)]
pub struct ControlRef {
    pub page: u16,
    pub usage: u16,
    /// Canonical source device, so a `ControlRef` bind and a spine rule agree on identity by type
    /// rather than by convention (see [`CanonicalPid`](crate::registry::CanonicalPid)).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pid: Option<crate::registry::CanonicalPid>,
}

impl<'de> serde::Deserialize<'de> for ControlRef {
    fn deserialize<D: serde::Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        #[derive(serde::Deserialize)]
        #[serde(untagged)]
        enum Raw {
            /// legacy `trigger = <vk>` form
            Vk(i64),
            Ctl {
                page: u16,
                usage: u16,
                #[serde(default)]
                pid: Option<crate::registry::CanonicalPid>,
            },
        }
        match Raw::deserialize(d)? {
            Raw::Vk(vk) => Ok(ControlRef::from_vk(vk as i32)),
            Raw::Ctl { page, usage, pid } => Ok(ControlRef { page, usage, pid }),
        }
    }
}

impl ControlRef {
    /// Map a legacy Windows virtual-key to its control identity (device-any). An unknown VK
    /// degrades to the historical default trigger (XBUTTON1) rather than an unbindable ghost —
    /// a config typo must never brick the cast engine.
    #[must_use]
    pub fn from_vk(vk: i32) -> Self {
        let (page, usage) = vk_to_control(vk).unwrap_or((0x09, 4));
        ControlRef {
            page,
            usage,
            pid: None,
        }
    }

    /// The equivalent [`Trigger::Input`] identity. Generic modifier usages are reserved query
    /// identities; callers matching live keyboard events must use [`control_held`] so either side
    /// is recognized.
    #[must_use]
    pub fn to_trigger(self) -> Trigger {
        Trigger::Input {
            page: self.page,
            usage: self.usage,
            pid: self.pid,
        }
    }

    /// The legacy virtual-key this control corresponds to, when one exists. Used ONLY as the
    /// degraded fallback (polling `GetAsyncKeyState` when no Raw-Input pump is alive — the CLI
    /// one-shots) and for the mouse-only click-guard arming. Macro keys and exotic controls have
    /// no VK — they are exactly the controls the registry path exists for.
    #[must_use]
    pub fn vk_hint(self) -> Option<i32> {
        control_to_vk(self.page, self.usage)
    }

    /// True for the five standard mouse buttons (Button page 1..=5).
    #[must_use]
    pub fn is_mouse_button(self) -> bool {
        self.page == 0x09 && (1..=5).contains(&self.usage)
    }

    /// The control's own name, without its device. `pointer`: the device is a pointer, so its
    /// five standard buttons read as mouse buttons; on a pad, Button 1 is Button 1.
    #[must_use]
    pub fn name_as(self, pointer: bool) -> String {
        let mouse = self.page == 0x09 && pointer;
        match (self.page, self.usage) {
            (0x09, 1) if mouse => "Left Mouse".to_string(),
            (0x09, 2) if mouse => "Right Mouse".to_string(),
            (0x09, 3) if mouse => "Middle Mouse".to_string(),
            (0x09, 4) if mouse => "Mouse 4 (thumb 1)".to_string(),
            (0x09, 5) if mouse => "Mouse 5 (thumb 2)".to_string(),
            (0x07, CONTROL_ANY_SHIFT) => "Shift (either side)".to_string(),
            (0x07, CONTROL_ANY_CTRL) => "Ctrl (either side)".to_string(),
            (0x07, CONTROL_ANY_ALT) => "Alt (either side)".to_string(),
            (p, u) => control_label(p, u),
        }
    }

    /// The control's name knowing nothing of its device: a device-any button is the pointer's.
    #[must_use]
    pub fn name(self) -> String {
        self.name_as(self.pid.is_none())
    }

    /// Plain label for logs and the CLI: the name, plus the device's pid when pid-bound. Surfaces
    /// that know the device name it by its badge instead.
    #[must_use]
    pub fn label(self) -> String {
        match self.pid {
            Some(p) => format!("{} @{p}", self.name()),
            None => self.name(),
        }
    }
}

/// Legacy VK → control identity. Mouse buttons map to the Button page; keyboard keys to their HID
/// Keyboard/Keypad usage. `None` for VKs with no stable control identity.
#[must_use]
pub fn vk_to_control(vk: i32) -> Option<(u16, u16)> {
    Some(match vk {
        0x01 => (0x09, 1),
        0x02 => (0x09, 2),
        0x04 => (0x09, 3),
        0x05 => (0x09, 4),
        0x06 => (0x09, 5),
        0x30 => (0x07, 0x27),                                // '0'
        v @ 0x31..=0x39 => (0x07, (v - 0x31) as u16 + 0x1E), // '1'..'9'
        v @ 0x41..=0x5A => (0x07, (v - 0x41) as u16 + 0x04), // 'A'..'Z'
        v @ 0x70..=0x7B => (0x07, (v - 0x70) as u16 + 0x3A), // F1..F12
        0x60 => (0x07, 0x62),                               // Numpad 0
        v @ 0x61..=0x69 => (0x07, (v - 0x61) as u16 + 0x59), // Numpad 1..9
        0x6A => (0x07, 0x55),                               // Numpad multiply
        0x6B => (0x07, 0x57),                               // Numpad add
        0x6D => (0x07, 0x56),                               // Numpad subtract
        0x6E => (0x07, 0x63),                               // Numpad decimal
        0x6F => (0x07, 0x54),                               // Numpad divide
        0x08 => (0x07, 0x2A),                                // Backspace
        0x09 => (0x07, 0x2B),                                // Tab
        0x0D => (0x07, 0x28),                                // Enter
        0x14 => (0x07, 0x39),                                // Caps Lock
        0x1B => (0x07, 0x29),                                // Esc
        0x20 => (0x07, 0x2C),                                // Space
        0x21 => (0x07, 0x4B),                                // Page Up
        0x22 => (0x07, 0x4E),                                // Page Down
        0x23 => (0x07, 0x4D),                                // End
        0x24 => (0x07, 0x4A),                                // Home
        0x25 => (0x07, 0x50),                                // Left
        0x26 => (0x07, 0x52),                                // Up
        0x27 => (0x07, 0x4F),                                // Right
        0x28 => (0x07, 0x51),                                // Down
        0x2D => (0x07, 0x49),                                // Insert
        0x2E => (0x07, 0x4C),                                // Delete
        0x10 => (0x07, CONTROL_ANY_SHIFT),                   // Generic Shift (either side)
        0x11 => (0x07, CONTROL_ANY_CTRL),                    // Generic Ctrl (either side)
        0x12 => (0x07, CONTROL_ANY_ALT),                     // Generic Alt (either side)
        0xA0 => (0x07, 0xE1),                                // Left Shift
        0xA2 => (0x07, 0xE0),                                // Left Ctrl
        0xA4 => (0x07, 0xE2),                                // Left Alt
        0xA1 => (0x07, 0xE5),                                // Right Shift
        0xA3 => (0x07, 0xE4),                                // Right Ctrl
        0xA5 => (0x07, 0xE6),                                // Right Alt
        0xBA => (0x07, 0x33),                                // ;
        0xBB => (0x07, 0x2E),                                // =
        0xBC => (0x07, 0x36),                                // ,
        0xBD => (0x07, 0x2D),                                // -
        0xBE => (0x07, 0x37),                                // .
        0xBF => (0x07, 0x38),                                // /
        0xC0 => (0x07, 0x35),                                // `
        0xDB => (0x07, 0x2F),                                // [
        0xDC => (0x07, 0x31),                                // \
        0xDD => (0x07, 0x30),                                // ]
        0xDE => (0x07, 0x34),                                // '
        _ => return None,
    })
}

/// Control identity → legacy VK (the inverse of [`vk_to_control`], for the degraded fallbacks).
#[must_use]
pub fn control_to_vk(page: u16, usage: u16) -> Option<i32> {
    match page {
        0x09 => Some(match usage {
            1 => 0x01,
            2 => 0x02,
            3 => 0x04,
            4 => 0x05,
            5 => 0x06,
            _ => return None,
        }),
        0x07 => Some(match usage {
            0x27 => 0x30,
            u @ 0x1E..=0x26 => i32::from(u - 0x1E) + 0x31,
            u @ 0x04..=0x1D => i32::from(u - 0x04) + 0x41,
            u @ 0x3A..=0x45 => i32::from(u - 0x3A) + 0x70,
            u @ 0x59..=0x61 => i32::from(u - 0x58) + 0x60,
            0x62 => 0x60,
            0x63 => 0x6E,
            0x54 => 0x6F,
            0x55 => 0x6A,
            0x56 => 0x6D,
            0x57 => 0x6B,
            0x2A => 0x08,
            0x2B => 0x09,
            0x28 => 0x0D,
            0x39 => 0x14,
            0x29 => 0x1B,
            0x2C => 0x20,
            0x4B => 0x21,
            0x4E => 0x22,
            0x4D => 0x23,
            0x4A => 0x24,
            0x50 => 0x25,
            0x52 => 0x26,
            0x4F => 0x27,
            0x51 => 0x28,
            0x49 => 0x2D,
            0x4C => 0x2E,
            0xE1 => 0xA0,
            0xE0 => 0xA2,
            0xE2 => 0xA4,
            0xE5 => 0xA1,
            0xE4 => 0xA3,
            0xE6 => 0xA5,
            CONTROL_ANY_SHIFT => 0x10,
            CONTROL_ANY_CTRL => 0x11,
            CONTROL_ANY_ALT => 0x12,
            0x33 => 0xBA,
            0x2E => 0xBB,
            0x36 => 0xBC,
            0x2D => 0xBD,
            0x37 => 0xBE,
            0x38 => 0xBF,
            0x35 => 0xC0,
            0x2F => 0xDB,
            0x31 => 0xDC,
            0x30 => 0xDD,
            0x34 => 0xDE,
            _ => return None,
        }),
        _ => None,
    }
}

// ── the SHARED HELD-STATE REGISTRY ──────────────────────────────────────────────────────────────
//
// The device-aware analogue of `GetAsyncKeyState`: which controls are down RIGHT NOW, with their
// source device. Fed by the Raw-Input pump at decode time (keyboard / mouse / HID branches) and by
// `inject_event` (macro keys), so it sees every edge the spine sees — including keystrokes a
// low-level hook swallows (Raw Input is delivered regardless; see `intercept`). Keyed by device
// PATH, not pid, because one physical device (the Naga: keyboard interface + mouse interface,
// same pid) sends independent snapshots per interface — pid-keying would let a mouse click
// clobber a held side-plate key. Consumers poll [`control_held`]; the same shared-stateless-state
// model as `capture::set_macro_held` (each consumer keeps its own prev[] and edge-detects).
type HeldControls = Vec<(String, Option<crate::registry::CanonicalPid>, Vec<(u16, u16)>)>;
static HELD: std::sync::Mutex<HeldControls> = std::sync::Mutex::new(Vec::new());

// Passive observers of the resident pump's already-decoded control stream. Unlike `INJECT`, this
// is NOT another input source and owns no Win32 registration: it is a tap on `note_held`, the one
// seam every native keyboard/mouse/HID edge and injected vendor edge already crosses. The GUI's
// press-to-bind capture subscribes here so it never creates a second Raw-Input window and therefore
// can never steal registration from the resident dispatcher.
static CONTROL_OBSERVERS: std::sync::Mutex<
    Vec<(u64, std::sync::mpsc::Sender<ControlEvent>)>,
> = std::sync::Mutex::new(Vec::new());
static CONTROL_OBSERVER_GEN: std::sync::atomic::AtomicU64 =
    std::sync::atomic::AtomicU64::new(0);

/// A passive subscription to decoded control snapshots from the resident input pump.
///
/// Dropping it unregisters the sink. It never registers Raw Input, installs a hook, or changes
/// dispatch; it only observes the same normalized `(page, usage, pid)` snapshots the held-state
/// registry receives.
pub struct ControlObserver {
    id: u64,
    rx: std::sync::mpsc::Receiver<ControlEvent>,
}

impl ControlObserver {
    /// Wait for the next decoded snapshot, bounded so callers can poll cancellation/timeout state.
    pub fn recv_timeout(
        &self,
        timeout: std::time::Duration,
    ) -> Result<ControlEvent, std::sync::mpsc::RecvTimeoutError> {
        self.rx.recv_timeout(timeout)
    }
}

impl Drop for ControlObserver {
    fn drop(&mut self) {
        CONTROL_OBSERVERS
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .retain(|(id, _)| *id != self.id);
    }
}

/// Observe decoded control snapshots without competing for the process's singleton Raw-Input
/// registration. Intended for transient GUI capture while the resident listener remains owner.
pub fn observe_controls() -> ControlObserver {
    let (tx, rx) = std::sync::mpsc::channel();
    let id = CONTROL_OBSERVER_GEN.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
    CONTROL_OBSERVERS
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .push((id, tx));
    ControlObserver { id, rx }
}

fn publish_control_observation(
    pid: Option<crate::registry::CanonicalPid>,
    stream: Stream,
    hits: &[(u16, u16)],
) {
    let ev = ControlEvent {
        pid,
        stream,
        hits: hits.to_vec(),
        raw: Vec::new(),
    };
    CONTROL_OBSERVERS
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .retain(|(_, tx)| tx.send(ev.clone()).is_ok());
}

/// Does this stream carry KEY contacts, as opposed to buttons and axes?
///
/// Three streams do, and the test used to name two of them: `Keyboard` and `RawInput` — the two Windows
/// ones. Linux input arrives as `Stream::Evdev(_)`, which the test excluded, so a keyboard read through
/// evdev published no key edges at all. The shipped `wildlife` pattern (a screen-edge trail driven by key
/// contacts) therefore never received an event on Linux, and its fallback — which engages when no
/// registry is live — never engaged either, because the pump registers a registry. A dead animation with
/// no visible cause.
///
/// The payload is already filtered to the key page inside the reader, so admitting the evdev stream here
/// cannot inject axes.
#[must_use]
fn stream_carries_keys(stream: Stream) -> bool {
    matches!(stream, Stream::Keyboard | Stream::RawInput | Stream::Evdev(_))
}

/// Record one input source's full current down-set (the same snapshot shape [`HoldEdges`] diffs).
/// An empty set removes the entry, so the list stays bounded by "devices with something held".
pub(crate) fn note_held(
    source: &str,
    pid: Option<crate::registry::CanonicalPid>,
    stream: Stream,
    hits: &[(u16, u16)],
) {
    let mut set = hits.to_vec();
    normalize_hits(&mut set);
    let mut g = HELD.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
    if stream_carries_keys(stream) {
        let prior = g.iter().find(|(s, _, _)| s == source).map(|(_, prior_pid, prior_hits)| (*prior_pid, prior_hits.clone()));
        for (edge_pid, page, usage, down) in held_key_edges(prior, pid, &set) {
            crate::capture::observe_key_edge(edge_pid, page, usage, down);
        }
    }
    let mut changed = false;
    match g.iter_mut().position(|(s, _, _)| s == source) {
        Some(i) if set.is_empty() => {
            g.swap_remove(i);
            changed = true;
        }
        _ if set.is_empty() => {}
        pos => {
            match pos {
                Some(i) => {
                    if g[i].1 != pid || g[i].2 != set {
                        g[i].1 = pid;
                        g[i].2 = set.clone();
                        changed = true;
                    }
                }
                None => {
                    g.push((source.to_string(), pid, set.clone()));
                    changed = true;
                }
            }
        }
    }
    drop(g);
    // Publish the new held snapshot before waking capture workers. The event is an auto-reset
    // notification, so waking first could let a worker consume it, read the old state, and sleep
    // until its reconciliation timeout with no second wake coming.
    if changed {
        crate::capture::note_key_transition();
    }
    publish_control_observation(pid, stream, &set);
}

type HeldObservationPrior = Option<(Option<crate::registry::CanonicalPid>, Vec<(u16, u16)>)>;
type HeldObservationEdge = (Option<crate::registry::CanonicalPid>, u16, u16, bool);

fn held_key_edges(
    prior: HeldObservationPrior,
    pid: Option<crate::registry::CanonicalPid>,
    hits: &[(u16, u16)],
) -> Vec<HeldObservationEdge> {
    let old_pid = prior.as_ref().and_then(|(old_pid, _)| *old_pid);
    let same_device = old_pid == pid;
    let old = prior.as_ref().map_or_else(Vec::new, |(_, previous)| {
        if same_device { previous.iter().copied().filter(|(page, _)| *page == 0x07).collect() } else { Vec::new() }
    });
    let new: Vec<_> = hits.iter().copied().filter(|(page, _)| *page == 0x07).collect();
    let mut edges = Vec::new();
    if let Some((previous_pid, previous)) = prior {
        for &(page, usage) in previous.iter().filter(|(page, _)| *page == 0x07) {
            if !same_device || !new.contains(&(page, usage)) {
                edges.push((previous_pid, page, usage, false));
            }
        }
    }
    for &(page, usage) in &new {
        if !old.contains(&(page, usage)) { edges.push((pid, page, usage, true)); }
    }
    edges
}

#[cfg(test)]
mod held_observation_tests {
    use super::held_key_edges;

    #[test]
    fn held_set_differences_emit_only_keyboard_downs_releases_and_device_replacements() {
        let pid_a = Some(crate::registry::CanonicalPid::of(0x7A71));
        let pid_b = Some(crate::registry::CanonicalPid::of(0x7A72));
        let first = held_key_edges(None, pid_a, &[(0x07, 0x04), (0x09, 1)]);
        assert_eq!(first, [(pid_a, 0x07, 0x04, true)]);
        assert!(held_key_edges(Some((pid_a, vec![(0x07, 0x04)])), pid_a, &[(0x07, 0x04)]).is_empty());
        assert_eq!(held_key_edges(Some((pid_a, vec![(0x07, 0x04)])), pid_a, &[]), [(pid_a, 0x07, 0x04, false)]);
        assert_eq!(held_key_edges(Some((pid_a, vec![(0x07, 0x04)])), pid_b, &[(0x07, 0x05)]), [(pid_a, 0x07, 0x04, false), (pid_b, 0x07, 0x05, true)]);
    }
}

/// The canonical source identity for a device path — the one transformation between "the pid this
/// event physically arrived under" (a link-mode or receiver-sideband pid) and "the device the user
/// bound". `None` when the path carries no parseable pid (an audio endpoint, a virtual source):
/// that is an honest "no device here", not a zero that would collide with a real one.
///
/// This replaces a hex-STRING round trip (`String -> u16 -> canonicalize -> String`) that every
/// decode site had to remember to call. Returning the typed
/// [`CanonicalPid`](crate::registry::CanonicalPid) means a site that forgets doesn't compile.
#[cfg_attr(not(windows), allow(dead_code))]
pub(crate) fn source_pid(pid_hex: &str) -> Option<crate::registry::CanonicalPid> {
    u16::from_str_radix(pid_hex, 16)
        .ok()
        .map(crate::registry::CanonicalPid::of)
}

/// Is any live Raw-Input pump feeding the registry? Every listen loop registers an inject drain
/// for its whole lifetime, so the sink list doubles as the pump-liveness signal — no extra
/// bookkeeping. When this is false (CLI one-shots, tests), [`control_held`] returns `None` and
/// callers degrade to their legacy VK poll.
pub fn held_registry_live() -> bool {
    !INJECT.lock().unwrap_or_else(std::sync::PoisonError::into_inner).is_empty()
}

/// Request any surviving Raw Input pump to re-register its device classes and wake up.
/// Used when a standalone Raw Input listener tears down. Windows-only by construction:
/// its only caller is the Raw Input HWND guard.
#[cfg(windows)]
pub(crate) fn rearm_raw_input() {
    win::rearm_and_wake();
}

/// A single Raw-Input mouse packet forwarded from the resident listener so auxiliary consumers
/// (`glyph` stroke capture) never register a competing `(0x01, 0x02)` Raw Input target.
#[cfg(windows)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct RawMouseSample {
    pub dx: i32,
    pub dy: i32,
    pub button_flags: u16,
    pub button_data: u16,
    pub time_ms: u32,
}

#[cfg(windows)]
const RAW_MOUSE_QUEUE_CAP: usize = 4096;

#[cfg(windows)]
type RawMouseQueue = std::sync::Arc<std::sync::Mutex<std::collections::VecDeque<RawMouseSample>>>;

#[cfg(windows)]
static RAW_MOUSE_PRODUCERS: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
#[cfg(windows)]
static RAW_MOUSE_TAP_ACTIVE: std::sync::atomic::AtomicBool =
    std::sync::atomic::AtomicBool::new(false);
#[cfg(windows)]
static RAW_MOUSE_SUB_GEN: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);
#[cfg(windows)]
static RAW_MOUSE_SUBS: std::sync::Mutex<Vec<(u64, RawMouseQueue, isize)>> =
    std::sync::Mutex::new(Vec::new());

/// Active tap receiving `RIM_TYPEMOUSE` samples from [`win::listen`] without stealing the
/// process-wide `(0x01, 0x02)` Raw Input registration.
#[cfg(windows)]
pub(crate) struct RawMouseSubscription {
    id: u64,
    queue: RawMouseQueue,
    wake: isize,
}

#[cfg(windows)]
impl RawMouseSubscription {
    #[must_use]
    pub fn wake_handle(&self) -> Option<windows_sys::Win32::Foundation::HANDLE> {
        (self.wake != 0).then_some(self.wake as windows_sys::Win32::Foundation::HANDLE)
    }

    /// Drain up to `limit` queued samples into `out`, returning whether more samples remain.
    pub fn drain_into(&self, limit: usize, out: &mut Vec<RawMouseSample>) -> bool {
        let mut q = self.queue.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        let take = q.len().min(limit);
        out.extend(q.drain(..take));
        !q.is_empty()
    }
}

#[cfg(windows)]
impl Drop for RawMouseSubscription {
    fn drop(&mut self) {
        let mut subs = RAW_MOUSE_SUBS
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        subs.retain(|(id, _, _)| *id != self.id);
        RAW_MOUSE_TAP_ACTIVE.store(!subs.is_empty(), std::sync::atomic::Ordering::Release);
        drop(subs);
        close_wake_event(self.wake);
    }
}

#[cfg(windows)]
#[must_use]
pub(crate) fn subscribe_raw_mouse() -> RawMouseSubscription {
    let id = RAW_MOUSE_SUB_GEN.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
    let queue = std::sync::Arc::new(std::sync::Mutex::new(
        std::collections::VecDeque::with_capacity(64),
    ));
    let wake = create_wake_event();
    let mut subs = RAW_MOUSE_SUBS
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    subs.push((id, queue.clone(), wake));
    RAW_MOUSE_TAP_ACTIVE.store(true, std::sync::atomic::Ordering::Release);
    RawMouseSubscription { id, queue, wake }
}

#[cfg(windows)]
#[inline]
fn raw_mouse_tap_active() -> bool {
    RAW_MOUSE_TAP_ACTIVE.load(std::sync::atomic::Ordering::Acquire)
}

#[cfg(windows)]
pub(crate) fn raw_mouse_resident_live() -> bool {
    RAW_MOUSE_PRODUCERS.load(std::sync::atomic::Ordering::Acquire) > 0 && held_registry_live()
}

#[cfg(windows)]
fn wake_raw_mouse_subs() {
    let subs = RAW_MOUSE_SUBS
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    for (_, _, wake) in subs.iter() {
        if *wake != 0 {
            // SAFETY: `wake` is owned by its live `RawMouseSubscription` under `RAW_MOUSE_SUBS`.
            unsafe {
                windows_sys::Win32::System::Threading::SetEvent(
                    *wake as windows_sys::Win32::Foundation::HANDLE,
                );
            }
        }
    }
}

/// Queue insertion preserving net `(dx, dy)` displacement and button/wheel edges at capacity.
#[cfg(windows)]
pub(crate) fn push_raw_mouse_sample(
    q: &mut std::collections::VecDeque<RawMouseSample>,
    sample: RawMouseSample,
    cap: usize,
) {
    if cap == 0 {
        return;
    }
    if q.len() < cap {
        q.push_back(sample);
        return;
    }
    if sample.button_flags == 0 {
        if let Some(back) = q.back_mut() {
            back.dx = back.dx.saturating_add(sample.dx);
            back.dy = back.dy.saturating_add(sample.dy);
            if back.button_flags == 0 {
                back.time_ms = sample.time_ms;
            }
            return;
        }
    }
    // Preserve flagged button/wheel events: fold an existing pure-motion sample into an adjacent slot.
    if let Some(pos) = q.iter().position(|s| s.button_flags == 0) {
        if let Some(removed) = q.remove(pos) {
            let target_idx = if pos < q.len() { Some(pos) } else { pos.checked_sub(1) };
            if let Some(dst) = target_idx.and_then(|i| q.get_mut(i)) {
                dst.dx = dst.dx.saturating_add(removed.dx);
                dst.dy = dst.dy.saturating_add(removed.dy);
            }
        }
        q.push_back(sample);
        return;
    }
    // All queued entries carry flags: try coalescing consecutive pure-wheel samples first.
    if sample.button_flags == 0x0400 {
        if let Some(back) = q.back_mut() {
            if back.button_flags == 0x0400 {
                back.dx = back.dx.saturating_add(sample.dx);
                back.dy = back.dy.saturating_add(sample.dy);
                let sum = i32::from(back.button_data as i16)
                    .saturating_add(i32::from(sample.button_data as i16))
                    .clamp(i32::from(i16::MIN), i32::from(i16::MAX));
                back.button_data = (sum as i16) as u16;
                back.time_ms = sample.time_ms;
                return;
            }
        }
    }
    if let Some(evicted) = q.pop_front() {
        if let Some(front) = q.front_mut() {
            front.dx = front.dx.saturating_add(evicted.dx);
            front.dy = front.dy.saturating_add(evicted.dy);
        }
    }
    q.push_back(sample);
}

#[cfg(windows)]
fn publish_raw_mouse(sample: RawMouseSample) {
    let subs = RAW_MOUSE_SUBS
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    for (_, queue, wake) in subs.iter() {
        {
            let mut q = queue.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
            push_raw_mouse_sample(&mut q, sample, RAW_MOUSE_QUEUE_CAP);
        }
        if *wake != 0 {
            // SAFETY: `wake` is owned by its live `RawMouseSubscription` under `RAW_MOUSE_SUBS`.
            unsafe {
                windows_sys::Win32::System::Threading::SetEvent(
                    *wake as windows_sys::Win32::Foundation::HANDLE,
                );
            }
        }
    }
}

/// Whether `(page, usage)` is currently held — device-aware. The reserved generic modifier
/// identities match either left or right; other usages match exactly. `pid = Some(p)` counts only
/// presses from device `p`; `None` counts any source. Returns `None` when no pump is alive to feed
/// the registry (caller falls back).
pub fn control_held(
    page: u16,
    usage: u16,
    pid: Option<crate::registry::CanonicalPid>,
) -> Option<bool> {
    if !held_registry_live() {
        return None;
    }
    // Both sides are already canonical by construction — no normalize-the-query step to forget.
    let g = HELD.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
    Some(g.iter().any(|(_, src_pid, set)| {
        (pid.is_none() || pid == *src_pid)
            && set
                .iter()
                .any(|&(held_page, held)| usage_matches(page, usage, held_page, held))
    }))
}

fn usage_matches(page: u16, query: u16, held_page: u16, held: u16) -> bool {
    if page != held_page {
        return false;
    }
    match (page, query) {
        (0x07, CONTROL_ANY_SHIFT) => matches!(held, 0xE1 | 0xE5),
        (0x07, CONTROL_ANY_CTRL) => matches!(held, 0xE0 | 0xE4),
        (0x07, CONTROL_ANY_ALT) => matches!(held, 0xE2 | 0xE6),
        _ => query == held,
    }
}

#[cfg(test)]
mod control_ref_tests {
    use super::*;

    #[test]
    fn legacy_vk_and_table_forms_both_deserialize() {
        // legacy `trigger = 6` (XBUTTON2) — the pre-ControlRef cast.toml form.
        #[derive(serde::Deserialize)]
        struct Doc {
            trigger: ControlRef,
        }
        let legacy: Doc = toml::from_str("trigger = 6").unwrap();
        assert_eq!(
            legacy.trigger,
            ControlRef { page: 0x09, usage: 5, pid: None }
        );
        // modern table form, pid-scoped (a Naga side-plate '1').
        let modern: Doc =
            toml::from_str("trigger = { page = 7, usage = 30, pid = 168 }").unwrap();
        assert_eq!(
            modern.trigger,
            ControlRef {
                page: 0x07,
                usage: 0x1E,
                pid: Some(crate::registry::CanonicalPid::of(0x00a8)),
            }
        );
        // serialize → reparse roundtrip (always the table form on the way out).
        let out = toml::to_string(&modern.trigger).unwrap();
        let back: ControlRef = toml::from_str(&out).unwrap();
        assert_eq!(back, modern.trigger);
    }

    #[test]
    fn vk_control_mapping_roundtrips_for_every_mapped_vk() {
        for vk in 1..256 {
            if let Some((page, usage)) = vk_to_control(vk) {
                let back = control_to_vk(page, usage).expect("mapped VK must map back");
                assert_eq!(back, vk, "vk 0x{vk:02X} roundtrip");
            }
        }
    }

    #[test]
    fn generic_modifier_controls_match_either_side_and_keep_stable_identity() {
        for (vk, usage, left, right, name) in [
            (0x10, CONTROL_ANY_SHIFT, 0xE1, 0xE5, "Shift (either side)"),
            (0x11, CONTROL_ANY_CTRL, 0xE0, 0xE4, "Ctrl (either side)"),
            (0x12, CONTROL_ANY_ALT, 0xE2, 0xE6, "Alt (either side)"),
        ] {
            let control = ControlRef::from_vk(vk);
            assert_eq!((control.page, control.usage), (0x07, usage));
            assert_eq!(control_to_vk(control.page, control.usage), Some(vk));
            assert_eq!(control.label(), name);
            assert!(usage_matches(0x07, usage, 0x07, left));
            assert!(usage_matches(0x07, usage, 0x07, right));
            assert!(!usage_matches(0x07, usage, 0x07, 0x04));
            assert!(!usage_matches(0x07, usage, 0x09, left));

            let serialized = toml::to_string(&control).unwrap();
            let restored: ControlRef = toml::from_str(&serialized).unwrap();
            assert_eq!(restored, control, "identity survives config round-trip");
        }
    }

    #[test]
    fn sided_modifier_controls_keep_sided_fallbacks() {
        for (vk, usage) in [(0xA0, 0xE1), (0xA1, 0xE5), (0xA2, 0xE0), (0xA3, 0xE4), (0xA4, 0xE2), (0xA5, 0xE6)] {
            let control = ControlRef::from_vk(vk);
            assert_eq!((control.page, control.usage), (0x07, usage));
            assert_eq!(control.vk_hint(), Some(vk));
        }
    }

    #[test]
    fn deferred_stream_and_raw_input_share_one_device_identity() {
        // A deferred-button/macro event and a normal button press from the SAME device must
        // produce the same pid in their triggers. This used to require unpacking a synthetic
        // `0xF000 | pid` bucket; now the stream is its own field, so identity arrives whole.
        let naga = crate::registry::CanonicalPid::of(0x00A7);
        let ev = ControlEvent {
            pid: Some(naga),
            stream: Stream::Deferred(0),
            hits: vec![(RAZER_MACRO_PAGE, 0x22)],
            raw: Vec::new(),
        };
        assert_eq!(
            event_trigger(&ev),
            Some(Trigger::Input { page: RAZER_MACRO_PAGE, usage: 0x22, pid: Some(naga) })
        );
        let ev2 = ControlEvent {
            pid: Some(crate::registry::CanonicalPid::of(0x0221)),
            stream: Stream::RawInput,
            hits: vec![(0x07, 0x1E)],
            raw: Vec::new(),
        };
        assert_eq!(
            event_trigger(&ev2),
            Some(Trigger::Input {
                page: 0x07,
                usage: 0x1E,
                pid: Some(crate::registry::CanonicalPid::of(0x0221)),
            })
        );
    }

    /// THE REGRESSION THE OLD BUCKET SCHEME COULD NOT SURVIVE. `0xF000 | (pid & 0x0FFF)` truncated
    /// silently for any pid >= 0x1000, so two different devices whose low 12 bits matched collapsed
    /// onto ONE bucket — a press on one read as a press on the other, in the held registry and in
    /// every pid-scoped bind. Only a `debug_assert` stood in the way, and that is compiled out of
    /// release builds. With the stream split out of the identity there is no mask left to alias.
    #[test]
    fn devices_sharing_low_12_bits_never_alias() {
        let a = crate::registry::CanonicalPid::of(0x00A7);
        let b = crate::registry::CanonicalPid::of(0x10A7); // same low 12 bits as `a`
        assert_ne!(a, b, "a 16-bit identity must keep all 16 bits");

        let mut edges = HoldEdges::new();
        let press = |pid, stream| ControlEvent {
            pid: Some(pid),
            stream,
            hits: vec![(0x09, 4)],
            raw: Vec::new(),
        };
        assert_eq!(edges.edges(&press(a, Stream::RawInput)).len(), 1, "a presses");
        // If `b` aliased onto `a`'s bucket this would be diffed as "already down" and yield
        // nothing. It must be its own down edge.
        assert_eq!(edges.edges(&press(b, Stream::RawInput)).len(), 1, "b is a separate device");
        // Same device, other stream: also its own bucket, so the grid and the normal buttons
        // cannot read as releases of each other.
        assert_eq!(edges.edges(&press(a, Stream::Deferred(0))).len(), 1, "streams are separate");
    }

    #[test]
    fn deferred_aggregator_keeps_units_independent_and_releases_on_last_pipe() {
        let mut agg = DeferredAggregator::new();
        let pid = crate::registry::CanonicalPid::of(0x00A8);
        let merged = agg.update("path-a1", 1, pid, vec![(RAZER_MACRO_PAGE, 0x20)]);
        assert_eq!(merged, vec![(RAZER_MACRO_PAGE, 0x20)]);
        let merged = agg.update("path-a2", 1, pid, vec![(RAZER_MACRO_PAGE, 0x52)]);
        assert_eq!(merged, vec![(RAZER_MACRO_PAGE, 0x20), (RAZER_MACRO_PAGE, 0x52)]);
        // Same-model twin unit must remain completely separate.
        let b = agg.update("path-b1", 2, pid, vec![(RAZER_MACRO_PAGE, 0x21)]);
        assert_eq!(b, vec![(RAZER_MACRO_PAGE, 0x21)]);

        // Removing path-a1 keeps path-a2's held button live; removing path-a2 releases unit 1 only.
        assert_eq!(agg.release("path-a1"), Some((1, pid, vec![(RAZER_MACRO_PAGE, 0x52)])));
        assert_eq!(agg.release("path-a2"), Some((1, pid, vec![])));
        assert_eq!(agg.release("path-b1"), Some((2, pid, vec![])));
    }

    #[cfg(windows)]
    #[test]
    fn raw_mouse_overflow_coalesces_motion_and_preserves_button_edges() {
        use std::collections::VecDeque;
        let mut q = VecDeque::new();
        for t in 1..=5u32 {
            push_raw_mouse_sample(
                &mut q,
                RawMouseSample { dx: 10, dy: -5, button_flags: 0, button_data: 0, time_ms: t },
                4,
            );
        }
        assert_eq!(q.len(), 4);
        assert_eq!(q.iter().map(|s| s.dx).sum::<i32>(), 50);
        assert_eq!(q.iter().map(|s| s.dy).sum::<i32>(), -25);

        push_raw_mouse_sample(
            &mut q,
            RawMouseSample { dx: 3, dy: 4, button_flags: 0x0008, button_data: 0, time_ms: 6 },
            4,
        );
        assert_eq!(q.len(), 4);
        assert_eq!(q.iter().map(|s| s.dx).sum::<i32>(), 53);
        assert_eq!(q.iter().map(|s| s.dy).sum::<i32>(), -21);
        assert!(q.iter().any(|s| s.button_flags == 0x0008));
    }

    #[test]
    fn passive_observer_receives_the_normalized_held_stream() {
        let observer = observe_controls();
        let pid = crate::registry::CanonicalPid::of(0xEFFE);
        note_held("observer-regression", Some(pid), Stream::RawInput, &[(0x09, 5), (0x07, 0x1E)]);

        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(1);
        let ev = loop {
            let left = deadline.saturating_duration_since(std::time::Instant::now());
            let ev = observer.recv_timeout(left).expect("held update reaches passive capture tap");
            if ev.pid_hex() == "effe" {
                break ev;
            }
        };
        assert_eq!(ev.hits, vec![(0x07, 0x1E), (0x09, 5)]);
        assert!(ev.raw.is_empty(), "the passive tap carries semantic state only");

        note_held("observer-regression", Some(pid), Stream::RawInput, &[]);
    }

    #[test]
    fn held_registry_is_device_aware_and_snapshot_replacing() {
        // No live pump in tests → the public query reports "no registry"; drive the internals.
        assert_eq!(control_held(0x07, 0x1E, None), None);
        let generation = crate::capture::key_transition_generation();
        note_held("test:naga-kbd", Some(crate::registry::CanonicalPid::of(0xa8)), Stream::RawInput, &[(0x07, 0x1E)]);
        assert!(
            crate::capture::key_transition_generation() > generation,
            "the held snapshot must publish before its transition notification returns"
        );
        note_held("test:kbd", Some(crate::registry::CanonicalPid::of(0x221)), Stream::RawInput, &[(0x07, 0x1E)]);
        {
            let g = HELD.lock().unwrap();
            let hit = |pid: Option<crate::registry::CanonicalPid>| {
                g.iter().any(|(_, p, set)| {
                    (pid.is_none() || pid == *p) && set.binary_search(&(0x07, 0x1E)).is_ok()
                })
            };
            assert!(hit(Some(crate::registry::CanonicalPid::of(0xa8)))
                && hit(Some(crate::registry::CanonicalPid::of(0x221)))
                && hit(None));
            assert!(
                !g.iter().any(|(_, p, _)| *p == Some(crate::registry::CanonicalPid::of(0x99))),
                "unknown pid holds nothing"
            );
        }
        // a mouse-interface snapshot from the SAME device must not clobber the keyboard
        // interface's held key — entries are per SOURCE, not per pid.
        note_held("test:naga-mouse", Some(crate::registry::CanonicalPid::of(0xa8)), Stream::RawInput, &[(0x09, 1)]);
        {
            let g = HELD.lock().unwrap();
            assert!(
                g.iter().any(|(s, _, set)| s == "test:naga-kbd"
                    && set.binary_search(&(0x07, 0x1E)).is_ok()),
                "side-plate key stays held across a same-pid mouse click"
            );
        }
        // an empty snapshot releases (and drops) the source.
        note_held("test:naga-kbd", Some(crate::registry::CanonicalPid::of(0xa8)), Stream::RawInput, &[]);
        note_held("test:naga-mouse", Some(crate::registry::CanonicalPid::of(0xa8)), Stream::RawInput, &[]);
        note_held("test:kbd", Some(crate::registry::CanonicalPid::of(0x221)), Stream::RawInput, &[]);
        assert!(HELD.lock().unwrap().iter().all(|(s, _, _)| !s.starts_with("test:")));
    }
}

/// Translate a [`Binding`] (control-event -> action, the `bindings.toml` row) into a spine
/// [`Rule`]. The trigger becomes a [`Trigger::Input`] (page/usage, optional pid filter); the
/// stringly-typed action becomes a typed [`Action`]:
///
/// * `mic-gain` -> [`Action::MicGain`] (delta percentage points)
/// * `mic-mute` -> [`Action::MicMute`] (mode on/off/toggle)
/// * `mic-gain-set` -> [`Action::MicGainSet`] (absolute percentage)
/// * `run`          -> [`Action::Run`] (shell command)
pub fn binding_rule(b: &Binding) -> Option<Rule> {
    let pid = b
        .pid
        .as_ref()
        .and_then(|p| u16::from_str_radix(p, 16).ok())
        .map(crate::registry::CanonicalPid::of);
    let trigger = Trigger::Input {
        page: b.page,
        usage: b.usage,
        pid,
    };
    let action = match b.action.as_str() {
        "mic-gain" => Action::MicGain {
            device: b.device.clone(),
            delta_pct: b.delta_pct.unwrap_or(0.0),
        },
        "mic-gain-set" => Action::MicGainSet {
            device: b.device.clone(),
            pct: b.pct.unwrap_or(0.0),
        },
        "mic-mute" => Action::MicMute {
            device: b.device.clone(),
            mode: b.mode.clone().unwrap_or_else(|| "toggle".into()),
        },
        "run" => Action::Run {
            cmd: b.cmd.clone().unwrap_or_default(),
        },
        _ => return None,
    };
    Some(Rule::new(trigger, action))
}

/// The assembled live runtime: the one [`Engine`] every input source dispatches through, plus the
/// bits the daemon needs that aren't expressible as plain `Rule`s.
pub struct Runtime {
    /// The unified dispatcher (base rules + named `HyperShift` layers).
    pub engine: Engine,
    /// The app-aware auto-switch ROUTING TABLE. Deliberately not folded into `engine`: see the
    /// note in [`build_runtime_from`]. Both the dispatcher and the UI lamp resolve a focused app
    /// through [`crate::profile::AppRules::resolve`], so one verdict drives both.
    pub app_rules: crate::profile::AppRules,
    /// The cast hold-trigger control (from `cast.toml`) — the button to watch to capture a
    /// gesture / radial flick and emit a [`Trigger::Gesture`] / [`Trigger::RadialSector`].
    /// A [`ControlRef`] (page/usage/pid), NOT a VK — the same identity namespace as every rule.
    ///
    /// LIVE in the GUI app: its weave watcher (neuron-app `beacon.rs`, the one owner of the cast
    /// trigger) captures the held stroke on a dedicated thread, resolves it through
    /// [`crate::cast::CastConfig::resolve`], and injects the resolved trigger into the live
    /// dispatch Engine. The CLI `run` daemon does NOT capture weaves (its blocking capture would
    /// freeze the Raw-Input pump) — CLI weaving stays on the one-shot `cast run` subcommand.
    pub cast_trigger: ControlRef,
    /// The cast radial sector count (so a dispatcher resolves a flick to the right wedge index).
    pub cast_sectors: usize,
    /// The radial menu name the cast wedges are registered under (matches the rules built here).
    pub cast_menu: String,
    /// Per-input `HyperShift` bookkeeping: which layer(s) each currently-held input activated, keyed
    /// by the activating [`Trigger`]. Lets a release of a SPECIFIC input drop ONLY that input's
    /// layer(s) — instead of the old `release_all()`-on-any-release that dropped every layer the
    /// moment any unrelated button went up.
    held_by: std::collections::HashMap<Trigger, Vec<String>>,
    /// Layers that are momentary whatever the stance ([`crate::engine::FN_LAYER`]), keyed by the
    /// input holding them.
    momentary_by: std::collections::HashMap<Trigger, Vec<String>>,
    /// The layer STANCE (see [`crate::feel::LayerMode`]) — hold / latch / smart / one-shot.
    /// Razer ships hold-only; the stance is Neuron's fix. Set from `feel.toml` by [`build_runtime`].
    layer_mode: crate::feel::LayerMode,
    /// The tap-vs-hold discriminator for the `Smart` stance (from `feel.toml`).
    hold_ms: u64,
    /// Layers currently LATCHED on (by the latch/smart/one-shot stances) — they survive the
    /// trigger's release and drop on the next toggle (or, for one-shots, the next fired trigger).
    latched: std::collections::HashSet<String>,
    /// One-shot-armed layers: released automatically after the next non-layer trigger fires.
    oneshot: std::collections::HashSet<String>,
    /// Down timestamps for the smart stance's tap-vs-momentary decision.
    down_at: std::collections::HashMap<Trigger, std::time::Instant>,
    /// Cached answer to "does the active engine bind anything that needs periodic polling
    /// (`Trigger::MicTap` / `Trigger::AppFocus`)?" — computed ONCE in [`build_runtime_from`] by
    /// scanning the assembled rule set, so the pump-cadence seam's per-tick check
    /// ([`needs_periodic_poll`](Self::needs_periodic_poll)) is O(1) instead of rescanning every
    /// rule on every tick.
    poll_needed: bool,
}

/// The precision DPI a sniper bind with `dpi = 0` drops to (the palette's "0 = default 400").
pub const SNIPER_DEFAULT_DPI: u16 = 400;

impl Runtime {
    /// The number of rules across base + all layers (for the daemon's startup banner).
    pub fn rule_count(&self) -> usize {
        self.engine.rules.len() + self.engine.layers.values().map(Vec::len).sum::<usize>()
    }

    /// Does the active engine bind a `Trigger::MicTap` or `Trigger::AppFocus` anywhere (base or
    /// any `HyperShift` layer)? Cheap — a cached bool from build time (see `poll_needed`'s doc), not
    /// a live scan. The pump-cadence seam uses this to decide whether the live worker still needs
    /// its ~50ms periodic-poll cadence or can idle.
    #[must_use]
    pub fn needs_periodic_poll(&self) -> bool {
        self.poll_needed
    }

    /// Does the active engine bind a [`Trigger::GameLight`] anywhere (base or any layer)? Scans
    /// the rule set, so call it when the runtime is rebuilt, not per tick.
    #[must_use]
    pub fn binds_game_light(&self) -> bool {
        self.engine
            .rules
            .iter()
            .chain(self.engine.layers.values().flatten())
            .any(|r| matches!(r.trigger, Trigger::GameLight { .. }))
    }

    /// Set the layer stance + timing from feel config (see [`crate::feel`]).
    pub fn set_feel(&mut self, feel: &crate::feel::FeelConfig) {
        self.layer_mode = feel.hypershift;
        self.hold_ms = feel.hold_ms;
    }

    /// If this trigger fires a [`crate::action::Action::MomentaryMic`], its `(device, mode)` — so
    /// the daemon's edge loop can do the press on DOWN and the restore on UP (a held action the
    /// stateless dispatch can't express on its own). `None` if no momentary-mic binds this input.
    #[must_use]
    pub fn momentary_mic_for(
        &self,
        trigger: &Trigger,
    ) -> Option<(Option<String>, crate::action::MomentaryMode)> {
        for rule in self.engine.resolve(trigger) {
            if let crate::action::Action::MomentaryMic { device, mode } = &rule.action {
                return Some((device.clone(), *mode));
            }
        }
        None
    }

    /// If this trigger fires a [`crate::action::Action::Sniper`], its precision `dpi` — so the
    /// daemon's edge loop can snapshot+drop the DPI on DOWN and restore it on UP (a held action the
    /// stateless dispatch can't express). `None` if no sniper binds this input. A `dpi` of 0 is the
    /// palette's "default" and drops to [`SNIPER_DEFAULT_DPI`]. Mirrors [`momentary_mic_for`].
    #[must_use]
    pub fn sniper_dpi_for(&self, trigger: &Trigger) -> Option<u16> {
        for rule in self.engine.resolve(trigger) {
            if let crate::action::Action::Sniper { dpi } = &rule.action {
                return Some(if *dpi == 0 { SNIPER_DEFAULT_DPI } else { *dpi });
            }
        }
        None
    }

    /// If this trigger binds a plain [`crate::action::Action::Key`] (an input→key REMAP), its key
    /// string — so the daemon's edge loop can HOLD the output key while the input is held (key down
    /// on DOWN, key up on UP), the way a real key behaves. `None` if no key remap binds this input
    /// (it then dispatches normally as a one-shot). Mirrors [`momentary_mic_for`] — both express a
    /// held action the stateless [`crate::action::Action`] layer (which can only tap) cannot.
    #[must_use]
    pub fn key_remap_for(&self, trigger: &Trigger) -> Option<String> {
        for rule in self.engine.resolve(trigger) {
            if let crate::action::Action::Key { key } = &rule.action {
                return Some(key.clone());
            }
        }
        None
    }

    /// Handle an input DOWN edge for `HyperShift`, in the configured STANCE:
    ///   * `Hold` — the layer lives while the input is held (Razer's behaviour).
    ///   * `Latch` — this press toggles the layer on/off; the up edge is ignored.
    ///   * `Smart` — the layer holds immediately (usable right now); the UP edge decides:
    ///     a tap latches it, a long hold was momentary. One trigger, both muscle memories.
    ///   * `OneShot` — this press arms the layer for exactly the next fired trigger; pressing
    ///     again before firing disarms (activation just to deactivate is free).
    ///
    /// Returns nothing; call [`Engine::resolve`]/`fire` separately to dispatch the input's action.
    pub fn hold_for_input(&mut self, trigger: &Trigger) {
        use crate::feel::LayerMode;
        // Scan ALL layers (held or not) for one whose rule matches this input — `resolve` would
        // only see a layer's rules once it's ALREADY held, so it can't discover the activating
        // input. `layers_activated_by` answers "pressing this input holds which layers?".
        let (momentary, layers): (Vec<String>, Vec<String>) = self
            .engine
            .layers_activated_by(trigger)
            .into_iter()
            .partition(|l| l == crate::engine::FN_LAYER);
        if !momentary.is_empty() {
            for l in &momentary {
                self.engine.hold(l.clone());
            }
            self.momentary_by.insert(trigger.clone(), momentary);
        }
        if layers.is_empty() {
            return;
        }
        match self.layer_mode {
            LayerMode::Hold => {
                for l in &layers {
                    self.engine.hold(l.clone());
                }
                self.held_by.insert(trigger.clone(), layers);
            }
            LayerMode::Latch => {
                for l in &layers {
                    if self.latched.remove(l) {
                        self.oneshot.remove(l);
                        if !self.kept_by_inputs(l) {
                            self.engine.release(l);
                        }
                    } else {
                        self.latched.insert(l.clone());
                        self.engine.hold(l.clone());
                    }
                }
            }
            LayerMode::Smart => {
                // hold NOW (zero latency while pressed); the release classifies tap vs momentary.
                for l in &layers {
                    self.engine.hold(l.clone());
                }
                self.held_by.insert(trigger.clone(), layers);
                self.down_at
                    .insert(trigger.clone(), std::time::Instant::now());
            }
            LayerMode::OneShot => {
                for l in &layers {
                    if self.latched.remove(l) {
                        self.oneshot.remove(l);
                        if !self.kept_by_inputs(l) {
                            self.engine.release(l);
                        }
                    } else {
                        self.latched.insert(l.clone());
                        self.oneshot.insert(l.clone());
                        self.engine.hold(l.clone());
                    }
                }
            }
        }
    }

    /// Handle an input UP edge for `HyperShift`. In the `Hold` stance this releases exactly the
    /// layer(s) this input activated; in `Smart` it classifies the press (tap = latch, long =
    /// momentary end); the latch/one-shot stances ignore up edges entirely.
    pub fn release_for_input(&mut self, trigger: &Trigger) {
        use crate::feel::LayerMode;
        if let Some(layers) = self.momentary_by.remove(trigger) {
            for l in &layers {
                if !self.momentary_by.values().any(|v| v.contains(l)) {
                    self.engine.release(l);
                }
            }
        }
        match self.layer_mode {
            LayerMode::Hold => {
                if let Some(layers) = self.held_by.remove(trigger) {
                    for l in &layers {
                        // Only release a layer once no other still-held input keeps it active.
                        if !self.kept_by_inputs(l) && !self.latched.contains(l) {
                            self.engine.release(l);
                        }
                    }
                }
            }
            LayerMode::Latch | LayerMode::OneShot => { /* the down edge did all the work */ }
            LayerMode::Smart => {
                let dur_ms = self
                    .down_at
                    .remove(trigger)
                    .map_or(u64::MAX, |t| t.elapsed().as_millis() as u64);
                if let Some(layers) = self.held_by.remove(trigger) {
                    for l in &layers {
                        if dur_ms < self.hold_ms {
                            // a TAP: toggle the latch. Already latched -> this tap unlatches.
                            if self.latched.remove(l) {
                                if !self.kept_by_inputs(l) {
                                    self.engine.release(l);
                                }
                            } else {
                                self.latched.insert(l.clone()); // stays held — latched on
                            }
                        } else {
                            // a long HOLD: momentary — ends with the button (unless latched).
                            if !self.latched.contains(l) && !self.kept_by_inputs(l) {
                                self.engine.release(l);
                            }
                        }
                    }
                }
            }
        }
    }

    /// A non-layer trigger fired — one-shot layers are now SPENT and drop. The arming press
    /// itself (a layer trigger) never consumes the shot.
    pub fn note_fired(&mut self, trigger: &Trigger) {
        if self.oneshot.is_empty() {
            return;
        }
        if !self.engine.layers_activated_by(trigger).is_empty() {
            return;
        }
        let spent: Vec<String> = self.oneshot.drain().collect();
        for l in spent {
            self.latched.remove(&l);
            if !self.kept_by_inputs(&l) {
                self.engine.release(&l);
            }
        }
    }

    /// Is `layer` still activated by some physically-held input (the `held_by` map)?
    fn kept_by_inputs(&self, layer: &str) -> bool {
        self.held_by.values().any(|v| v.iter().any(|x| x == layer))
    }

    /// Reconcile a SOFTWARE latch on a named layer (the tray/hotkey "`HyperShift` ON" toggle, as
    /// opposed to a physically-held input). `on` asserts the layer held; `!on` releases it — but
    /// ONLY if neither a physically-held input nor a stance latch still owns it, so dropping the
    /// tray latch can't yank a layer out from under a finger (or a latched stance). Engine layers
    /// are a SET (re-holding is a no-op), so calling this every tick is cheap and self-healing.
    pub fn latch_layer(&mut self, layer: &str, on: bool) {
        if on {
            self.engine.hold(layer.to_string());
        } else if !self.kept_by_inputs(layer) && !self.latched.contains(layer) {
            self.engine.release(layer);
        }
    }

    /// Release EVERY held layer and clear the per-input + stance bookkeeping — the focus-loss /
    /// pause safety net (not the normal release path, which is [`release_for_input`]). Use when the
    /// daemon can no longer trust its down-set (window focus lost, loop paused) so a layer can't
    /// get stuck.
    pub fn release_all_layers(&mut self) {
        self.engine.release_all();
        self.held_by.clear();
        self.momentary_by.clear();
        self.latched.clear();
        self.oneshot.clear();
        self.down_at.clear();
    }
}

/// The radial menu name the cast wedges register under in the spine. One name so the daemon's
/// fired [`Trigger::RadialSector`] matches the rules [`build_engine`] created.
pub const CAST_MENU: &str = "comms";

/// Build the unified [`Engine`] from every on-disk config source the run-daemon honours. This is
/// the heart of live-wiring the spine: instead of three dispatchers, one.
///
/// Sources folded in (all backward compatible — formats unchanged):
/// 1. **`bindings.toml`** device-control remaps -> [`Trigger::Input`] rules.
/// 2. **`cast.toml`** radial wedges -> [`Trigger::RadialSector`] rules (one per bound sector) and
///    glyph spells -> [`Trigger::Gesture`] rules.
/// 3. **`profiles/*.rules.toml`** sidecars (the migration importer's spine output, and any future
///    GUI-authored rules) -> their `Rule`s verbatim, *including* `HyperShift` `layer` tags, so an
///    imported held-layer bind dispatches as a real layer.
/// 4. **`apps.toml`** app-switch rules -> [`Trigger::AppFocus`] -> [`Action::ProfileSwitch`] rules,
///    so focus-driven profile switching is the same spine primitive (a daemon intent).
///
/// Returns a [`Runtime`] (the engine + the leftovers the daemon needs). Pure aside from reading the
/// config files; safe to call at daemon startup.
#[must_use]
pub fn build_runtime() -> Runtime {
    let bindings = Bindings::load();
    let cast = CastConfig::load();
    // The sidecar scope is keyed off the active-profile cursor, so make sure the cursor is the
    // remembered one before reading sidecars — this function owns that dependency rather than
    // trusting a caller to have restored it first (see `profile::restore_active_once`).
    let _ = crate::profile::restore_active_once();
    let app_rules = AppRules::load();
    let mut rt = build_runtime_from(&bindings, &cast, &app_rules, &load_rule_sidecars());
    {
        let reg = crate::registry::shared();
        let mut rules = rt.engine.to_rules();
        let mut defaults = plate_default_rules(&reg.devices, &rules);
        defaults.extend(driver_mode_key_rules(&reg, &rules));
        if !defaults.is_empty() {
            rules.extend(defaults);
            rt.engine = Engine::from_rules(rules);
        }
    }
    // the layer stance + timing windows come from feel.toml (defaults when absent).
    rt.set_feel(&crate::feel::FeelConfig::load());
    rt
}

/// The binds each device's plates come with (`side_plate_binds`), as plate-layer rules, minus any
/// button the user has bound on that plate's layer or on the base layer (either would fire too).
#[must_use]
pub fn plate_default_rules(defs: &[crate::registry::DeviceDef], user: &[Rule]) -> Vec<Rule> {
    let mut out = Vec::new();
    for def in defs {
        let Some(first) = def.modes.first() else { continue };
        let pid = Some(crate::registry::CanonicalPid::of(first.product_id));
        for (label, binds) in &def.side_plate_binds {
            let layer = crate::engine::side_plate_layer(label);
            for (usage, spec) in binds {
                let (Some(usage), Ok(action)) = (
                    u16::from_str_radix(usage.trim_start_matches("0x"), 16).ok(),
                    crate::authoring::parse_action(spec),
                ) else {
                    continue;
                };
                let trigger = Trigger::Input { page: 0x07, usage, pid };
                let taken = user.iter().any(|r| {
                    r.trigger == trigger && r.layer.as_deref().is_none_or(|l| l == layer)
                });
                if !taken {
                    out.push(Rule::on_layer(layer.clone(), trigger, action));
                }
            }
        }
    }
    out
}

/// The Fn code a keyboard's report 04 carries while Fn is held.
pub const RAZER_FN_CODE: u16 = 0x01;

/// The media key a keyboard's report 04 code stands for. Mice reuse these codes for their DPI and
/// profile buttons, so this applies to keyboards only.
#[must_use]
pub fn razer_keyboard_media(code: u16) -> Option<crate::action::MediaKind> {
    use crate::action::MediaKind;
    Some(match code {
        0x50 => MediaKind::VolumeDown,
        0x51 => MediaKind::VolumeUp,
        0x52 => MediaKind::VolumeMute,
        0x53 => MediaKind::Next,
        0x54 => MediaKind::Prev,
        0x55 => MediaKind::PlayPause,
        _ => return None,
    })
}

/// What a keyboard in driver mode loses to the host, given back as rules: its media codes as media
/// actions, and its `[fn_binds]` as the [`crate::engine::FN_LAYER`] held by Fn. A trigger the user
/// binds is left to the user; binding Fn itself drops that keyboard's Fn layer.
#[must_use]
pub fn driver_mode_key_rules(reg: &crate::registry::Registry, user: &[Rule]) -> Vec<Rule> {
    use crate::engine::FN_LAYER;
    use crate::registry::CanonicalPid;
    let keyboards = reg.razer_macro_key_pids();
    let mut seen = std::collections::BTreeSet::new();
    let mut out = Vec::new();
    for def in &reg.devices {
        for raw in def.owned_event_pids().filter(|p| keyboards.contains(p)) {
            let canonical = CanonicalPid::of(raw);
            if !seen.insert(canonical) {
                continue;
            }
            let pid = Some(canonical);
            let bound = |t: &Trigger| user.iter().any(|r| &r.trigger == t);
            for code in 0x50..=0x55 {
                let trigger = Trigger::Input { page: RAZER_MACRO_PAGE, usage: code, pid };
                if let (Some(key), false) = (razer_keyboard_media(code), bound(&trigger)) {
                    out.push(Rule::new(trigger, Action::Media { key }));
                }
            }
            let fn_key = Trigger::Input { page: RAZER_MACRO_PAGE, usage: RAZER_FN_CODE, pid };
            if def.fn_binds.is_empty() || bound(&fn_key) {
                continue;
            }
            out.push(Rule::on_layer(FN_LAYER, fn_key, Action::Noop));
            for (usage, spec) in &def.fn_binds {
                let (Some(usage), Ok(action)) = (
                    u16::from_str_radix(usage.trim_start_matches("0x"), 16).ok(),
                    crate::authoring::parse_action(spec),
                ) else {
                    continue;
                };
                let trigger = Trigger::Input { page: 0x07, usage, pid };
                let taken = user.iter().any(|r| r.trigger == trigger && r.layer.as_deref() == Some(FN_LAYER));
                if !taken && action != Action::Noop {
                    out.push(Rule::on_layer(FN_LAYER, trigger, action));
                }
            }
        }
    }
    out
}

/// Testable core of [`build_runtime`]: assemble the [`Runtime`] from already-loaded configs. Keeps
/// the file IO ([`build_runtime`]) separate from the pure rule-folding so the mapping is unit-
/// testable without touching disk.
#[must_use]
pub fn build_runtime_from(
    bindings: &Bindings,
    cast: &CastConfig,
    app_rules: &AppRules,
    sidecar_rules: &[Rule],
) -> Runtime {
    let mut rules: Vec<Rule> = Vec::new();
    // 1. device-control bindings -> Input rules.
    for b in &bindings.bindings {
        if let Some(r) = binding_rule(b) {
            rules.push(r);
        }
    }

    // 2. cast radial wedges -> RadialSector rules; glyph spells -> Gesture rules. A `Noop` wedge is
    //    skipped (an unbound wedge contributes no rule), and wedges past the configured sector
    //    count are unreachable (a flick can only resolve 0..sectors) so they contribute none either
    //    — shrinking the wheel keeps the surplus actions on disk but out of the live engine.
    for (i, a) in cast.radial.iter().take(cast.sectors).enumerate() {
        if *a != Action::Noop {
            rules.push(Rule::new(
                Trigger::RadialSector {
                    menu: CAST_MENU.into(),
                    sector: i as u8,
                },
                a.clone(),
            ));
        }
    }
    // 2b. HYPERSHIFT radial wedges (when enabled) -> the SAME RadialSector triggers, but tagged on the
    //     "hypershift" layer, so the EXISTING layer resolution fires them instead of the base wedge
    //     while a HyperShift layer is held. Pure reuse of the layer engine — no new dispatch path, no
    //     new backend; the overlay just renders `active_radial` to match what the engine will fire.
    if cast.hyper_radial_on {
        for (i, a) in cast.hyper_radial.iter().take(cast.sectors).enumerate() {
            if *a != Action::Noop {
                rules.push(Rule::on_layer(
                    "hypershift",
                    Trigger::RadialSector {
                        menu: CAST_MENU.into(),
                        sector: i as u8,
                    },
                    a.clone(),
                ));
            }
        }
    }
    for (name, a) in &cast.gestures {
        if *a != Action::Noop {
            rules.push(Rule::new(
                Trigger::Gesture { name: name.clone() },
                a.clone(),
            ));
        }
    }
    // 2c. cast RHYTHM map -> Cast{taps} rules. Each "N taps then hold" on the cast trigger is a
    //     first-class trigger the engine resolves to its bound action: this is what makes a
    //     rhythm remappable AND lets `inject_trigger(Trigger::Cast{taps})` (from the capture
    //     state machine) fire through the ONE spine instead of a hard-wired instrument route.
    //     taps=0 (the weave's own plain hold) and Noop are skipped — the weave resolves itself.
    for rb in &cast.rhythm_actions {
        if rb.action != Action::Noop && rb.taps != 0 {
            rules.push(Rule::new(Trigger::Cast { taps: rb.taps }, rb.action.clone()));
        }
    }

    // 3. imported / GUI-authored spine sidecars verbatim (HyperShift layer tags preserved).
    rules.extend(sidecar_rules.iter().cloned());

    // 4. app-aware profile switching is NOT folded in as rules. It used to be — one
    //    `AppFocus -> ProfileSwitch` rule per entry — but the executor fires EVERY matching rule,
    //    so two overlapping needles ("chrome" and "rome" both match `chrome.exe`) applied two
    //    profiles back-to-back and the LAST one won, while the lamp lit the first and the docs
    //    promised first-match. apps.toml is a routing TABLE, not a set of independent binds: the
    //    dispatcher resolves it through `AppRules::resolve` (first match, else the `default`
    //    fallback) and the UI lamp reads the same verdict. A hand-authored `AppFocus` rule in a
    //    sidecar still folds in above and still fires — those ARE independent binds.

    // Computed ONCE here (build time), not per-tick — see `Runtime::poll_needed`'s doc.
    // Auto-switch needs the foreground poll even with zero AppFocus RULES now that routing lives
    // outside the engine, so any rule (or a fallback) keeps the poll alive.
    let poll_needed = rules
        .iter()
        .any(|r| matches!(r.trigger, Trigger::MicTap | Trigger::AppFocus { .. }))
        || !app_rules.rules.is_empty()
        || app_rules.default.is_some();

    Runtime {
        app_rules: app_rules.clone(),
        engine: Engine::from_rules(rules),
        cast_trigger: cast.trigger,
        cast_sectors: cast.sectors,
        cast_menu: CAST_MENU.into(),
        held_by: std::collections::HashMap::new(),
        momentary_by: std::collections::HashMap::new(),
        layer_mode: crate::feel::LayerMode::default(),
        hold_ms: crate::feel::FeelConfig::default().hold_ms,
        latched: std::collections::HashSet::new(),
        oneshot: std::collections::HashSet::new(),
        down_at: std::collections::HashMap::new(),
        poll_needed,
    }
}

/// The always-on sidecar: the rules the GUI itself authors. Not owned by any profile, so it is
/// live whatever profile you're on (or none).
pub const GUI_RULES_FILE: &str = "gui.rules.toml";

/// Is this sidecar live right now? `gui.rules.toml` always is; every other `<name>.rules.toml`
/// belongs to the profile of the same name and is live only while that profile is active.
///
/// This is the scoping the rest of the app already assumed and the loader didn't do. Every sidecar
/// used to fold into the spine unconditionally, so importing two Synapse profiles put BOTH bind
/// sets on your keyboard at once, and deleting a profile left its binds firing forever. The import
/// wizard's own status line says "press apply on the profile to make it live" — this makes that
/// true. A profile is one object: settings, lighting, AND binds.
#[must_use]
pub fn sidecar_is_live(file_name: &str, active_profile: &str) -> bool {
    if file_name == GUI_RULES_FILE {
        return true;
    }
    let Some(stem) = file_name.strip_suffix(".rules.toml") else {
        return false;
    };
    // compare on the canonical on-disk key: the sidecar's stem is already sanitized (it was derived
    // from `Profile::path`), and the active name is a display name that may not be.
    !active_profile.is_empty()
        && crate::profile::Profile::file_key(stem) == crate::profile::Profile::file_key(active_profile)
}

/// Load the spine sidecars that are live for `active_profile` (see [`sidecar_is_live`]) into a flat
/// `Vec<Rule>`. Missing dir degrades to an empty list rather than failing the daemon; a sidecar that
/// won't parse is reported through [`take_sidecar_faults`] so a client can say so instead of the
/// user's binds quietly not existing.
#[must_use]
pub fn load_rule_sidecars() -> Vec<Rule> {
    load_rule_sidecars_with(|name| sidecar_is_live(name, &crate::profile::active()))
}

/// The live sidecars minus the ones the bind page lists as its own editable rows: `gui.rules.toml`
/// and the active profile's sidecar.
#[must_use]
pub fn load_provenance_sidecars() -> Vec<Rule> {
    let active = crate::profile::active();
    let own = crate::authoring::BindStore::active_profile()
        .and_then(|s| s.path().file_name().map(|n| n.to_string_lossy().into_owned()));
    load_rule_sidecars_with(move |name| {
        name != GUI_RULES_FILE && own.as_deref() != Some(name) && sidecar_is_live(name, &active)
    })
}

/// Sidecars that failed to parse on the last load, as `(file name, reason)`. A malformed sidecar
/// used to print to stderr and vanish — invisible in the GUI, where "my binds are gone" had no
/// explanation on screen.
static SIDECAR_FAULTS: std::sync::Mutex<Vec<(String, String)>> = std::sync::Mutex::new(Vec::new());

/// Take (and clear) the faults recorded by the last sidecar load.
pub fn take_sidecar_faults() -> Vec<(String, String)> {
    std::mem::take(
        &mut *SIDECAR_FAULTS
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner),
    )
}

fn load_rule_sidecars_with(include: impl Fn(&str) -> bool) -> Vec<Rule> {
    use crate::engine::RuleDoc;
    let mut out = Vec::new();
    let mut faults = Vec::new();
    let _lifecycle = match crate::profile::lock_and_recover() {
        Ok(lock) => lock,
        Err(e) => {
            faults.push(("profiles/".to_string(), format!("profile recovery: {e}")));
            *SIDECAR_FAULTS
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner) = faults;
            return Vec::new();
        }
    };
    // The fault list is published on EVERY path, including the early return below. Returning before
    // the store left the previous load's faults standing, so a fixed sidecar would keep reporting
    // its old error (and a directory that vanished would keep reporting a file that no longer
    // exists). The publish is deferred to one place at the end for exactly that reason.
    match std::fs::read_dir(crate::profile::profiles_dir()) {
        Ok(rd) => {
            for entry in rd.flatten() {
                let path = entry.path();
                let Some(file_name) = path.file_name().and_then(|n| n.to_str()) else {
                    continue;
                };
                if !file_name.ends_with(".rules.toml") || !include(file_name) {
                    continue;
                }
                let first_line = |e: &dyn std::fmt::Display| {
                    e.to_string()
                        .lines()
                        .next()
                        .unwrap_or("unreadable")
                        .trim()
                        .to_string()
                };
                match std::fs::read_to_string(&path) {
                    Ok(s) => match toml::from_str::<RuleDoc>(&s) {
                        Ok(doc) => out.extend(doc.rules),
                        Err(e) => {
                            eprintln!("  (skipping {}: {e})", path.display());
                            faults.push((file_name.to_string(), first_line(&e)));
                        }
                    },
                    // A sidecar that won't OPEN (locked by another process, permissions) is just as
                    // invisible to the user as one that won't parse — same report, not a silent skip.
                    Err(e) => {
                        eprintln!("  (skipping {}: {e})", path.display());
                        faults.push((file_name.to_string(), first_line(&e)));
                    }
                }
            }
        }
        // No profiles dir yet is the normal empty state, not a fault worth reporting.
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
        Err(e) => faults.push(("profiles/".to_string(), e.to_string())),
    }
    *SIDECAR_FAULTS
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner) = faults;
    out
}

#[cfg(test)]
mod spine_tests {
    use super::*;

    #[test]
    fn a_plate_comes_with_its_binds_until_the_user_binds_that_button() {
        let naga: crate::registry::DeviceDef =
            toml::from_str(include_str!("../devices/razer-naga-v2-pro.toml")).unwrap();
        let back = |r: &Rule| r.action == Action::MouseButton { button: crate::action::MouseButtonKind::Back };
        let defaults = plate_default_rules(std::slice::from_ref(&naga), &[]);
        assert_eq!(defaults.len(), 2, "the 2-button plate is back/forward: {defaults:?}");
        assert!(defaults.iter().all(|r| r.layer.as_deref() == Some("plate:2-button")));
        assert!(defaults.iter().any(back));
        let pid = Some(crate::registry::CanonicalPid::of(0x00A7));
        let mine = Rule::on_layer("plate:2-button", Trigger::Input { page: 0x07, usage: 0x2D, pid }, Action::Echo);
        let left = plate_default_rules(std::slice::from_ref(&naga), &[mine]);
        assert_eq!(left.len(), 1, "the user's own bind on that button replaces the default");
        assert!(!left.iter().any(back));
    }
    use crate::action::{Action, Direction};
    use crate::bindings::Binding;
    use crate::cast::CastConfig;
    use crate::engine::Trigger;
    use crate::profile::{AppRule, AppRules};

    #[test]
    fn control_label_names_any_control_legibly() {
        // keyboard keys read by their PHYSICAL name (layout-independent); buttons + media too; and
        // anything unmapped still yields an exact, never-blank id — so a weird controller is legible.
        assert_eq!(control_label(0x07, 0x04), "A");
        assert_eq!(control_label(0x07, 0x68), "F13");
        assert_eq!(control_label(0x07, 0xE0), "Left Ctrl");
        assert_eq!(control_label(0x07, 0x99), "Key 0x99"); // unmapped keyboard usage
        assert_eq!(control_label(0x09, 4), "Button 4");
        assert_eq!(control_label(0x0C, 0xE9), "Volume Up");
        assert_eq!(control_label(0xFF07, 0x42), "Scancode 0x042");
        assert_eq!(control_label(RAZER_MACRO_PAGE, 0x50), "Profile Button");
        assert_eq!(control_label(RAZER_MACRO_PAGE, 0x52), "DPI Button");
        assert_eq!(control_label(RAZER_MACRO_PAGE, 0x57), "Scroll Mode");
        assert_eq!(control_label(0x42, 0x99), "0x42/0x99"); // unknown page → exact hex
    }

    #[test]
    fn razer_deferred_decode_surfaces_dpi_profile_scroll_and_release() {
        assert_eq!(decode_razer_deferred(&[0x05, 0x52]), None);
        assert_eq!(decode_razer_deferred(&[0x04, 0x00]), Some(vec![]));
        assert_eq!(
            decode_razer_deferred(&[0x04, 0x52, 0x20, 0x01, 0x00]),
            Some(vec![
                (RAZER_MACRO_PAGE, 0x01),
                (RAZER_MACRO_PAGE, 0x20),
                (RAZER_MACRO_PAGE, 0x52),
            ])
        );
    }

    #[cfg(windows)]
    #[test]
    fn raw_mouse_tap_queues_wakes_and_clears_active_flag_on_drop() {
        use windows_sys::Win32::Foundation::WAIT_OBJECT_0;
        use windows_sys::Win32::System::Threading::WaitForSingleObject;
        let sub = super::subscribe_raw_mouse();
        assert!(super::raw_mouse_tap_active());
        let sample = super::RawMouseSample {
            dx: 7,
            dy: -4,
            button_flags: 0x0001,
            button_data: 0,
            time_ms: 99,
        };
        super::publish_raw_mouse(sample);
        if let Some(h) = sub.wake_handle() {
            assert_eq!(unsafe { WaitForSingleObject(h, 0) }, WAIT_OBJECT_0);
        }
        let mut drained = Vec::new();
        assert!(!sub.drain_into(16, &mut drained));
        assert_eq!(drained, vec![sample]);
        drop(sub);
        assert!(!super::raw_mouse_tap_active());
    }

    #[cfg(windows)]
    #[test]
    fn usb_and_bluetooth_paths_both_name_their_device() {
        use super::{pid_from_path, vid_from_path};
        let usb = r"\?\HID#VID_24C6&PID_543A&IG_00#7&1&0&0000#{4d1e55b2-f16f-11cf-88cb-001111000030}";
        assert_eq!((vid_from_path(usb).as_str(), pid_from_path(usb).as_str()), ("24c6", "543a"));
        let bt = r"\?\HID#{00001124-0000-1000-8000-00805f9b34fb}_VID&0002057e_PID&2009#9&2&0&0000#{4d1e55b2-f16f-11cf-88cb-001111000030}";
        assert_eq!((vid_from_path(bt).as_str(), pid_from_path(bt).as_str()), ("057e", "2009"));
    }

    #[cfg(windows)]
    #[test]
    fn scancode_maps_physical_keys_layout_independently() {
        use super::win::scancode_to_usage;
        // the scancode is the PHYSICAL key, so these hold on US, AZERTY, or Dvorak alike.
        assert_eq!(scancode_to_usage(0x1E, false), Some(0x04), "A-position key -> usage 0x04");
        assert_eq!(scancode_to_usage(0x3B, false), Some(0x3A), "F1");
        assert_eq!(scancode_to_usage(0x1C, false), Some(0x28), "Enter");
        assert_eq!(scancode_to_usage(0x39, false), Some(0x2C), "Space");
        assert_eq!(scancode_to_usage(0x48, true), Some(0x52), "E0 -> Up arrow");
        assert_eq!(scancode_to_usage(0x1D, true), Some(0xE4), "E0 -> Right Ctrl");
        assert_eq!(scancode_to_usage(0x99, false), None, "unmapped -> raw fallback");
    }

    fn bind(page: u16, usage: u16, action: &str) -> Binding {
        Binding {
            desc: String::new(),
            page,
            usage,
            pid: None,
            action: action.into(),
            device: None,
            delta_pct: None,
            pct: None,
            mode: None,
            cmd: None,
        }
    }

    /// Serializes the tests that touch the process-global INJECT registry (this one asserts INJECT
    /// starts empty; the multi-listener wake test registers listeners) so cargo's parallel runner
    /// can't race them. Poison-tolerant — a panicking test must not wedge the other.
    static INJECT_TEST_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

    #[test]
    fn injected_event_before_any_listener_is_buffered_then_delivered() {
        let _guard = INJECT_TEST_LOCK.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        // The startup race (issue: first macro keypress dropped): the macro-key reader can push an
        // injected control BEFORE the live-dispatch listener registers its drain. The event must be
        // BUFFERED and handed to the first sink that registers — so no first keypress is lost.
        // (No listen loop runs in tests, so INJECT starts empty here, exercising the buffer path.)
        let ev = ControlEvent {
            pid: crate::registry::CanonicalPid::of(0xf042).into(),
            stream: crate::controls::Stream::RawInput,
            hits: vec![(RAZER_MACRO_PAGE, 0x20)],
            raw: vec![0x04, 0x20],
        };
        inject_event(ev.clone()); // arrives with no listener yet → buffered, not dropped
        let (id, rx, _wake) = inject_register(); // a listener arms — it must inherit the buffered edge
        let got = rx
            .try_recv()
            .expect("the pre-registration macro keypress was delivered to the new sink");
        assert_eq!(got.ev.hits, ev.hits, "the buffered keypress survived the race");
        // and once a sink exists, further injects broadcast straight through (no second buffering).
        inject_event(ev);
        assert!(
            rx.try_recv().is_ok(),
            "post-registration events broadcast directly to the live sink"
        );
        inject_unregister(id);
    }

    // The multi-listener root fix: a single shared auto-reset event releases only ONE of several
    // concurrently-blocked pumps (resident dispatch + a transient press-to-bind capture), so the
    // wrong pump could consume the wake and strand the intended one's command/inject until its
    // timeout. This proves each listener owns a DISTINCT wake event and that BOTH `wake_pump` and
    // `inject_event` signal every one. Windows-only — it inspects real Win32 event state.
    #[test]
    #[cfg(windows)]
    fn every_concurrent_listener_is_woken_not_just_one() {
        use windows_sys::Win32::Foundation::{HANDLE, WAIT_OBJECT_0};
        use windows_sys::Win32::System::Threading::WaitForSingleObject;
        // Poll-and-consume the signaled state of an auto-reset event (0 timeout).
        fn signaled(h: isize) -> bool {
            unsafe { WaitForSingleObject(h as HANDLE, 0) == WAIT_OBJECT_0 }
        }
        let _guard = INJECT_TEST_LOCK.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        let (id_a, _rx_a, wake_a) = inject_register();
        let (id_b, rx_b, wake_b) = inject_register();
        assert!(wake_a != 0 && wake_b != 0, "each listener minted its own wake event");
        assert_ne!(wake_a, wake_b, "distinct events, NOT one shared handle");
        // start from a clean (non-signaled) slate
        let _ = signaled(wake_a);
        let _ = signaled(wake_b);
        // the crux: wake_pump signals BOTH, not just whichever the OS would release from a shared event
        wake_pump();
        assert!(signaled(wake_a), "wake_pump signals listener A");
        assert!(signaled(wake_b), "wake_pump signals listener B — every listener, not just one");
        // inject_event (broadcast) must wake both in place AND deliver the edge
        let ev = ControlEvent {
            pid: crate::registry::CanonicalPid::of(0xf042).into(),
            stream: crate::controls::Stream::RawInput,
            hits: vec![(RAZER_MACRO_PAGE, 0x21)],
            raw: vec![0x04, 0x21],
        };
        inject_event(ev);
        assert!(signaled(wake_a) && signaled(wake_b), "inject_event wakes every listener");
        assert!(rx_b.try_recv().is_ok(), "and the injected edge reached the listener");
        inject_unregister(id_a);
        inject_unregister(id_b);
    }

    // A press-to-bind capture spawns its own `listen`, which STEALS the process-wide Raw-Input
    // registration; on teardown the resident dispatch pump must take it back. Raising REARM alone
    // was not enough once the pump started BLOCKING — the flag is only read at the top of the loop,
    // so it sat unseen until `plan_wait`'s timeout, up to IDLE_CADENCE (1000 ms), leaving the
    // dispatcher deaf to every key. A completed bind masked it (`request_reload` wakes the pump
    // anyway); a CANCELLED capture — ESC, the cancel button, the 30 s cap — writes nothing and
    // reloads nothing, so it ate the full second. This pins the wake half of the pair.
    #[test]
    #[cfg(windows)]
    fn a_capture_teardown_wakes_the_surviving_pump_it_stole_from() {
        use windows_sys::Win32::Foundation::{HANDLE, WAIT_OBJECT_0};
        use windows_sys::Win32::System::Threading::WaitForSingleObject;
        fn signaled(h: isize) -> bool {
            unsafe { WaitForSingleObject(h as HANDLE, 0) == WAIT_OBJECT_0 }
        }
        let _guard = INJECT_TEST_LOCK.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        // The resident dispatch pump, blocked in its wait.
        let (id, _rx, wake) = inject_register();
        let _ = signaled(wake); // clean, non-signaled slate

        // A transient capture finishes and runs its teardown notification.
        super::win::rearm_and_wake();

        assert!(
            signaled(wake),
            "listener teardown must WAKE the surviving pump, not just set REARM — an unwoken \
             pump does not re-register until its cadence elapses, which is the up-to-1s deafness \
             users feel as \"rebinding is laggy\""
        );
        inject_unregister(id);
    }

    #[test]
    fn event_trigger_uses_first_hit_and_pid() {
        let ev = ControlEvent {
            pid: crate::registry::CanonicalPid::of(0x0529).into(),
            stream: crate::controls::Stream::RawInput,
            hits: vec![(0x0C, 0xE9)],
            raw: vec![],
        };
        let t = event_trigger(&ev).unwrap();
        assert_eq!(
            t,
            Trigger::Input {
                page: 0x0C,
                usage: 0xE9,
                pid: Some(crate::registry::CanonicalPid::of(0x0529))
            }
        );
        // a release report (no hits) yields no trigger (it drives hold edges, not dispatch).
        let rel = ControlEvent {
            pid: crate::registry::CanonicalPid::of(0x0529).into(),
            stream: crate::controls::Stream::RawInput,
            hits: vec![],
            raw: vec![],
        };
        assert!(event_trigger(&rel).is_none());
    }

    #[test]
    fn hold_edges_diffs_down_and_up() {
        let mut he = HoldEdges::new();
        let ev = |hits: Vec<(u16, u16)>| ControlEvent {
            pid: crate::registry::CanonicalPid::of(0x00a8).into(),
            stream: crate::controls::Stream::RawInput,
            hits,
            raw: vec![],
        };
        // press button A -> one Down edge.
        let e = he.edges(&ev(vec![(0x09, 0x01)]));
        assert_eq!(
            e,
            vec![InputEdge::Down(Trigger::Input {
                page: 0x09,
                usage: 0x01,
                pid: Some(crate::registry::CanonicalPid::of(0x00a8))
            })]
        );
        // now press B while A stays down -> only B is a new Down (A is NOT re-emitted).
        let e = he.edges(&ev(vec![(0x09, 0x01), (0x09, 0x02)]));
        assert_eq!(
            e,
            vec![InputEdge::Down(Trigger::Input {
                page: 0x09,
                usage: 0x02,
                pid: Some(crate::registry::CanonicalPid::of(0x00a8))
            })],
            "a second button held with the first dispatches; the first is not dropped or re-fired"
        );
        // release A only (B still down) -> ONE Up edge for A, nothing for B.
        let e = he.edges(&ev(vec![(0x09, 0x02)]));
        assert_eq!(
            e,
            vec![InputEdge::Up(Trigger::Input {
                page: 0x09,
                usage: 0x01,
                pid: Some(crate::registry::CanonicalPid::of(0x00a8))
            })],
            "releasing one button yields an Up for ONLY that button"
        );
        // empty report -> B's Up edge (all-released), not a blanket release of unrelated state.
        let e = he.edges(&ev(vec![]));
        assert_eq!(
            e,
            vec![InputEdge::Up(Trigger::Input {
                page: 0x09,
                usage: 0x02,
                pid: Some(crate::registry::CanonicalPid::of(0x00a8))
            })]
        );
    }

    #[test]
    fn hold_edges_are_per_device() {
        let mut he = HoldEdges::new();
        let a = ControlEvent {
            pid: crate::registry::CanonicalPid::of(0x00a8).into(),
            stream: crate::controls::Stream::RawInput,
            hits: vec![(0x09, 0x01)],
            raw: vec![],
        };
        let b_empty = ControlEvent {
            pid: crate::registry::CanonicalPid::of(0x0221).into(),
            stream: crate::controls::Stream::RawInput,
            hits: vec![],
            raw: vec![],
        };
        assert_eq!(he.edges(&a).len(), 1, "device A press");
        // an empty report from a DIFFERENT device must not release device A's button.
        assert!(
            he.edges(&b_empty).is_empty(),
            "device B empty report does not touch device A"
        );
    }

    #[test]
    fn runtime_releases_only_the_inputs_own_layer() {
        // sniper layer activated by input X; comms layer activated by input Y. Releasing Y must NOT
        // drop sniper (the old release_all dropped both on any release).
        let x = Trigger::Input {
            page: 0x09,
            usage: 0x01,
            pid: None,
        };
        let y = Trigger::Input {
            page: 0x09,
            usage: 0x02,
            pid: None,
        };
        let sidecar = vec![
            Rule::on_layer("sniper", x.clone(), Action::DpiSet { dpi: 400 }),
            Rule::on_layer("comms", y.clone(), Action::Noop),
        ];
        let mut rt = build_runtime_from(
            &Bindings::default(),
            &CastConfig::default(),
            &AppRules::default(),
            &sidecar,
        );
        rt.hold_for_input(&x);
        rt.hold_for_input(&y);
        assert!(rt.engine.is_held("sniper") && rt.engine.is_held("comms"));
        // release Y -> only comms drops; sniper stays held.
        rt.release_for_input(&y);
        assert!(
            rt.engine.is_held("sniper"),
            "unrelated layer must stay held"
        );
        assert!(
            !rt.engine.is_held("comms"),
            "the released input's layer drops"
        );
        // release X -> sniper drops.
        rt.release_for_input(&x);
        assert!(!rt.engine.is_held("sniper"));
    }

    /// A small runtime with ONE hypershift-style layer activated by input X (the stance tests).
    fn stance_rt(mode: crate::feel::LayerMode) -> (Runtime, Trigger) {
        let x = Trigger::Input {
            page: 0x09,
            usage: 0x01,
            pid: None,
        };
        let sidecar = vec![Rule::on_layer("hypershift", x.clone(), Action::Noop)];
        let mut rt = build_runtime_from(
            &Bindings::default(),
            &CastConfig::default(),
            &AppRules::default(),
            &sidecar,
        );
        rt.set_feel(&crate::feel::FeelConfig {
            hypershift: mode,
            ..Default::default()
        });
        (rt, x)
    }

    fn blackwidow() -> crate::registry::Registry {
        crate::registry::Registry {
            devices: vec![toml::from_str(crate::registry::BUILTINS[1]).unwrap()],
        }
    }

    #[test]
    fn a_driver_mode_keyboard_gets_its_media_codes_and_fn_layer_back() {
        use crate::action::MediaKind;
        use crate::engine::FN_LAYER;
        let reg = blackwidow();
        let pid = Some(crate::registry::CanonicalPid::of(0x0221));
        let rules = driver_mode_key_rules(&reg, &[]);
        let find = |page, usage, layer: Option<&str>| {
            rules.iter().find(|r| r.trigger == Trigger::Input { page, usage, pid } && r.layer.as_deref() == layer).map(|r| r.action.clone())
        };
        assert_eq!(find(RAZER_MACRO_PAGE, 0x52, None), Some(Action::Media { key: MediaKind::VolumeMute }));
        assert_eq!(find(RAZER_MACRO_PAGE, RAZER_FN_CODE, Some(FN_LAYER)), Some(Action::Noop), "Fn is the hold key");
        assert_eq!(find(0x07, 0x3B, Some(FN_LAYER)), Some(Action::Media { key: MediaKind::VolumeDown }));
        assert_eq!(find(0x07, 0x48, Some(FN_LAYER)), Some(Action::Sleep));
        assert_eq!(find(0x07, 0x43, Some(FN_LAYER)), Some(Action::GameMode), "F10 is the firmware's own game mode");
        assert_eq!(find(0x07, 0x42, Some(FN_LAYER)), None, "F9 has no neuron action and keeps its key");

        // The user's own binds win: a shifted F2 replaces the default, binding Fn drops the layer.
        let f2 = Rule::on_layer(FN_LAYER, Trigger::Input { page: 0x07, usage: 0x3B, pid }, Action::Echo);
        assert!(!driver_mode_key_rules(&reg, &[f2]).iter().any(|r| r.trigger == Trigger::Input { page: 0x07, usage: 0x3B, pid }));
        let fn_bind = Rule::new(Trigger::Input { page: RAZER_MACRO_PAGE, usage: RAZER_FN_CODE, pid }, Action::Echo);
        let without = driver_mode_key_rules(&reg, &[fn_bind]);
        assert!(without.iter().all(|r| r.layer.is_none()), "{without:?}");
        assert!(without.iter().any(|r| r.trigger == Trigger::Input { page: RAZER_MACRO_PAGE, usage: 0x55, pid }));
    }

    #[test]
    fn mice_and_firmware_custody_keep_their_codes() {
        let naga = crate::registry::Registry {
            devices: vec![toml::from_str(crate::registry::BUILTINS[0]).unwrap()],
        };
        assert!(driver_mode_key_rules(&naga, &[]).is_empty(), "on a mouse 0x5x are DPI and profile buttons");
    }

    #[test]
    fn the_fn_layer_stays_momentary_under_a_latching_stance() {
        let reg = blackwidow();
        let pid = Some(crate::registry::CanonicalPid::of(0x0221));
        let fn_key = Trigger::Input { page: RAZER_MACRO_PAGE, usage: RAZER_FN_CODE, pid };
        let f2 = Trigger::Input { page: 0x07, usage: 0x3B, pid };
        let mut rt = build_runtime_from(&Bindings::default(), &CastConfig::default(), &AppRules::default(), &driver_mode_key_rules(&reg, &[]));
        rt.set_feel(&crate::feel::FeelConfig { hypershift: crate::feel::LayerMode::Latch, ..Default::default() });

        rt.hold_for_input(&f2);
        assert!(!rt.engine.is_held(crate::engine::FN_LAYER), "a shifted key alone does not shift");
        rt.release_for_input(&f2);

        rt.hold_for_input(&fn_key);
        assert!(rt.engine.is_held(crate::engine::FN_LAYER));
        assert_eq!(rt.engine.resolve_top(&f2).map(|r| r.action.clone()), Some(Action::Media { key: crate::action::MediaKind::VolumeDown }));
        rt.release_for_input(&fn_key);
        assert!(!rt.engine.is_held(crate::engine::FN_LAYER), "Fn up ends the layer even when HyperShift latches");
        assert!(rt.engine.resolve_top(&f2).is_none());
    }

    #[test]
    fn latch_stance_taps_on_and_off() {
        let (mut rt, x) = stance_rt(crate::feel::LayerMode::Latch);
        // tap 1: down toggles ON; the up edge is ignored.
        rt.hold_for_input(&x);
        rt.release_for_input(&x);
        assert!(
            rt.engine.is_held("hypershift"),
            "latched on past the release"
        );
        // tap 2: down toggles OFF — activation just to deactivate, free.
        rt.hold_for_input(&x);
        rt.release_for_input(&x);
        assert!(!rt.engine.is_held("hypershift"), "second tap unlatches");
    }

    #[test]
    fn smart_stance_tap_latches_hold_is_momentary() {
        let (mut rt, x) = stance_rt(crate::feel::LayerMode::Smart);
        // a TAP (down+up inside hold_ms): latches.
        rt.hold_for_input(&x);
        assert!(
            rt.engine.is_held("hypershift"),
            "held immediately on down (zero latency)"
        );
        rt.release_for_input(&x); // released instantly = a tap
        assert!(rt.engine.is_held("hypershift"), "a tap LATCHES the stance");
        // a second tap unlatches.
        rt.hold_for_input(&x);
        rt.release_for_input(&x);
        assert!(
            !rt.engine.is_held("hypershift"),
            "tap again to drop the latch"
        );
        // a LONG hold is momentary: simulate by zeroing hold_ms so any press reads "long".
        rt.set_feel(&crate::feel::FeelConfig {
            hypershift: crate::feel::LayerMode::Smart,
            hold_ms: 0,
            ..Default::default()
        });
        rt.hold_for_input(&x);
        assert!(rt.engine.is_held("hypershift"));
        rt.release_for_input(&x);
        assert!(
            !rt.engine.is_held("hypershift"),
            "a long hold releases with the button"
        );
    }

    #[test]
    fn one_shot_stance_arms_for_exactly_one_fire() {
        let (mut rt, x) = stance_rt(crate::feel::LayerMode::OneShot);
        let other = Trigger::Input {
            page: 0x09,
            usage: 0x07,
            pid: None,
        };
        // arm: tap the layer trigger.
        rt.hold_for_input(&x);
        rt.release_for_input(&x);
        assert!(rt.engine.is_held("hypershift"), "armed");
        // the arming press itself must not consume the shot.
        rt.note_fired(&x);
        assert!(
            rt.engine.is_held("hypershift"),
            "the arming trigger doesn't spend the shot"
        );
        // the next real trigger spends it.
        rt.note_fired(&other);
        assert!(!rt.engine.is_held("hypershift"), "spent after one fire");
        // arming then tapping again DISARMS (free deactivate), without firing anything.
        rt.hold_for_input(&x);
        rt.release_for_input(&x);
        rt.hold_for_input(&x);
        rt.release_for_input(&x);
        assert!(
            !rt.engine.is_held("hypershift"),
            "tap-tap = arm then disarm"
        );
    }

    #[test]
    fn tray_latch_respects_stance_latches() {
        let (mut rt, x) = stance_rt(crate::feel::LayerMode::Latch);
        rt.hold_for_input(&x); // stance-latched ON
        rt.release_for_input(&x);
        // the tray reconcile asserting OFF must NOT yank a stance-latched layer.
        rt.latch_layer("hypershift", false);
        assert!(
            rt.engine.is_held("hypershift"),
            "stance latch owns the layer"
        );
        // dropping the stance latch then lets the tray reconcile release it.
        rt.hold_for_input(&x);
        rt.release_for_input(&x);
        rt.latch_layer("hypershift", false);
        assert!(!rt.engine.is_held("hypershift"));
    }

    #[test]
    fn binding_rule_maps_typed_actions() {
        let mut g = bind(0x0C, 0xE9, "mic-gain");
        g.delta_pct = Some(4.0);
        g.device = Some("seiren".into());
        let r = binding_rule(&g).unwrap();
        assert_eq!(
            r.trigger,
            Trigger::Input {
                page: 0x0C,
                usage: 0xE9,
                pid: None
            }
        );
        assert_eq!(
            r.action,
            Action::MicGain {
                device: Some("seiren".into()),
                delta_pct: 4.0
            }
        );

        let mut m = bind(0x0B, 0x2F, "mic-mute");
        m.mode = Some("off".into());
        assert_eq!(
            binding_rule(&m).unwrap().action,
            Action::MicMute {
                device: None,
                mode: "off".into()
            }
        );

        let mut run = bind(0xF000, 0x01, "run");
        run.cmd = Some("echo hi".into());
        assert_eq!(
            binding_rule(&run).unwrap().action,
            Action::Run {
                cmd: "echo hi".into()
            }
        );

        let mut set = bind(0x0C, 0xE9, "mic-gain-set");
        set.pct = Some(42.0);
        assert_eq!(
            binding_rule(&set).unwrap().action,
            Action::MicGainSet {
                device: None,
                pct: 42.0
            }
        );
    }

    #[test]
    fn build_runtime_folds_every_source_into_one_engine() {
        let mut gain = bind(0x0C, 0xE9, "mic-gain");
        gain.delta_pct = Some(4.0);
        let mut set = bind(0x0C, 0xEA, "mic-gain-set");
        set.pct = Some(55.0);
        let bindings = Bindings {
            bindings: vec![gain, set],
        };

        // cast: a radial wedge + a glyph spell (+ a Noop wedge that must be skipped)
        let mut cast = CastConfig {
            radial: vec![
                Action::Key { key: "1".into() },
                Action::Noop, // skipped
            ],
            trigger: ControlRef::from_vk(0x06),
            ..Default::default()
        };
        cast.gestures
            .insert("bolt".into(), Action::Key { key: "f".into() });

        // app rule -> AppFocus -> ProfileSwitch
        let apps = AppRules {
            default: None,
            rules: vec![AppRule {
                app: "valorant".into(),
                profile: "fps".into(),
            }],
        };

        // a HyperShift sidecar rule (imported)
        let sidecar = vec![Rule::on_layer(
            "sniper",
            Trigger::Input {
                page: 0x09,
                usage: 0x05,
                pid: None,
            },
            Action::DpiSet { dpi: 400 },
        )];

        let rt = build_runtime_from(&bindings, &cast, &apps, &sidecar);

        assert_eq!(rt.cast_trigger, ControlRef::from_vk(0x06));

        // base rules: mic-gain + mic-gain-set + radial wedge 0 + gesture + the default cast
        // rhythm (teleport on tap-then-hold) = 5. App-focus ROUTING is deliberately not among
        // them — it rides on `rt.app_rules` as a table (see `app_rules_do_not_become_engine_rules`).
        assert_eq!(rt.engine.rules.len(), 5, "five base rules folded in");
        // one HyperShift layer from the sidecar
        assert_eq!(rt.engine.layers.len(), 1);
        assert_eq!(rt.engine.layers["sniper"].len(), 1);

        // the folded engine actually dispatches each source's trigger:
        let ctx = crate::macros::context::Context::default();
        // device input (mic-gain) -> 1 match
        assert_eq!(
            rt.engine
                .dispatch(
                    &Trigger::Input {
                        page: 0x0C,
                        usage: 0xE9,
                        pid: None
                    },
                    &ctx
                )
                .len(),
            1
        );
        // radial wedge 0 -> 1 match; wedge 1 (Noop) -> 0
        assert_eq!(
            rt.engine
                .dispatch(
                    &Trigger::RadialSector {
                        menu: CAST_MENU.into(),
                        sector: 0
                    },
                    &ctx
                )
                .len(),
            1
        );
        assert_eq!(
            rt.engine
                .dispatch(
                    &Trigger::RadialSector {
                        menu: CAST_MENU.into(),
                        sector: 1
                    },
                    &ctx
                )
                .len(),
            0,
            "an unbound (Noop) wedge contributes no rule"
        );
        // the default cast RHYTHM is folded as a first-class Cast trigger -> its bound action.
        assert_eq!(
            rt.engine.dispatch(&Trigger::Cast { taps: 1 }, &ctx).len(),
            1,
            "the tap-then-hold rhythm dispatches through the one engine"
        );
        // gesture -> 1
        assert_eq!(
            rt.engine
                .dispatch(
                    &Trigger::Gesture {
                        name: "bolt".into()
                    },
                    &ctx
                )
                .len(),
            1
        );
        // app focus (substring) routes to its profile — through the table, not the engine.
        assert_eq!(rt.app_rules.resolve("valorant.exe").profile(), Some("fps"));
        assert_eq!(
            rt.engine
                .dispatch(
                    &Trigger::AppFocus {
                        app: "valorant.exe".into(),
                    },
                    &ctx,
                )
                .len(),
            0,
            "no engine rule for routing — a hand-authored AppFocus bind would be the only match"
        );
    }

    #[test]
    fn hypershift_sidecar_only_fires_while_held() {
        let sidecar = vec![Rule::on_layer(
            "sniper",
            Trigger::Input {
                page: 0x09,
                usage: 0x05,
                pid: None,
            },
            Action::DpiSet { dpi: 400 },
        )];
        let mut rt = build_runtime_from(
            &Bindings::default(),
            &CastConfig::default(),
            &AppRules::default(),
            &sidecar,
        );
        let input = Trigger::Input {
            page: 0x09,
            usage: 0x05,
            pid: None,
        };
        assert_eq!(
            rt.engine.resolve(&input).len(),
            0,
            "layer rule dormant until held"
        );
        rt.engine.hold("sniper");
        assert_eq!(
            rt.engine.resolve(&input).len(),
            1,
            "held -> the layer rule dispatches"
        );
    }

    /// An app rule still routes a focused exe to its profile by substring — but through the
    /// routing table on the Runtime, not as an engine rule. See `app_rules_do_not_become_engine_rules`
    /// for why: the executor fires EVERY matching rule, so overlapping needles applied two profiles
    /// back-to-back with the last one winning while the UI lamp lit the first.
    #[test]
    fn app_focus_routes_to_its_profile_by_substring() {
        let apps = AppRules {
            default: None,
            rules: vec![AppRule {
                app: "code".into(),
                profile: "work".into(),
            }],
        };
        let rt = build_runtime_from(&Bindings::default(), &CastConfig::default(), &apps, &[]);
        assert_eq!(rt.app_rules.resolve("code.exe").profile(), Some("work"));
        assert_eq!(rt.app_rules.resolve("code.exe").rule_index(), 0);
    }

    // keep `Direction` import used (it documents the intent surface the daemon drives)
    #[test]
    fn dpi_cycle_action_exposes_intent() {
        let a = Action::DpiCycle { dir: Direction::Up };
        assert!(a.intent().is_some());
    }
}

// ── pump wake events (per-listener — how a producer wakes a blocked pump) ────────────────────────
//
// `win::listen`'s tail blocks in `MsgWaitForMultipleObjectsEx` on (a) its listener window's message
// queue and (b) a wake event. A producer with work for a pump `SetEvent`s that pump's wake event so
// the wait returns at once instead of sitting out the (up to ~1s idle) cadence — this is what keeps
// a queued LiveCommand (`neuron-app::dispatch::send_live`) or an injected control edge
// (`inject_event`) from waiting until the next timeout.
//
// CRUCIAL: each listener owns its OWN event (minted in `inject_register`, stored in the INJECT
// registry, closed in `inject_unregister`), NOT one shared event. The resident dispatch pump and a
// transient press-to-bind capture pump can be blocked at the same moment; a single auto-reset event
// releases only ONE waiter — possibly the wrong one — so the intended pump's work would strand until
// its timeout. `wake_pump` (and inject_event's in-place signal) therefore wake EVERY registered
// listener; a listener woken with nothing to do just runs one tick and re-blocks (harmless).

/// Create one auto-reset, initially-non-signaled, unnamed Win32 event for a single listen loop,
/// returned as an `isize` handle (0 if creation fails, or off-Windows where there is no blocking
/// wait). Each `inject_register` mints its own — see the module note above.
#[cfg(windows)]
fn create_wake_event() -> isize {
    // SAFETY: FFI with valid null/null optional-pointer args per CreateEventW's contract; returns a
    // valid HANDLE or NULL (0), both fine to stash as a bit pattern.
    let h = unsafe {
        windows_sys::Win32::System::Threading::CreateEventW(
            std::ptr::null(),
            0, // bManualReset = FALSE (auto-reset)
            0, // bInitialState = FALSE (non-signaled)
            std::ptr::null(),
        )
    };
    h as isize
}

/// `EFD_NONBLOCK` because the write side can be called from a producer that must never block — the
/// counter saturates instead, and the reader drains it. `EFD_CLOEXEC` so a spawned tool inherits none of
/// it.
#[cfg(target_os = "linux")]
fn create_wake_event() -> isize {
    // SAFETY: `eventfd` with a valid initial value of 0; the flags are the documented set. Returns a
    // non-negative fd or -1, both fine to stash as a bit pattern (-1 is "no wake", which the poll plan skips).
    let fd = unsafe { libc::eventfd(0, libc::EFD_CLOEXEC | libc::EFD_NONBLOCK) };
    fd as isize
}

#[cfg(not(any(windows, target_os = "linux")))]

#[cfg(not(any(windows, target_os = "linux")))]
#[allow(dead_code)]
fn create_wake_event() -> isize {
    0
}

/// Close a wake event minted by [`create_wake_event`] (no-op for 0 / off-Windows).
#[cfg(windows)]
fn close_wake_event(handle: isize) {
    if handle != 0 {
        // SAFETY: `handle` is an event this module created and is removing from the registry under
        // the INJECT lock; no pump waits on it after removal.
        unsafe {
            windows_sys::Win32::Foundation::CloseHandle(
                handle as windows_sys::Win32::Foundation::HANDLE,
            );
        }
    }
}


#[cfg(target_os = "linux")]
fn close_wake_event(handle: isize) {
    if handle >= 0 {
        // SAFETY: `handle` is an fd this module created, closed exactly once, under the INJECT lock, after
        // the owning pump has unregistered its sink and stopped polling it.
        unsafe { libc::close(handle as libc::c_int) };
    }
}

#[cfg(not(any(windows, target_os = "linux")))]

#[cfg(not(any(windows, target_os = "linux")))]
#[allow(dead_code)]
fn close_wake_event(_handle: isize) {}

/// `SetEvent` every listener's wake event in a locked INJECT slice — the lock-free core shared by
/// [`wake_pump`] (which locks first) and [`inject_event`] (which already holds the lock; calling
/// `wake_pump` there would re-lock INJECT and self-deadlock). No-op off-Windows.
#[cfg(windows)]
fn signal_listeners(sinks: &[(u64, std::sync::mpsc::Sender<Injected>, isize)]) {
    for (_, _, wake) in sinks {
        if *wake != 0 {
            // SAFETY: `wake` is a live event handle owned by the registry (closed only by
            // inject_unregister under the INJECT lock the caller holds), valid for SetEvent.
            unsafe {
                windows_sys::Win32::System::Threading::SetEvent(
                    *wake as windows_sys::Win32::Foundation::HANDLE,
                );
            }
        }
    }
}

/// Bump every Linux listener's eventfd, which is what makes `poll` return.
///
/// One `write` of eight bytes per sink, and a saturated counter is harmless: the reader only needs to know
/// that SOMETHING arrived, and it drains the queue itself.
#[cfg(target_os = "linux")]
fn signal_listeners(sinks: &[(u64, std::sync::mpsc::Sender<Injected>, isize)]) {
    let one: u64 = 1;
    for (_, _, wake) in sinks {
        if *wake >= 0 {
            // SAFETY: `wake` is a live eventfd owned by the registry (closed only by `inject_unregister`
            // under the INJECT lock the caller holds), opened EFD_NONBLOCK so this write cannot block.
            unsafe {
                libc::write(*wake as libc::c_int, (&raw const one).cast(), 8);
            }
        }
    }
}

#[cfg(not(any(windows, target_os = "linux")))]

#[cfg(not(any(windows, target_os = "linux")))]
fn signal_listeners(_sinks: &[(u64, std::sync::mpsc::Sender<Injected>, isize)]) {}

/// Wake EVERY registered listen loop by signaling its wake event. Called by every producer of
/// listener work — `neuron-app`'s `send_live` (a `LiveCommand` for the resident worker), the runtime's
/// stop, and (in place) `inject_event` — so the pump drains the work on its next wait return instead
/// of sitting out its cadence. Wakes ALL listeners, not just one: see the module note above on why a
/// single shared event is wrong. Safe to call from any thread; no-op off-Windows.
pub fn wake_pump() {
    let sinks = INJECT.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
    signal_listeners(&sinks);
}

// ── pump wait-plan (pure, unit-tested) ──────────────────────────────────────────────────────
//
// `win::listen`'s tail turns the `on_tick` cadence hint (turbo ~8ms / mic-or-appfocus-bound
// ~50ms / idle ~1000ms) into a concrete Win32 `MsgWaitForMultipleObjectsEx` wait. `plan_wait` is
// the pure (no FFI) half of that decision, split out so it's unit-testable without hardware —
// `win::listen` itself stays a thin, un-testable shell around it.

/// The Win32 wait recipe derived from one `on_tick` cadence hint.
#[cfg(windows)]
struct WaitPlan {
    /// Also arm the high-resolution waitable timer: `MsgWaitForMultipleObjectsEx`'s own millisecond
    /// timeout is too coarse (~15.6ms) to hit a TURBO cadence (< 16ms) reliably, so the timer does
    /// the fine timing. `timeout_ms` stays finite even then (see below) — the timer is an addition,
    /// not a replacement.
    use_timer: bool,
    /// The timeout passed straight to `MsgWaitForMultipleObjectsEx` — ALWAYS a real millisecond
    /// value, NEVER infinite. For a turbo the hi-res timer (when armed) fires first and gives the
    /// fine cadence; this stays a coarse BACKSTOP so a missing or failed-to-arm timer degrades to a
    /// coarse-but-live repeat instead of an indefinite hang.
    timeout_ms: u32,
    /// The relative due time for `SetWaitableTimer`, in NEGATIVE 100ns units (negative = relative
    /// to now, per `SetWaitableTimer`'s contract — an absolute due time would need wall-clock
    /// alignment this pump has no use for). Only meaningful when `use_timer` is true.
    due_100ns: i64,
}

/// Turn an `on_tick` cadence hint into a concrete Win32 wait recipe (see [`WaitPlan`]).
#[cfg(windows)]
fn plan_wait(cadence: std::time::Duration) -> WaitPlan {
    let ms = cadence.as_millis().clamp(1, u128::from(u32::MAX)) as u32;
    let turbo = cadence < std::time::Duration::from_millis(16);
    WaitPlan {
        use_timer: turbo,
        // ALWAYS finite (never infinite): the hi-res timer (when armed) provides the fine timing for
        // a turbo, but the millisecond timeout stays as a backstop so a missing/failed timer degrades
        // to a coarse repeat instead of blocking forever (the turbo-hang bug this guards against).
        timeout_ms: ms,
        due_100ns: if turbo { -((cadence.as_nanos() / 100) as i64) } else { 0 },
    }
}

#[cfg(all(test, windows))]
mod plan_wait_tests {
    use super::*;
    use std::time::Duration;

    #[test]
    fn idle_cadence_is_a_plain_long_timeout() {
        let plan = plan_wait(Duration::from_secs(1));
        assert!(!plan.use_timer);
        assert_eq!(plan.timeout_ms, 1000);
    }

    #[test]
    fn mic_bound_cadence_is_a_plain_mid_timeout() {
        let plan = plan_wait(Duration::from_millis(50));
        assert!(!plan.use_timer);
        assert_eq!(plan.timeout_ms, 50);
    }

    #[test]
    fn turbo_cadence_arms_the_hires_timer_with_a_finite_backstop() {
        let plan = plan_wait(Duration::from_millis(8));
        assert!(plan.use_timer);
        assert_eq!(plan.due_100ns, -80_000); // 8ms == 80_000 * 100ns
        // The timeout is the cadence in ms, NOT infinite — so a missing/failed hi-res timer degrades
        // to a coarse repeat instead of hanging the turbo (the regression this pins).
        assert_eq!(plan.timeout_ms, 8);
    }

    #[test]
    fn sub_millisecond_cadence_never_yields_a_zero_timeout() {
        // Sub-ms cadences land in the turbo branch too (< 16ms), so the timer does the actual
        // timing rather than `ms` — but this pins the invariant the `clamp(1, ..)` above exists
        // for: whichever branch is taken, the wait's timeout must never collapse to 0 (which
        // would busy-spin `MsgWaitForMultipleObjectsEx`, defeating the entire point).
        let plan = plan_wait(Duration::from_micros(100));
        assert!(plan.timeout_ms >= 1);
    }

    #[test]
    fn wait_queue_must_be_drained_without_a_window_filter() {
        use windows_sys::Win32::Foundation::WAIT_OBJECT_0;
        use windows_sys::Win32::System::Threading::GetCurrentThreadId;
        use windows_sys::Win32::UI::WindowsAndMessaging::{
            CreateWindowExW, DestroyWindow, MsgWaitForMultipleObjectsEx, PeekMessageW,
            PostThreadMessageW, MSG, MWMO_INPUTAVAILABLE, PM_REMOVE, QS_ALLINPUT, WM_APP,
        };

        // SAFETY: the hidden window and the posted message belong to this test thread.
        unsafe {
            let cls: Vec<u16> = "Static\0".encode_utf16().collect();
            let hwnd = CreateWindowExW(0, cls.as_ptr(), std::ptr::null(), 0, 0, 0, 0, 0,
                std::ptr::null_mut(), std::ptr::null_mut(), std::ptr::null_mut(), std::ptr::null());
            assert!(!hwnd.is_null());
            let mut msg: MSG = std::mem::zeroed();
            while PeekMessageW(&raw mut msg, std::ptr::null_mut(), 0, 0, PM_REMOVE) != 0 {}
            assert_ne!(PostThreadMessageW(GetCurrentThreadId(), WM_APP + 17, 0, 0), 0);
            assert_eq!(PeekMessageW(&raw mut msg, hwnd, 0, 0, PM_REMOVE), 0);
            assert_eq!(MsgWaitForMultipleObjectsEx(0, std::ptr::null(), 0, QS_ALLINPUT,
                MWMO_INPUTAVAILABLE), WAIT_OBJECT_0);
            assert!(win::peek_thread_message(&mut msg));
            assert!(msg.hwnd.is_null());
            assert_eq!(msg.message, WM_APP + 17);
            DestroyWindow(hwnd);
        }
    }
}

/// The device VID from a device path, as a 4-hex lowercase string ("" if absent). USB paths carry
/// `vid_XXXX`; Bluetooth paths carry `_vid&SSSSXXXX`, a 4-hex source prefix before the id; a
/// GameInput pad's path is `gameinput#VVVV:PPPP#…`.
pub fn vid_from_path(path: &str) -> String {
    let p = path.to_lowercase();
    if let Some(ids) = p.strip_prefix("gameinput#") {
        return ids.chars().take(4).collect();
    }
    if let Some(s) = p.split("vid_").nth(1) {
        return s.chars().take(4).collect();
    }
    p.split("vid&").nth(1).map(|s| s.chars().skip(4).take(4).collect()).unwrap_or_default()
}

/// The device PID (`pid_XXXX`, or Bluetooth's `pid&XXXX`) from a Raw-Input device path, as a
/// 4-hex lowercase string ("" if absent) — the same key the capture + dispatch tag triggers with.
pub fn pid_from_path(path: &str) -> String {
    let p = path.to_lowercase();
    if let Some(ids) = p.strip_prefix("gameinput#") {
        return ids.chars().skip(5).take(4).collect();
    }
    p.split("pid_")
        .nth(1)
        .or_else(|| p.split("pid&").nth(1))
        .map(|s| s.chars().take(4).collect::<String>())
        .unwrap_or_default()
}

#[cfg(target_os = "linux")]
mod linux {
    use super::{ControlEvent, Stream};
    use crate::registry::CanonicalPid;
    use evdev::{Device, EventType, InputEvent, SynchronizationCode};
    use std::collections::{HashMap, HashSet};
    use std::os::fd::AsRawFd;
    use std::path::{Path, PathBuf};
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::time::{Duration, Instant};

    struct Source {
        path: PathBuf,
        stream: Stream,
        device: Device,
        pid: CanonicalPid,
        hits: Vec<(u16, u16)>,
        replay: Option<evdev::uinput::VirtualDevice>,
        packet: Vec<InputEvent>,
        retry_after: Instant,
        /// Alt held on THIS keyboard — the gaming-mode chord state (the Win32 twin tracks the
        /// same bit inside its hook proc; here it lives with the device whose events carry it).
        alt_down: bool,
        /// Keys whose PRESS the gaming-mode filter swallowed and whose replay therefore never
        /// saw a down: their RELEASE must be eaten too, or the desktop gets a stray key-up for a
        /// key it never saw pressed.
        swallowed: HashSet<u16>,
        /// What the mirror is holding: the PHYSICAL evdev keycode -> the TARGET keycode the replay
        /// actually pushed for it. The release packet and the repeats are built from this, and from
        /// nothing else — the physical `hits` set above is HID (page, usage) pairs of what the USER is
        /// holding, which is a different fact: for a remapped key the mirror holds a code `hits` never
        /// contained, so releasing from `hits` would let go of the wrong key entirely (a held A
        /// released as a 6, because A's HID page is 0x07). This is the mapping every uinput tool keeps
        /// for release-on-teardown, and it is the one the mirror's own packet must round-trip through.
        held_targets: HashMap<u16, u16>,
        /// Per-axis wheel travel remainder, for whole-notch wheel binds (the Windows
        /// reader's twin): hi-res wheels report a notch as many small deltas.
        wheel: [super::WheelAccum; 2],
        /// This device publishes HI_RES wheel codes, per axis [vertical, horizontal]:
        /// the coarse REL_WHEEL/REL_HWHEEL detents then describe the same rotation
        /// and must not double-count.
        wheel_hires: [bool; 2],
    }

    impl Drop for Source {
        fn drop(&mut self) {
            crate::linux_input::forget_physical_device(&self.path);
            if self.replay.is_some() {
                crate::linux_input::note_grab(self.pid, false);
                let _ = self.device.ungrab();
            }
        }
    }

    fn forget_source(path: &Path, source: &Source, on_event: &mut impl FnMut(&ControlEvent)) {
        let ev = ControlEvent {
            pid: Some(source.pid), stream: source.stream,
            hits: Vec::new(), raw: Vec::new(),
        };
        super::note_held(&path.to_string_lossy(), ev.pid, ev.stream, &[]);
        on_event(&ev);
    }

    /// The stream id for an evdev node path, stable across pump lifetimes.
    ///
    /// Pure registry (path → id, minted once): a reopened listener scanning the same nodes gets the
    /// SAME ids, so process-global held state keyed on `(pid, stream)` reconciles instead of
    /// duplicating. Minting from a per-scan counter meant every pump restart re-issued ids — old
    /// `(pid, stream)` entries were never cleared (their sources were dropped with the old pump, not
    /// forgotten), so held controls re-fired as new presses and the held map grew per restart.
    fn stream_for(path: &std::path::Path) -> u64 {
        use std::sync::atomic::Ordering;
        static NEXT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);
        static INTERNED: std::sync::OnceLock<std::sync::Mutex<HashMap<PathBuf, u64>>> =
            std::sync::OnceLock::new();
        let map = INTERNED.get_or_init(|| std::sync::Mutex::new(HashMap::new()));
        let mut map = map.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        *map.entry(path.to_path_buf()).or_insert_with(|| NEXT.fetch_add(1, Ordering::Relaxed))
    }

    fn scan(sources: &mut HashMap<PathBuf, Source>, on_event: &mut impl FnMut(&ControlEvent)) {
        let devices: Vec<(PathBuf, Device)> = evdev::enumerate().collect();
        let seen: HashSet<&PathBuf> = devices.iter().map(|(path, _)| path).collect();
        let gone: Vec<PathBuf> = sources.keys().filter(|path| !seen.contains(*path)).cloned().collect();
        for path in gone {
            if let Some(source) = sources.remove(&path) { forget_source(&path, &source, on_event); }
        }
        for (path, device) in devices {
            if sources.contains_key(&path)
                || device.name().is_some_and(|name| name.starts_with("neuron "))
            {
                continue;
            }
            if device.set_nonblocking(true).is_err() {
                continue;
            }
            let pid = CanonicalPid::of(device.input_id().product());
            let wheel_hires = {
                let has = |want: evdev::RelativeAxisCode| {
                    device
                        .supported_relative_axes()
                        .is_some_and(|set| set.iter().any(|code| code == want))
                };
                [
                    has(evdev::RelativeAxisCode::REL_WHEEL_HI_RES),
                    has(evdev::RelativeAxisCode::REL_HWHEEL_HI_RES),
                ]
            };
            let stream = Stream::Evdev(stream_for(&path));
            sources.insert(path.clone(), Source {
                path,
                stream,
                device, pid, hits: Vec::new(), replay: None,
                packet: Vec::new(), retry_after: Instant::now(),
                alt_down: false, swallowed: HashSet::new(), held_targets: HashMap::new(),
                wheel: [super::WheelAccum::new(); 2],
                wheel_hires,
            });
        }
    }

    /// What the grab boundary should do on this pass.
    ///
    /// Extracted because the boundary is where input is lost, and it is invisible from the outside: a
    /// stuck modifier and a working remap produce the same logs.
    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    enum Grab {
        /// Nothing to do — already in the state asked for, or a retry is still pending.
        Hold,
        /// Wanted, but the device has keys down: come back. See the note at the call site.
        Defer,
        /// No longer wanted: let go of the device and take the mirror's key state down with it.
        LetGo,
        /// Wanted and the device is quiet: take the grab.
        Take,
    }

    /// The grab decision, given what this source looks like right now.
    ///
    /// The ordering matters and is the protocol: a device that no longer wants the grab ALWAYS lets go,
    /// whatever else is true (a held key must not keep a grab alive — the keys would strand on the
    /// mirror), and a device that wants the grab but has keys down DEFERS rather than taking it.
    fn next_grab(wanted: bool, grabbed: bool, retry_pending: bool, held_keys: usize) -> Grab {
        if !wanted {
            return if grabbed { Grab::LetGo } else { Grab::Hold };
        }
        if grabbed || retry_pending {
            return Grab::Hold;
        }
        // The grab trap: a grab taken mid-key strands that key for the session.
        if held_keys > 0 {
            return Grab::Defer;
        }
        Grab::Take
    }

    fn reconcile_grab(source: &mut Source, allow_grab: bool) {
        // CanonicalPid is product-only; a same-numbered third-party device must never inherit
        // a Razer remap claim and become exclusively grabbed by accident.
        let wanted = allow_grab && crate::linux_input::output_ready() && (
            // a device-scoped remap claim (Razer only), or
            (source.device.input_id().vendor() == 0x1532
                && crate::intercept::linux_wants_grab(source.pid))
            // an active gaming-mode policy: its chords are suppressed on EVERY keyboard, the way
            // the Windows LL hook sees the whole desktop.
            //
            // Gated on the shared arm switch (`takes_private_keys`), which the Windows twin is: the
            // LL hook's identical suppression is checked per edge (see `hook_edge`), so a policy that
            // survives a disarm grabs nothing there. This branch consulted only the policy cell, so in
            // Device mode with any game profile every keyboard was EVIOCGRABbed and its Win/Alt/F4
            // chords died while input was DISARMED — and app-focus auto-switch installs a gaming
            // policy on every profile switch, so that is a mainstream state, not an exotic one.
            || (crate::intercept::takes_private_keys() && crate::hook::policy().any() && looks_like_keyboard(&source.device))
        );
        let decision = next_grab(
            wanted,
            source.replay.is_some(),
            Instant::now() < source.retry_after,
            source.hits.len(),
        );
        match decision {
            Grab::Hold => return,
            Grab::Defer => {
                source.retry_after = Instant::now() + Duration::from_millis(40);
                return;
            }
            Grab::LetGo => {
                let _ = source.device.ungrab();
                release_mirror(source);
                crate::linux_input::note_grab(source.pid, false);
                return;
            }
            Grab::Take => {}
        }
        if !source.hits.is_empty() {
            source.retry_after = Instant::now() + Duration::from_millis(40);
            return;
        }
        // The replay device must exist before EVIOCGRAB. On any failure the physical device
        // remains with the compositor and desktop; no key is swallowed speculatively.
        let Ok(replay) = crate::linux_input::virtual_for_device(&source.device) else {
            source.retry_after = Instant::now() + Duration::from_secs(2);
            return;
        };
        if source.device.grab().is_ok() {
            source.replay = Some(replay);
            crate::linux_input::note_grab(source.pid, true);
        } else {
            source.retry_after = Instant::now() + Duration::from_secs(2);
        }
    }

    /// One relative wheel event -> (vertical, whole notches completed), or None if not wheel.
    /// REL_WHEEL/REL_HWHEEL report ±1 per detent (scaled to the 120/notch accumulator);
    /// the HI_RES codes report in 120ths directly. Pure, so the accumulation is testable
    /// without a device.
    /// Whether a wheel code counts given the device's per-axis `[vertical, horizontal]`
    /// hi-res publication: coarse detent codes describe the same rotation as the HI_RES
    /// ones on that axis (duplex detents would double-fire), so coarse counts only when
    /// no hi-res exists on ITS axis.
    fn wheel_code_counts(code: u16, hires: [bool; 2]) -> bool {
        let (coarse, axis) = if code == evdev::RelativeAxisCode::REL_WHEEL.0
            || code == evdev::RelativeAxisCode::REL_WHEEL_HI_RES.0
        {
            (code == evdev::RelativeAxisCode::REL_WHEEL.0, 0)
        } else if code == evdev::RelativeAxisCode::REL_HWHEEL.0
            || code == evdev::RelativeAxisCode::REL_HWHEEL_HI_RES.0
        {
            (code == evdev::RelativeAxisCode::REL_HWHEEL.0, 1)
        } else {
            return true; // not a wheel code: the question does not arise
        };
        !coarse || !hires[axis]
    }

    fn wheel_notches(wheel: &mut [super::WheelAccum; 2], code: u16, value: i32) -> Option<(bool, i32)> {
        let (vertical, delta) = match code {
            c if c == evdev::RelativeAxisCode::REL_WHEEL.0 => (true, value.saturating_mul(super::WHEEL_NOTCH)),
            c if c == evdev::RelativeAxisCode::REL_WHEEL_HI_RES.0 => (true, value),
            c if c == evdev::RelativeAxisCode::REL_HWHEEL.0 => (false, value.saturating_mul(super::WHEEL_NOTCH)),
            c if c == evdev::RelativeAxisCode::REL_HWHEEL_HI_RES.0 => (false, value),
            _ => return None,
        };
        let mut notches = 0;
        let mut remaining = delta;
        while remaining != 0 {
            let step = remaining.clamp(i32::from(i16::MIN), i32::from(i16::MAX));
            notches += wheel[usize::from(!vertical)].add(step as i16);
            remaining -= step;
        }
        Some((vertical, notches))
    }

    fn process(
        path: &Path,
        source: &mut Source,
        event: InputEvent,
        esc_stops: bool,
        on_event: &mut impl FnMut(&ControlEvent),
    ) -> bool {
        if event.event_type() == EventType::SYNCHRONIZATION {
            if event.code() == SynchronizationCode::SYN_DROPPED.0 {
                desync(source, on_event);
                return false;
            }
            if event.code() == SynchronizationCode::SYN_REPORT.0 && !source.packet.is_empty() {
                flush_replay(source);
            }
            return false;
        }
        if event.event_type() != EventType::KEY {
            if event.event_type() == EventType::RELATIVE {
                crate::linux_input::note_relative(event.code(), event.value());
                if wheel_code_counts(event.code(), source.wheel_hires) {
                    if let Some((vertical, notches)) = wheel_notches(&mut source.wheel, event.code(), event.value()) {
                        if notches != 0 {
                            let Some(usage) = super::wheel_usage(vertical, notches) else { return false };
                            // One press+release per whole notch, the Windows reader's shape.
                            // The held set is preserved around the tap (source.hits ± the wheel
                            // key): emitting [wheel] then [] on this stream would read as every
                            // held button released mid-scroll, then pressed again.
                            for _ in 0..notches.unsigned_abs() {
                                let key = (super::WHEEL_PAGE, usage);
                                let mut held = source.hits.clone();
                                if !held.contains(&key) {
                                    held.push(key);
                                }
                                super::note_held(&path.to_string_lossy(), Some(source.pid), source.stream, &held);
                                on_event(&ControlEvent {
                                    pid: Some(source.pid),
                                    stream: source.stream,
                                    hits: held,
                                    raw: Vec::new(),
                                });
                                super::note_held(&path.to_string_lossy(), Some(source.pid), source.stream, &source.hits);
                                on_event(&ControlEvent {
                                    pid: Some(source.pid),
                                    stream: source.stream,
                                    hits: source.hits.clone(),
                                    raw: Vec::new(),
                                });
                            }
                            // A claimed direction takes every event (the hook-wheel contract):
                            // no part of a claimed notch scrolls the app underneath, even the
                            // hi-res remainder that completed no notch.
                            if source.replay.is_some() && crate::intercept::linux_wheel_claimed(source.pid, usage) {
                                return false;
                            }
                        } else if source.replay.is_some()
                            && super::wheel_usage(vertical, event.value())
                                .is_some_and(|usage| crate::intercept::linux_wheel_claimed(source.pid, usage))
                        {
                            return false;
                        }
                    }
                }
                // Mid-glyph-capture, a GRABBED device's motion feeds the weave but must not move
                // the desktop cursor — the Linux ClipCursor. Un-grabbed devices pass through (the
                // capture never claimed them), so only the drawing hand freezes.
                if source.replay.is_some() && crate::linux_input::motion_capture_active()
                    && matches!(event.code(), c if c == evdev::RelativeAxisCode::REL_X.0
                        || c == evdev::RelativeAxisCode::REL_Y.0)
                {
                    return false;
                }
            }
            if source.replay.is_some() {
                source.packet.push(event);
            }
            return false;
        }
        let code = event.code();
        let value = event.value();
        if value != 0 && value != 1 {
            // Anything but a clean down/up is an AUTO-REPEAT (evdev value 2). A repeat of a key this
            // source swallowed must die like the press did: the down and the up were both eaten, so the
            // desktop never learned the key was down, and a repeat arriving now reappears out of
            // nowhere — gaming mode's Win/Alt suppression quietly stopped working the moment autorepeat
            // kicked in, which is about a quarter second into holding the key.
            if value == 2 && source.swallowed.contains(&code) {
                return false;
            }
            if source.replay.is_some() {
                // The repeat is replayed against what the mirror HOLDS, not as the source sent it. The
                // mirror is a uinput keyboard and declares no EV_REP, so libinput generates no repeats of
                // its own — the source's repeats are the only ones the desktop gets. Forwarding the
                // PHYSICAL code would repeat a key the desktop never saw down (the mirror holds the
                // remapped target), which is the same wrong-key shape the release packet had.
                let repeat = source.held_targets.get(&code).map(|target| {
                    InputEvent::new(EventType::KEY.0, *target, event.value())
                });
                source.packet.push(repeat.unwrap_or(event));
            }
            return false;
        }
        // Gaming-mode chords die FIRST on a grabbed keyboard: no replay, no dispatch — the
        // equivalent of the Windows LL hook eating the key before anything else sees it. The
        // press being swallowed owns its release too (the desktop never saw the down).
        if source.replay.is_some() {
            if value == 1 {
                if gaming_suppresses(source, code, true) {
                    source.swallowed.insert(code);
                    return false;
                }
            } else if source.swallowed.remove(&code) {
                gaming_suppresses(source, code, false); // keep Alt tracking honest
                return false;
            }
        }
        let hit = crate::linux_input::hit_for_keycode(code);
        if value == 1 {
            if !source.hits.contains(&hit) { source.hits.push(hit); }
        } else {
            source.hits.retain(|h| *h != hit);
        }
        crate::linux_input::note_physical_key(path, code, value == 1);
        crate::linux_input::note_mouse_button(code, value == 1);
        if source.replay.is_some() {
            let physkey = if hit.0 == 0x09 { crate::intercept::mouse_physkey(hit.1) } else { code };
            if let Some(output) = crate::intercept::linux_resolve(physkey, value == 1, source.pid) {
                let out_code = if output.scancode & crate::intercept::MOUSE_PHYSKEY_BASE != 0 {
                    0x10F + (output.scancode & !crate::intercept::MOUSE_PHYSKEY_BASE)
                } else { output.scancode };
                // Record what the mirror was told, at the only place it is told. `held_targets` is what
                // the release packet and the repeats are built from; recording the PHYSICAL hit here
                // instead is what made a held A release as a 6.
                if output.down {
                    source.held_targets.insert(code, out_code);
                } else {
                    source.held_targets.remove(&code);
                }
                source.packet.push(InputEvent::new(EventType::KEY.0, out_code, i32::from(output.down)));
            }
            // A bound action can spend tens of milliseconds on HID or audio I/O. Physical
            // pass-through must reach the desktop before the dispatcher runs that action.
            flush_replay(source);
        }
        let ev = ControlEvent {
            pid: Some(source.pid), stream: source.stream,
            hits: source.hits.clone(),
            raw: [code.to_le_bytes().as_slice(), value.to_le_bytes().as_slice()].concat(),
        };
        super::note_held(&path.to_string_lossy(), ev.pid, ev.stream, &ev.hits);
        crate::latency::with_edge(Instant::now(), || on_event(&ev));
        esc_stops && code == evdev::KeyCode::KEY_ESC.0 && value == 1
    }

    /// A keyboard, not a mouse/remote/media keypad: carries letter keys. EVIOGRAB on the wrong
    /// node (a power button, a lid switch) would break the machine's semantics for no gain.
    fn looks_like_keyboard(device: &Device) -> bool {
        device.supported_keys().is_some_and(|keys| keys.iter().any(|c| c == evdev::KeyCode::KEY_A))
    }

    /// evdev keycode -> the Windows VK the gaming-mode policy speaks. Only the keys the policy
    /// cares about (Alt/Win/Tab/F4/Esc) are mapped; everything else is None (never suppressed).
    fn gaming_vk(code: u16) -> Option<u32> {
        use evdev::KeyCode as K;
        Some(match code {
            c if c == K::KEY_TAB.0 => 0x09,
            c if c == K::KEY_F4.0 => 0x73,
            c if c == K::KEY_ESC.0 => 0x1B,
            c if c == K::KEY_LEFTMETA.0 => 0x5B,
            c if c == K::KEY_RIGHTMETA.0 => 0x5C,
            c if c == K::KEY_LEFTALT.0 => 0xA4,
            c if c == K::KEY_RIGHTALT.0 => 0xA5,
            _ => return None,
        })
    }

    #[cfg(test)]
    #[test]
    fn gaming_vk_maps_only_the_chord_keys() {
        use evdev::KeyCode as K;
        assert_eq!(gaming_vk(K::KEY_TAB.0), Some(0x09));
        assert_eq!(gaming_vk(K::KEY_F4.0), Some(0x73));
        assert_eq!(gaming_vk(K::KEY_ESC.0), Some(0x1B));
        assert_eq!(gaming_vk(K::KEY_LEFTMETA.0), Some(0x5B));
        assert_eq!(gaming_vk(K::KEY_RIGHTMETA.0), Some(0x5C));
        assert_eq!(gaming_vk(K::KEY_LEFTALT.0), Some(0xA4));
        assert_eq!(gaming_vk(K::KEY_RIGHTALT.0), Some(0xA5));
        assert_eq!(gaming_vk(K::KEY_A.0), None, "ordinary keys are never gaming-filtered");
    }

    /// The gaming-mode filter on one KEY event of a GRABBED keyboard: update Alt tracking, then
    /// ask the shared policy. A swallowed chord dies here — no replay to the desktop, no dispatch
    /// to the engine — which is exactly what a Windows LL hook's `return 1` achieves.
    fn gaming_suppresses(source: &mut Source, code: u16, down: bool) -> bool {
        let Some(vk) = gaming_vk(code) else { return false };
        // The per-edge gate, which is what the Windows twin does (`hook_edge` checks the same two
        // things before it swallows a key). The grab gate above already refuses a grab while disarmed,
        // but a disarm that lands WHILE a grab is live would otherwise keep suppressing keys until the
        // next pass re-evaluates the grab — a window where the user's Win/Alt/F4 die with the product
        // nominally paused.
        // `takes_private_keys` is the shared gate — the same `!standing_down() && input_armed()` the
        // Windows twin checks per edge.
        if !crate::intercept::takes_private_keys() {
            return false;
        }
        let policy = crate::hook::policy();
        if !policy.any() {
            return false;
        }
        if matches!(vk, 0xA4 | 0xA5 | 0x12) {
            source.alt_down = down;
        }
        let ev = crate::hook::KeyEvent { vk, down };
        let mods = crate::hook::Mods { alt: source.alt_down };
        crate::hook::decide(&policy, ev, mods)
    }

    fn flush_replay(source: &mut Source) {
        if source.packet.is_empty() { return; }
        if source.replay.as_mut().is_some_and(|dev| dev.emit(&source.packet).is_err()) {
            let _ = source.device.ungrab();
            release_mirror(source);
            crate::linux_input::note_grab(source.pid, false);
            source.retry_after = Instant::now() + Duration::from_secs(2);
        }
        source.packet.clear();
    }

    /// The source has lost sync with the kernel: `SYN_DROPPED` means a run of events went missing and the
    /// releases inside it will never arrive.
    ///
    /// The rule is one line and it is the whole fix: **unknown is not held.** Everything this pump believes
    /// about the device's keys came from a stream that has just admitted it lost part of itself, so every
    /// key it thinks is down is released — in our state, in the engine's, and on the mirror the compositor
    /// is looking at.
    ///
    /// Without this the consequences are silent and permanent, not a dropped event:
    /// - a modifier stays down, so every later chord is modified;
    /// - a Turbo bound to the stuck trigger keeps synthesizing input at its clamped rate for the rest of
    ///   the session, because the release that would stop it is the one that was dropped;
    /// - the device stays registered as held, so `observe_controls` reports a control the user is not
    ///   touching.
    ///
    /// The grab is kept. A desynchronised device is still the device the user is typing on, and dropping
    /// the grab mid-word would swallow the keystrokes that are about to arrive.
    fn desync(source: &mut Source, on_event: &mut impl FnMut(&ControlEvent)) {
        release_mirror_keys(source);
        source.hits.clear();
        source.swallowed.clear();
        source.held_targets.clear();
        source.packet.clear();
        source.alt_down = false;
        let ev = ControlEvent {
            pid: Some(source.pid),
            stream: source.stream,
            hits: Vec::new(),
            raw: Vec::new(),
        };
        // The same call `forget_source` makes, and for the same reason: the engine must be told the held
        // set is empty, or its own edge tracking keeps waiting for releases that will never come.
        super::note_held(&source.path.to_string_lossy(), ev.pid, ev.stream, &[]);
        on_event(&ev);
    }

    /// Take the mirror's key state down to nothing, then remove it.
    ///
    /// Destroying a uinput device and relying on the compositor to notice is a bet: whether libinput
    /// releases the keys of a device that vanishes is the compositor's business, not ours, and a
    /// compositor that does not leaves the user's Shift down after we let go. The explicit releases cost
    /// one packet and make the boundary ours: whatever the compositor does next, it was told.
    ///
    /// Nothing is released for a key we never pressed — `hits` is the same set the replay was built
    /// from, so this cannot release a key the desktop never saw down. The scan code is left at 0,
    /// which is what the kernel itself sends for a release with no scan context.
    fn release_mirror(source: &mut Source) {
        release_mirror_keys(source);
        source.replay = None;
    }

    /// Release everything the mirror believes is down, and keep the mirror.
    ///
    /// Used where the grab must survive what we just told the compositor: the mirror's key state and the
    /// engine's held state have to agree, and agreeing by dropping the device out of the middle is not
    /// available.
    fn release_mirror_keys(source: &mut Source) {
        let Some(replay) = source.replay.as_mut() else { return };
        let packet = mirror_releases(&source.held_targets);
        if !packet.is_empty() {
            let _ = replay.emit(&packet);
        }
    }

    /// The release packet that matches exactly what the mirror is holding.
    ///
    /// `held` is the physical -> target map the replay built, so the codes here are EVDEV KEYCODES — the
    /// same numbers the mirror was told to press, which is the whole contract: releasing from the
    /// physical hit set instead would let go of the wrong key (a held A is `(0x07, 0x04)` in HID terms,
    /// and 0x07 is KEY_6 in evdev's table — the desktop would see a 6 go up and the A stay down).
    ///
    /// Pure, because the two ways this can be wrong are both invisible afterwards: a key released twice,
    /// or a key released that was never pressed. One release per distinct target code, value 0, no scan
    /// code — which is what the kernel itself sends for a release with no scan context.
    fn mirror_releases(held: &HashMap<u16, u16>) -> Vec<InputEvent> {
        let mut seen = HashSet::new();
        held.values()
            .filter(|target| seen.insert(**target))
            .map(|target| InputEvent::new(EventType::KEY.0, *target, 0))
            .collect()
    }

/// The poll set and timeout for one wait: every open node, plus the wake fd, and the caller's cadence as
    /// the ceiling.
    ///
    /// Pure, because "is the wake fd in the set" and "is the hint honoured" are the two properties the
    /// latency fix rests on, and neither is visible from a test any other way. The floor is 1 ms because
    /// `poll` takes an `int` and a zero timeout turns a cadence into a busy loop.
    fn plan_poll(
        device_fds: impl Iterator<Item = std::os::fd::RawFd>,
        wake: std::os::fd::RawFd,
        cadence: std::time::Duration,
    ) -> (Vec<libc::pollfd>, i32) {
        let mut fds: Vec<libc::pollfd> = device_fds
            .map(|fd| libc::pollfd { fd, events: libc::POLLIN, revents: 0 })
            .collect();
        // The wake fd goes LAST so the drain check can look at `fds.last()` without searching, and only
        // when there is one: a pump without a wake (an embedded test, a platform with no eventfd) must not
        // hand `poll` a negative fd, which some kernels treat as a real descriptor.
        if wake >= 0 {
            fds.push(libc::pollfd { fd: wake, events: libc::POLLIN, revents: 0 });
        }
        let timeout = cadence.as_millis().clamp(1, i32::MAX as u128) as i32;
        (fds, timeout)
    }

    pub fn listen(
        seconds: Option<u64>, stop: &AtomicBool, esc_stops: bool, allow_grab: bool,
        mut on_event: impl FnMut(&ControlEvent), mut on_tick: impl FnMut() -> Duration,
    ) {
        // The wake fd is the pump's interrupt, and binding it to `_` here is what made the whole wake
        // channel dead code: `plan_poll` put it in the set and was called only from tests, so a green suite
        // was covering a path the pump never took. Every non-evdev producer — a macro key, a gamepad button,
        // `send_live`, a reload — was paced by the cadence instead.
        let (inject_id, injected, wake) = super::inject_register();
        let started = Instant::now();
        let mut last_scan = crate::timing::ago(Duration::from_secs(3));
        let mut sources = HashMap::<PathBuf, Source>::new();
        while !stop.load(Ordering::Relaxed) && seconds.is_none_or(|s| started.elapsed().as_secs() < s) {
            if last_scan.elapsed() >= Duration::from_secs(2) {
                scan(&mut sources, &mut on_event);
                last_scan = Instant::now();
            }
            for source in sources.values_mut() { reconcile_grab(source, allow_grab); }
            for event in injected.try_iter() {
                crate::latency::with_edge(event.at, || on_event(&event.ev));
            }
            let mut end_on_escape = false;
            let mut dead = Vec::new();
            for (path, source) in &mut sources {
                let fetched = source.device.fetch_events().map(std::iter::Iterator::collect::<Vec<_>>);
                let events = match fetched {
                    Ok(events) => events,
                    Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => continue,
                    Err(_) => {
                        dead.push(path.clone());
                        continue;
                    }
                };
                for event in events {
                    end_on_escape |= process(path, source, event, esc_stops, &mut on_event);
                }
            }
            for path in dead {
                if let Some(source) = sources.remove(&path) { forget_source(&path, &source, &mut on_event); }
            }
            if end_on_escape { break; }
            // The cadence is the caller's hint, honoured as given — no clamp. It was clamped to 50 ms,
            // which made a 1 s idle cadence unreachable and had the pump waking twenty times a second for
            // the life of the session to expire state nothing had changed. With the wake fd in the set,
            // work that must be prompt has a way to SAY so instead of being bought with a short timeout.
            let cadence = on_tick();
            let (mut fds, timeout) = plan_poll(
                sources.values().map(|source| source.device.as_raw_fd()),
                wake as std::os::fd::RawFd,
                cadence,
            );
            // SAFETY: poll only borrows the contiguous pollfd array for the duration of this call.
            let ready = unsafe { libc::poll(fds.as_mut_ptr(), fds.len() as libc::nfds_t, timeout) };
            if ready < 0 {
                // A signal is not a failure and must not skip the rest of the pass; anything else would
                // spin this loop at full speed, since the timeout was the only thing pacing it.
                let interrupted = std::io::Error::last_os_error().raw_os_error() == Some(libc::EINTR);
                if !interrupted {
                    std::thread::sleep(Duration::from_millis(10));
                }
                continue;
            }
            // Drain the wake, or it stays readable and every poll after this returns at once. The injected
            // queue below is what it was announcing.
            if ready > 0 && fds.last().is_some_and(|last| last.revents & libc::POLLIN != 0) {
                let mut token: u64 = 0;
                // SAFETY: `wake` is this pump's own eventfd (guarded by `wake >= 0` in `plan_poll`), open
                // O_NONBLOCK, and `token` is a live u64.
                unsafe { libc::read(wake as libc::c_int, (&raw mut token).cast(), 8) };
            }
        }
        super::inject_unregister(inject_id);
    }

/// The Linux wake channel, end to end through the kernel: mint an eventfd, signal it the way a producer
/// does, and see `poll` return.
///
/// This is the test that was missing when the whole channel was Windows-only, and it is the one piece of
/// this that CAN be proven on a machine with no input hardware: `create_wake_event`, `signal_listeners` and
/// the drain in the pump are three lines of real syscalls, and here they run against the real kernel. What
/// it cannot prove is a latency delta end to end — the one path this box can measure (a synthetic pad into
/// `neuron pads`) never traverses the pump's wait.
#[cfg(all(test, target_os = "linux"))]
mod linux_wake_tests {
    use crate::controls::{Injected, close_wake_event, create_wake_event, signal_listeners};
    use crate::controls::linux::plan_poll;
    use std::time::{Duration, Instant};

    /// The wake handle is an `isize` bit pattern everywhere it is stashed (0 or a Windows HANDLE included);
    /// `poll` wants the fd itself.
    fn fd(wake: isize) -> std::os::fd::RawFd {
        wake as std::os::fd::RawFd
    }

    #[test]
    fn a_signalled_wake_returns_poll_immediately() {
        let wake = create_wake_event();
        assert!(wake >= 0, "a Linux pump must be able to mint a wake fd, got {wake}");
        let sinks: Vec<(u64, std::sync::mpsc::Sender<Injected>, isize)> =
            vec![(1, std::sync::mpsc::channel().0, wake)];

        // Nothing signalled: poll waits out its (short) timeout and returns zero, the ordinary idle pass.
        let (mut fds, timeout) = plan_poll(std::iter::empty(), fd(wake), Duration::from_millis(5));
        let ready = unsafe { libc::poll(fds.as_mut_ptr(), fds.len() as libc::nfds_t, timeout) };
        assert_eq!(ready, 0, "an unsignalled wake does not wake the pump");

        // Signalled the way a producer signals it.
        signal_listeners(&sinks);
        let started = Instant::now();
        let ready = unsafe { libc::poll(fds.as_mut_ptr(), fds.len() as libc::nfds_t, 1000) };
        let took = started.elapsed();
        assert_eq!(ready, 1, "a signalled wake ends the wait");
        assert!(took < Duration::from_millis(200), "and it ends it at once, not at the timeout ({took:?})");

        // And the pump drains it, so the next wait is an ordinary idle wait again. A wake left readable
        // would make every poll after it return instantly — a busy loop wearing a wake channel's clothes.
        let mut token: u64 = 0;
        // SAFETY: `wake` is the eventfd just minted, and `token` is a live u64.
        assert_eq!(unsafe { libc::read(fd(wake), (&raw mut token).cast(), 8) }, 8);
        let ready = unsafe { libc::poll(fds.as_mut_ptr(), fds.len() as libc::nfds_t, timeout) };
        assert_eq!(ready, 0, "a drained wake is quiet again");

        close_wake_event(wake);
    }

    /// The counter saturates rather than blocking a producer: `EFD_NONBLOCK` means a producer that signals
    /// faster than the pump drains gets a short write and carries on, which is what a wake channel must do.
    #[test]
    fn signalling_never_blocks_the_producer() {
        let wake = create_wake_event();
        assert!(wake >= 0);
        let sinks: Vec<(u64, std::sync::mpsc::Sender<Injected>, isize)> =
            vec![(1, std::sync::mpsc::channel().0, wake)];
        let started = Instant::now();
        for _ in 0..10_000 {
            signal_listeners(&sinks);
        }
        assert!(
            started.elapsed() < Duration::from_secs(2),
            "ten thousand signals took {:?}; a producer must never wait on the pump",
            started.elapsed()
        );
        close_wake_event(wake);
    }
}

#[cfg(test)]
mod pad_stream_tests {
    use crate::controls::pad_stream;

    /// Two pads get two streams, and identical pads still do.
    ///
    /// This is the cross-release fix. Held state is keyed on `(pid, stream)`, and a shared `Stream::Pad`
    /// bucket meant pad A holding SOUTH and pad B pressing EAST published one release for A's button and
    /// one press for B's — one player's button releasing the other's held action — and one pad's release
    /// cleared every pad's held state. The pad key is display name + node, which two identical pads
    /// cannot collide on, so its hash is the discriminator; the product id is not, because identical pads
    /// share one.
    #[test]
    fn two_pads_get_two_streams_and_identical_pads_still_do() {
        let a = pad_stream("/dev/input/event12");
        let b = pad_stream("/dev/input/event13");
        assert_ne!(a, b, "different nodes, different streams");

        // Two identical pads: same name, different node behind it. The key carries both halves.
        let same_name_1 = pad_stream("Controller (uinput) /dev/input/event12");
        let same_name_2 = pad_stream("Controller (uinput) /dev/input/event13");
        assert_ne!(
            same_name_1, same_name_2,
            "identical pads on different nodes must not share a held-state bucket"
        );

        // The same pad always gets the same id, which is what makes a release match its own hold.
        assert_eq!(pad_stream("/dev/input/event12"), a, "stable within a session");
        // And a Windows pad's device path works the same way.
        assert_ne!(pad_stream(r"\\?\HID#VID_1038&PID_1402"), pad_stream(r"\\?\HID#VID_1038&PID_1403"));
    }
}

#[cfg(test)]
mod stream_intern_tests {
    use super::stream_for;
    use std::path::PathBuf;

    /// A reopened listener scanning the same nodes gets the SAME stream ids.
    ///
    /// Held state is keyed on `(pid, stream)` process-wide while sources live per pump run: minting
    /// ids from a per-scan counter meant every pump restart re-issued them, so old held entries were
    /// never cleared and held controls re-fired as new presses while the map grew per restart.
    #[test]
    fn stream_ids_are_stable_per_node_path_across_scans() {
        let a = PathBuf::from("/dev/input/event3");
        let b = PathBuf::from("/dev/input/event7");
        assert_eq!(stream_for(&a), stream_for(&a), "same node, same stream, every scan");
        assert_ne!(stream_for(&a), stream_for(&b), "different nodes, different streams");
        // And stability is not first-come luck: re-resolving after others keeps every answer.
        let a_again = stream_for(&a);
        let _ = stream_for(&PathBuf::from("/dev/input/event11"));
        assert_eq!(stream_for(&a), a_again);
    }
}

#[cfg(test)]
mod replay_boundary_tests {
    use super::mirror_releases;
    use evdev::{EventType, KeyCode};
    use std::collections::HashMap;

    /// The release packet carries EVDEV keycodes — the same numbers the mirror was told to press.
    ///
    /// This is the shape-rot-proof. The map the replay builds is physical -> target; the physical hit set
    /// is HID `(page, usage)` pairs. The two look identical to a `(u16, u16)` destructure, and the first
    /// time this was written the release packet was built from the HID pairs: a held A "released" evdev
    /// 0x07 — which is KEY_6 — and the A stayed down on the compositor. The test round-trips a real key
    /// through [`hit_for_keycode`] so both shapes cannot both compile against this contract.
    #[test]
    fn the_mirror_release_packet_carries_evdev_keycodes_not_hid_pages() {
        // The HID facts first, so the test fails loudly if the mapping table moves under it: a letter's
        // usage page is 0x07, and that page is what a (page, usage)-shaped destructure would emit.
        let a = crate::linux_input::hit_for_keycode(KeyCode::KEY_A.0);
        assert_eq!(a.0, 0x07, "A's HID usage page — the value the wrong shape would emit");
        assert_eq!(a.1, 0x04, "A's HID usage");

        let held: HashMap<u16, u16> = [(KeyCode::KEY_A.0, KeyCode::KEY_A.0)].into_iter().collect();
        let released = mirror_releases(&held);
        assert_eq!(released.len(), 1);
        assert_eq!(
            released[0].code(),
            KeyCode::KEY_A.0,
            "the SAME evdev code the mirror was told to press — not the HID page, not the usage"
        );
        assert_eq!(released[0].value(), 0, "a release is 0; a 1 here would press it again");
        assert_eq!(released[0].event_type(), EventType::KEY);

        // A remapped key: the mirror holds the TARGET, and the release must name the target — that is
        // the case desync exists for, since it is the one path that keeps the grab and the mirror, so
        // this packet is the only release the desktop ever gets for that key.
        let remapped: HashMap<u16, u16> = [(KeyCode::KEY_A.0, KeyCode::KEY_F13.0)].into_iter().collect();
        let out = mirror_releases(&remapped);
        assert_eq!(out.len(), 1);
        assert_eq!(out[0].code(), KeyCode::KEY_F13.0, "the target the desktop is holding");

        // A duplicate target (what a desynchronised map cannot produce, but a hand-edited one can) is
        // released once.
        let dupes: HashMap<u16, u16> = [(30u16, 42u16), (31u16, 42u16)].into_iter().collect();
        assert_eq!(mirror_releases(&dupes).len(), 1, "each distinct target once");
        assert!(mirror_releases(&HashMap::new()).is_empty(), "nothing held, nothing released");
    }
}

#[cfg(test)]
mod grab_boundary_tests {
    use super::next_grab;
    use super::Grab;

    /// The grab boundary, not the grab, is where input is lost.
    ///
    /// A grab taken while a key is down strands that key for the session: libinput still holds the press
    /// it already saw on the PHYSICAL device, the pump keeps the release for itself, so the compositor
    /// believes the key is down until logout. No replay fixes it — the mirror is a different device, and
    /// the compositor's record of the physical one is what is stuck. So the pump does not take the grab
    /// until the device is quiet, and lets go immediately when a grab is no longer wanted (a held key
    /// must not keep a grab alive, or those keys strand on the mirror instead).
    #[test]
    fn wheel_notches_count_whole_detents_on_both_scales() {
        use super::super::WheelAccum;
        use super::wheel_notches;
        let mut wheel = [WheelAccum::new(); 2];
        let up = evdev::RelativeAxisCode::REL_WHEEL_HI_RES.0;
        let detent = evdev::RelativeAxisCode::REL_WHEEL.0;
        // Hi-res partials accumulate: 40 + 40 completes nothing, +40 more is one notch up.
        assert_eq!(wheel_notches(&mut wheel, up, 40), Some((true, 0)));
        assert_eq!(wheel_notches(&mut wheel, up, 40), Some((true, 0)));
        assert_eq!(wheel_notches(&mut wheel, up, 40), Some((true, 1)));
        // A coarse detent is a whole notch immediately, either direction.
        assert_eq!(wheel_notches(&mut wheel, detent, -1), Some((true, -1)));
        assert_eq!(wheel_notches(&mut wheel, detent, 2), Some((true, 2)));
        // Direction change drops the remainder (the accumulator's contract).
        assert_eq!(wheel_notches(&mut wheel, up, 60), Some((true, 0)));
        assert_eq!(wheel_notches(&mut wheel, up, -60), Some((true, 0)));
        // Tilt is the other axis; non-wheel codes are not wheel at all.
        let tilt = evdev::RelativeAxisCode::REL_HWHEEL.0;
        assert_eq!(wheel_notches(&mut wheel, tilt, 1), Some((false, 1)));
        assert_eq!(wheel_notches(&mut wheel, evdev::RelativeAxisCode::REL_X.0, 5), None);
        // Hi-res preference: coarse codes count only when no hi-res exists.
        assert!(super::wheel_code_counts(detent, [false, false]));
        assert!(!super::wheel_code_counts(detent, [true, false]));
        assert!(super::wheel_code_counts(detent, [false, true]), "hi-res on the other axis does not suppress this one");
        assert!(super::wheel_code_counts(up, [true, true]));
    }

    #[test]
    fn a_grab_defers_while_a_key_is_down_and_always_lets_go() {
        // The normal case: wanted, quiet, not yet grabbed → take it.
        assert_eq!(next_grab(true, false, false, 0), Grab::Take);
        // Wanted with a key down → defer. This is the whole fix.
        assert_eq!(next_grab(true, false, false, 1), Grab::Defer);
        assert_eq!(next_grab(true, false, false, 7), Grab::Defer);
        // Already grabbed → nothing to do, held keys or not: the mirror carries them and their releases
        // will be replayed.
        assert_eq!(next_grab(true, true, false, 0), Grab::Hold);
        assert_eq!(next_grab(true, true, false, 3), Grab::Hold);
        // A pending retry is respected, so a device that failed to grab is not hammered.
        assert_eq!(next_grab(true, false, true, 0), Grab::Hold);

        // Not wanted → let go, even with keys held. The mirror's state comes down with the grab, and a
        // held key must not be the reason a grab outlives its reason.
        assert_eq!(next_grab(false, true, false, 0), Grab::LetGo);
        assert_eq!(next_grab(false, true, true, 4), Grab::LetGo);
        // Not wanted and not grabbed → nothing.
        assert_eq!(next_grab(false, false, false, 0), Grab::Hold);
        assert_eq!(next_grab(false, false, false, 2), Grab::Hold);
    }
}

#[cfg(test)]
mod plan_poll_tests {
    use super::plan_poll;
    use std::time::Duration;

    /// The wake fd is in the set. This is the whole fix: without it, a macro key or a gamepad button waits
    /// out the timeout — up to 50 ms — because nothing else can interrupt the wait.
    #[test]
    fn the_wake_fd_is_polled() {
        let (fds, _) = plan_poll([7, 9].into_iter(), 42, Duration::from_millis(50));
        let watched: Vec<i32> = fds.iter().map(|entry| entry.fd).collect();
        assert_eq!(watched, vec![7, 9, 42], "every node, then the wake");
        assert!(fds.iter().all(|entry| entry.events & libc::POLLIN != 0), "all for reading");
    }

    /// A pump with no wake fd must not hand `poll` a negative descriptor.
    #[test]
    fn no_wake_fd_means_no_entry() {
        let (fds, _) = plan_poll([7].into_iter(), -1, Duration::from_millis(50));
        assert_eq!(fds.len(), 1);
        assert_eq!(fds[0].fd, 7);
    }

    /// The caller's cadence is the timeout, not a 50 ms ceiling. The clamp used to make a 1 s idle cadence
    /// unreachable, so the pump woke twenty times a second forever to expire state nothing had changed.
    #[test]
    fn the_cadence_hint_is_the_timeout() {
        let (_, idle) = plan_poll(std::iter::empty(), -1, Duration::from_secs(1));
        assert_eq!(idle, 1000, "a one-second idle cadence is honoured, not clamped to 50");
        let (_, quick) = plan_poll(std::iter::empty(), -1, Duration::from_millis(5));
        assert_eq!(quick, 5);
        // A zero cadence would be a busy loop, so there is a floor of one millisecond.
        let (_, floor) = plan_poll(std::iter::empty(), -1, Duration::ZERO);
        assert_eq!(floor, 1, "never zero: `poll(0)` is a spin");
    }
}

}


#[cfg(windows)]
pub(crate) mod win {
    use super::{pid_from_path, vid_from_path, ControlEvent, PROBE_PAGES};
    use std::ffi::c_void;
    use std::time::{Duration, Instant};
    use windows_sys::Win32::Devices::HumanInterfaceDevice::{
        HidP_GetCaps, HidP_GetUsageValue, HidP_GetUsages, HidP_GetValueCaps, HidP_Input,
        HidP_MaxUsageListLength, HIDP_CAPS, HIDP_STATUS_SUCCESS, HIDP_VALUE_CAPS,
    };
    use windows_sys::Win32::Foundation::{CloseHandle, HANDLE, HWND, WAIT_FAILED};
    use windows_sys::Win32::System::Threading::{
        CancelWaitableTimer, CreateWaitableTimerExW, SetWaitableTimer,
        CREATE_WAITABLE_TIMER_HIGH_RESOLUTION, TIMER_ALL_ACCESS,
    };
    use windows_sys::Win32::UI::Input::KeyboardAndMouse::GetAsyncKeyState;
    use windows_sys::Win32::UI::Input::{
        GetRawInputData, GetRawInputDeviceInfoW, RegisterRawInputDevices, HRAWINPUT, RAWINPUT,
        RAWINPUTDEVICE, RAWINPUTHEADER, RIDEV_DEVNOTIFY, RIDEV_INPUTSINK, RIDI_DEVICENAME, RIDI_PREPARSEDDATA,
        RID_INPUT, RIM_TYPEHID, RIM_TYPEKEYBOARD, RIM_TYPEMOUSE,
    };
    use windows_sys::Win32::UI::WindowsAndMessaging::{
        CreateWindowExW, DestroyWindow, DispatchMessageW, GetForegroundWindow,
        MsgWaitForMultipleObjectsEx, PeekMessageW, TranslateMessage, MSG, MWMO_INPUTAVAILABLE,
        PM_REMOVE, QS_ALLINPUT, WM_INPUT, WM_INPUT_DEVICE_CHANGE, WM_QUIT,
    };
    /// `WM_INPUT_DEVICE_CHANGE` wParam: the device was removed.
    const GIDC_REMOVAL: usize = 2;

    // RAWKEYBOARD.Flags bits (windows-sys doesn't name them).
    const RI_KEY_BREAK: u16 = 0x01; // this report is a key-UP (release)
    const RI_KEY_E0: u16 = 0x02; // the extended (E0) scancode prefix

    // Raw Input registration is PER-PROCESS and SINGLE-OWNER per (usagePage, usage) pair:
    // `RegisterRawInputDevices` re-points a pair's delivery at whichever window registered it
    // LAST. So a TRANSIENT listener (the press-to-bind control capture spawns its own `listen`)
    // silently STEALS every collection from the resident dispatch pump — and when the transient
    // window is destroyed, delivery just stops process-wide: the resident window stays alive but
    // DEAF, forever (the "sniper rebind needs a restart" bug — the rule was fine; the pump never
    // heard another native edge). The flag heals it: every `listen` teardown raises it AND wakes
    // every surviving pump, so the re-registration lands on the next wait return instead of
    // whenever the cadence happens to elapse. That wake is load-bearing, not a nicety — the pump
    // blocks now, so an unaccompanied flag is only noticed after `plan_wait`'s timeout, up to
    // IDLE_CADENCE (1000 ms). (This note used to say "~5 ms"; that was true of the old fixed 5 ms
    // poll loop and went stale the day the pump started blocking.) A spurious raise (e.g. the
    // resident pump's own shutdown) costs one redundant re-registration — a no-op.
    static REARM: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

    /// Raise the re-arm flag AND wake every surviving pump.
    ///
    /// These are ONE operation, and live in one function so they cannot drift apart again.
    /// Raising the flag alone is exactly the bug: the pump blocks now, so an unaccompanied flag
    /// sits unread until `plan_wait`'s timeout elapses — up to a second of a fully deaf
    /// dispatcher after every press-to-bind capture. A completed bind hid it (`request_reload`
    /// wakes the pump for its own reasons); a CANCELLED capture had nothing to hide behind.
    pub(super) fn rearm_and_wake() {
        REARM.store(true, std::sync::atomic::Ordering::Relaxed);
        super::wake_pump();
    }

    /// PS/2 scan-code set 1 (`RAWKEYBOARD.MakeCode`) → HID Keyboard/Keypad (page 0x07) usage. The
    /// scancode is the PHYSICAL key, so this is LAYOUT-INDEPENDENT (the A-position key → usage 0x04 on
    /// US / AZERTY / Dvorak alike). `e0` is the extended-key prefix. `None` for an unmapped code — the
    /// caller then keeps it as a raw `(0xFF07, code)` so even an exotic key stays bindable.
    pub(crate) fn scancode_to_usage(make: u16, e0: bool) -> Option<u16> {
        Some(if e0 {
            match make {
                0x1C => 0x58, 0x1D => 0xE4, 0x35 => 0x54, 0x38 => 0xE6,
                0x47 => 0x4A, 0x48 => 0x52, 0x49 => 0x4B, 0x4B => 0x50, 0x4D => 0x4F,
                0x4F => 0x4D, 0x50 => 0x51, 0x51 => 0x4E, 0x52 => 0x49, 0x53 => 0x4C,
                0x5B => 0xE3, 0x5C => 0xE7, 0x5D => 0x65,
                _ => return None,
            }
        } else {
            match make {
                0x01 => 0x29,
                0x02..=0x0A => 0x1E + (make - 0x02),
                0x0B => 0x27, 0x0C => 0x2D, 0x0D => 0x2E, 0x0E => 0x2A, 0x0F => 0x2B,
                0x10 => 0x14, 0x11 => 0x1A, 0x12 => 0x08, 0x13 => 0x15, 0x14 => 0x17,
                0x15 => 0x1C, 0x16 => 0x18, 0x17 => 0x0C, 0x18 => 0x12, 0x19 => 0x13,
                0x1A => 0x2F, 0x1B => 0x30, 0x1C => 0x28, 0x1D => 0xE0,
                0x1E => 0x04, 0x1F => 0x16, 0x20 => 0x07, 0x21 => 0x09, 0x22 => 0x0A,
                0x23 => 0x0B, 0x24 => 0x0D, 0x25 => 0x0E, 0x26 => 0x0F,
                0x27 => 0x33, 0x28 => 0x34, 0x29 => 0x35, 0x2A => 0xE1, 0x2B => 0x31,
                0x2C => 0x1D, 0x2D => 0x1B, 0x2E => 0x06, 0x2F => 0x19, 0x30 => 0x05,
                0x31 => 0x11, 0x32 => 0x10, 0x33 => 0x36, 0x34 => 0x37, 0x35 => 0x38,
                0x36 => 0xE5, 0x37 => 0x55, 0x38 => 0xE2, 0x39 => 0x2C, 0x3A => 0x39,
                0x3B..=0x44 => 0x3A + (make - 0x3B),
                0x45 => 0x53, 0x46 => 0x47,
                0x47 => 0x5F, 0x48 => 0x60, 0x49 => 0x61, 0x4A => 0x56,
                0x4B => 0x5C, 0x4C => 0x5D, 0x4D => 0x5E, 0x4E => 0x57,
                0x4F => 0x59, 0x50 => 0x5A, 0x51 => 0x5B, 0x52 => 0x62, 0x53 => 0x63,
                0x57 => 0x44, 0x58 => 0x45,
                0x64 => 0x68, 0x65 => 0x69, 0x66 => 0x6A, 0x67 => 0x6B,
                0x68 => 0x6C, 0x69 => 0x6D, 0x6A => 0x6E, 0x6B => 0x6F,
                0x6C => 0x70, 0x6D => 0x71, 0x6E => 0x72, 0x76 => 0x73,
                _ => return None,
            }
        })
    }

    /// Inverse of [`scancode_to_usage`]: a HID Keyboard/Keypad (page 0x07) usage → the physical
    /// scancode that produces it, folded as `make | (0x100 if extended-E0)` — the same "physkey"
    /// shape [`crate::intercept`] matches on. Found by scanning the scancode space (the forward
    /// table is the single source of truth; no parallel table to drift). `None` for a usage no
    /// scancode maps to (e.g. a synthetic/consumer usage).
    pub(crate) fn usage_to_physkey(usage: u16) -> Option<u16> {
        for make in 0u16..=0x7F {
            if scancode_to_usage(make, false) == Some(usage) {
                return Some(make);
            }
        }
        for make in 0u16..=0x7F {
            if scancode_to_usage(make, true) == Some(usage) {
                return Some(make | 0x100);
            }
        }
        None
    }

    unsafe fn device_path(hdev: isize) -> String {
        let mut size: u32 = 0;
        GetRawInputDeviceInfoW(hdev as _, RIDI_DEVICENAME, std::ptr::null_mut(), &raw mut size);
        if size == 0 || size > 1024 {
            return String::new();
        }
        let mut buf = vec![0u16; size as usize];
        let got = GetRawInputDeviceInfoW(
            hdev as _,
            RIDI_DEVICENAME,
            buf.as_mut_ptr().cast::<c_void>(),
            &raw mut size,
        );
        if got == u32::MAX {
            return String::new();
        }
        let end = buf.iter().position(|&c| c == 0).unwrap_or(buf.len());
        String::from_utf16_lossy(&buf[..end])
    }

    unsafe fn preparsed_data(hdev: isize) -> Vec<u8> {
        let mut size: u32 = 0;
        GetRawInputDeviceInfoW(
            hdev as _,
            RIDI_PREPARSEDDATA,
            std::ptr::null_mut(),
            &raw mut size,
        );
        if size == 0 || size > 1 << 20 {
            return Vec::new();
        }
        let mut buf = vec![0u8; size as usize];
        let got = GetRawInputDeviceInfoW(
            hdev as _,
            RIDI_PREPARSEDDATA,
            buf.as_mut_ptr().cast::<c_void>(),
            &raw mut size,
        );
        if got == u32::MAX {
            return Vec::new();
        }
        buf
    }

    /// One value field of a device's input reports, with what reading it back needs.
    #[derive(Clone, Copy)]
    struct ValueField {
        field: crate::analog::Field,
        bits: u16,
    }

    /// The absolute value fields a device's input reports declare, from its preparsed data.
    unsafe fn value_fields(preparsed: &[u8]) -> Vec<ValueField> {
        if preparsed.is_empty() {
            return Vec::new();
        }
        let pp = preparsed.as_ptr() as isize;
        let mut caps: HIDP_CAPS = std::mem::zeroed();
        if HidP_GetCaps(pp, &raw mut caps) != HIDP_STATUS_SUCCESS {
            return Vec::new();
        }
        let mut n = caps.NumberInputValueCaps;
        let mut vcaps: Vec<HIDP_VALUE_CAPS> = vec![std::mem::zeroed(); usize::from(n)];
        if n == 0 || HidP_GetValueCaps(HidP_Input, vcaps.as_mut_ptr(), &raw mut n, pp) != HIDP_STATUS_SUCCESS {
            return Vec::new();
        }
        let mut out = Vec::new();
        for v in &vcaps[..usize::from(n)] {
            if v.IsAbsolute == 0 {
                continue; // a relative delta (a wheel tick) is motion, not a position
            }
            let (lo, hi) = if v.IsRange != 0 {
                (v.Anonymous.Range.UsageMin, v.Anonymous.Range.UsageMax)
            } else {
                (v.Anonymous.NotRange.Usage, v.Anonymous.NotRange.Usage)
            };
            for usage in lo..=hi {
                out.push(ValueField {
                    field: crate::analog::Field {
                        page: v.UsagePage,
                        usage,
                        logical_min: v.LogicalMin,
                        logical_max: v.LogicalMax,
                    },
                    bits: v.BitSize,
                });
            }
        }
        // Controls feed the analog model; every other declared value (a battery level, a
        // sensor) is a reading.
        out.retain(|f| f.field.logical_max > f.field.logical_min);
        out
    }

    /// Read every field this report carries. A field of another report id is skipped (the call
    /// fails for it); a signed field is sign-extended from its bit size.
    unsafe fn read_values(preparsed: &[u8], report: &mut [u8], fields: &[ValueField]) -> Vec<(crate::analog::Field, i32)> {
        let pp = preparsed.as_ptr() as isize;
        let mut out = Vec::with_capacity(fields.len());
        for f in fields {
            let mut raw: u32 = 0;
            let st = HidP_GetUsageValue(
                HidP_Input,
                f.field.page,
                0,
                f.field.usage,
                &raw mut raw,
                pp,
                report.as_mut_ptr(),
                report.len() as u32,
            );
            if st != HIDP_STATUS_SUCCESS {
                continue;
            }
            let v = if f.field.logical_min < 0 && f.bits > 0 && f.bits < 32 {
                let shift = 32 - u32::from(f.bits);
                ((raw << shift) as i32) >> shift
            } else {
                raw as i32
            };
            out.push((f.field, v));
        }
        out
    }

    /// Decode the active usages on one page from a report, given its preparsed data.
    unsafe fn decode(preparsed: &[u8], report: &mut [u8], page: u16) -> Vec<u16> {
        if preparsed.is_empty() {
            return Vec::new();
        }
        let pp = preparsed.as_ptr() as isize; // PHIDP_PREPARSED_DATA
        let max = HidP_MaxUsageListLength(HidP_Input, page, pp);
        if max == 0 {
            return Vec::new();
        }
        let mut list = vec![0u16; max as usize];
        let mut len = max;
        let st = HidP_GetUsages(
            HidP_Input,
            page,
            0,
            list.as_mut_ptr(),
            &raw mut len,
            pp,
            report.as_mut_ptr(),
            report.len() as u32,
        );
        if st == HIDP_STATUS_SUCCESS {
            list.truncate(len as usize);
            list
        } else {
            Vec::new()
        }
    }

    #[inline]
    pub(super) fn peek_thread_message(msg: &mut MSG) -> bool {
        // SAFETY: `msg` is a valid output buffer and the caller owns this thread's queue.
        unsafe { PeekMessageW(msg, std::ptr::null_mut(), 0, 0, PM_REMOVE) != 0 }
    }

    pub fn listen(
        seconds: Option<u64>,
        stop: &std::sync::atomic::AtomicBool,
        esc_stops: bool,
        mut on_event: impl FnMut(&ControlEvent),
        mut on_tick: impl FnMut() -> Duration,
    ) {
        unsafe {
            let cls: Vec<u16> = "Static\0".encode_utf16().collect();
            // A normal top-level (but never-shown) window. NOT a message-only window
            // (HWND_MESSAGE): those do not reliably receive WM_INPUT with RIDEV_INPUTSINK.
            let hwnd = CreateWindowExW(
                0,
                cls.as_ptr(),
                std::ptr::null(),
                0,
                0,
                0,
                0,
                0,
                std::ptr::null_mut(), // top-level (no parent)
                std::ptr::null_mut(),
                std::ptr::null_mut(),
                std::ptr::null(),
            );
            if hwnd.is_null() {
                println!("failed to create listener window");
                return;
            }

            // Register EVERY input collection so any control on any device is visible — keyboard,
            // mouse, gamepad/joystick, AND the original Consumer (knob/media) + Telephony (mute).
            // `RIDEV_INPUTSINK` = receive even when not foreground (the whole point of a binder).
            // `RIDEV_DEVNOTIFY` = hear removals, so a device unplugged mid-press releases.
            let rid = |page: u16, usage: u16| RAWINPUTDEVICE {
                usUsagePage: page,
                usUsage: usage,
                dwFlags: RIDEV_INPUTSINK | RIDEV_DEVNOTIFY,
                hwndTarget: hwnd,
            };
            let rids = [
                rid(0x01, 0x06), // keyboard
                rid(0x01, 0x07), // keypad
                rid(0x01, 0x02), // mouse
                rid(0x01, 0x05), // game pad
                rid(0x01, 0x04), // joystick
                rid(0x0C, 0x01), // consumer (media / knob)
                rid(0x0B, 0x05), // telephony headset
                rid(0x0B, 0x01), // telephony (mute)
            ];
            if RegisterRawInputDevices(
                rids.as_ptr(),
                rids.len() as u32,
                std::mem::size_of::<RAWINPUTDEVICE>() as u32,
            ) == 0
            {
                println!("RegisterRawInputDevices failed");
                DestroyWindow(hwnd);
                return;
            }

            struct ListenGuard {
                hwnd: HWND,
                timer: HANDLE,
                inject_id: Option<u64>,
                counted_producer: bool,
            }
            impl Drop for ListenGuard {
                fn drop(&mut self) {
                    unsafe {
                        if !self.timer.is_null() {
                            CloseHandle(self.timer);
                        }
                        if let Some(id) = self.inject_id.take() {
                            crate::controls::inject_unregister(id);
                            crate::prof::pump::forget_listener(id);
                        }
                        if self.counted_producer {
                            crate::controls::RAW_MOUSE_PRODUCERS
                                .fetch_sub(1, std::sync::atomic::Ordering::Release);
                        }
                        DestroyWindow(self.hwnd);
                    }
                    rearm_and_wake();
                    crate::controls::wake_raw_mouse_subs();
                }
            }
            let mut _listen_guard = ListenGuard {
                hwnd,
                timer: std::ptr::null_mut(),
                inject_id: None,
                counted_producer: false,
            };

            let header = std::mem::size_of::<RAWINPUTHEADER>() as u32;
            let dbg = std::env::var("NEURON_DEBUG").is_ok();
            // Keyboard/mouse Raw-Input arrives as TRANSITIONS (one key down/up), but the edge detector
            // wants a SNAPSHOT of what's currently down per device (like a HID report). So we keep the
            // live down-set per device path and emit the whole set on each change — exactly the shape
            // the HID path already produces. (HID devices report their own full state, so they skip this.)
            // Analog state per device: its value fields (read once) and what each has learned.
            let mut analog_fields: std::collections::HashMap<String, Vec<ValueField>> = std::collections::HashMap::new();
            let mut analog = crate::analog::Devices::default();
            let mut honesty: std::collections::HashMap<String, crate::honesty::Monitor> = std::collections::HashMap::new();
            // The last raw value of each non-control field, so a reading is published when it moves.
            let mut sensor_last: std::collections::HashMap<(String, u16, u16), i32> = std::collections::HashMap::new();
            // Each HID device handle's path, so a removal (which names only the handle) can be traced.
            let mut hid_paths: std::collections::HashMap<isize, String> = std::collections::HashMap::new();
            // The same for keyboards and mice, whose held state lives in `down_sets`.
            let mut kbm_paths: std::collections::HashMap<isize, String> = std::collections::HashMap::new();
            let mut wheel_rest: std::collections::HashMap<(String, bool), super::WheelAccum> =
                std::collections::HashMap::new();
            // The mouse last reported to the interceptor as active, and when.
            let mut pointer_seen: (isize, Option<Instant>) = (0, None);
            let analog_epoch = Instant::now();
            let mut down_sets: std::collections::HashMap<String, (super::Stream, Vec<(u16, u16)>)> =
                std::collections::HashMap::new();
            // Foreground window at the last tick — a change means we may have MISSED transitions (see
            // the focus-loss flush below). 0 = not yet sampled, so the first tick never flushes.
            let mut last_fg: isize = 0;
            // Injected HID sources (the Razer macro-key reader) broadcast ControlEvents here; we
            // drain them into the SAME on_event below, so they bind + dispatch like native input.
            let (inject_id, inject_rx, wake_ev) = super::inject_register();
            _listen_guard.inject_id = Some(inject_id);
            super::RAW_MOUSE_PRODUCERS.fetch_add(1, std::sync::atomic::Ordering::Release);
            _listen_guard.counted_producer = true;
            let mut n_input = 0u32;
            let mut n_hid = 0u32;
            let start = Instant::now();
            // ── measurement harness (crate::prof::pump) — NO behavior change ──────────────
            // Wraps the caller's `on_event` so the wake -> first-edge latency for THIS
            // iteration lands in the histogram exactly once, then forwards the call
            // unchanged. `iter_start`/`first_edge_pending` are reset every iteration below.
            let iter_start = std::cell::Cell::new(Instant::now());
            let first_edge_pending = std::cell::Cell::new(true);
            // ── latency instrument: the EDGE ORIGIN ────────────────────────────────────────────
            // Every edge is dispatched inside `latency::with_edge`, so the first keystroke the edge
            // causes records `PRESS_TO_OUTPUT` no matter how many threads it travels through (see
            // `crate::latency`). The origin is normally "now" (a raw-input report we are decoding
            // this instant), but an INJECTED edge was published by another thread earlier and
            // carries its own stamp — the drain loop parks it here so the wrapper uses the real
            // press time instead of restarting the clock and hiding the whole cross-thread hop.
            let origin_override: std::cell::Cell<Option<Instant>> = std::cell::Cell::new(None);
            let mut on_event = |ev: &ControlEvent| {
                if first_edge_pending.replace(false) {
                    crate::prof::pump::record_latency_us(
                        iter_start.get().elapsed().as_micros() as u64
                    );
                }
                let origin = origin_override.take().unwrap_or_else(Instant::now);
                crate::latency::with_edge(origin, || on_event(ev));
            };
            // ── blocking-wait pump setup (replaces the fixed-5ms busy poll below) ──────────────
            // `NEURON_PUMP=poll` is the field escape hatch back to the old busy sleep, in case the
            // blocking wait ever needs to be ruled out live without a rebuild. Read ONCE — the
            // env var doesn't change mid-run.
            let use_wait = std::env::var("NEURON_PUMP").map_or(true, |v| v != "poll");
            // THIS listener's own wake event (minted by `inject_register` above; see `wake_pump`'s
            // note on why each listener needs its own). A producer `SetEvent`s it to turn queued
            // work into an instant wake instead of waiting out the cadence. May be 0 (null) if
            // `CreateEventW` failed; the wait below just omits it from the handle set then.
            let wake: HANDLE = wake_ev as HANDLE;
            // A high-resolution waitable timer for TURBO cadences (~8ms): `MsgWaitForMultipleObjectsEx`'s
            // own millisecond timeout is too coarse to hit those reliably. A null return (old
            // Windows, or the rare allocation failure) just degrades: turbo iterations fall back
            // to the plain millisecond timeout in `plan_wait` — still far better than the fixed
            // 5ms sleep it replaces. Created once, closed after the loop.
            let timer: HANDLE = if use_wait {
                CreateWaitableTimerExW(
                    std::ptr::null(),
                    std::ptr::null(),
                    CREATE_WAITABLE_TIMER_HIGH_RESOLUTION,
                    TIMER_ALL_ACCESS,
                )
            } else {
                std::ptr::null_mut()
            };
            _listen_guard.timer = timer;
            'listen: while seconds.is_none_or(|s| start.elapsed().as_secs() < s) {
                iter_start.set(Instant::now());
                first_edge_pending.set(true);
                // A GUI worker thread (or any caller of `listen_until`) flips this to tear the
                // loop down cleanly from another thread; the CLI passes a flag that is never set.
                if stop.load(std::sync::atomic::Ordering::Relaxed) {
                    break;
                }
                // ESC ends INTERACTIVE listens only (watch / press-to-bind). A resident engine
                // (the GUI's live dispatch) must survive ESC — it's the weave-cancel key AND the
                // close-the-game-menu key; dying on it silently killed every cast until restart.
                if esc_stops && (GetAsyncKeyState(0x1B) as u16 & 0x8000) != 0 {
                    break;
                }
                // A transient listener ended and left the process registration pointing at its
                // dead window — take the collections back (see REARM above).
                if REARM.swap(false, std::sync::atomic::Ordering::Relaxed) {
                    RegisterRawInputDevices(
                        rids.as_ptr(),
                        rids.len() as u32,
                        std::mem::size_of::<RAWINPUTDEVICE>() as u32,
                    );
                    crate::capture::note_key_transition();
                }
                let mut msg: MSG = std::mem::zeroed();
                let mut got_msg = false; // prof: this iteration's wake-reason (see record_wake below)
                // MsgWaitForMultipleObjectsEx watches this THREAD's whole queue. Drain the
                // same queue: filtering PeekMessage to `hwnd` leaves a thread message or a
                // second window's message pending, so MWMO_INPUTAVAILABLE returns at once
                // forever and the resident dispatch worker burns a core while idle.
                // A finite batch lets stop, command delivery and periodic safety work run
                // even if a high-report-rate device keeps the message queue nonempty.
                let mut message_budget = 256;
                while message_budget > 0 && peek_thread_message(&mut msg) {
                    message_budget -= 1;
                    if msg.message == WM_QUIT {
                        break 'listen;
                    }
                    if msg.hwnd == hwnd && msg.message == WM_INPUT_DEVICE_CHANGE && msg.wParam == GIDC_REMOVAL {
                        // A HID device left: whatever it held is released, and what was learned
                        // about it (sticks, shapes, a descriptor verdict) starts afresh on replug.
                        // A keyboard or mouse that leaves mid-press releases what it held, or
                        // the next press of that control would read as already down.
                        if let Some(path) = kbm_paths.remove(&(msg.lParam as isize)) {
                            if let Some((stream, set)) = down_sets.remove(&path) {
                                if !set.is_empty() {
                                    let pid = super::source_pid(&pid_from_path(&path));
                                    super::note_held(&path, pid, stream, &[]);
                                    on_event(&ControlEvent { pid, stream, hits: Vec::new(), raw: Vec::new() });
                                }
                            }
                        }
                        if let Some(path) = hid_paths.remove(&(msg.lParam as isize)) {
                            let pid = super::source_pid(&pid_from_path(&path));
                            crate::analog::publish_sticks(&path, Vec::new());
                            crate::sensors::forget(&path);
                            sensor_last.retain(|(p, _, _), _| *p != path);
                            analog.forget(&path);
                            analog_fields.remove(&path);
                            honesty.remove(&path);
                            let stream = super::Stream::Collection(super::collection_id(&path));
                            super::note_held(&path, pid, stream, &[]);
                            on_event(&ControlEvent { pid, stream, hits: Vec::new(), raw: Vec::new() });
                        }
                    }
                    if msg.hwnd == hwnd && msg.message == WM_INPUT {
                        got_msg = true;
                        n_input += 1;
                        let mut size: u32 = 0;
                        GetRawInputData(
                            msg.lParam as HRAWINPUT,
                            RID_INPUT,
                            std::ptr::null_mut(),
                            &raw mut size,
                            header,
                        );
                        if size > 0 && size < 4096 {
                            let mut buf = vec![0u8; size as usize];
                            let got = GetRawInputData(
                                msg.lParam as HRAWINPUT,
                                RID_INPUT,
                                buf.as_mut_ptr().cast::<c_void>(),
                                &raw mut size,
                                header,
                            );
                            if got != u32::MAX && got > 0 {
                                let ri = &*buf.as_ptr().cast::<RAWINPUT>();
                                let hdev = ri.header.hDevice as isize;
                                match ri.header.dwType {
                                    // ── ANY HID device: gamepad, multi-button mouse, the headset knob,
                                    // an oddball controller. No vendor filter, every probed page decoded.
                                    RIM_TYPEHID => 'hid: {
                                        n_hid += 1;
                                        let path = hid_paths.entry(hdev).or_insert_with(|| device_path(hdev)).clone();
                                        let n =
                                            (ri.data.hid.dwSizeHid * ri.data.hid.dwCount) as usize;
                                        if dbg {
                                            let bytes = std::slice::from_raw_parts(
                                                ri.data.hid.bRawData.as_ptr(),
                                                n.min(16),
                                            );
                                            let hex: String =
                                                bytes.iter().map(|b| format!("{b:02X} ")).collect();
                                            eprintln!("    [dbg] HID ev {n}B  {hex}  dev={path}");
                                        }
                                        let mut report = std::slice::from_raw_parts(
                                            ri.data.hid.bRawData.as_ptr(),
                                            n,
                                        )
                                        .to_vec();
                                        // An XInput-compatible HID shadow ("IG_" in its path) is
                                        // withheld from background Raw Input, and GameInput serves
                                        // it; so does any pad GameInput already delivers.
                                        if crate::gameinput::running()
                                            && (path.to_ascii_lowercase().contains("&ig_")
                                                || u16::from_str_radix(&pid_from_path(&path), 16).is_ok_and(crate::gameinput::owns))
                                        {
                                            break 'hid;
                                        }
                                        let pp = preparsed_data(hdev);
                                        let mut hits = Vec::new();
                                        // A device whose descriptor doesn't describe its stream is
                                        // decoded by its layout file instead (see `layout`).
                                        let ids = u16::from_str_radix(&vid_from_path(&path), 16)
                                            .ok()
                                            .zip(u16::from_str_radix(&pid_from_path(&path), 16).ok());
                                        let layout = ids.and_then(|(vid, pid)| crate::layout::find(vid, pid).map(|l| (l, vid, pid)));
                                        if let Some((layout, vid, pid)) = layout {
                                            let Some(pad) = layout.decode(&report) else {
                                                break 'hid; // a report the layout doesn't describe
                                            };
                                            crate::layout::note_report(vid, pid);
                                            hits.extend(pad.button_hits());
                                            let now = analog_epoch.elapsed().as_millis() as u64;
                                            let dev = analog.device(&path);
                                            hits.extend(dev.observe(&pad.values(), now));
                                            crate::analog::publish_sticks(&path, dev.sticks());
                                        } else {
                                            // The HidP usage walk across every probed page — the
                                            // only real CPU on the pump's receive path.
                                            let _t = crate::latency::start(&crate::latency::RAW_DECODE);
                                            for &page in &PROBE_PAGES {
                                                for u in decode(&pp, &mut report, page) {
                                                    hits.push((page, u));
                                                }
                                            }
                                            // Sticks, triggers, hats: controls learned from the
                                            // descriptor's value fields (see `analog`).
                                            let fields = analog_fields
                                                .entry(path.clone())
                                                .or_insert_with(|| value_fields(&pp));
                                            let mut sticks = Vec::new();
                                            if !fields.is_empty() {
                                                let values = read_values(&pp, &mut report, fields);
                                                for &(field, raw) in values.iter().filter(|(f, _)| !f.is_control()) {
                                                    if sensor_last.insert((path.clone(), field.page, field.usage), raw) != Some(raw) {
                                                        let (key, reading) = crate::sensors::from_field(&field, raw);
                                                        crate::sensors::publish(&path, &key, reading);
                                                    }
                                                }
                                                let now = analog_epoch.elapsed().as_millis() as u64;
                                                let dev = analog.device(&path);
                                                hits.extend(dev.observe(&values, now));
                                                sticks = dev.sticks();
                                            }
                                            // A stream its descriptor doesn't describe feeds no binds
                                            // and aims nothing.
                                            let now = analog_epoch.elapsed().as_millis() as u64;
                                            let monitor = honesty.entry(path.clone()).or_default();
                                            let was = monitor.is_dishonest();
                                            if !monitor.observe(&hits, now) {
                                                if !was {
                                                    eprintln!("[controls] {path}: reports don't match the device's descriptor; ignoring its controls (needs a layout file)");
                                                }
                                                hits.clear();
                                                sticks.clear();
                                            }
                                            crate::analog::publish_sticks(&path, sticks);
                                        }
                                        let pid = super::source_pid(&pid_from_path(&path));
                                        let stream = super::Stream::Collection(super::collection_id(&path));
                                        super::note_held(&path, pid, stream, &hits);
                                        on_event(&ControlEvent {
                                            pid,
                                            stream,
                                            hits,
                                            raw: report,
                                        });
                                    }
                                    // ── ANY keyboard: read the SCANCODE (the physical key — layout-proof,
                                    // never the VKey) → a HID 0x07 usage, and emit the device's full
                                    // currently-down set (the edge detector diffs snapshots).
                                    RIM_TYPEKEYBOARD => {
                                        let kb = &ri.data.keyboard;
                                        // skip Windows' synthetic shim events (key-overrun / the fake
                                        // shift injected around the numpad) — no real key behind them —
                                        // and neuron's own action output, which is never a trigger.
                                        if kb.VKey != 0xFF
                                            && kb.MakeCode != 0
                                            && kb.ExtraInformation as usize != crate::action::ACTION_SYNTH_SIG
                                        {
                                            let e0 = (kb.Flags & RI_KEY_E0) != 0;
                                            let up = (kb.Flags & RI_KEY_BREAK) != 0;
                                            let key = match scancode_to_usage(kb.MakeCode, e0) {
                                                Some(u) => (0x07u16, u),
                                                None => (
                                                    0xFF07u16,
                                                    kb.MakeCode | if e0 { 0x100 } else { 0 },
                                                ),
                                            };
                                            let path = device_path(hdev);
                                            if hdev != 0 {
                                                kbm_paths.insert(hdev, path.clone());
                                            }
                                            // DEVICE-SIDE REMAP SHIM: feed every raw keyboard edge
                                            // (with its source pid) to the interceptor so it can
                                            // attribute a hook-swallowed keystroke and inject the
                                            // remapped key. No-op unless armed (see `intercept`).
                                            {
                                                let physkey =
                                                    kb.MakeCode | if e0 { 0x100 } else { 0 };
                                                // The shim's door canonicalizes; hand it the raw
                                                // pid off the wire rather than canonicalizing here
                                                // too (one door, not a convention repeated at
                                                // every call site).
                                                let pid = u16::from_str_radix(
                                                    &pid_from_path(&path),
                                                    16,
                                                )
                                                .unwrap_or(0);
                                                crate::intercept::on_raw_keyboard(physkey, !up, pid);
                                            }
                                            // A firmware-reassigned button still binds by its stock
                                            // key: map what it emitted back to the physical button.
                                            // A private key is the hook's to deliver, so it is dropped
                                            // here while the hook takes it; otherwise (mid-capture,
                                            // disarmed) it arrives here and reads as its button.
                                            let raw_pid = u16::from_str_radix(&pid_from_path(&path), 16).unwrap_or(0);
                                            let instance = crate::transport::path_instance(&path);
                                            let private = key.0 == 0x07
                                                && crate::buttons::is_private(raw_pid, key.1)
                                                && crate::intercept::takes_private_keys();
                                            let key = match key {
                                                (0x07, u) => (0x07, crate::buttons::translate_instance(raw_pid, &instance, u)),
                                                other => other,
                                            };
                                            let (_, set) = down_sets.entry(path.clone()).or_insert((super::Stream::Keyboard, Vec::new()));
                                            let changed = if private {
                                                false
                                            } else if up {
                                                let before = set.len();
                                                set.retain(|&k| k != key);
                                                set.len() != before
                                            } else if !set.contains(&key) {
                                                set.push(key);
                                                true
                                            } else {
                                                false // auto-repeat: already down, no new edge
                                            };
                                            if changed {
                                                let pid = super::source_pid(&pid_from_path(&path));
                                                super::note_held(
                                                    &path,
                                                    pid,
                                                    super::Stream::Keyboard,
                                                    set,
                                                );
                                                on_event(&ControlEvent {
                                                    pid,
                                                    stream: super::Stream::Keyboard,
                                                    hits: set.clone(),
                                                    raw: Vec::new(),
                                                });
                                            }
                                        }
                                    }
                                    // ── ANY mouse: the 5 standard buttons (L/R/M + 2 side) as Button-page
                                    // usages, same down-set snapshot model as the keyboard.
                                    RIM_TYPEMOUSE => {
                                        let flags =
                                            ri.data.mouse.Anonymous.Anonymous.usButtonFlags;
                                        let button_data =
                                            ri.data.mouse.Anonymous.Anonymous.usButtonData;
                                        if super::raw_mouse_tap_active() {
                                            super::publish_raw_mouse(super::RawMouseSample {
                                                dx: ri.data.mouse.lLastX,
                                                dy: ri.data.mouse.lLastY,
                                                button_flags: flags,
                                                button_data,
                                                time_ms: msg.time,
                                            });
                                        }
                                        // Any physical movement, click or scroll that reached the desktop
                                        // marks its pointer active; `hdev == 0` is synthetic and
                                        // ignored so injected events never spoof physical mice.
                                        let now = Instant::now();
                                        if hdev != 0
                                            && (flags != 0
                                                || pointer_seen.0 != hdev
                                                || pointer_seen.1.is_none_or(|at| {
                                                    now.duration_since(at) >= Duration::from_millis(10)
                                                }))
                                        {
                                            let path = kbm_paths
                                                .entry(hdev)
                                                .or_insert_with(|| device_path(hdev));
                                            let source = super::source_pid(&pid_from_path(path));
                                            crate::intercept::on_raw_pointer_device(source);
                                            pointer_seen = (hdev, Some(now));
                                        }
                                        if flags != 0 {
                                            // (down-bit, up-bit, button number) for buttons 1..=5
                                            const BTN: [(u16, u16, u16); 5] = [
                                                (0x0001, 0x0002, 1),
                                                (0x0004, 0x0008, 2),
                                                (0x0010, 0x0020, 3),
                                                (0x0040, 0x0080, 4),
                                                (0x0100, 0x0200, 5),
                                            ];
                                            let path = device_path(hdev);
                                            // MOUSE-SIDE REMAP SHIM: feed middle/X button edges
                                            // (with their canonical source pid) to the
                                            // interceptor so it can attribute a hook-swallowed
                                            // click and replay unclaimed-device ones. The twin
                                            // of the keyboard feed above; no-op unless armed.
                                            {
                                                // Raw pid; `on_raw_mouse` canonicalizes at its door.
                                                let pid = u16::from_str_radix(
                                                    &pid_from_path(&path),
                                                    16,
                                                )
                                                .unwrap_or(0);
                                                for &(d, u, n) in &BTN {
                                                    if n == 1 || (3..=5).contains(&n) {
                                                        if flags & d != 0 {
                                                            crate::intercept::on_raw_mouse(
                                                                n, true, pid,
                                                            );
                                                        }
                                                        if flags & u != 0 {
                                                            crate::intercept::on_raw_mouse(
                                                                n, false, pid,
                                                            );
                                                        }
                                                    }
                                                }
                                            }
                                            if hdev != 0 {
                                                kbm_paths.insert(hdev, path.clone());
                                            }
                                            let (_, set) = down_sets.entry(path.clone()).or_insert((super::Stream::Pointer, Vec::new()));
                                            let pid = super::source_pid(&pid_from_path(&path));
                                            // Presses, then releases, each published on its own: a
                                            // report that carries both edges of one click must still
                                            // show the button down once.
                                            for phase in [true, false] {
                                                let mut changed = false;
                                                for &(d, u, n) in &BTN {
                                                    let key = (0x09u16, n);
                                                    if phase && flags & d != 0 && !set.contains(&key) {
                                                        set.push(key);
                                                        changed = true;
                                                    }
                                                    if !phase && flags & u != 0 {
                                                        let before = set.len();
                                                        set.retain(|&k| k != key);
                                                        changed |= set.len() != before;
                                                    }
                                                }
                                                if changed {
                                                    super::note_held(&path, pid, super::Stream::Pointer, set);
                                                    on_event(&ControlEvent {
                                                        pid,
                                                        stream: super::Stream::Pointer,
                                                        hits: set.clone(),
                                                        raw: Vec::new(),
                                                    });
                                                }
                                            }
                                            // A wheel notch or tilt: one press and release of its
                                            // wheel control per whole notch. usButtonData is the
                                            // signed delta.
                                            const RI_MOUSE_WHEEL: u16 = 0x0400;
                                            const RI_MOUSE_HWHEEL: u16 = 0x0800;
                                            let delta = ri.data.mouse.Anonymous.Anonymous.usButtonData as i16;
                                            let axis = if flags & RI_MOUSE_WHEEL != 0 {
                                                Some(true)
                                            } else if flags & RI_MOUSE_HWHEEL != 0 {
                                                Some(false)
                                            } else {
                                                None
                                            };
                                            let notches = axis.map_or(0, |vertical| {
                                                wheel_rest.entry((path.clone(), vertical)).or_default().add(delta)
                                            });
                                            let wheel = axis.and_then(|vertical| super::wheel_usage(vertical, notches));
                                            for usage in std::iter::repeat_n(wheel, notches.unsigned_abs() as usize).flatten() {
                                                let key = (super::WHEEL_PAGE, usage);
                                                for down in [true, false] {
                                                    if down {
                                                        set.push(key);
                                                    } else {
                                                        set.retain(|&k| k != key);
                                                    }
                                                    super::note_held(&path, pid, super::Stream::Pointer, set);
                                                    on_event(&ControlEvent {
                                                        pid,
                                                        stream: super::Stream::Pointer,
                                                        hits: set.clone(),
                                                        raw: Vec::new(),
                                                    });
                                                }
                                            }
                                        }
                                    }
                                    _ => {}
                                }
                            }
                        }
                    }
                    TranslateMessage(&raw const msg);
                    DispatchMessageW(&raw const msg);
                }
                // FOCUS-LOSS SAFETY NET (the down-set's teardown, mirroring the engine's focus-loss
                // release_all): a key/button released while another app — or the secure desktop /
                // lock screen, where Raw Input pauses — held focus may never reach this background
                // sink. That leaves a PHANTOM "still down" in the synthesized down-set, which then
                // SWALLOWS that control's next press (the snapshot already thinks it's held) and can
                // strand a held HyperShift layer or remapped output key. Keyboard/mouse arrive as
                // transitions and can't self-correct (HID devices send a full snapshot each frame, so
                // they do and aren't tracked here). When the foreground window changes we can no longer
                // trust the down-set, so flush it: emit an all-released report per device (the edge
                // detector raises the Up edges → layers/remaps/momentary all release), then forget the
                // stale state so the next real press registers cleanly.
                let fg = GetForegroundWindow() as isize;
                if last_fg != 0 && fg != last_fg {
                    crate::intercept::stand_down_taken();
                    if !down_sets.is_empty() {
                        let stale: Vec<(String, super::Stream)> = down_sets
                            .iter()
                            .filter(|(_, (_, set))| !set.is_empty())
                            .map(|(path, (stream, _))| (path.clone(), *stream))
                            .collect();
                        down_sets.clear();
                        for (path, stream) in stale {
                            let pid = super::source_pid(&pid_from_path(&path));
                            super::note_held(&path, pid, stream, &[]);
                            on_event(&ControlEvent {
                                pid,
                                stream,
                                hits: Vec::new(),
                                raw: Vec::new(),
                            });
                        }
                    }
                }
                last_fg = fg;
                // Drain injected events (Razer macro keys + future HID readers) through the same
                // on_event path as Raw Input — captured to bind, dispatched to fire, identically.
                // An injected control arrives on `inject_rx` + the listener WAKE EVENT, not the Win32
                // message queue, so it counts as INPUT for the wake-reason diagnostic just like a
                // WM_INPUT does — recording that here (after this drain, not before) is what keeps a
                // macro-key / HID mic-tap wake from being mislabelled `tick_only`.
                let mut got_input = got_msg;
                for inj in inject_rx.try_iter() {
                    got_input = true;
                    // The cross-thread delivery cost (channel + SetEvent + the scheduler actually
                    // running this pump). A starved pump — the classic "my macro fired late while a
                    // game had the CPU" — reads out HERE and nowhere else.
                    crate::latency::INJECT_HOP.record(inj.at.elapsed());
                    // Dispatch against the ORIGINAL press time, not now (see `origin_override`).
                    origin_override.set(Some(inj.at));
                    on_event(&inj.ev);
                }
                crate::prof::pump::record_wake(got_input);
                // The returned cadence is the max time this pump should wait before its next tick
                // (turbo→~8ms, mic/appfocus-bound→50ms, idle→1000ms) — `plan_wait` turns it into a
                // concrete Win32 wait recipe below.
                let cadence = on_tick();
                // Starvation watchdog, per THIS listener and cadence-aware: a gap far beyond `cadence`
                // means this pump is genuinely stalled. Keyed by `inject_id` + the cadence so a
                // healthy concurrent listener can't mask it, and the variable idle cadence (up to
                // ~1s) is never mistaken for starvation. See prof::pump.
                crate::prof::pump::record_tick(
                    inject_id,
                    cadence.as_millis().min(u128::from(u32::MAX)) as u32,
                );
                if use_wait {
                    let plan = super::plan_wait(cadence);
                    // Built fresh each iteration (cheap — at most 2 handles): which ones are live
                    // depends on this iteration's plan.
                    let mut handles: [HANDLE; 2] = [std::ptr::null_mut(), std::ptr::null_mut()];
                    let mut n: u32 = 0;
                    if !wake.is_null() {
                        handles[n as usize] = wake;
                        n += 1;
                    }
                    if plan.use_timer && !timer.is_null() {
                        // Relative (negative) due time — see `WaitPlan::due_100ns`'s doc.
                        SetWaitableTimer(timer, &raw const plan.due_100ns, 0, None, std::ptr::null(), 0);
                        handles[n as usize] = timer;
                        n += 1;
                    } else if !timer.is_null() {
                        // Not a turbo iteration — make sure a PRIOR turbo iteration's still-armed
                        // timer can't spuriously signal into this (longer) wait.
                        CancelWaitableTimer(timer);
                    }
                    let ptr = if n == 0 {
                        std::ptr::null()
                    } else {
                        handles.as_ptr()
                    };
                    // `MWMO_INPUTAVAILABLE` is MANDATORY: without it, input already sitting in the
                    // queue (peeked-but-not-yet-removed) does NOT wake the wait — a keypress reads
                    // as "stuck" until some unrelated wake. `QS_ALLINPUT` is what makes hardware-event
                    // latency ~0 (any input returns the wait immediately); `wake` is what makes a
                    // queued LiveCommand return it immediately too.
                    // How long this pump actually sits blocked. Not a latency reading — an
                    // IDLE-HEALTH one: if this collapses toward zero the pump has started
                    // busy-spinning, which is the CPU-and-battery regression the blocking wait
                    // exists to prevent, and it would otherwise be invisible from the outside.
                    let waited = Instant::now();
                    let r = MsgWaitForMultipleObjectsEx(
                        n,
                        ptr,
                        plan.timeout_ms,
                        QS_ALLINPUT,
                        MWMO_INPUTAVAILABLE,
                    );
                    crate::latency::PUMP_BLOCKED.record(waited.elapsed());
                    if r == WAIT_FAILED {
                        // Never busy-spin on an error path — degrade to (at worst) a short sleep.
                        std::thread::sleep(Duration::from_millis(1));
                    }
                } else {
                    // NEURON_PUMP=poll — the old fixed busy-poll, kept as the field escape hatch.
                    std::thread::sleep(Duration::from_millis(5));
                }
            }
            if dbg {
                eprintln!("    [dbg] WM_INPUT msgs={n_input}  HID events={n_hid}");
            }
            drop(_listen_guard);
        }
    }
}

#[cfg(test)]
mod sidecar_scope_tests {
    use super::*;

    /// A profile's binds ride WITH the profile. `gui.rules.toml` is the app's own always-on set;
    /// every `<name>.rules.toml` belongs to the profile of that name and is live only while it's
    /// active. Before this, every sidecar folded into the spine unconditionally: importing two
    /// Synapse profiles put both keymaps on your keyboard at once, and deleting a profile left its
    /// binds firing with no UI able to remove them. The import wizard's own status line already
    /// promised the opposite ("press apply on the profile to make it live").
    #[test]
    fn only_the_active_profiles_sidecar_is_live() {
        assert!(sidecar_is_live(GUI_RULES_FILE, ""), "the GUI's own set is always live");
        assert!(sidecar_is_live(GUI_RULES_FILE, "fps"));

        assert!(sidecar_is_live("fps.rules.toml", "fps"));
        assert!(!sidecar_is_live("fps.rules.toml", "chill"));
        assert!(
            !sidecar_is_live("fps.rules.toml", ""),
            "with no profile active a profile's binds are not live"
        );
    }

    /// The stem is compared on the canonical on-disk key, because the sidecar's name is already
    /// sanitized while the active profile is a display name that may not be ("FPS/competitive"
    /// lives at `FPS_competitive.rules.toml`), and Windows filenames are case-insensitive.
    #[test]
    fn sidecar_scope_compares_the_on_disk_key_not_the_raw_name() {
        assert!(sidecar_is_live("FPS_competitive.rules.toml", "FPS/competitive"));
        assert!(sidecar_is_live("Valorant.rules.toml", "valorant"));
        assert!(!sidecar_is_live("apex.rules.toml", "valorant"));
        // a file that isn't a sidecar at all never qualifies.
        assert!(!sidecar_is_live("fps.toml", "fps"));
    }

    /// Auto-switch routing is NOT folded into the engine — see the note in `build_runtime_from`.
    /// The executor fires every matching rule, so two overlapping needles used to apply two
    /// profiles back-to-back with the last one winning. The table lives on the Runtime instead.
    #[test]
    fn app_rules_do_not_become_engine_rules() {
        use crate::profile::{AppRule, AppRules};
        let apps = AppRules {
            default: Some("everyday".into()),
            rules: vec![
                AppRule {
                    app: "chrome".into(),
                    profile: "chill".into(),
                },
                AppRule {
                    app: "rome".into(),
                    profile: "fps".into(),
                },
            ],
        };
        let rt = build_runtime_from(
            &Bindings::default(),
            &CastConfig::default(),
            &apps,
            &[],
        );
        assert!(
            !rt.engine
                .rules
                .iter()
                .any(|r| matches!(r.trigger, Trigger::AppFocus { .. })),
            "routing is a table, not a set of binds — otherwise all matches fire and last wins"
        );
        assert_eq!(rt.app_rules.rules.len(), 2, "the table rides on the Runtime");
        // and the poll stays alive even though no AppFocus RULE exists any more.
        assert!(rt.needs_periodic_poll(), "auto-switch still needs the foreground poll");
    }
}
