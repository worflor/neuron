// SPDX-FileCopyrightText: 2026 Woflo Labs
// SPDX-License-Identifier: GPL-3.0-or-later
// Additional permission: Neuron-Woflo exception; see repository-root LICENSE.md.

//! Linux evdev/uinput boundary. The live listener owns physical devices; actions only write to
//! this module's virtual device after the process-wide input arm gate has been opened.

use evdev::uinput::VirtualDevice;
use evdev::{AttributeSet, Device, EventType, InputEvent, KeyCode, RelativeAxisCode};
use std::sync::{mpsc, Mutex, OnceLock};
use std::sync::atomic::{AtomicBool, AtomicI32, Ordering};
use crate::registry::CanonicalPid;
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};

// HID keyboard-page usages and Linux input-event codes. The table is deliberately bidirectional:
// a key captured on Linux gets the same portable HID trigger a Windows Raw-Input capture gets.
const KEYS: &[(u16, KeyCode)] = &[
    (0x04, KeyCode::KEY_A), (0x05, KeyCode::KEY_B), (0x06, KeyCode::KEY_C),
    (0x07, KeyCode::KEY_D), (0x08, KeyCode::KEY_E), (0x09, KeyCode::KEY_F),
    (0x0A, KeyCode::KEY_G), (0x0B, KeyCode::KEY_H), (0x0C, KeyCode::KEY_I),
    (0x0D, KeyCode::KEY_J), (0x0E, KeyCode::KEY_K), (0x0F, KeyCode::KEY_L),
    (0x10, KeyCode::KEY_M), (0x11, KeyCode::KEY_N), (0x12, KeyCode::KEY_O),
    (0x13, KeyCode::KEY_P), (0x14, KeyCode::KEY_Q), (0x15, KeyCode::KEY_R),
    (0x16, KeyCode::KEY_S), (0x17, KeyCode::KEY_T), (0x18, KeyCode::KEY_U),
    (0x19, KeyCode::KEY_V), (0x1A, KeyCode::KEY_W), (0x1B, KeyCode::KEY_X),
    (0x1C, KeyCode::KEY_Y), (0x1D, KeyCode::KEY_Z),
    (0x1E, KeyCode::KEY_1), (0x1F, KeyCode::KEY_2), (0x20, KeyCode::KEY_3),
    (0x21, KeyCode::KEY_4), (0x22, KeyCode::KEY_5), (0x23, KeyCode::KEY_6),
    (0x24, KeyCode::KEY_7), (0x25, KeyCode::KEY_8), (0x26, KeyCode::KEY_9),
    (0x27, KeyCode::KEY_0), (0x28, KeyCode::KEY_ENTER), (0x29, KeyCode::KEY_ESC),
    (0x2A, KeyCode::KEY_BACKSPACE), (0x2B, KeyCode::KEY_TAB),
    (0x2C, KeyCode::KEY_SPACE), (0x2D, KeyCode::KEY_MINUS),
    (0x2E, KeyCode::KEY_EQUAL), (0x2F, KeyCode::KEY_LEFTBRACE),
    (0x30, KeyCode::KEY_RIGHTBRACE), (0x31, KeyCode::KEY_BACKSLASH),
    (0x32, KeyCode::KEY_102ND), (0x33, KeyCode::KEY_SEMICOLON),
    (0x34, KeyCode::KEY_APOSTROPHE), (0x35, KeyCode::KEY_GRAVE),
    (0x36, KeyCode::KEY_COMMA), (0x37, KeyCode::KEY_DOT),
    (0x38, KeyCode::KEY_SLASH), (0x39, KeyCode::KEY_CAPSLOCK),
    (0x3A, KeyCode::KEY_F1), (0x3B, KeyCode::KEY_F2), (0x3C, KeyCode::KEY_F3),
    (0x3D, KeyCode::KEY_F4), (0x3E, KeyCode::KEY_F5), (0x3F, KeyCode::KEY_F6),
    (0x40, KeyCode::KEY_F7), (0x41, KeyCode::KEY_F8), (0x42, KeyCode::KEY_F9),
    (0x43, KeyCode::KEY_F10), (0x44, KeyCode::KEY_F11), (0x45, KeyCode::KEY_F12),
    (0x46, KeyCode::KEY_SYSRQ), (0x47, KeyCode::KEY_SCROLLLOCK),
    (0x48, KeyCode::KEY_PAUSE), (0x49, KeyCode::KEY_INSERT),
    (0x4A, KeyCode::KEY_HOME), (0x4B, KeyCode::KEY_PAGEUP),
    (0x4C, KeyCode::KEY_DELETE), (0x4D, KeyCode::KEY_END),
    (0x4E, KeyCode::KEY_PAGEDOWN), (0x4F, KeyCode::KEY_RIGHT),
    (0x50, KeyCode::KEY_LEFT), (0x51, KeyCode::KEY_DOWN),
    (0x52, KeyCode::KEY_UP), (0x53, KeyCode::KEY_NUMLOCK),
    (0x54, KeyCode::KEY_KPSLASH), (0x55, KeyCode::KEY_KPASTERISK),
    (0x56, KeyCode::KEY_KPMINUS), (0x57, KeyCode::KEY_KPPLUS),
    (0x58, KeyCode::KEY_KPENTER), (0x59, KeyCode::KEY_KP1),
    (0x5A, KeyCode::KEY_KP2), (0x5B, KeyCode::KEY_KP3),
    (0x5C, KeyCode::KEY_KP4), (0x5D, KeyCode::KEY_KP5),
    (0x5E, KeyCode::KEY_KP6), (0x5F, KeyCode::KEY_KP7),
    (0x60, KeyCode::KEY_KP8), (0x61, KeyCode::KEY_KP9),
    (0x62, KeyCode::KEY_KP0), (0x63, KeyCode::KEY_KPDOT),
    (0x65, KeyCode::KEY_COMPOSE),
    (0x68, KeyCode::KEY_F13), (0x69, KeyCode::KEY_F14),
    (0x6A, KeyCode::KEY_F15), (0x6B, KeyCode::KEY_F16),
    (0x6C, KeyCode::KEY_F17), (0x6D, KeyCode::KEY_F18),
    (0x6E, KeyCode::KEY_F19), (0x6F, KeyCode::KEY_F20),
    (0x70, KeyCode::KEY_F21), (0x71, KeyCode::KEY_F22),
    (0x72, KeyCode::KEY_F23), (0x73, KeyCode::KEY_F24),
    (0xE0, KeyCode::KEY_LEFTCTRL), (0xE1, KeyCode::KEY_LEFTSHIFT),
    (0xE2, KeyCode::KEY_LEFTALT), (0xE3, KeyCode::KEY_LEFTMETA),
    (0xE4, KeyCode::KEY_RIGHTCTRL), (0xE5, KeyCode::KEY_RIGHTSHIFT),
    (0xE6, KeyCode::KEY_RIGHTALT), (0xE7, KeyCode::KEY_RIGHTMETA),
];

pub fn keycode_for_usage(usage: u16) -> Option<u16> {
    KEYS.iter().find(|(u, _)| *u == usage).map(|(_, k)| k.0)
}

/// The reverse of [`keycode_for_usage`]: an evdev keycode back to its HID usage. Needed wherever a
/// platform's events arrive as keycodes while the rest of neuron speaks usages — the private-button
/// pool (firmware-assigned F13..F24) is the live consumer.
pub fn usage_for_keycode(keycode: u16) -> Option<u16> {
    KEYS.iter().find(|(_, k)| k.0 == keycode).map(|(u, _)| *u)
}

pub fn keycode_for_name(name: &str) -> Option<u16> {
    if let Some(usage) = crate::action::hid_usage_for_key(name) {
        return keycode_for_usage(u16::from(usage));
    }
    let name = name.trim().to_ascii_lowercase();
    if let Some(digit) = name.strip_prefix("num").and_then(|n| n.parse::<u16>().ok()) {
        if digit <= 9 {
            return keycode_for_usage(if digit == 0 { 0x62 } else { 0x58 + digit });
        }
    }
    Some(match name.as_str() {
        "num*" => KeyCode::KEY_KPASTERISK.0,
        "num+" => KeyCode::KEY_KPPLUS.0,
        "num-" => KeyCode::KEY_KPMINUS.0,
        "num." => KeyCode::KEY_KPDOT.0,
        "num/" => KeyCode::KEY_KPSLASH.0,
        "media-play-pause" | "media-play" | "play-pause" => KeyCode::KEY_PLAYPAUSE.0,
        "media-stop" => KeyCode::KEY_STOPCD.0,
        "media-next" => KeyCode::KEY_NEXTSONG.0,
        "media-prev" | "media-previous" => KeyCode::KEY_PREVIOUSSONG.0,
        "volume-up" => KeyCode::KEY_VOLUMEUP.0,
        "volume-down" => KeyCode::KEY_VOLUMEDOWN.0,
        "volume-mute" => KeyCode::KEY_MUTE.0,
        "browser-back" => KeyCode::KEY_BACK.0,
        "browser-forward" => KeyCode::KEY_FORWARD.0,
        "browser-refresh" => KeyCode::KEY_REFRESH.0,
        _ => return None,
    })
}

pub fn keycode_for_vk(vk: u16) -> Option<u16> {
    keycode_for_name(&crate::action::key_param_for_vk(vk))
}

pub fn hit_for_keycode(code: u16) -> (u16, u16) {
    if let Some((usage, _)) = KEYS.iter().find(|(_, k)| k.0 == code) {
        return (0x07, *usage);
    }
    match code {
        0x110..=0x114 => (0x09, code - 0x10F),
        c if c == KeyCode::KEY_VOLUMEUP.0 => (0x0C, 0xE9),
        c if c == KeyCode::KEY_VOLUMEDOWN.0 => (0x0C, 0xEA),
        c if c == KeyCode::KEY_MUTE.0 => (0x0C, 0xE2),
        c if c == KeyCode::KEY_PLAYPAUSE.0 => (0x0C, 0xCD),
        c if c == KeyCode::KEY_NEXTSONG.0 => (0x0C, 0xB5),
        c if c == KeyCode::KEY_PREVIOUSSONG.0 => (0x0C, 0xB6),
        c if c == KeyCode::KEY_STOPCD.0 => (0x0C, 0xB7),
        _ => (0xFF07, code),
    }
}

fn output_device() -> std::io::Result<VirtualDevice> {
    let mut keys = AttributeSet::<KeyCode>::new();
    for &(_, code) in KEYS {
        keys.insert(code);
    }
    for code in [
        KeyCode::BTN_LEFT, KeyCode::BTN_RIGHT, KeyCode::BTN_MIDDLE,
        KeyCode::BTN_SIDE, KeyCode::BTN_EXTRA, KeyCode::KEY_VOLUMEUP,
        KeyCode::KEY_VOLUMEDOWN, KeyCode::KEY_MUTE,
        KeyCode::KEY_PLAYPAUSE, KeyCode::KEY_NEXTSONG,
        KeyCode::KEY_PREVIOUSSONG, KeyCode::KEY_STOPCD,
        KeyCode::KEY_BACK, KeyCode::KEY_FORWARD, KeyCode::KEY_REFRESH,
    ] {
        keys.insert(code);
    }
    let mut rel = AttributeSet::<RelativeAxisCode>::new();
    rel.insert(RelativeAxisCode::REL_X);
    rel.insert(RelativeAxisCode::REL_Y);
    rel.insert(RelativeAxisCode::REL_WHEEL);
    rel.insert(RelativeAxisCode::REL_HWHEEL);
    VirtualDevice::builder()?
        .name("neuron virtual input")
        .with_keys(&keys)?
        .with_relative_axes(&rel)?
        .build()
}

static OUTPUT: OnceLock<Mutex<Option<VirtualDevice>>> = OnceLock::new();
static GRABBED: OnceLock<Mutex<HashMap<CanonicalPid, usize>>> = OnceLock::new();
static DOWN: OnceLock<Mutex<HashMap<PathBuf, HashSet<u16>>>> = OnceLock::new();
static MOTION: OnceLock<Mutex<Vec<mpsc::SyncSender<Motion>>>> = OnceLock::new();
static WHEEL: AtomicI32 = AtomicI32::new(0);
static LEFT_DOWN: AtomicI32 = AtomicI32::new(0);
static RIGHT_DOWN: AtomicI32 = AtomicI32::new(0);
static RIGHT_UP: AtomicI32 = AtomicI32::new(0);

// ── glyph-capture cursor freeze ───────────────────────────────────────────────────────────────
//
// While a glyph/radial capture is live, the trigger device's motion feeds the WEAVE — the pointer
// itself must hold still (the Windows twin `ClipCursor`s it away). On Linux the equivalent is
// dropping the grabbed device's REL events from the REPLAY (they still reach the capture channel
// through `note_relative`), so the compositor's cursor freezes for that device mid-capture and
// resumes untouched after.
static MOTION_CAPTURE: AtomicBool = AtomicBool::new(false);

/// Announce that a glyph capture is starting (`true`) or finished (`false`). Held for the whole
/// capture; the listener checks it per REL event, so a capture that ends by timeout or cancel
/// un-freezes the cursor on the next event.
pub fn set_motion_capture(active: bool) {
    MOTION_CAPTURE.store(active, Ordering::Relaxed);
}

pub fn motion_capture_active() -> bool {
    MOTION_CAPTURE.load(Ordering::Relaxed)
}

#[derive(Clone, Copy)]
pub struct Motion { pub dx: i32, pub dy: i32, pub at_ms: u32 }

fn motion_stamp() -> u32 {
    static EPOCH: OnceLock<std::time::Instant> = OnceLock::new();
    EPOCH.get_or_init(std::time::Instant::now).elapsed().as_millis() as u32
}

/// Motion events buffered per subscriber before the pump starts dropping.
 ///
 /// Large enough that a subscriber draining every few milliseconds (the glyph capture drains every
 /// 3 ms) never loses one; small enough that a subscriber that STOPS draining cannot grow memory
 /// without bound. Motion is inherently lossy — `drain` accumulates deltas — so a dropped event
 /// degrades a stroke, it never corrupts state.
const MOTION_BUFFER: usize = 1024;

pub fn observe_motion() -> mpsc::Receiver<Motion> {
    let (tx, rx) = mpsc::sync_channel(MOTION_BUFFER);
    MOTION.get_or_init(|| Mutex::new(Vec::new()))
        .lock().unwrap_or_else(std::sync::PoisonError::into_inner).push(tx);
    rx
}

pub fn note_relative(code: u16, value: i32) {
    let at_ms = motion_stamp();
    let motion = match code {
        c if c == RelativeAxisCode::REL_X.0 => Some(Motion { dx: value, dy: 0, at_ms }),
        c if c == RelativeAxisCode::REL_Y.0 => Some(Motion { dx: 0, dy: value, at_ms }),
        c if c == RelativeAxisCode::REL_WHEEL.0 => {
            WHEEL.fetch_add(value, Ordering::Relaxed);
            None
        }
        _ => None,
    };
    if let Some(motion) = motion {
        MOTION.get_or_init(|| Mutex::new(Vec::new()))
            .lock().unwrap_or_else(std::sync::PoisonError::into_inner)
            // `try_send`: never block the pump on a slow subscriber. Evict only the DEAD ones
            // (Disconnected): a Full subscriber is a live capture whose buffer momentarily
            // filled — evicting it would silently end that capture. The motion is dropped
            // for that subscriber this frame, and the next one lands when it drains.
            .retain(|tx| match tx.try_send(motion) {
                Ok(()) => true,
                Err(std::sync::mpsc::TrySendError::Full(_)) => true,
                Err(std::sync::mpsc::TrySendError::Disconnected(_)) => false,
            });
    }
}

pub fn note_mouse_button(code: u16, down: bool) {
    match (code, down) {
        (0x110, true) => { LEFT_DOWN.fetch_add(1, Ordering::Relaxed); }
        (0x111, true) => { RIGHT_DOWN.fetch_add(1, Ordering::Relaxed); }
        (0x111, false) => { RIGHT_UP.fetch_add(1, Ordering::Relaxed); }
        _ => {}
    }
}

pub fn take_wheel_ticks() -> i32 { WHEEL.swap(0, Ordering::Relaxed) }
pub fn take_click_edges() -> (i32, i32, i32) {
    (LEFT_DOWN.swap(0, Ordering::Relaxed), RIGHT_DOWN.swap(0, Ordering::Relaxed), RIGHT_UP.swap(0, Ordering::Relaxed))
}

pub fn note_physical_key(path: &Path, code: u16, down: bool) {
    let mut all = DOWN.get_or_init(|| Mutex::new(HashMap::new()))
        .lock().unwrap_or_else(std::sync::PoisonError::into_inner);
    let keys = all.entry(path.to_path_buf()).or_default();
    if down { keys.insert(code); } else { keys.remove(&code); }
}

pub fn forget_physical_device(path: &Path) {
    DOWN.get_or_init(|| Mutex::new(HashMap::new()))
        .lock().unwrap_or_else(std::sync::PoisonError::into_inner)
        .remove(path);
}

pub fn physical_key_down(vk: i32) -> bool {
    let code = match vk {
        0x01 => Some(KeyCode::BTN_LEFT.0),
        0x02 => Some(KeyCode::BTN_RIGHT.0),
        0x04 => Some(KeyCode::BTN_MIDDLE.0),
        0x05 => Some(KeyCode::BTN_SIDE.0),
        0x06 => Some(KeyCode::BTN_EXTRA.0),
        vk if (0..256).contains(&vk) => keycode_for_vk(vk as u16),
        _ => None,
    };
    code.is_some_and(|code| DOWN.get_or_init(|| Mutex::new(HashMap::new()))
        .lock().unwrap_or_else(std::sync::PoisonError::into_inner)
        .values().any(|keys| keys.contains(&code)))
}

pub fn note_grab(pid: CanonicalPid, grabbed: bool) {
    let mut all = GRABBED.get_or_init(|| Mutex::new(HashMap::new()))
        .lock().unwrap_or_else(std::sync::PoisonError::into_inner);
    if grabbed {
        *all.entry(pid).or_default() += 1;
    } else if let Some(count) = all.get_mut(&pid) {
        *count = count.saturating_sub(1);
        if *count == 0 { all.remove(&pid); }
    }
}

pub fn grabbed(pid: CanonicalPid) -> bool {
    GRABBED.get_or_init(|| Mutex::new(HashMap::new()))
        .lock().unwrap_or_else(std::sync::PoisonError::into_inner)
        .contains_key(&pid)
}

/// Can this session WRITE to /dev/uinput at all — the cheap half of `output_ready` that
/// creates nothing. Opening the node for write and dropping it proves access; the virtual
/// device itself is only minted by `output_ready` on the emit path, so a seam report or a
/// GUI render asking "could input work here?" does not manufacture hardware as a side effect.
pub fn output_writable() -> bool {
    std::fs::OpenOptions::new()
        .write(true)
        .open("/dev/uinput")
        .is_ok()
}

pub fn output_ready() -> bool {
    let output = OUTPUT.get_or_init(|| Mutex::new(None));
    let mut guard = output.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
    if guard.is_none() {
        *guard = output_device().ok();
    }
    guard.is_some()
}

pub fn emit(event: InputEvent) -> bool {
    if !crate::action::input_armed() || !output_ready() {
        return false;
    }
    let Some(output) = OUTPUT.get() else { return false };
    let mut guard = output.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
    let Some(device) = guard.as_mut() else { return false };
    if device.emit(&[event]).is_err() {
        *guard = None;
        return false;
    }
    true
}

pub fn emit_key(code: u16, down: bool) -> bool {
    emit(InputEvent::new(EventType::KEY.0, code, i32::from(down)))
}

/// Absolute cursor placement on the virtual screen, the ydotool-free way: a relative pointer
/// cannot ask the compositor where it is, but the screen EDGE is a reference everyone shares.
/// Park the cursor against the top-left corner (any overshoot clamps), then step to the target
/// with deltas small enough to sit in libinput's flat-acceleration zone — the recipe verified
/// against a live GNOME session, where compositors instead remap ABS axes through their own
/// tablet-space transforms. Target must be non-negative: the corner is (0,0) by construction.
pub fn move_to_absolute(x: i32, y: i32) -> Result<(), &'static str> {
    use evdev::RelativeAxisCode as R;
    if x < 0 || y < 0 {
        return Err("negative coordinates are outside the (0,0) corner this walk can reach");
    }
    if !output_ready() {
        return Err("uinput unavailable");
    }
    // Corner park: generous enough to reach the edge from any position even with a
    // lower-acceleration profile, small enough not to flood the input queue.
    const PARK_STEPS: u32 = 30;
    for _ in 0..PARK_STEPS {
        let ok = emit_relative(R::REL_X, -200) & emit_relative(R::REL_Y, -200);
        if !ok {
            return Err("uinput unavailable");
        }
        std::thread::sleep(std::time::Duration::from_millis(6));
    }
    std::thread::sleep(std::time::Duration::from_millis(60));
    // Step to (x, y) in the flat zone: 2-count deltas map ~1:1 to pixels.
    //
    // The step count is BOUNDED, and that is the whole safety argument for this function. An unbounded
    // `while x != 0` loop has an iteration count that IS the coordinate: `(2000000000, 2000000000)`
    // passes the `i32` clamp at the call site and would run roughly seventy days on a thread that never
    // returns, emitting two billion relative motion events into the compositor's queue — and because the
    // Python side gives up on `_act(timeout=…)`, a macro looping on the call would start a FRESH one of
    // those threads every iteration: unbounded threads and unbounded synthesized input, which is precisely
    // what the arm gate exists to bound.
    //
    // So: the budget is declared here, the loop counts against it, and a target that cannot be walked
    // within it is REFUSED rather than partially travelled. The budget is generous for any real screen
    // (see [`steps_for`], which derives the budget from the coordinate rather than guessing).
    const STEP: i32 = 2;
    let budget = steps_for(x, y);
    let mut x = x;
    let mut y = y;
    let mut taken = 0u32;
    while (x != 0 || y != 0) && taken < budget {
        let dx = x.signum() * x.abs().min(STEP);
        let dy = y.signum() * y.abs().min(STEP);
        let ok = (dx == 0 || emit_relative(R::REL_X, dx)) & (dy == 0 || emit_relative(R::REL_Y, dy));
        if !ok {
            return Err("uinput unavailable");
        }
        x -= dx;
        y -= dy;
        taken += 1;
        std::thread::sleep(std::time::Duration::from_millis(3));
    }
    // Anything left over is a target too far to walk: report failure, never a partial move reported as
    // success.
    if x == 0 && y == 0 {
        Ok(())
    } else {
        Err("target is beyond the bounded walk for one absolute move")
    }
}

/// How many steps this move is allowed, derived from the distance rather than picked.
///
/// One step covers `STEP` pixels, so the honest cost is `distance / STEP`, plus a margin for the tail.
/// The cap exists so a caller cannot buy unbounded work with a coordinate: the number is bounded by the
/// largest legitimate screen we support, not by what was asked for.
#[must_use]
pub fn steps_for(x: i32, y: i32) -> u32 {
    /// The largest screen we will walk to, in pixels. A desktop larger than this is refused by the bound
    /// rather than walked — see [`MAX_STEPS_FOR`].
    const MAX_PX: i32 = 16_384;
    const STEP: i32 = 2;
    let distance = (x.unsigned_abs()).max(y.unsigned_abs());
    if distance > MAX_PX as u32 {
        return 0;
    }
    distance / STEP as u32 + 1
}

pub fn emit_relative(code: RelativeAxisCode, value: i32) -> bool {
    emit(InputEvent::new(EventType::RELATIVE.0, code.0, value))
}

pub fn virtual_for_device(device: &Device) -> std::io::Result<VirtualDevice> {
    let mut builder = VirtualDevice::builder()?.name("neuron replay input");
    if let Some(original) = device.supported_keys() {
        let mut keys = AttributeSet::<KeyCode>::new();
        for key in original { keys.insert(key); }
        for &(_, key) in KEYS { keys.insert(key); }
        builder = builder.with_keys(&keys)?;
    }
    if let Some(axes) = device.supported_relative_axes() {
        builder = builder.with_relative_axes(axes)?;
    }
    if let Ok(axes) = device.get_absinfo() {
        for (code, info) in axes {
            builder = builder.with_absolute_axis(&evdev::UinputAbsSetup::new(code, info))?;
        }
    }
    if let Some(switches) = device.supported_switches() {
        builder = builder.with_switches(switches)?;
    }
    if let Some(misc) = device.misc_properties() {
        builder = builder.with_msc(misc)?;
    }
    builder.build()
}


#[cfg(test)]
mod tests {
    use super::steps_for;
    use super::{note_relative, observe_motion};
    use evdev::RelativeAxisCode;

    /// A subscriber that stops draining cannot wedge the pump or grow memory without bound.
    ///
    /// The old channel was unbounded: every motion event queued behind a wedged receiver, forever.
    /// Now the pump `try_send`s into a 1024-deep buffer and evicts on full — so 5000 events into a
    /// neglected subscription must finish fast (no block, ever) and a fresh subscriber must still
    /// receive new events afterwards.
    #[test]
    fn a_neglected_motion_subscriber_neither_blocks_nor_starves_the_next_one() {
        let _neglected = observe_motion(); // never drained
        let started = std::time::Instant::now();
        for _ in 0..5000 {
            note_relative(RelativeAxisCode::REL_X.0, 1);
        }
        assert!(
            started.elapsed() < std::time::Duration::from_secs(5),
            "5000 undrained events must not block the pump"
        );
        // The neglected subscription's buffer filled and stayed (Full retains it, dropping
        // frames); a fresh subscriber still receives new events.
        let fresh = observe_motion();
        note_relative(RelativeAxisCode::REL_X.0, 7);
        let got: Vec<_> = fresh.try_iter().collect();
        assert!(
            got.iter().any(|m| m.dx == 7),
            "a new subscriber receives events after the flood"
        );
    }



    /// A synthesized move is bounded by what a screen can be, not by what a caller asked for.
    ///
    /// Without the budget the loop's iteration count IS the coordinate: `(2000000000, 2000000000)`
    /// passes the `i32` clamp at the call site and means about seventy days emitting two billion motion
    /// events, with a macro looping on the call starting a fresh thread of those every iteration.
    #[test]
    fn a_synthesized_move_has_a_budget_and_a_coordinate_past_it_gets_none() {
        // A real screen: 4K, walked two pixels per step, and the budget covers it with room to spare.
        let budget = steps_for(3840, 2160);
        assert!(budget >= 3840 / 2, "a 4K screen must be walkable: {budget} steps");
        assert!(budget < 8_000, "and the budget is not itself unbounded: {budget}");

        // The attack: a coordinate no display has. Refused outright, not slowly walked.
        assert_eq!(steps_for(i32::MAX, i32::MAX), 0, "an impossible coordinate gets no budget");
        assert_eq!(steps_for(i32::MAX, 0), 0);
        assert_eq!(steps_for(0, i32::MAX), 0);
        assert_eq!(steps_for(2_000_000_000, 2_000_000_000), 0);

        // Monotone, and never zero for a real target — including the origin, which needs no stepping.
        assert_eq!(steps_for(0, 0), 1);
        assert!(steps_for(100, 0) < steps_for(1000, 0), "further is further");
        assert!(steps_for(1000, 1000) < steps_for(2000, 2000));
        // Both axes step in the same iteration, so the budget is the LARGER axis — a diagonal costs no
        // more than its longer side, which is the point of stepping them together.
        assert_eq!(steps_for(1000, 0), steps_for(1000, 1000));
    }

    /// The shipped udev rule and its documented non-systemd fallback must differ ONLY in the tag
    /// or the MODE/GROUP clause. The fallback said `ATTRS{name}=="neuron *"` while the live rule said
    /// `"neuron*"` and
    /// the devices register as "neuron virtual input" / "neuron replay input" — so a user who
    /// followed the comment lost synthesized input entirely, silently, on the compositors the rule
    /// exists for. Read both lines out of the shipped file and compare their match expressions.
    #[test]
    fn the_documented_udev_fallback_matches_the_live_rule() {
        let path = concat!(env!("CARGO_MANIFEST_DIR"), "/../../packaging/linux/70-neuron.rules");
        let body = std::fs::read_to_string(path).expect("the shipped udev rules");
        // The MATCH expression is everything up to the permission clause: the fallback differs from
        // the live rule by its permissions (group vs seat tag) and by nothing else.
        let match_of = |line: &str| -> String {
            let start = line.find("KERNEL==").expect("a KERNEL match");
            let tail = &line[start..];
            // Either permission clause ends the match expression: the `uaccess` tag, or a MODE/GROUP
            // pair. Those are the ONLY differences the fallback is allowed to have.
            let cut = tail
                .find("TAG+=")
                .or_else(|| tail.find("MODE="))
                .or_else(|| tail.find("GROUP="))
                .unwrap_or(tail.len());
            tail[..cut].trim().trim_end_matches(',').to_string()
        };
        let live: Vec<String> = body
            .lines()
            .filter(|line| !line.trim_start().starts_with('#') && line.contains("KERNEL=="))
            .map(match_of)
            .collect();
        let fallback: Vec<String> = body
            .lines()
            .filter(|line| line.trim_start().starts_with("#KERNEL=="))
            .map(match_of)
            .collect();
        assert_eq!(live.len(), 5, "the live rule set changed: {live:?}");
        assert_eq!(fallback.len(), 5, "the documented fallback set changed: {fallback:?}");
        // Every documented rule must match a live one, in the same order.
        for (index, (documented, live)) in fallback.iter().zip(live.iter()).enumerate() {
            assert_eq!(documented, live, "fallback rule {index} drifted from the live one");
        }
    }

    use super::*;

    #[test]
    fn keyboard_map_round_trips_without_arming_input() {
        for &(usage, code) in KEYS {
            assert_eq!(keycode_for_usage(usage), Some(code.0));
            assert_eq!(hit_for_keycode(code.0), (0x07, usage));
        }
    }

    /// The reverse map is not a convenience: the private-button pool (firmware-assigned F13..F24)
    /// is identified by HID usage, so an event that arrives as a keycode has to find its way back or
    /// a failed button restore cannot be honoured on this platform at all. Round-trip every entry.
    #[test]
    fn the_reverse_key_map_answers_for_every_key_it_maps() {
        for &(usage, code) in KEYS {
            assert_eq!(usage_for_keycode(code.0), Some(usage), "usage 0x{usage:02x}");
        }
        // And it is honest about what it does not know: a keycode outside the table is unknown,
        // never silently reported as another key's usage.
        assert_eq!(usage_for_keycode(0xFFFF), None);
    }

    #[test]
    fn mouse_and_consumer_pages_are_distinct() {
        assert_eq!(hit_for_keycode(KeyCode::BTN_SIDE.0), (0x09, 4));
        assert_eq!(hit_for_keycode(KeyCode::KEY_VOLUMEUP.0), (0x0C, 0xE9));
    }
    /// The name/VK translator behind every synthesized key on Linux: plain names go through
    /// the HID table, numpad/media names through the alias table, unknowns refuse.
    #[test]
    fn keycode_for_name_covers_letters_numpad_and_media() {
        use evdev::KeyCode;
        assert_eq!(keycode_for_name("a"), Some(KeyCode::KEY_A.0));
        assert_eq!(keycode_for_name("A"), Some(KeyCode::KEY_A.0), "names fold case");
        assert_eq!(keycode_for_name("num0"), keycode_for_usage(0x62));
        for digit in 1..=9u16 {
            assert_eq!(
                keycode_for_name(&format!("num{digit}")),
                keycode_for_usage(0x58 + digit),
                "num{digit} rides usage {:#x}",
                0x58 + digit
            );
        }
        assert_eq!(keycode_for_name("volume-up"), Some(KeyCode::KEY_VOLUMEUP.0));
        assert_eq!(keycode_for_name("volume-down"), Some(KeyCode::KEY_VOLUMEDOWN.0));
        assert_eq!(keycode_for_name("media-play-pause"), Some(KeyCode::KEY_PLAYPAUSE.0));
        assert_eq!(keycode_for_name("definitely-not-a-key"), None);
        assert_eq!(keycode_for_name("num10"), None, "only num0..num9 exist");
    }

    #[test]
    fn keycode_for_vk_round_trips_through_key_param() {
        use evdev::KeyCode;
        // VK 'A' (0x41) -> param "a" -> KEY_A; VK space (0x20) -> KEY_SPACE via its param name.
        assert_eq!(keycode_for_vk(0x41), Some(KeyCode::KEY_A.0));
        assert_eq!(keycode_for_vk(0x20), Some(KeyCode::KEY_SPACE.0));
        assert_eq!(keycode_for_vk(0x10), Some(KeyCode::KEY_LEFTSHIFT.0), "VK_SHIFT names a shift key");
    }

}
